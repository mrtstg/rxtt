use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rusqlite::Connection;
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(10);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("rxtt-mcp-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Client {
    server: Child,
    lines: Receiver<String>,
    next_id: u64,
}

impl Client {
    fn start(database: &Path, config: &Path) -> Self {
        let mut server = Command::new(env!("CARGO_BIN_EXE_rxtt"))
            .arg("--config")
            .arg(config)
            .args(["mcp", "--database"])
            .arg(database)
            .env_remove("DISPLAY")
            .env("TZ", "UTC")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = server.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if sender.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            server,
            lines,
            next_id: 1,
        };
        let result = client.request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "rxtt test", "version": "1"}
            }),
        );
        assert_eq!(result["protocolVersion"], "2025-11-25");
        assert_eq!(result["serverInfo"]["name"], "rxtt");
        assert_eq!(result["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert!(result["capabilities"]["tools"].is_object());
        client.send(json!({"jsonrpc":"2.0", "method":"notifications/initialized"}));
        client
    }

    fn send(&mut self, message: Value) {
        let input = self.server.stdin.as_mut().unwrap();
        writeln!(input, "{message}").unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}));
        let line = self
            .lines
            .recv_timeout(TIMEOUT)
            .expect("MCP response on stdout");
        let message: Value = serde_json::from_str(&line).expect("stdout must contain MCP JSON");
        assert_eq!(message["id"], id);
        assert!(message["result"].is_object(), "{message}");
        message["result"].clone()
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name":name, "arguments":arguments}))
    }

    fn data(&mut self, name: &str, arguments: Value) -> Value {
        let result = self.call(name, arguments);
        assert_ne!(result["isError"], true, "{result}");
        let data = &result["structuredContent"];
        assert!(data.is_object(), "{result}");
        let fallback: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(data, &fallback);
        data.clone()
    }

    fn finish(mut self) {
        drop(self.server.stdin.take());
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.server.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "server did not exit after stdin EOF"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

fn seed(path: &Path) {
    let database = Connection::open(path).unwrap();
    database.execute_batch(
        "PRAGMA user_version = 1;
         CREATE TABLE activity_interval (
            id INTEGER PRIMARY KEY, state TEXT, started_at INTEGER, ended_at INTEGER,
            initial_title TEXT, app_id TEXT, initial_pid INTEGER,
            initial_wm_instance TEXT, initial_executable TEXT, initial_wm_class TEXT,
            initial_window_id INTEGER, tracker_interval_id INTEGER NOT NULL DEFAULT 1,
            start_reason TEXT NOT NULL DEFAULT 'start', end_reason TEXT NOT NULL DEFAULT 'end'
         );
         CREATE TABLE window_metadata_change (
            id INTEGER PRIMARY KEY, interval_id INTEGER, observed_at INTEGER, window_id INTEGER,
            title TEXT, app_id TEXT,
            pid INTEGER, wm_instance TEXT, executable TEXT, wm_class TEXT
         );
         INSERT INTO activity_interval
            (id, state, started_at, ended_at, initial_title, app_id, initial_pid,
             initial_wm_instance, initial_executable, initial_wm_class, initial_window_id)
         VALUES
            (1, 'active', 10, 30, 'first title', 'Editor', 1001, 'editor', '/usr/bin/editor', 'EditorClass', 42),
            (2, 'idle', 30, 40, NULL, 'Idle', NULL, NULL, NULL, NULL, NULL),
            (3, 'active', 60, 80, NULL, 'Browser', NULL, NULL, NULL, NULL, NULL),
            (4, 'active', 100, 90, 'invalid', 'Browser', NULL, NULL, NULL, NULL, NULL);",
    ).unwrap();
    database
        .execute(
            "INSERT INTO window_metadata_change VALUES
                (1, 1, 20, 42, ?1, 'Editor', 1001, 'editor', '/usr/bin/editor', 'EditorClass'),
                (2, 1, 25, 42, ?1, 'Editor', 1002, 'editor-preview', NULL, 'EditorClass')",
            ["  original\nтема  "],
        )
        .unwrap();
}

#[test]
fn serves_activity_tools_over_stdio() {
    let root = TestDirectory::new();
    let database = root.0.join("history.sqlite3");
    let config = root.0.join("config.toml");
    let mut client = Client::start(&database, &config);
    let listed = client.request("tools/list", json!({}));
    let tools = listed["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 5);
    for name in [
        "rxtt_summary",
        "rxtt_timeline",
        "rxtt_gaps",
        "rxtt_intervals",
        "rxtt_window_metadata_changes",
    ] {
        let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert_eq!(tool["outputSchema"]["type"], "object");
        assert!(tool["inputSchema"]["properties"]["since"].is_object());
        let (filter, field, field_count) = match name {
            "rxtt_intervals" => ("state", "initial_wm_class", 14),
            "rxtt_window_metadata_changes" => ("interval_id", "wm_class", 10),
            _ => continue,
        };
        assert!(tool["inputSchema"]["properties"][filter].is_object());
        assert!(tool["inputSchema"]["properties"]["after_id"].is_object());
        let schema = &tool["outputSchema"];
        let items = &schema["properties"]["entries"]["items"];
        let row_schema = if let Some(reference) = items["$ref"].as_str() {
            schema
                .pointer(reference.strip_prefix('#').unwrap())
                .unwrap()
        } else {
            items
        };
        let properties = row_schema["properties"].as_object().unwrap();
        assert_eq!(properties.len(), field_count);
        assert!(properties.contains_key(field));
    }

    let day = json!({"since":"1970-01-01","until":"1970-01-01"});
    assert_eq!(client.call("rxtt_summary", day.clone())["isError"], true);
    assert!(!database.exists());
    seed(&database);

    let summary = client.data("rxtt_summary", day.clone());
    assert_eq!(summary["elapsed_seconds"], 86_400);
    assert_eq!(summary["active_seconds"], 40);
    assert_eq!(summary["excluded_intervals"], 1);
    assert_eq!(summary["unlogged_seconds"], 86_350);
    assert_eq!(
        summary["apps"],
        json!([
            {"app_id":"Browser", "duration_seconds":20},
            {"app_id":"Editor", "duration_seconds":20}
        ])
    );

    let timeline = client.data("rxtt_timeline", day.clone());
    assert_eq!(
        timeline["entries"],
        json!([
            {"started_at":10, "ended_at":30, "duration_seconds":20, "app_id":"Editor"},
            {"started_at":60, "ended_at":80, "duration_seconds":20, "app_id":"Browser"}
        ])
    );
    let mut titled = day.clone();
    titled["include_titles"] = json!(true);
    titled["limit"] = json!(1);
    let first = client.data("rxtt_timeline", titled.clone());
    assert_eq!(first["entries"][0]["title"], "first title");
    titled["offset"] = first["next_offset"].clone();
    assert_eq!(titled["offset"], 1);
    let second = client.data("rxtt_timeline", titled.clone());
    assert_eq!(second["entries"][0]["title"], "  original\nтема  ");
    titled["offset"] = second["next_offset"].clone();
    let third = client.data("rxtt_timeline", titled);
    assert_eq!(third["entries"][0].get("title"), Some(&Value::Null));
    assert!(third.get("next_offset").is_none());

    let mut with_metadata = day.clone();
    with_metadata["include_window_metadata"] = json!(true);
    let metadata = client.data("rxtt_timeline", with_metadata.clone());
    assert_eq!(
        metadata["entries"],
        json!([
            {"started_at":10, "ended_at":25, "duration_seconds":15, "app_id":"Editor",
             "pid":1001, "wm_instance":"editor", "executable":"/usr/bin/editor"},
            {"started_at":25, "ended_at":30, "duration_seconds":5, "app_id":"Editor",
             "pid":1002, "wm_instance":"editor-preview", "executable":null},
            {"started_at":60, "ended_at":80, "duration_seconds":20, "app_id":"Browser",
             "pid":null, "wm_instance":null, "executable":null}
        ])
    );
    with_metadata["include_titles"] = json!(true);
    let both = client.data("rxtt_timeline", with_metadata);
    assert_eq!(both["entries"].as_array().unwrap().len(), 4);
    assert_eq!(both["entries"][1]["title"], "  original\nтема  ");
    assert_eq!(both["entries"][1]["pid"], 1001);
    assert_eq!(both["entries"][2]["pid"], 1002);

    let gaps = client.data("rxtt_gaps", day);
    assert_eq!(gaps["unlogged_seconds"], 86_350);
    assert_eq!(
        gaps["entries"],
        json!([
            {"started_at":0, "ended_at":10, "duration_seconds":10},
            {"started_at":40, "ended_at":60, "duration_seconds":20},
            {"started_at":80, "ended_at":86_400, "duration_seconds":86_320}
        ])
    );
    assert_eq!(
        client.call("rxtt_gaps", json!({"limit":0}))["isError"],
        true
    );
    assert_eq!(
        client.call("rxtt_summary", json!({"since":"invalid"}))["isError"],
        true
    );
    assert_eq!(
        client.call(
            "rxtt_summary",
            json!({
                "since":"1970-01-02", "until":"1970-01-01"
            })
        )["isError"],
        true
    );
    for arguments in [json!({"limit": 501}), json!({"offset": -1})] {
        assert_eq!(client.call("rxtt_timeline", arguments)["isError"], true);
    }
    let gap_page = client.data(
        "rxtt_gaps",
        json!({"since":"1970-01-01", "until":"1970-01-01", "offset":1, "limit":1}),
    );
    assert_eq!(
        gap_page["entries"],
        json!([
            {"started_at":40, "ended_at":60, "duration_seconds":20}
        ])
    );
    assert_eq!(gap_page["next_offset"], 2);
    assert_eq!(gap_page["unlogged_seconds"], 86_350);

    let before = chrono::Utc::now();
    let today = client.data("rxtt_summary", json!({}));
    let after = chrono::Utc::now();
    let ended_at = today["ended_at"].as_i64().unwrap();
    assert!((before.timestamp()..=after.timestamp()).contains(&ended_at));
    let effective_date = chrono::DateTime::from_timestamp(ended_at, 0)
        .unwrap()
        .date_naive()
        .to_string();
    assert_eq!(today["since"], effective_date);
    assert_eq!(today["until"], effective_date);
    let future = client.data(
        "rxtt_summary",
        json!({"since":"9999-01-01","until":"9999-01-01"}),
    );
    assert_eq!(future["started_at"], future["ended_at"]);
    assert_eq!(future["apps"], json!([]));
    client.finish();
    assert!(!config.exists());
}

#[test]
fn raw_tools_expose_stored_rows_with_filters_and_id_pagination() {
    let root = TestDirectory::new();
    let database = root.0.join("history.sqlite3");
    let mut client = Client::start(&database, &root.0.join("config.toml"));
    assert_eq!(client.call("rxtt_intervals", json!({}))["isError"], true);
    assert!(!database.exists());
    seed(&database);

    let connection = Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "INSERT INTO activity_interval (id, state, started_at, ended_at, app_id)
         VALUES (5, 'idle', 86390, 86400, 'Idle'),
                (6, 'idle', 86400, 86400, 'Idle'),
                (7, 'active', 253370764800, 253370764810, 'Future'),
                (8, 'idle', 86410, 86390, 'Idle');
         INSERT INTO window_metadata_change (id, interval_id, observed_at, window_id, app_id)
         VALUES (3, 2, 35, 52, 'Idle'),
                (4, 5, 86400, 52, 'Idle'),
                (5, 4, 5, 54, 'Browser');",
        )
        .unwrap();

    let intervals = client.data("rxtt_intervals", json!({}));
    let ids = |page: &Value| {
        page["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&intervals), vec![1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(intervals["entries"][3]["started_at"], 100);
    assert_eq!(intervals["entries"][3]["ended_at"], 90);
    assert_eq!(intervals["entries"][6]["started_at"], 253370764800_i64);

    let idle = client.data("rxtt_intervals", json!({"state":"idle", "limit":2}));
    assert_eq!(ids(&idle), vec![2, 5]);
    assert_eq!(idle["next_after_id"], 5);
    assert_eq!(
        idle["entries"][0],
        json!({
            "id":2, "tracker_interval_id":1, "state":"idle", "started_at":30, "ended_at":40,
            "start_reason":"start", "end_reason":"end", "initial_window_id":null,
            "initial_title":null, "initial_wm_instance":null, "initial_wm_class":null,
            "initial_pid":null, "initial_executable":null, "app_id":"Idle"
        })
    );
    let rest = client.data(
        "rxtt_intervals",
        json!({"state":"idle", "limit":2, "after_id":idle["next_after_id"]}),
    );
    assert_eq!(ids(&rest), vec![6, 8]);
    assert!(rest.get("next_after_id").is_none());

    let first_day = client.data("rxtt_intervals", json!({"until":"1970-01-01"}));
    assert_eq!(ids(&first_day), vec![1, 2, 3, 4, 5, 8]);
    let next_day = client.data(
        "rxtt_intervals",
        json!({"since":"1970-01-02", "until":"1970-01-02"}),
    );
    assert_eq!(ids(&next_day), vec![6, 8]);
    assert_eq!(next_day["entries"][1]["ended_at"], 86_390);

    let events = client.data("rxtt_window_metadata_changes", json!({"limit":2}));
    assert_eq!(ids(&events), vec![1, 2]);
    assert_eq!(
        events["entries"][0],
        json!({
            "id":1, "interval_id":1, "observed_at":20, "window_id":42,
            "title":"  original\nтема  ", "wm_instance":"editor", "wm_class":"EditorClass",
            "pid":1001, "executable":"/usr/bin/editor", "app_id":"Editor"
        })
    );
    assert_eq!(events["entries"][0]["title"], events["entries"][1]["title"]);
    assert_eq!(events["entries"][1]["pid"], 1002);
    assert_eq!(events["entries"][1]["executable"], Value::Null);
    let last_events = client.data(
        "rxtt_window_metadata_changes",
        json!({"after_id":events["next_after_id"]}),
    );
    assert_eq!(ids(&last_events), vec![3, 4, 5]);
    assert_eq!(last_events["entries"][2]["observed_at"], 5);
    assert!(last_events.get("next_after_id").is_none());

    let parent = client.data(
        "rxtt_intervals",
        json!({"id":events["entries"][0]["interval_id"], "state":"active"}),
    );
    assert_eq!(
        parent["entries"][0],
        json!({
            "id":1, "tracker_interval_id":1, "state":"active", "started_at":10, "ended_at":30,
            "start_reason":"start", "end_reason":"end", "initial_window_id":42,
            "initial_title":"first title", "initial_wm_instance":"editor", "initial_wm_class":"EditorClass",
            "initial_pid":1001, "initial_executable":"/usr/bin/editor", "app_id":"Editor"
        })
    );
    let idle_events = client.data("rxtt_window_metadata_changes", json!({"interval_id":2}));
    assert_eq!(ids(&idle_events), vec![3]);
    assert_eq!(idle_events["entries"][0]["title"], Value::Null);
    let before_midnight = client.data(
        "rxtt_window_metadata_changes",
        json!({"until":"1970-01-01"}),
    );
    assert_eq!(ids(&before_midnight), vec![1, 2, 3, 5]);
    let from_midnight = client.data(
        "rxtt_window_metadata_changes",
        json!({"since":"1970-01-02"}),
    );
    assert_eq!(ids(&from_midnight), vec![4]);

    for arguments in [
        json!({"since":"invalid"}),
        json!({"since":"1970-01-02", "until":"1970-01-01"}),
        json!({"limit":501}),
    ] {
        assert_eq!(client.call("rxtt_intervals", arguments)["isError"], true);
    }
    client.finish();
}

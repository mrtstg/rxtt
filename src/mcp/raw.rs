use std::path::PathBuf;

use rusqlite::{Connection, named_params};

use super::{
    AppResult, Deserialize, Json, JsonSchema, Serialize, ToolResult, default_limit,
    open_database_read_only, parse_date, schemars, tool_error, validate_limit,
};
use crate::time::local_midnight;

#[derive(Deserialize, JsonSchema)]
pub(super) struct PageArgs {
    /// First included local date, YYYY-MM-DD. Omit for no lower date bound.
    since: Option<String>,
    /// Last included local date, YYYY-MM-DD. Omit for no upper date bound.
    until: Option<String>,
    /// Maximum number of rows to return.
    #[serde(default = "default_limit")]
    #[schemars(range(min = 1, max = 500))]
    limit: i64,
    /// Return rows with IDs strictly greater than this value. Use next_after_id from the previous page.
    after_id: Option<i64>,
}

impl PageArgs {
    pub(super) async fn read<T: Send + 'static>(
        self,
        database: PathBuf,
        query: impl FnOnce(&Connection, &Selection) -> AppResult<Page<T>> + Send + 'static,
    ) -> ToolResult<Page<T>> {
        let limit = validate_limit(self.limit)?;
        let since = parse_date("since", self.since.as_deref())?;
        let until = parse_date("until", self.until.as_deref())?;
        if let (Some(since), Some(until)) = (since, until)
            && until < since
        {
            return Err(tool_error("until must not be earlier than since".into()));
        }
        let bounds = || -> AppResult<_> {
            let start = since.map(local_midnight).transpose()?;
            let end = until
                .map(|date| {
                    local_midnight(date.succ_opt().ok_or("until is too late to represent")?)
                })
                .transpose()?;
            Ok(Selection {
                start: start.map(|time| time.timestamp()),
                end: end.map(|time| time.timestamp()),
                after_id: self.after_id,
                limit,
            })
        };
        let selection = bounds().map_err(|error| tool_error(error.to_string()))?;
        tokio::task::spawn_blocking(move || {
            let read = || -> AppResult<_> {
                let mut connection = open_database_read_only(&database)?;
                let transaction = connection.transaction()?;
                let page = query(&transaction, &selection)?;
                transaction.commit()?;
                Ok(page)
            };
            read().map_err(|error| tool_error(error.to_string()))
        })
        .await
        .map_err(|error| tool_error(format!("activity query worker failed: {error}")))?
        .map(Json)
    }
}

pub(super) struct Selection {
    start: Option<i64>,
    end: Option<i64>,
    after_id: Option<i64>,
    limit: usize,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(super) enum State {
    Active,
    Idle,
}

impl State {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Idle => "idle",
        }
    }
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct IntervalArgs {
    #[serde(flatten)]
    pub page: PageArgs,
    /// Limit results to this state. Omit to read both active and idle intervals.
    pub state: Option<State>,
    /// Exact database interval ID.
    pub id: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct MetadataArgs {
    #[serde(flatten)]
    pub page: PageArgs,
    /// Exact parent database interval ID.
    pub interval_id: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Page<T> {
    entries: Vec<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_after_id: Option<i64>,
}

impl<T> Page<T> {
    fn from_rows(
        rows: impl Iterator<Item = rusqlite::Result<T>>,
        limit: usize,
        id: impl FnOnce(&T) -> i64,
    ) -> rusqlite::Result<Self> {
        let mut entries = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        let next_after_id = if entries.len() > limit {
            entries.pop();
            entries.last().map(id)
        } else {
            None
        };
        Ok(Self {
            entries,
            next_after_id,
        })
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Interval {
    id: i64,
    tracker_interval_id: i64,
    state: String,
    started_at: i64,
    ended_at: i64,
    start_reason: String,
    end_reason: String,
    initial_window_id: Option<i64>,
    initial_title: Option<String>,
    initial_wm_instance: Option<String>,
    initial_wm_class: Option<String>,
    initial_pid: Option<i64>,
    initial_executable: Option<String>,
    app_id: String,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct MetadataChange {
    id: i64,
    interval_id: i64,
    observed_at: i64,
    window_id: i64,
    title: Option<String>,
    wm_instance: Option<String>,
    wm_class: Option<String>,
    pid: Option<i64>,
    executable: Option<String>,
    app_id: String,
}

pub(super) fn intervals(
    connection: &Connection,
    page: &Selection,
    state: Option<State>,
    id: Option<i64>,
) -> AppResult<Page<Interval>> {
    let mut statement = connection.prepare(
        "SELECT id, tracker_interval_id, state, started_at, ended_at, start_reason, end_reason,
                initial_window_id, initial_title, initial_wm_instance, initial_wm_class,
                initial_pid, initial_executable, app_id
         FROM main.activity_interval
         WHERE id >= COALESCE(:after_id, -9223372036854775808) AND id IS NOT :after_id
           AND (:id IS NULL OR id = :id)
           AND (:state IS NULL OR state = :state)
           AND (:start IS NULL OR MAX(started_at, ended_at) > :start
                OR (started_at = :start AND ended_at = :start))
           AND (:end IS NULL OR MIN(started_at, ended_at) < :end)
         ORDER BY id LIMIT :limit",
    )?;
    let rows = statement.query_map(
        named_params! {
            ":after_id": page.after_id, ":id": id, ":state": state.as_ref().map(State::as_str),
            ":start": page.start, ":end": page.end, ":limit": page.limit as i64 + 1,
        },
        |row| {
            Ok(Interval {
                id: row.get("id")?,
                tracker_interval_id: row.get("tracker_interval_id")?,
                state: row.get("state")?,
                started_at: row.get("started_at")?,
                ended_at: row.get("ended_at")?,
                start_reason: row.get("start_reason")?,
                end_reason: row.get("end_reason")?,
                initial_window_id: row.get("initial_window_id")?,
                initial_title: row.get("initial_title")?,
                initial_wm_instance: row.get("initial_wm_instance")?,
                initial_wm_class: row.get("initial_wm_class")?,
                initial_pid: row.get("initial_pid")?,
                initial_executable: row.get("initial_executable")?,
                app_id: row.get("app_id")?,
            })
        },
    )?;
    Ok(Page::from_rows(rows, page.limit, |row| row.id)?)
}

pub(super) fn metadata_changes(
    connection: &Connection,
    page: &Selection,
    interval_id: Option<i64>,
) -> AppResult<Page<MetadataChange>> {
    let mut statement = connection.prepare(
        "SELECT id, interval_id, observed_at, window_id, title, wm_instance, wm_class,
                pid, executable, app_id
         FROM main.window_metadata_change
         WHERE id >= COALESCE(:after_id, -9223372036854775808) AND id IS NOT :after_id
           AND (:interval_id IS NULL OR interval_id = :interval_id)
           AND (:start IS NULL OR observed_at >= :start)
           AND (:end IS NULL OR observed_at < :end)
         ORDER BY id LIMIT :limit",
    )?;
    let rows = statement.query_map(
        named_params! {
            ":after_id": page.after_id, ":interval_id": interval_id,
            ":start": page.start, ":end": page.end, ":limit": page.limit as i64 + 1,
        },
        |row| {
            Ok(MetadataChange {
                id: row.get("id")?,
                interval_id: row.get("interval_id")?,
                observed_at: row.get("observed_at")?,
                window_id: row.get("window_id")?,
                title: row.get("title")?,
                wm_instance: row.get("wm_instance")?,
                wm_class: row.get("wm_class")?,
                pid: row.get("pid")?,
                executable: row.get("executable")?,
                app_id: row.get("app_id")?,
            })
        },
    )?;
    Ok(Page::from_rows(rows, page.limit, |row| row.id)?)
}

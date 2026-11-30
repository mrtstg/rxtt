use std::path::Path;

use chrono::Local;
use rusqlite::{Connection, params};
use serde::Serialize;

use crate::Result;
use crate::presentation::{TextStyles, format_duration, format_period, format_title};
use crate::storage::open_database_read_only;
use crate::time::TimeRange;
use crate::unlogged::{Gap, load_unlogged};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WorkflowEntry {
    pub app_id: String,
    pub title: Option<String>,
    pub metadata: Option<WindowMetadata>,
    pub started_at: i64,
    pub ended_at: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WindowMetadata {
    pub pid: Option<i64>,
    pub wm_instance: Option<String>,
    pub executable: Option<String>,
}

impl WorkflowEntry {
    pub(crate) fn duration_seconds(&self) -> i64 {
        self.ended_at - self.started_at
    }
}

pub struct WorkflowOptions {
    pub no_ansi: bool,
    pub json: bool,
    pub verbose: bool,
}

pub fn print_workflow(path: &Path, range: TimeRange, options: WorkflowOptions) -> Result<()> {
    let WorkflowOptions {
        no_ansi,
        json,
        verbose,
    } = options;
    let now = Local::now().timestamp();
    let mut connection = open_database_read_only(path)?;
    let transaction = connection.transaction()?;
    crate::history::prepare_reader(&transaction, range)?;
    let entries = load_workflow(&transaction, range, true, false)?;
    let gaps = load_unlogged(&transaction, range, now)?;
    let excluded = crate::history::excluded_count(&transaction)?;
    transaction.commit()?;
    crate::history::warn_excluded(excluded);
    if json {
        println!(
            "{}",
            if verbose {
                render_verbose_json(&entries, &gaps)?
            } else {
                render_workflow_json(&entries)?
            }
        );
    } else {
        println!("{}", render_workflow(&entries, &gaps, range, !no_ansi));
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum VerboseEntry<'a> {
    Active(WorkflowJsonEntry<'a>),
    Unlogged {
        started_at: i64,
        ended_at: i64,
        duration_seconds: i64,
    },
}

fn render_verbose_json(entries: &[WorkflowEntry], gaps: &[Gap]) -> serde_json::Result<String> {
    let mut rows: Vec<_> = entries
        .iter()
        .map(|entry| {
            (
                entry.started_at,
                entry.ended_at,
                VerboseEntry::Active(entry.into()),
            )
        })
        .collect();
    rows.extend(gaps.iter().map(|gap| {
        (
            gap.started_at,
            gap.ended_at,
            VerboseEntry::Unlogged {
                started_at: gap.started_at,
                ended_at: gap.ended_at,
                duration_seconds: gap.duration_seconds(),
            },
        )
    }));
    rows.sort_by_key(|(start, end, _)| (*start, *end));
    serde_json::to_string_pretty(
        &rows
            .into_iter()
            .map(|(_, _, entry)| entry)
            .collect::<Vec<_>>(),
    )
}

#[derive(Serialize)]
struct WorkflowJsonEntry<'a> {
    app_id: &'a str,
    title: Option<&'a str>,
    started_at: i64,
    ended_at: i64,
    duration_seconds: i64,
}

impl<'a> From<&'a WorkflowEntry> for WorkflowJsonEntry<'a> {
    fn from(entry: &'a WorkflowEntry) -> Self {
        Self {
            app_id: &entry.app_id,
            title: entry.title.as_deref(),
            started_at: entry.started_at,
            ended_at: entry.ended_at,
            duration_seconds: entry.duration_seconds(),
        }
    }
}

fn render_workflow_json(entries: &[WorkflowEntry]) -> serde_json::Result<String> {
    serde_json::to_string_pretty(
        &entries
            .iter()
            .map(WorkflowJsonEntry::from)
            .collect::<Vec<_>>(),
    )
}

pub(crate) fn load_workflow(
    connection: &Connection,
    range: TimeRange,
    include_titles: bool,
    include_window_metadata: bool,
) -> Result<Vec<WorkflowEntry>> {
    let (metadata_columns, metadata_joins) = if include_window_metadata {
        (
            ", COALESCE(i.initial_pid, m.pid),
               COALESCE(i.initial_wm_instance, m.wm_instance),
               COALESCE(i.initial_executable, m.executable)",
            "LEFT JOIN main.activity_interval AS i ON s.metadata_id IS NULL AND i.id = s.interval_id
             LEFT JOIN main.window_metadata_change AS m ON m.id = s.metadata_id",
        )
    } else {
        ("", "")
    };
    let mut statement = connection.prepare(&format!(
        "SELECT s.app_id,
                CASE WHEN ?3 THEN s.title END,
                MAX(segment_start, ?1) AS started_at,
                MIN(segment_end, ?2) AS ended_at {metadata_columns}
         FROM valid_activity_title_segment AS s
         {metadata_joins}
         WHERE segment_end > ?1
           AND segment_start < ?2
           AND segment_end > segment_start
         ORDER BY started_at, ended_at, s.interval_id"
    ))?;
    let entries = statement
        .query_map(params![range.start, range.end, include_titles], |row| {
            Ok(WorkflowEntry {
                app_id: row.get(0)?,
                title: row.get(1)?,
                metadata: if include_window_metadata {
                    Some(WindowMetadata {
                        pid: row.get(4)?,
                        wm_instance: row.get(5)?,
                        executable: row.get(6)?,
                    })
                } else {
                    None
                },
                started_at: row.get(2)?,
                ended_at: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(merge_adjacent(entries))
}

fn merge_adjacent(entries: Vec<WorkflowEntry>) -> Vec<WorkflowEntry> {
    let mut merged: Vec<WorkflowEntry> = Vec::new();
    for entry in entries {
        if let Some(previous) = merged.last_mut()
            && previous.ended_at == entry.started_at
            && previous.app_id == entry.app_id
            && previous.title == entry.title
            && previous.metadata == entry.metadata
        {
            previous.ended_at = entry.ended_at;
        } else {
            merged.push(entry);
        }
    }
    merged
}

fn render_workflow(
    entries: &[WorkflowEntry],
    gaps: &[Gap],
    range: TimeRange,
    ansi: bool,
) -> String {
    let styles = TextStyles::new(ansi);
    let heading = if range.since == range.until {
        format!("Workflow for {}", range.since)
    } else {
        format!("Workflow from {} through {}", range.since, range.until)
    };
    let mut output = styles.header(&heading);
    if entries.is_empty() {
        output.push('\n');
        output.push_str(&styles.muted("No completed active intervals."));
    }

    let mut rows = Vec::new();
    for entry in entries {
        rows.push((
            entry.started_at,
            entry.ended_at,
            format!(
                "{}  {}  {}  {}",
                styles.time(&format_period(
                    entry.started_at,
                    entry.ended_at,
                    range.since != range.until
                )),
                styles.application(&crate::presentation::escape_terminal(&entry.app_id)),
                styles.title(&format_title(entry.title.as_deref())),
                styles.duration(&format_duration(entry.duration_seconds())),
            ),
        ));
    }
    rows.extend(
        gaps.iter()
            .map(|gap| (gap.started_at, gap.ended_at, gap.render(range, &styles))),
    );
    rows.sort_by_key(|(start, end, _)| (*start, *end));
    for (_, _, row) in rows {
        output.push('\n');
        output.push_str(&row);
    }
    output
}

#[cfg(test)]
mod tests {
    use crate::presentation::format_timestamp;
    use chrono::NaiveDate;

    use super::*;

    fn range(start: i64, end: i64, since: &str, until: &str) -> TimeRange {
        TimeRange {
            start,
            end,
            since: NaiveDate::parse_from_str(since, "%Y-%m-%d").unwrap(),
            until: NaiveDate::parse_from_str(until, "%Y-%m-%d").unwrap(),
        }
    }

    #[test]
    fn clock_corruption_is_excluded_before_building_workflow_segments() -> Result<()> {
        let connection = crate::history::tests::corrupted_history();
        let range = crate::history::tests::selection(61200, 72000);
        crate::history::prepare_reader(&connection, range)?;
        let entries = load_workflow(&connection, range, true, false)?;
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries
                .iter()
                .map(WorkflowEntry::duration_seconds)
                .sum::<i64>(),
            30
        );
        let json: serde_json::Value = serde_json::from_str(&render_workflow_json(&entries)?)?;
        assert_eq!(json[0]["title"], "valid");
        assert_eq!(json[1]["title"], "valid second");
        assert_eq!(json[0].as_object().unwrap().len(), 5);
        Ok(())
    }

    #[test]
    fn workflow_clips_orders_and_merges_exact_adjacent_segments() -> Result<()> {
        let connection = Connection::open_in_memory()?;
        connection.execute_batch(
            "CREATE TABLE valid_activity_title_segment (
                 interval_id INTEGER NOT NULL,
                 app_id TEXT NOT NULL,
                 title TEXT,
                 segment_start INTEGER NOT NULL,
                 segment_end INTEGER NOT NULL
             );
             INSERT INTO valid_activity_title_segment VALUES
                 (1, 'Alpha', 'same', 0, 10),
                 (2, 'Alpha', 'same', 10, 15),
                 (3, 'Alpha', 'other', 15, 20),
                 (4, 'Beta', NULL, 22, 30),
                 (5, 'Ignored', 'zero', 18, 18);",
        )?;

        let entries = load_workflow(
            &connection,
            range(5, 25, "1970-01-01", "1970-01-01"),
            true,
            false,
        )?;
        assert_eq!(
            entries,
            vec![
                WorkflowEntry {
                    app_id: "Alpha".into(),
                    title: Some("same".into()),
                    metadata: None,
                    started_at: 5,
                    ended_at: 15,
                },
                WorkflowEntry {
                    app_id: "Alpha".into(),
                    title: Some("other".into()),
                    metadata: None,
                    started_at: 15,
                    ended_at: 20,
                },
                WorkflowEntry {
                    app_id: "Beta".into(),
                    title: None,
                    metadata: None,
                    started_at: 22,
                    ended_at: 25,
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn workflow_does_not_merge_gaps_or_different_raw_titles() {
        let entries = merge_adjacent(vec![
            WorkflowEntry {
                app_id: "Example".into(),
                title: Some("first".into()),
                metadata: None,
                started_at: 0,
                ended_at: 5,
            },
            WorkflowEntry {
                app_id: "Example".into(),
                title: Some("second".into()),
                metadata: None,
                started_at: 5,
                ended_at: 10,
            },
            WorkflowEntry {
                app_id: "Example".into(),
                title: Some("second".into()),
                metadata: None,
                started_at: 11,
                ended_at: 15,
            },
        ]);
        assert_eq!(entries.len(), 3);
    }

    #[test]
    fn workflow_rendering_supports_plain_text_and_multiple_dates() {
        let entries = vec![WorkflowEntry {
            app_id: "Example".into(),
            title: None,
            metadata: None,
            started_at: 0,
            ended_at: 65,
        }];
        let rendered = render_workflow(
            &entries,
            &[],
            range(0, 86_400, "1970-01-01", "1970-01-02"),
            false,
        );
        assert!(rendered.starts_with("Workflow from 1970-01-01 through 1970-01-02"));
        assert!(rendered.contains(&format!(
            "{}–{}",
            format_timestamp(0, true),
            format_timestamp(65, true)
        )));
        assert!(rendered.contains("Example  \"<untitled>\"  1m 05s"));
        assert!(!rendered.contains("\u{1b}["));
    }

    #[test]
    fn empty_workflow_has_a_clear_message() {
        let rendered = render_workflow(&[], &[], range(0, 1, "1970-01-01", "1970-01-01"), false);
        assert!(rendered.contains("No completed active intervals."));
    }

    #[test]
    fn workflow_json_exports_clipped_entry_facts() {
        let json = render_workflow_json(&[WorkflowEntry {
            app_id: "Example".into(),
            title: None,
            metadata: None,
            started_at: 10,
            ended_at: 75,
        }])
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value,
            serde_json::json!([{
                "app_id": "Example",
                "title": null,
                "started_at": 10,
                "ended_at": 75,
                "duration_seconds": 65,
            }])
        );
    }
    #[test]
    fn unlogged_rows_are_chronological_and_verbose_json_is_typed() -> Result<()> {
        let entries = [WorkflowEntry {
            app_id: "Example".into(),
            title: None,
            metadata: None,
            started_at: 10,
            ended_at: 20,
        }];
        let gaps = [
            Gap {
                started_at: 0,
                ended_at: 10,
            },
            Gap {
                started_at: 20,
                ended_at: 30,
            },
        ];
        let selected = range(0, 30, "1970-01-01", "1970-01-01");
        let rendered = render_workflow(&entries, &gaps, selected, false);
        let lines: Vec<_> = rendered.lines().collect();
        assert!(lines[1].contains("Unlogged"));
        assert!(lines[2].contains("Example"));
        assert!(lines[3].contains("Unlogged"));
        assert!(!rendered.contains('\x1b'));
        let json: serde_json::Value = serde_json::from_str(&render_verbose_json(&entries, &gaps)?)?;
        assert_eq!(
            json[0],
            serde_json::json!({"kind": "unlogged", "started_at": 0, "ended_at": 10, "duration_seconds": 10})
        );
        assert_eq!(json[1]["kind"], "active");
        assert_eq!(json[1]["title"], serde_json::Value::Null);
        assert_eq!(json[2]["started_at"], 20);
        let empty = render_workflow(&[], &gaps, selected, false);
        assert!(empty.contains("No completed active intervals."));
        assert_eq!(empty.matches("Unlogged").count(), 2);
        Ok(())
    }
    #[test]
    fn json_keeps_raw_values_while_text_escapes_them() {
        let raw = "a\x1b[31m\n\u{202e}\\b";
        let entries = [WorkflowEntry {
            app_id: raw.into(),
            title: Some(raw.into()),
            metadata: None,
            started_at: 0,
            ended_at: 1,
        }];
        for json in [
            render_workflow_json(&entries).unwrap(),
            render_verbose_json(&entries, &[]).unwrap(),
        ] {
            let value: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(value[0]["app_id"], raw);
            assert_eq!(value[0]["title"], raw);
        }
        let text = render_workflow(
            &entries,
            &[],
            range(0, 1, "1970-01-01", "1970-01-01"),
            false,
        );
        assert_eq!(text.lines().count(), 2);
        assert!(!text.contains('\x1b'));
        assert!(text.contains("\\u{202e}"));
    }
}

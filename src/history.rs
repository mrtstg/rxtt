use rusqlite::{Connection, params};

use crate::Result;
use crate::time::TimeRange;

// Prepare once per reader, inside the transaction that will consume the result.
pub(crate) fn prepare_reader(connection: &Connection, range: TimeRange) -> Result<()> {
    // Both sides of the envelope can come from either the interval endpoints or
    // metadata. The EXISTS probes use the interval/observed-at index.
    connection.execute(
        "CREATE TEMP TABLE interval_health AS
         WITH candidates AS MATERIALIZED (
             SELECT i.id, i.state, i.started_at, i.ended_at, i.app_id, i.initial_title
             FROM main.activity_interval AS i
             WHERE (MAX(i.started_at, i.ended_at) >= ?1 OR EXISTS (
                 SELECT 1 FROM main.window_metadata_change AS m
                 WHERE m.interval_id = i.id AND m.observed_at >= ?1
             ))
             AND (MIN(i.started_at, i.ended_at) < ?2 OR EXISTS (
                 SELECT 1 FROM main.window_metadata_change AS m
                 WHERE m.interval_id = i.id AND m.observed_at < ?2
             ))
         ), ordered_metadata AS (
             SELECT m.interval_id, m.observed_at,
                    LAG(m.observed_at) OVER (PARTITION BY m.interval_id ORDER BY m.id) AS previous_at
             FROM candidates AS i
             CROSS JOIN main.window_metadata_change AS m ON m.interval_id = i.id
         ), metadata_health AS (
             SELECT interval_id, MIN(observed_at) AS first_at, MAX(observed_at) AS last_at,
                    MAX(CASE WHEN observed_at < previous_at THEN 1 ELSE 0 END) AS reversed
             FROM ordered_metadata GROUP BY interval_id
         )
         SELECT i.*,
                CASE WHEN i.ended_at < i.started_at
                       OR m.first_at < i.started_at OR m.last_at > i.ended_at
                       OR m.reversed = 1 THEN 1 ELSE 0 END AS invalid
         FROM candidates AS i
         LEFT JOIN metadata_health AS m ON m.interval_id = i.id",
        params![range.start, range.end],
    )?;
    connection.execute_batch(
        "CREATE TEMP VIEW valid_activity_interval AS
         SELECT * FROM interval_health WHERE invalid = 0;

         CREATE TEMP VIEW valid_activity_title_segment AS
         WITH title_points AS (
             SELECT id AS interval_id, app_id, initial_title AS title,
                    started_at AS segment_start, ended_at AS interval_end, NULL AS metadata_id
             FROM valid_activity_interval WHERE state = 'active'
             UNION ALL
             SELECT m.interval_id, m.app_id, m.title, m.observed_at, i.ended_at, m.id
             FROM valid_activity_interval AS i
             CROSS JOIN main.window_metadata_change AS m ON m.interval_id = i.id
             WHERE i.state = 'active'
         ), segments AS (
             SELECT interval_id, app_id, title, metadata_id, segment_start,
                    LEAD(segment_start, 1, interval_end) OVER (
                        PARTITION BY interval_id ORDER BY segment_start, COALESCE(metadata_id, 0)
                    ) AS segment_end
             FROM title_points
         )
         SELECT *, segment_end - segment_start AS duration_seconds FROM segments;",
    )?;
    Ok(())
}

pub(crate) fn excluded_count(connection: &Connection) -> Result<i64> {
    Ok(connection.query_row(
        "SELECT COUNT(*) FROM temp.interval_health WHERE invalid = 1",
        [],
        |row| row.get(0),
    )?)
}

pub(crate) fn warn_excluded(count: i64) {
    if count > 0 {
        eprintln!(
            "WARNING: excluded {count} interval(s) with inconsistent timestamps; exact durations cannot be recovered. Stored records are unchanged."
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::storage::open_database;
    use std::path::Path;

    pub(crate) fn corrupted_history() -> Connection {
        let connection = open_database(Path::new(":memory:")).unwrap();
        connection.execute_batch(
            "INSERT INTO activity_interval
             (id, tracker_interval_id, state, started_at, ended_at, start_reason, end_reason, app_id, initial_title)
             VALUES
             (1, 1, 'active', 61230, 61260, '', '', 'Alacritty', 'valid'),
             (10091, 2, 'active', 71990, 61224, '', '', 'Alacritty', 'nmtui'),
             (3, 3, 'active', 61300, 61400, '', '', 'Alacritty', 'out of bounds'),
             (4, 4, 'idle', 61500, 61600, '', '', 'Alacritty', 'reversed metadata'),
             (5, 5, 'active', 61700, 61700, '', '', 'Alacritty', 'zero');
             INSERT INTO window_metadata_change (interval_id, observed_at, window_id, title, app_id)
             VALUES
             (1, 61245, 1, 'valid second', 'Alacritty'),
             (10091, 61215, 1, './naive', 'Alacritty'),
             (3, 61401, 1, 'outside', 'Alacritty'),
             (4, 61580, 1, 'later', 'Alacritty'),
             (4, 61520, 1, 'earlier', 'Alacritty');",
        ).unwrap();
        connection
    }

    pub(crate) fn selection(start: i64, end: i64) -> TimeRange {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 9, 19).unwrap();
        TimeRange {
            start,
            end,
            since: date,
            until: date,
        }
    }

    #[test]
    fn validity_is_shared_by_intervals_segments_and_coverage() -> Result<()> {
        let connection = corrupted_history();
        prepare_reader(&connection, selection(61200, 72000))?;
        let ids: Vec<i64> = connection
            .prepare("SELECT id FROM valid_activity_interval ORDER BY id")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(ids, [1, 5]);
        let seconds: i64 = connection.query_row(
            "SELECT SUM(duration_seconds) FROM valid_activity_title_segment",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(seconds, 30);
        let gaps = crate::unlogged::load_unlogged(&connection, selection(61200, 72000), 72000)?;
        assert_eq!(
            gaps,
            [
                crate::unlogged::Gap {
                    started_at: 61200,
                    ended_at: 61230
                },
                crate::unlogged::Gap {
                    started_at: 61260,
                    ended_at: 72000
                },
            ]
        );
        // The historical schema and its corrupted record have not been rewritten.
        let seconds: i64 = connection.query_row(
            "SELECT ended_at - started_at FROM main.activity_interval WHERE id = 10091",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(seconds, -10766);
        Ok(())
    }

    #[test]
    fn warning_selection_uses_metadata_and_endpoint_envelopes() -> Result<()> {
        for (start, end, expected) in [
            (61200, 72000, 3),
            (61215, 61216, 1),
            (61216, 61217, 1),
            (61401, 61402, 2),
            (61200, 61215, 0),
            (71991, 72000, 0),
        ] {
            let connection = corrupted_history();
            prepare_reader(&connection, selection(start, end))?;
            assert_eq!(excluded_count(&connection)?, expected, "{start}..{end}");
        }
        Ok(())
    }
}

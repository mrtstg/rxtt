use rusqlite::{Connection, params};

use crate::Result;
use crate::time::TimeRange;

// TEMP views belong only to this reader connection, including when the database
// was opened read-only. The version-1 schema and original evidence stay intact.
pub(crate) fn prepare_reader(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TEMP VIEW interval_health AS
         WITH ordered_metadata AS (
             SELECT interval_id, observed_at,
                    LAG(observed_at) OVER (PARTITION BY interval_id ORDER BY id) AS previous_at
             FROM main.window_metadata_change
         ), metadata_health AS (
             SELECT interval_id, MIN(observed_at) AS first_at, MAX(observed_at) AS last_at,
                    MAX(CASE WHEN observed_at < previous_at THEN 1 ELSE 0 END) AS reversed
             FROM ordered_metadata GROUP BY interval_id
         )
         SELECT i.*,
                MIN(i.started_at, i.ended_at, COALESCE(m.first_at, i.started_at)) AS envelope_start,
                MAX(i.started_at, i.ended_at, COALESCE(m.last_at, i.ended_at)) AS envelope_end,
                CASE WHEN i.ended_at < i.started_at
                       OR m.first_at < i.started_at OR m.last_at > i.ended_at
                       OR m.reversed = 1 THEN 1 ELSE 0 END AS invalid
         FROM main.activity_interval AS i
         LEFT JOIN metadata_health AS m ON m.interval_id = i.id;

         CREATE TEMP VIEW valid_activity_interval AS
         SELECT * FROM interval_health WHERE invalid = 0;

         CREATE TEMP VIEW valid_activity_title_segment AS
         WITH title_points AS (
             SELECT id AS interval_id, app_id, initial_title AS title,
                    started_at AS segment_start, ended_at AS interval_end, 0 AS point_order
             FROM valid_activity_interval WHERE state = 'active'
             UNION ALL
             SELECT m.interval_id, m.app_id, m.title, m.observed_at, i.ended_at, m.id
             FROM main.window_metadata_change AS m
             JOIN valid_activity_interval AS i ON i.id = m.interval_id
             WHERE i.state = 'active'
         ), segments AS (
             SELECT interval_id, app_id, title, segment_start,
                    LEAD(segment_start, 1, interval_end) OVER (
                        PARTITION BY interval_id ORDER BY segment_start, point_order
                    ) AS segment_end
             FROM title_points
         )
         SELECT *, segment_end - segment_start AS duration_seconds FROM segments;",
    )?;
    Ok(())
}

pub(crate) fn excluded_count(connection: &Connection, range: TimeRange) -> Result<i64> {
    Ok(connection.query_row(
        "SELECT COUNT(*) FROM interval_health
         WHERE invalid = 1 AND envelope_end >= ?1 AND envelope_start < ?2",
        params![range.start, range.end],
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
        prepare_reader(&connection).unwrap();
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
        let connection = corrupted_history();
        assert_eq!(excluded_count(&connection, selection(61200, 72000))?, 3);
        assert_eq!(excluded_count(&connection, selection(61215, 61216))?, 1);
        assert_eq!(excluded_count(&connection, selection(61401, 61402))?, 2);
        assert_eq!(excluded_count(&connection, selection(61200, 61215))?, 0);
        assert_eq!(excluded_count(&connection, selection(71991, 72000))?, 0);
        Ok(())
    }
}

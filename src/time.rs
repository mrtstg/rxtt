use std::time::Instant;

use chrono::{DateTime, Local, NaiveDate, TimeZone};

#[derive(Clone, Copy, Debug)]
pub(crate) struct ClockObservation {
    pub wall: DateTime<Local>,
    pub mono: Instant,
}

impl ClockObservation {
    pub fn now() -> Self {
        Self {
            wall: Local::now(),
            mono: Instant::now(),
        }
    }

    pub fn discontinuous_since(self, previous: Self) -> bool {
        let wall_elapsed = self.wall.signed_duration_since(previous.wall);
        let mono_elapsed = chrono::Duration::from_std(self.mono.duration_since(previous.mono))
            .expect("monotonic observation gap fits chrono duration");
        wall_elapsed < chrono::Duration::zero()
            || (wall_elapsed - mono_elapsed).abs() > chrono::Duration::seconds(1)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TimeRange {
    pub start: i64,
    pub end: i64,
    pub since: NaiveDate,
    pub until: NaiveDate,
}

pub(crate) fn time_range(
    since: Option<NaiveDate>,
    until: Option<NaiveDate>,
) -> crate::Result<TimeRange> {
    time_range_for_date(since, until, Local::now().date_naive())
}

pub(crate) fn time_range_for_date(
    since: Option<NaiveDate>,
    until: Option<NaiveDate>,
    today: NaiveDate,
) -> crate::Result<TimeRange> {
    let since = since.unwrap_or(today);
    let until = until.unwrap_or(today);
    if until < since {
        return Err("--until must not be earlier than --since".into());
    }
    let end_date = until.succ_opt().ok_or("--until is too late to represent")?;
    Ok(TimeRange {
        start: local_midnight(since)?.timestamp(),
        end: local_midnight(end_date)?.timestamp(),
        since,
        until,
    })
}

pub(crate) fn local_midnight(date: NaiveDate) -> crate::Result<chrono::DateTime<Local>> {
    Local
        .from_local_datetime(&date.and_hms_opt(0, 0, 0).ok_or("invalid report date")?)
        .earliest()
        .ok_or_else(|| format!("cannot determine local midnight for {date}").into())
}

pub(crate) fn selected_elapsed_seconds(range: TimeRange, now: i64) -> i64 {
    range.end.min(now).saturating_sub(range.start).max(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn clock_discontinuities_compare_full_precision_wall_and_monotonic_time() {
        let previous = ClockObservation::now();
        for (wall_millis, mono_millis, expected) in [
            (250, 250, false),
            (1_250, 250, false),
            (1_251, 250, true),
            (0, 1_000, false),
            (0, 1_001, true),
            (-1, 250, true),
            (-10_799_750, 250, true),
            (10_800_250, 250, true),
        ] {
            let now = ClockObservation {
                wall: previous.wall + chrono::Duration::milliseconds(wall_millis),
                mono: previous.mono + Duration::from_millis(mono_millis),
            };
            assert_eq!(
                now.discontinuous_since(previous),
                expected,
                "{wall_millis}/{mono_millis}"
            );
        }
    }
}

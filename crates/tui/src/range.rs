//! Local-time ranges for the views.

use anyhow::Result;
use jiff::ZonedDateTime;

/// A range of local time with a label for display. Days are computed in the
/// system time zone, so a day with a DST change is 23 or 25 hours long.
pub struct Range {
    pub label: String,
    pub start: ZonedDateTime,
    pub end: ZonedDateTime,
}

impl Range {
    /// The day `offset` days from today (0 = today so far, -1 = yesterday,
    /// …). Past days run midnight to midnight.
    pub fn day(now: &ZonedDateTime, offset: u32) -> Result<Self> {
        let mut start = now.start_of_day()?;
        for _ in 0..offset {
            start = start.yesterday()?.start_of_day()?;
        }
        let end = if offset == 0 {
            now.clone()
        } else {
            start.tomorrow()?.start_of_day()?
        };
        let date = start.strftime("%a %-d %b");
        let label = match offset {
            0 => format!("Today, {date}"),
            1 => format!("Yesterday, {date}"),
            _ => date.to_string(),
        };
        Ok(Self { label, start, end })
    }

    /// Start and end as unix milliseconds.
    pub fn millis(&self) -> (i64, i64) {
        (
            self.start.timestamp().as_millisecond(),
            self.end.timestamp().as_millisecond(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn today_starts_at_local_midnight() {
        let now: ZonedDateTime = "2026-12-22T14:30[Asia/Kolkata]".parse().unwrap();
        let range = Range::day(&now, 0).unwrap();
        assert_eq!(range.label, "Today, Tue 22 Dec");
        assert_eq!(
            range.start.to_string(),
            "2026-12-22T00:00:00+05:30[Asia/Kolkata]"
        );
        assert_eq!(range.end, now);
    }

    #[test]
    fn past_days_run_midnight_to_midnight() {
        let now: ZonedDateTime = "2026-12-22T14:30[Asia/Kolkata]".parse().unwrap();
        let range = Range::day(&now, 2).unwrap();
        assert_eq!(range.label, "Sun 20 Dec");
        assert_eq!(
            range.start.to_string(),
            "2026-12-20T00:00:00+05:30[Asia/Kolkata]"
        );
        assert_eq!(
            range.end.to_string(),
            "2026-12-21T00:00:00+05:30[Asia/Kolkata]"
        );
    }

    #[test]
    fn yesterday_across_a_dst_change_is_23_hours() {
        // US clocks sprang forward on 8 March 2026.
        let now: ZonedDateTime = "2026-03-09T12:00[America/New_York]".parse().unwrap();
        let range = Range::day(&now, 1).unwrap();
        assert_eq!(range.label, "Yesterday, Sun 8 Mar");
        let (start, end) = range.millis();
        assert_eq!(end - start, 23 * 3_600_000);
    }
}

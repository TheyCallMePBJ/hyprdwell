//! Local-time ranges for the views.

use anyhow::Result;
use jiff::civil::Date;
use jiff::{ToSpan, ZonedDateTime};

/// How much time a view covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Period {
    #[default]
    Day,
    /// Monday to Sunday.
    Week,
    Month,
}

impl Period {
    pub fn name(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
        }
    }

    /// The first day of the period that contains `date`.
    fn first_day(self, date: Date) -> Result<Date> {
        Ok(match self {
            Self::Day => date,
            Self::Week => date.checked_sub(date.weekday().to_monday_zero_offset().days())?,
            Self::Month => date.first_of_month(),
        })
    }

    fn last_day(self, date: Date) -> Result<Date> {
        Ok(match self {
            Self::Day => date,
            Self::Week => self.first_day(date)?.checked_add(6.days())?,
            Self::Month => date.last_of_month(),
        })
    }

    /// `date` moved by `count` periods. Months clamp: 31 March − 1 month is
    /// 28 or 29 February.
    fn shift(self, date: Date, count: i32) -> Result<Date> {
        Ok(date.checked_add(match self {
            Self::Day => count.days(),
            Self::Week => count.weeks(),
            Self::Month => count.months(),
        })?)
    }
}

/// Which period is on screen: one containing `date`, or the current one.
/// Switching between day, week and month keeps the date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Position {
    pub period: Period,
    /// `None` follows today, also past midnight.
    pub date: Option<Date>,
}

impl Position {
    pub fn back(&mut self, today: Date) {
        if let Ok(date) = self.period.shift(self.date.unwrap_or(today), -1) {
            self.date = Some(date);
        }
    }

    /// Never goes past the current period.
    pub fn forward(&mut self, today: Date) {
        let Some(date) = self.date else { return };
        let next = self.period.shift(date, 1);
        self.date = next.ok().filter(|&next| {
            matches!(
                (self.period.first_day(next), self.period.first_day(today)),
                (Ok(next), Ok(current)) if next < current
            )
        });
    }
}

/// A range of local time with a label for display. Days are computed in the
/// system time zone, so a day with a DST change is 23 or 25 hours long.
pub struct Range {
    pub label: String,
    pub start: ZonedDateTime,
    /// The end of the period, or now if it isn't over.
    pub end: ZonedDateTime,
    /// Every day of the period, including those still to come.
    pub days: Vec<Date>,
}

impl Range {
    /// The `period` that contains `date`.
    pub fn new(period: Period, date: Date, now: &ZonedDateTime) -> Result<Self> {
        let today = now.date();
        let (first, last) = (period.first_day(date)?, period.last_day(date)?);
        let mut days = vec![first];
        while let Some(&day) = days.last().filter(|&&day| day < last) {
            days.push(day.tomorrow()?);
        }

        let start = midnight(first, now)?;
        let end = if last < today {
            midnight(last.tomorrow()?, now)?
        } else {
            now.clone()
        };

        let previous = period.first_day(period.shift(today, -1)?)?;
        let relative = if first == period.first_day(today)? {
            match period {
                Period::Day => "Today, ",
                Period::Week => "This week, ",
                Period::Month => "This month, ",
            }
        } else if first == previous {
            match period {
                Period::Day => "Yesterday, ",
                Period::Week => "Last week, ",
                Period::Month => "Last month, ",
            }
        } else {
            ""
        };
        let dates = match period {
            Period::Day => first.strftime("%a %-d %b").to_string(),
            Period::Week if first.month() == last.month() => {
                format!("{}–{}", first.day(), last.strftime("%-d %b"))
            }
            Period::Week => format!("{} – {}", first.strftime("%-d %b"), last.strftime("%-d %b")),
            Period::Month => first.strftime("%B").to_string(),
        };
        let year = if last.year() == today.year() || !relative.is_empty() {
            String::new()
        } else {
            format!(" {}", last.year())
        };
        Ok(Self {
            label: format!("{relative}{dates}{year}"),
            start,
            end,
            days,
        })
    }

    /// Start and end as unix milliseconds.
    pub fn millis(&self) -> (i64, i64) {
        (
            self.start.timestamp().as_millisecond(),
            self.end.timestamp().as_millisecond(),
        )
    }

    /// The local midnights around each of `days`, one more than there are
    /// days, as unix milliseconds.
    pub fn day_boundaries(&self) -> Result<Vec<i64>> {
        let mut out = Vec::with_capacity(self.days.len() + 1);
        for &day in &self.days {
            out.push(midnight(day, &self.start)?.timestamp().as_millisecond());
        }
        if let Some(last) = self.days.last() {
            let end = midnight(last.tomorrow()?, &self.start)?;
            out.push(end.timestamp().as_millisecond());
        }
        Ok(out)
    }

    /// The start of each local hour of each of `days`, 24 per day, plus the
    /// end of the last day, as unix milliseconds. An hour skipped by a clock
    /// change is empty, and a repeated one lasts two hours.
    pub fn hour_boundaries(&self) -> Result<Vec<i64>> {
        let zone = self.start.time_zone();
        let mut out = Vec::with_capacity(self.days.len() * 24 + 1);
        for &day in &self.days {
            for hour in 0..24 {
                let start = day.at(hour, 0, 0, 0).to_zoned_datetime(zone.clone())?;
                out.push(start.timestamp().as_millisecond());
            }
        }
        out.extend(self.day_boundaries()?.last());
        Ok(out)
    }
}

/// The first instant of `date` in the time zone of `like`.
fn midnight(date: Date, like: &ZonedDateTime) -> Result<ZonedDateTime> {
    Ok(date.to_zoned_datetime(like.time_zone().clone())?)
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    fn at(s: &str) -> ZonedDateTime {
        s.parse().unwrap()
    }

    fn range(period: Period, day: Date, now: &str) -> (String, String, String) {
        let r = Range::new(period, day, &at(now)).unwrap();
        let short = |z: &ZonedDateTime| z.strftime("%Y-%m-%d %H:%M").to_string();
        (r.label.clone(), short(&r.start), short(&r.end))
    }

    fn row(label: &str, start: &str, end: &str) -> (String, String, String) {
        (label.into(), start.into(), end.into())
    }

    /// A Tuesday.
    const NOW: &str = "2026-12-22T14:30[Asia/Kolkata]";

    #[test]
    fn days() {
        assert_eq!(
            range(Period::Day, date(2026, 12, 22), NOW),
            row("Today, Tue 22 Dec", "2026-12-22 00:00", "2026-12-22 14:30")
        );
        assert_eq!(
            range(Period::Day, date(2026, 12, 21), NOW),
            row(
                "Yesterday, Mon 21 Dec",
                "2026-12-21 00:00",
                "2026-12-22 00:00"
            )
        );
        assert_eq!(
            range(Period::Day, date(2025, 12, 20), NOW),
            row("Sat 20 Dec 2025", "2025-12-20 00:00", "2025-12-21 00:00")
        );
    }

    #[test]
    fn weeks_run_monday_to_sunday() {
        assert_eq!(
            range(Period::Week, date(2026, 12, 22), NOW),
            row(
                "This week, 21–27 Dec",
                "2026-12-21 00:00",
                "2026-12-22 14:30"
            )
        );
        // A Sunday belongs to the week that started six days earlier.
        assert_eq!(
            range(Period::Week, date(2026, 12, 20), NOW),
            row(
                "Last week, 14–20 Dec",
                "2026-12-14 00:00",
                "2026-12-21 00:00"
            )
        );
        assert_eq!(
            range(Period::Week, date(2026, 12, 1), NOW).0,
            "30 Nov – 6 Dec"
        );
    }

    #[test]
    fn months() {
        assert_eq!(
            range(Period::Month, date(2026, 12, 5), NOW),
            row(
                "This month, December",
                "2026-12-01 00:00",
                "2026-12-22 14:30"
            )
        );
        assert_eq!(
            range(Period::Month, date(2026, 11, 30), NOW),
            row(
                "Last month, November",
                "2026-11-01 00:00",
                "2026-12-01 00:00"
            )
        );
        assert_eq!(
            range(Period::Month, date(2025, 2, 10), NOW).0,
            "February 2025"
        );
        let r = Range::new(Period::Month, date(2026, 12, 5), &at(NOW)).unwrap();
        assert_eq!(r.days.len(), 31, "includes days still to come");
    }

    #[test]
    fn a_week_with_a_dst_change_has_a_23_hour_day() {
        // US clocks sprang forward on Sunday 8 March 2026.
        let now = at("2026-03-09T12:00[America/New_York]");
        let r = Range::new(Period::Week, date(2026, 3, 8), &now).unwrap();
        let hours: Vec<_> = r
            .day_boundaries()
            .unwrap()
            .windows(2)
            .map(|w| (w[1] - w[0]) / 3_600_000)
            .collect();
        assert_eq!(hours, [24, 24, 24, 24, 24, 24, 23]);
    }

    #[test]
    fn moving_stops_at_the_current_period() {
        let today = date(2026, 12, 22);
        let mut p = Position::default();
        p.forward(today);
        assert_eq!(p.date, None);
        p.back(today);
        assert_eq!(p.date, Some(date(2026, 12, 21)));
        p.forward(today);
        assert_eq!(p.date, None, "follows today again");

        // 24 Nov + 1 month would be after today, but it's this month.
        p.period = Period::Month;
        p.date = Some(date(2026, 11, 24));
        p.forward(today);
        assert_eq!(p.date, None);
    }

    #[test]
    fn switching_period_keeps_the_date() {
        let today = date(2026, 12, 22);
        let mut p = Position {
            period: Period::Week,
            date: None,
        };
        p.back(today);
        p.period = Period::Day;
        assert_eq!(p.date, Some(date(2026, 12, 15)), "same weekday");
        p.period = Period::Month;
        p.date = Some(date(2026, 3, 31));
        p.back(today);
        assert_eq!(p.date, Some(date(2026, 2, 28)));
    }

    #[test]
    fn hours_across_clock_changes() {
        let hours = |day: Date, now: &str| -> Vec<i64> {
            let r = Range::new(Period::Day, day, &at(now)).unwrap();
            let edges = r.hour_boundaries().unwrap();
            assert_eq!(edges.len(), 25);
            edges.windows(2).map(|w| (w[1] - w[0]) / 60_000).collect()
        };
        let mut spring = vec![60; 24];
        spring[2] = 0; // 02:00 doesn't exist
        assert_eq!(
            hours(date(2026, 3, 8), "2026-03-09T12:00[America/New_York]"),
            spring
        );
        let mut autumn = vec![60; 24];
        autumn[1] = 120; // 01:00 happens twice
        assert_eq!(
            hours(date(2026, 11, 1), "2026-11-02T12:00[America/New_York]"),
            autumn
        );
    }
}

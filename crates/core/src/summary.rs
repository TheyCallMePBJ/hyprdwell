//! Aggregation for summaries: where the time in a range went. Pure.

use std::collections::HashMap;

use crate::recorder::Interval;

/// Time spent in one app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppTotal {
    pub class: String,
    pub ms: i64,
}

/// Totals for the range `[start_ms, end_ms)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub start_ms: i64,
    pub end_ms: i64,
    pub total_ms: i64,
    /// Most time first; ties by class name.
    pub apps: Vec<AppTotal>,
}

/// Sums `intervals` per app, counting only the part inside the range.
#[must_use]
pub fn summarize(intervals: &[Interval], start_ms: i64, end_ms: i64) -> Summary {
    let mut by_class: HashMap<&str, i64> = HashMap::new();
    for interval in intervals {
        let ms = interval.end_ms.min(end_ms) - interval.start_ms.max(start_ms);
        if ms > 0 {
            *by_class.entry(&interval.focus.class).or_default() += ms;
        }
    }
    let mut apps: Vec<AppTotal> = by_class
        .into_iter()
        .map(|(class, ms)| AppTotal {
            class: class.to_owned(),
            ms,
        })
        .collect();
    apps.sort_by(|a, b| b.ms.cmp(&a.ms).then_with(|| a.class.cmp(&b.class)));
    Summary {
        start_ms,
        end_ms,
        total_ms: apps.iter().map(|a| a.ms).sum(),
        apps,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::Focus;

    fn iv(start_ms: i64, end_ms: i64, class: &str) -> Interval {
        Interval {
            start_ms,
            end_ms,
            focus: Focus {
                class: class.into(),
                title: String::new(),
                workspace: None,
                monitor: None,
            },
        }
    }

    fn totals(s: &Summary) -> Vec<(&str, i64)> {
        s.apps.iter().map(|a| (a.class.as_str(), a.ms)).collect()
    }

    #[test]
    fn sums_per_app_most_first() {
        let s = summarize(
            &[
                iv(0, 10, "kitty"),
                iv(10, 40, "zen"),
                iv(40, 50, "kitty"),
                iv(50, 70, "zed"),
            ],
            0,
            100,
        );
        assert_eq!(totals(&s), [("zen", 30), ("kitty", 20), ("zed", 20)]);
        assert_eq!(s.total_ms, 70);
    }

    #[test]
    fn counts_only_the_part_inside_the_range() {
        // An interval running past midnight counts toward each day separately.
        let s = summarize(&[iv(90, 130, "kitty"), iv(130, 300, "zen")], 100, 200);
        assert_eq!(totals(&s), [("zen", 70), ("kitty", 30)]);
        assert_eq!(s.total_ms, 100);
    }

    #[test]
    fn empty_range() {
        let s = summarize(&[iv(0, 50, "kitty")], 100, 200);
        assert!(s.apps.is_empty());
        assert_eq!(s.total_ms, 0);
    }
}

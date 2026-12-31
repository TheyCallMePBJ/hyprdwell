//! Aggregation for summaries: where the time in a range went. Pure.

use std::collections::HashMap;

use crate::apps::AppNames;
use crate::recorder::{Focus, Interval};
use crate::steam;

/// Time spent in one app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppTotal {
    pub class: String,
    /// The window title, only where the class is shared by different games
    /// (see [`steam::is_shared_class`]).
    pub title: Option<String>,
    pub ms: i64,
}

impl AppTotal {
    /// The name to show.
    #[must_use]
    pub fn name<'a>(&'a self, names: &'a AppNames) -> &'a str {
        match &self.title {
            Some(title) => title,
            None => names.name(&self.class),
        }
    }
}

/// Totals for the range `[start_ms, end_ms)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub start_ms: i64,
    pub end_ms: i64,
    pub total_ms: i64,
    /// Most time first; ties by class name, then title.
    pub apps: Vec<AppTotal>,
}

impl Summary {
    /// Splits the apps into those worth listing and a tail of brief ones to
    /// show as a single "N more" line: apps under `below_ms`, unless that
    /// would fold everything, or just one app.
    #[must_use]
    pub fn split_brief(&self, below_ms: i64) -> (&[AppTotal], &[AppTotal]) {
        let listed = self.apps.partition_point(|a| a.ms >= below_ms);
        match self.apps.split_at(listed) {
            (listed, rest) if !listed.is_empty() && rest.len() >= 2 => (listed, rest),
            _ => (&self.apps, &[]),
        }
    }
}

/// Sums `intervals` per app, counting only the part inside the range.
#[must_use]
pub fn summarize(intervals: &[Interval], start_ms: i64, end_ms: i64) -> Summary {
    let mut by_app: HashMap<(&str, Option<&str>), i64> = HashMap::new();
    for interval in intervals {
        let ms = interval.end_ms.min(end_ms) - interval.start_ms.max(start_ms);
        if ms > 0 {
            *by_app.entry(app(&interval.focus)).or_default() += ms;
        }
    }
    let mut apps: Vec<AppTotal> = by_app
        .into_iter()
        .map(|((class, title), ms)| AppTotal {
            class: class.to_owned(),
            title: title.map(str::to_owned),
            ms,
        })
        .collect();
    apps.sort_by(|a, b| {
        b.ms.cmp(&a.ms)
            .then_with(|| (&a.class, &a.title).cmp(&(&b.class, &b.title)))
    });
    Summary {
        start_ms,
        end_ms,
        total_ms: apps.iter().map(|a| a.ms).sum(),
        apps,
    }
}

/// What identifies the app: its class, and for a shared one the title.
fn app(focus: &Focus) -> (&str, Option<&str>) {
    let title = focus
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty() && steam::is_shared_class(&focus.class));
    (&focus.class, title)
}

/// Total time in each stretch between consecutive `boundaries` (ascending),
/// e.g. the midnights around the days of a week. Intervals that cross a
/// boundary count towards both sides.
#[must_use]
pub fn totals_between(intervals: &[Interval], boundaries: &[i64]) -> Vec<i64> {
    let mut totals = vec![0; boundaries.len().saturating_sub(1)];
    for interval in intervals {
        // The stretch the interval starts in, or the first one.
        let first = boundaries
            .partition_point(|&b| b <= interval.start_ms)
            .saturating_sub(1);
        for (total, edges) in totals.iter_mut().zip(boundaries.windows(2)).skip(first) {
            if edges[0] >= interval.end_ms {
                break;
            }
            let ms = interval.end_ms.min(edges[1]) - interval.start_ms.max(edges[0]);
            *total += ms.max(0);
        }
    }
    totals
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iv(start_ms: i64, end_ms: i64, class: &str) -> Interval {
        Interval {
            start_ms,
            end_ms,
            focus: Focus {
                class: class.into(),
                title: None,
                workspace: None,
                monitor: None,
            },
            idle: false,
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
    fn games_sharing_a_class_are_told_apart_by_title() {
        let titled = |start, end, class: &str, title: Option<&str>| {
            let mut interval = iv(start, end, class);
            interval.focus.title = title.map(str::to_owned);
            interval
        };
        let s = summarize(
            &[
                titled(0, 40, "steam_proton", Some("Balatro")),
                titled(40, 70, "steam_proton", Some("Celeste")),
                titled(70, 80, "steam_proton", Some("Balatro")),
                // Titles turned off, or not set yet.
                titled(80, 85, "steam_proton", None),
                titled(85, 90, "steam_proton", Some(" ")),
                titled(90, 95, "kitty", Some("vim")),
                titled(95, 99, "kitty", Some("tmux")),
            ],
            0,
            100,
        );
        let names = AppNames::default();
        let shown: Vec<_> = s.apps.iter().map(|a| (a.name(&names), a.ms)).collect();
        assert_eq!(
            shown,
            [
                ("Balatro", 50),
                ("Celeste", 30),
                ("steam_proton", 10),
                ("kitty", 9)
            ]
        );
    }

    #[test]
    fn split_brief_folds_only_a_real_tail() {
        let s = summarize(
            &[iv(0, 100, "zen"), iv(100, 105, "a"), iv(105, 108, "b")],
            0,
            1000,
        );
        let (listed, rest) = s.split_brief(50);
        assert_eq!((listed.len(), rest.len()), (1, 2));
        // One brief app isn't worth a "1 more" line.
        let s = summarize(&[iv(0, 100, "zen"), iv(100, 105, "a")], 0, 1000);
        assert_eq!(s.split_brief(50).1.len(), 0);
        // Nor is folding everything.
        let s = summarize(&[iv(0, 5, "a"), iv(5, 8, "b")], 0, 1000);
        assert_eq!(s.split_brief(50).1.len(), 0);
    }

    #[test]
    fn empty_range() {
        let s = summarize(&[iv(0, 50, "kitty")], 100, 200);
        assert_eq!(s.apps, Vec::<AppTotal>::new());
        assert_eq!(s.total_ms, 0);
    }

    #[test]
    fn totals_between_splits_at_boundaries() {
        let intervals = [
            iv(-50, 20, "before the first"),
            iv(90, 130, "across one"),
            iv(150, 160, "inside"),
            iv(190, 450, "across several and past the end"),
        ];
        assert_eq!(
            totals_between(&intervals, &[0, 100, 200, 300, 400]),
            [30, 50, 100, 100]
        );
        assert_eq!(totals_between(&intervals, &[0]), Vec::<i64>::new());
        assert_eq!(totals_between(&[], &[0, 1]), [0]);
    }
}

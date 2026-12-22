//! `hyprdwell`: the dashboard and CLI. Read-only over the daemon's database.
//!
//! `HYPRDWELL_DB` overrides the database path, as for the daemon.

use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};
use hyprdwell_core::apps::AppNames;
use hyprdwell_core::db::{self, Reader};
use hyprdwell_core::summary::{Summary, summarize};
use jiff::ZonedDateTime;
use serde_json::json;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Without a subcommand, opens the dashboard.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Print where your time went, for scripts and status bars.
    Summary(SummaryArgs),
}

#[derive(Args)]
struct SummaryArgs {
    /// Today so far (the default).
    #[arg(long, conflicts_with = "yesterday")]
    today: bool,
    /// Yesterday, midnight to midnight.
    #[arg(long)]
    yesterday: bool,
    /// Print JSON instead of plain text.
    #[arg(long)]
    json: bool,
}

fn main() -> Result<()> {
    match Cli::parse().command {
        None => bail!("the dashboard isn't implemented yet; try `hyprdwell summary`"),
        Some(Command::Summary(args)) => summary(&args),
    }
}

fn summary(args: &SummaryArgs) -> Result<()> {
    let now = ZonedDateTime::now();
    let range = if args.yesterday {
        Range::yesterday(&now)?
    } else {
        Range::today(&now)?
    };
    let (start_ms, end_ms) = range.millis();
    let reader = open_reader()?;
    let summary = summarize(&reader.intervals(start_ms, end_ms)?, start_ms, end_ms);
    if args.json {
        println!("{}", to_json(&summary, &range, &AppNames::load()));
    } else {
        print!("{}", to_text(&summary, &range.label, &AppNames::load()));
    }
    Ok(())
}

fn open_reader() -> Result<Reader> {
    let path = match std::env::var_os("HYPRDWELL_DB") {
        Some(path) => PathBuf::from(path),
        None => db::default_path()?,
    };
    Ok(Reader::open(&path)?)
}

/// A local-time range. Days are computed in the system time zone, so a day
/// with a DST change is 23 or 25 hours long.
struct Range {
    label: String,
    start: ZonedDateTime,
    end: ZonedDateTime,
}

impl Range {
    fn today(now: &ZonedDateTime) -> Result<Self> {
        Ok(Self {
            label: format!("Today, {}", now.strftime("%a %-d %b")),
            start: now.start_of_day()?,
            end: now.clone(),
        })
    }

    fn yesterday(now: &ZonedDateTime) -> Result<Self> {
        let end = now.start_of_day()?;
        let start = end.yesterday()?.start_of_day()?;
        Ok(Self {
            label: format!("Yesterday, {}", start.strftime("%a %-d %b")),
            start,
            end,
        })
    }

    fn millis(&self) -> (i64, i64) {
        (
            self.start.timestamp().as_millisecond(),
            self.end.timestamp().as_millisecond(),
        )
    }
}

/// Apps with less time than this are folded into one line in text output.
const FOLD_BELOW_MS: i64 = 60_000;

fn to_text(summary: &Summary, label: &str, names: &AppNames) -> String {
    let mut out = format!("{label}: {}\n", duration(summary.total_ms));
    if summary.apps.is_empty() {
        out.push_str("Nothing recorded.\n");
        return out;
    }
    out.push('\n');

    // Fold the long tail of brief apps (file dialogs, a glance at a mixer),
    // unless that would hide everything or fold a single app.
    let shown = summary.apps.partition_point(|a| a.ms >= FOLD_BELOW_MS);
    let (apps, rest) = match summary.apps.split_at(shown) {
        (shown, rest) if !shown.is_empty() && rest.len() >= 2 => (shown, rest),
        _ => (&summary.apps[..], &[][..]),
    };
    let mut lines: Vec<(i64, String)> = apps
        .iter()
        .map(|a| (a.ms, names.name(&a.class).to_owned()))
        .collect();
    if !rest.is_empty() {
        let ms = rest.iter().map(|a| a.ms).sum();
        lines.push((ms, format!("{} more under a minute", rest.len())));
    }

    let width = lines
        .iter()
        .map(|(ms, _)| duration(*ms).len())
        .max()
        .unwrap_or(0);
    for (ms, name) in lines {
        let percent = (ms * 100 + summary.total_ms / 2) / summary.total_ms;
        let _ = writeln!(out, "  {:>width$}  {percent:>3}%  {name}", duration(ms));
    }
    out
}

fn to_json(summary: &Summary, range: &Range, names: &AppNames) -> serde_json::Value {
    let rfc3339 = |z: &ZonedDateTime| z.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string();
    json!({
        "start": rfc3339(&range.start),
        "end": rfc3339(&range.end),
        "total_secs": summary.total_ms / 1000,
        "apps": summary.apps.iter().map(|a| json!({
            "class": a.class,
            "name": names.name(&a.class),
            "secs": a.ms / 1000,
        })).collect::<Vec<_>>(),
    })
}

/// `4h 05m`, `12m` or `45s`.
fn duration(ms: i64) -> String {
    let secs = ms / 1000;
    let (hours, minutes) = (secs / 3600, secs / 60 % 60);
    if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m")
    } else {
        format!("{secs}s")
    }
}

#[cfg(test)]
mod tests {
    use hyprdwell_core::summary::AppTotal;

    use super::*;

    #[test]
    fn durations() {
        assert_eq!(duration(0), "0s");
        assert_eq!(duration(59_999), "59s");
        assert_eq!(duration(60_000), "1m");
        assert_eq!(duration(3_599_000), "59m");
        assert_eq!(duration(3_600_000), "1h 00m");
        assert_eq!(duration(14_700_000), "4h 05m");
    }

    #[test]
    fn text_output() {
        let summary = Summary {
            start_ms: 0,
            end_ms: 0,
            total_ms: 4_000_000,
            apps: vec![
                AppTotal {
                    class: "app.zen_browser.zen".into(),
                    ms: 3_700_000,
                },
                AppTotal {
                    class: "com.mitchellh.ghostty".into(),
                    ms: 300_000,
                },
            ],
        };
        assert_eq!(
            to_text(&summary, "Today, Tue 22 Dec", &AppNames::default()),
            "Today, Tue 22 Dec: 1h 06m\n\
             \n  \
             1h 01m   93%  app.zen_browser.zen\n  \
             \x20   5m    8%  com.mitchellh.ghostty\n"
        );
    }

    #[test]
    fn text_output_folds_the_long_tail() {
        let app = |class: &str, ms| AppTotal {
            class: class.into(),
            ms,
        };
        let mut summary = Summary {
            start_ms: 0,
            end_ms: 0,
            total_ms: 3_660_000,
            apps: vec![
                app("zen", 3_600_000),
                app("steam", 30_000),
                app("mpv", 20_000),
                app("easyeffects", 10_000),
            ],
        };
        assert_eq!(
            to_text(&summary, "Today", &AppNames::default()),
            "Today: 1h 01m\n\
             \n  \
             1h 00m   98%  zen\n  \
             \x20   1m    2%  3 more under a minute\n"
        );
        // A single brief app isn't worth folding.
        summary.apps.truncate(2);
        assert!(to_text(&summary, "Today", &AppNames::default()).contains("steam"));
        // Nor is everything, early in the day.
        summary.apps.remove(0);
        assert!(to_text(&summary, "Today", &AppNames::default()).contains("steam"));
    }

    #[test]
    fn text_output_when_empty() {
        let summary = summarize(&[], 0, 1);
        assert_eq!(
            to_text(&summary, "Today, Tue 22 Dec", &AppNames::default()),
            "Today, Tue 22 Dec: 0s\nNothing recorded.\n"
        );
    }

    #[test]
    fn yesterday_across_a_dst_change_is_23_hours() {
        // US clocks sprang forward on 8 March 2026.
        let now: ZonedDateTime = "2026-03-09T12:00[America/New_York]".parse().unwrap();
        let range = Range::yesterday(&now).unwrap();
        assert_eq!(range.label, "Yesterday, Sun 8 Mar");
        let (start, end) = range.millis();
        assert_eq!(end - start, 23 * 3_600_000);
    }

    #[test]
    fn today_starts_at_local_midnight() {
        let now: ZonedDateTime = "2026-12-22T14:30[Asia/Kolkata]".parse().unwrap();
        let range = Range::today(&now).unwrap();
        assert_eq!(range.label, "Today, Tue 22 Dec");
        assert_eq!(
            range.start.to_string(),
            "2026-12-22T00:00:00+05:30[Asia/Kolkata]"
        );
        let json = to_json(&summarize(&[], 0, 1), &range, &AppNames::default());
        assert_eq!(json["start"], "2026-12-22T00:00:00+05:30");
        assert_eq!(json["end"], "2026-12-22T14:30:00+05:30");
    }
}

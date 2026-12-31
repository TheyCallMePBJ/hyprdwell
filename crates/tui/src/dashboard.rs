//! The interactive dashboard: where a day's, week's or month's time went.
//!
//! Rendering is a pure function of [`View`] so it can be tested against
//! ratatui's `TestBackend`; [`run`] adds the terminal and the event loop.

use std::time::{Duration, Instant};

use anyhow::Result;
use hyprdwell_core::apps::AppNames;
use hyprdwell_core::db::Reader;
use hyprdwell_core::summary::{Summary, summarize, totals_between};
use jiff::ZonedDateTime;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Margin, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::{DefaultTerminal, Frame};

use crate::chart::{self, Day};
use crate::heatmap::{self, Heatmap};
use crate::range::{Period, Position, Range};
use crate::{FOLD_BELOW_MS, duration};

/// How often to re-read the database. The daemon writes on every focus
/// change and every 30 s heartbeat, and a query takes a few milliseconds.
const REFRESH: Duration = Duration::from_secs(5);

/// Widest duration (`12h 34m`) and percentage (`100%`) columns.
const DURATION_WIDTH: usize = 7;
const PERCENT_WIDTH: usize = 4;

/// Shortest inner height that has room for the day chart above the apps.
const CHART_MIN_HEIGHT: u16 = 14;
const HEATMAP_MIN_HEIGHT: u16 = 15;

/// Opens the dashboard and runs until the user quits.
pub fn run(reader: Reader, names: AppNames) -> Result<()> {
    let mut app = App {
        reader,
        names,
        position: Position::default(),
        by_hour: false,
        view: View::default(),
    };
    app.reload();
    ratatui::run(|terminal| app.run(terminal))
}

struct App {
    reader: Reader,
    names: AppNames,
    position: Position,
    /// Weeks and months show a heatmap of hours instead of a bar per day.
    by_hour: bool,
    view: View,
}

/// Everything the screen shows.
#[derive(Default)]
struct View {
    period: Period,
    label: String,
    summary: Option<Summary>,
    /// Time per day; empty when showing a single day.
    days: Vec<Day>,
    /// Shown instead of the chart of `days`.
    heatmap: Option<Heatmap>,
    error: Option<String>,
}

impl App {
    fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        let mut loaded = Instant::now();
        loop {
            terminal.draw(|frame| render(frame, &self.view, &self.names))?;
            if !event::poll(REFRESH.saturating_sub(loaded.elapsed()))? {
                self.reload();
                loaded = Instant::now();
                continue;
            }
            // Anything else (resize, focus) just redraws.
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            let today = ZonedDateTime::now().date();
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(());
                }
                KeyCode::Char('d') => self.position.period = Period::Day,
                KeyCode::Char('w') => self.position.period = Period::Week,
                KeyCode::Char('m') => self.position.period = Period::Month,
                KeyCode::Tab if self.position.period != Period::Day => {
                    self.by_hour = !self.by_hour;
                }
                KeyCode::Left | KeyCode::Char('h') => self.position.back(today),
                KeyCode::Right | KeyCode::Char('l') => self.position.forward(today),
                KeyCode::Char('t') => self.position.date = None,
                KeyCode::Char('r') => {}
                _ => continue,
            }
            self.reload();
            loaded = Instant::now();
        }
    }

    /// Re-reads the selected period. Errors are shown on screen and the last
    /// good data stays, so a busy or briefly missing database isn't fatal.
    fn reload(&mut self) {
        match self.load(&ZonedDateTime::now()) {
            Ok(view) => self.view = view,
            Err(e) => self.view.error = Some(format!("{e:#}")),
        }
    }

    fn load(&self, now: &ZonedDateTime) -> Result<View> {
        let Position { period, date } = self.position;
        let range = Range::new(period, date.unwrap_or(now.date()), now)?;
        let (start, end) = range.millis();
        let intervals = self.reader.intervals(start, end)?;
        let days = if period == Period::Day {
            Vec::new()
        } else {
            let totals = totals_between(&intervals, &range.day_boundaries()?);
            range
                .days
                .iter()
                .zip(totals)
                .map(|(&date, ms)| Day {
                    date,
                    ms,
                    today: date == now.date(),
                })
                .collect()
        };
        let heatmap = if self.by_hour && period != Period::Day {
            let edges = range.hour_boundaries()?;
            let totals = totals_between(&intervals, &edges);
            Some(if period == Period::Week {
                Heatmap::of_days(&range.days, &totals, &edges, end)
            } else {
                Heatmap::of_weekdays(&range.days, &totals)
            })
        } else {
            None
        };
        Ok(View {
            period,
            label: range.label,
            summary: Some(summarize(&intervals, start, end)),
            days,
            heatmap,
            error: None,
        })
    }
}

fn render(frame: &mut Frame, view: &View, names: &AppNames) {
    let area = frame.area();
    let block = Block::bordered()
        .border_style(Style::new().dark_gray())
        .title_top(Line::from(" hyprdwell ").bold())
        .title_top(
            Line::from(format!(" {} ", view.label))
                .right_aligned()
                .reset(),
        )
        .title_bottom(Line::from(keys(view, area.width)).dark_gray().centered());
    let inner = block.inner(area).inner(Margin::new(1, 0));
    frame.render_widget(block, area);

    let mut lines = Vec::new();
    if let Some(error) = &view.error {
        lines.push(Line::from(error.as_str()).red());
    }
    let Some(summary) = &view.summary else {
        frame.render_widget(Paragraph::new(lines), inner);
        return;
    };
    if summary.apps.is_empty() {
        lines.push(Line::from("Nothing recorded.").dark_gray());
        frame.render_widget(Paragraph::new(lines), inner);
        return;
    }
    lines.push(headline(summary, &view.days, inner.width));
    lines.push(Line::default());

    let head = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    frame.render_widget(Paragraph::new(lines), inner);
    let mut rest = below(inner, head);
    if let Some(heatmap) = &view.heatmap {
        if inner.height >= HEATMAP_MIN_HEIGHT {
            heatmap.render(frame.buffer_mut(), rest);
            rest = below(rest, heatmap::ROWS + 1);
        }
    } else if !view.days.is_empty() && inner.height >= CHART_MIN_HEIGHT {
        let bars = ((inner.height - 8) / 2).clamp(3, 8);
        let area = Rect {
            height: bars + chart::EXTRA_ROWS,
            ..rest
        };
        chart::render(frame.buffer_mut(), area, &view.days);
        rest = below(rest, area.height + 1);
    }
    let apps = app_lines(summary, names, rest, usize::from(rest.height));
    frame.render_widget(Paragraph::new(apps), rest);
}

/// `area` without its top `rows`.
fn below(area: Rect, rows: u16) -> Rect {
    let rows = rows.min(area.height);
    Rect {
        y: area.y + rows,
        height: area.height - rows,
        ..area
    }
}

/// Key hints that fit between the corners of a `width` wide frame.
fn keys(view: &View, width: u16) -> String {
    let period = view.period.name();
    let (tab, short_tab) = match (view.period, &view.heatmap) {
        (Period::Day, _) => ("", ""),
        (_, None) => (" · tab hours", " · tab"),
        (_, Some(_)) => (" · tab days", " · tab"),
    };
    [
        format!(" d/w/m view{tab} · ←/→ {period} · t today · r refresh · q quit "),
        format!(" d/w/m view{tab} · ←/→ {period} · t today · q quit "),
        format!(" d/w/m{short_tab} · ←/→ · t today · q quit "),
        format!(" d/w/m{short_tab} · ←/→ · q quit "),
    ]
    .into_iter()
    .find(|keys| keys.chars().count() + 2 <= usize::from(width))
    .unwrap_or_else(|| " q quit ".into())
}

/// The total, and for several days the average over those with any time, so
/// days before hyprdwell was installed or still to come don't lower it.
fn headline(summary: &Summary, days: &[Day], width: u16) -> Line<'static> {
    let mut spans = vec![
        Span::from(duration(summary.total_ms)).bold(),
        Span::from(" active"),
    ];
    let used = days.iter().filter(|d| d.ms > 0).count();
    if used > 1 {
        let average = duration(summary.total_ms / i64::try_from(used).unwrap_or(i64::MAX));
        let room = usize::from(width).saturating_sub(Line::from(spans.clone()).width());
        let text = [
            format!(" · {average} a day over {used} days"),
            format!(" · {average} a day"),
        ]
        .into_iter()
        .find(|text| text.chars().count() <= room);
        spans.extend(text.map(|text| Span::from(text).dark_gray()));
    }
    Line::from(spans)
}

/// One line per app with a bar scaled to the busiest one, at most `room`
/// lines: brief apps, and whatever doesn't fit, fold into "N more".
fn app_lines(summary: &Summary, names: &AppNames, area: Rect, room: usize) -> Vec<Line<'static>> {
    if room == 0 {
        return Vec::new();
    }
    let (listed, rest) = summary.split_brief(FOLD_BELOW_MS);
    let fits = if listed.len() + usize::from(!rest.is_empty()) > room {
        room - 1
    } else {
        listed.len()
    };
    let mut rows: Vec<(i64, String, bool)> = listed[..fits]
        .iter()
        .map(|a| (a.ms, a.name(names).to_owned(), false))
        .collect();
    let folded = &summary.apps[fits..];
    if !folded.is_empty() {
        let ms = folded.iter().map(|a| a.ms).sum();
        rows.push((ms, format!("{} more", folded.len()), true));
    }

    let width = usize::from(area.width);
    let name_width = rows
        .iter()
        .map(|(_, name, _)| name.chars().count())
        .max()
        .unwrap_or(0)
        .min(24);
    let bar_width = width.saturating_sub(name_width + DURATION_WIDTH + PERCENT_WIDTH + 6);
    let max_ms = rows.iter().map(|(ms, _, _)| *ms).max().unwrap_or(1).max(1);

    rows.into_iter()
        .map(|(ms, name, folded)| {
            let percent = (ms * 100 + summary.total_ms / 2) / summary.total_ms.max(1);
            let name_style = if folded {
                Style::new().dark_gray()
            } else {
                Style::new()
            };
            let mut spans = vec![
                Span::styled(fit(&name, name_width), name_style),
                "  ".into(),
            ];
            if bar_width >= 4 {
                let bar = bar(ms, max_ms, bar_width);
                let pad = bar_width - bar.chars().count();
                spans.push(Span::styled(bar, Style::new().fg(Color::Cyan)));
                spans.push(" ".repeat(pad + 2).into());
            }
            spans.push(format!("{:>DURATION_WIDTH$}", duration(ms)).into());
            spans.push(Span::styled(
                format!("{percent:>PERCENT_WIDTH$}"),
                Style::new().dark_gray(),
            ));
            spans.push(Span::styled("%", Style::new().dark_gray()));
            Line::from(spans)
        })
        .collect()
}

/// `name` padded or truncated (with `…`) to exactly `width` characters.
fn fit(name: &str, width: usize) -> String {
    if name.chars().count() <= width {
        format!("{name:<width$}")
    } else {
        let mut cut: String = name.chars().take(width.saturating_sub(1)).collect();
        cut.push('…');
        cut
    }
}

/// A horizontal bar `ms / max_ms` of `width` cells long, drawn with eighth
/// blocks so its length is exact to 1/8 of a cell.
fn bar(ms: i64, max_ms: i64, width: usize) -> String {
    const PARTIAL: [char; 7] = ['▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    let cells = i64::try_from(width).unwrap_or(i64::MAX);
    let eighths = usize::try_from((ms * cells * 8 + max_ms / 2) / max_ms).unwrap_or(0);
    let mut bar = "█".repeat(eighths / 8);
    if eighths % 8 > 0 {
        bar.push(PARTIAL[eighths % 8 - 1]);
    }
    bar
}

#[cfg(test)]
mod tests {
    use hyprdwell_core::summary::AppTotal;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;

    fn summary(apps: &[(&str, i64)]) -> Summary {
        let apps: Vec<_> = apps
            .iter()
            .map(|&(class, ms)| AppTotal {
                class: class.into(),
                title: None,
                ms,
            })
            .collect();
        Summary {
            start_ms: 0,
            end_ms: 0,
            total_ms: apps.iter().map(|a| a.ms).sum(),
            apps,
        }
    }

    /// Renders `view` and returns the screen as text, one string per row.
    fn screen(view: &View, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render(frame, view, &AppNames::default()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    const MIN: i64 = 60_000;

    #[test]
    fn folds_what_does_not_fit() {
        let view = View {
            label: "Today".into(),
            summary: Some(summary(&[
                ("a", 50 * MIN),
                ("b", 40 * MIN),
                ("c", 30 * MIN),
                ("d", 20 * MIN),
                ("e", 10 * MIN),
            ])),
            ..View::default()
        };
        let rows = screen(&view, 40, 7);
        assert!(rows[3].starts_with("│ a "), "{rows:#?}");
        assert!(rows[4].contains(" b "));
        assert!(rows[5].contains("3 more"), "{rows:#?}");
    }

    #[test]
    fn narrow_terminals_drop_the_bars() {
        let view = View {
            label: "Today".into(),
            summary: Some(summary(&[("zen", 60 * MIN)])),
            ..View::default()
        };
        let rows = screen(&view, 24, 6);
        assert_eq!(rows[3], "│ zen   1h 00m 100%    │");
    }

    #[test]
    fn shows_errors_and_empty_days() {
        let view = View {
            label: "Sun 20 Dec".into(),
            summary: Some(summary(&[])),
            error: Some("database is locked".into()),
            ..View::default()
        };
        let rows = screen(&view, 40, 5);
        assert!(rows[1].contains("database is locked"));
        assert!(rows[2].contains("Nothing recorded."));
    }

    #[test]
    fn bars_are_exact_to_an_eighth() {
        assert_eq!(bar(100, 100, 4), "████");
        assert_eq!(bar(50, 100, 4), "██");
        assert_eq!(bar(10, 100, 4), "▍"); // 3.2 eighths → 3
        assert_eq!(bar(0, 100, 4), "");
    }

    #[test]
    fn renders_a_day() {
        let view = View {
            label: "Today, Tue 22 Dec".into(),
            summary: Some(summary(&[
                ("zen", 180 * MIN),
                ("jellyfin", 60 * MIN),
                ("ghostty", 15 * MIN),
                ("steam", 20_000),
                ("mpv", 10_000),
            ])),
            ..View::default()
        };
        assert_eq!(
            screen(&view, 56, 10),
            [
                "┌ hyprdwell ──────────────────────── Today, Tue 22 Dec ┐",
                "│ 4h 15m active                                        │",
                "│                                                      │",
                "│ zen       ███████████████████████████   3h 00m  70%  │",
                "│ jellyfin  █████████                     1h 00m  23%  │",
                "│ ghostty   ██▎                              15m   6%  │",
                "│ 2 more    ▏                                30s   0%  │",
                "│                                                      │",
                "│                                                      │",
                "└ d/w/m view · ←/→ day · t today · r refresh · q quit ─┘",
            ]
        );
    }

    /// Monday 21 December 2026 on, one entry per day.
    fn days(minutes: &[i64]) -> Vec<Day> {
        let mut date = jiff::civil::date(2026, 12, 21);
        minutes
            .iter()
            .map(|&m| {
                let day = Day {
                    date,
                    ms: m * MIN,
                    today: date.day() == 24,
                };
                date = date.tomorrow().unwrap();
                day
            })
            .collect()
    }

    fn week() -> View {
        View {
            period: Period::Week,
            label: "This week, 21–27 Dec".into(),
            summary: Some(summary(&[("zen", 600 * MIN), ("kitty", 300 * MIN)])),
            days: days(&[480, 240, 0, 180, 0, 0, 0]),
            ..View::default()
        }
    }

    #[test]
    fn renders_a_week_with_a_column_per_day() {
        assert_eq!(
            screen(&week(), 62, 17),
            [
                "┌ hyprdwell ─────────────────────────── This week, 21–27 Dec ┐",
                "│ 15h 00m active · 5h 00m a day over 3 days                  │",
                "│                                                            │",
                "│ 8h 00m                                                     │",
                "│ ████   4h 00m          3h 00m                              │",
                "│ ████    ▄▄▄▄            ▁▁▁▁                               │",
                "│ ████    ████            ████                               │",
                "│ Mon 21 Tue 22  Wed 23  Thu 24  Fri 25  Sat 26  Sun 27      │",
                "│                                                            │",
                "│ zen    ████████████████████████████████████  10h 00m  67%  │",
                "│ kitty  ██████████████████                     5h 00m  33%  │",
                "│                                                            │",
                "│                                                            │",
                "│                                                            │",
                "│                                                            │",
                "│                                                            │",
                "└─── d/w/m view · tab hours · ←/→ week · t today · q quit ───┘",
            ]
        );
    }

    #[test]
    fn low_terminals_drop_the_chart() {
        let rows = screen(&week(), 62, 12);
        assert!(rows[1].contains("5h 00m a day over 3 days"), "{rows:#?}");
        assert!(rows[3].contains("zen"), "{rows:#?}");
    }

    #[test]
    fn text_shortens_to_fit() {
        let rows = screen(&week(), 36, 17);
        assert!(
            rows[1].contains("15h 00m active · 5h 00m a day  "),
            "{rows:#?}"
        );
        assert!(
            rows[16].contains(" d/w/m · tab · ←/→ · q quit "),
            "{rows:#?}"
        );
        assert!(screen(&week(), 20, 17)[16].contains(" q quit "));
    }

    #[test]
    fn the_heatmap_replaces_the_day_chart() {
        let dates: Vec<_> = week().days.iter().map(|d| d.date).collect();
        let view = View {
            heatmap: Some(Heatmap::of_weekdays(&dates, &[60 * MIN; 7 * 24])),
            ..week()
        };
        let rows = screen(&view, 62, 17);
        assert!(rows[4].starts_with("│ Mon ████"), "{rows:#?}");
        assert!(rows[13].contains("zen"), "{rows:#?}");
        assert!(rows[16].contains("tab days"), "{rows:#?}");
        // Too low for the heatmap: the apps move up.
        assert!(screen(&view, 62, 16)[3].contains("zen"));
    }
}

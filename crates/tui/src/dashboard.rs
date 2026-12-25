//! The interactive dashboard: where a day's time went, per app.
//!
//! Rendering is a pure function of [`View`] so it can be tested against
//! ratatui's `TestBackend`; [`run`] adds the terminal and the event loop.

use std::time::{Duration, Instant};

use anyhow::Result;
use hyprdwell_core::apps::AppNames;
use hyprdwell_core::db::Reader;
use hyprdwell_core::summary::{Summary, summarize};
use jiff::ZonedDateTime;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Margin, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::{DefaultTerminal, Frame};

use crate::range::Range;
use crate::{FOLD_BELOW_MS, duration};

/// How often to re-read the database. The daemon writes on every focus
/// change and every 30 s heartbeat, and a query takes a few milliseconds.
const REFRESH: Duration = Duration::from_secs(5);

/// Widest duration (`12h 34m`) and percentage (`100%`) columns.
const DURATION_WIDTH: usize = 7;
const PERCENT_WIDTH: usize = 4;

const KEYS: &str = " ←/→ day · t today · r refresh · q quit ";

/// Opens the dashboard and runs until the user quits.
pub fn run(reader: Reader, names: AppNames) -> Result<()> {
    let mut app = App {
        reader,
        names,
        days_back: 0,
        view: View::default(),
    };
    app.reload();
    ratatui::run(|terminal| app.run(terminal))
}

struct App {
    reader: Reader,
    names: AppNames,
    /// 0 = today, 1 = yesterday, …
    days_back: u32,
    view: View,
}

/// Everything the screen shows.
#[derive(Default)]
struct View {
    label: String,
    summary: Option<Summary>,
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
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(());
                }
                KeyCode::Left | KeyCode::Char('h') => self.days_back += 1,
                KeyCode::Right | KeyCode::Char('l') => {
                    self.days_back = self.days_back.saturating_sub(1);
                }
                KeyCode::Char('t') => self.days_back = 0,
                KeyCode::Char('r') => {}
                _ => continue,
            }
            self.reload();
            loaded = Instant::now();
        }
    }

    /// Re-reads the selected day. Errors are shown on screen and the last
    /// good data stays, so a busy or briefly missing database isn't fatal.
    fn reload(&mut self) {
        let result = Range::day(&ZonedDateTime::now(), self.days_back).and_then(|range| {
            let (start, end) = range.millis();
            let intervals = self.reader.intervals(start, end)?;
            Ok((range.label, summarize(&intervals, start, end)))
        });
        match result {
            Ok((label, summary)) => {
                self.view = View {
                    label,
                    summary: Some(summary),
                    error: None,
                };
            }
            Err(e) => self.view.error = Some(format!("{e:#}")),
        }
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
        .title_bottom(Line::from(KEYS).dark_gray().centered());
    let inner = block.inner(area).inner(Margin::new(1, 0));
    frame.render_widget(block, area);

    let mut lines = Vec::new();
    if let Some(error) = &view.error {
        lines.push(Line::from(error.as_str()).red());
    }
    match &view.summary {
        None => {}
        Some(summary) if summary.apps.is_empty() => {
            lines.push(Line::from("Nothing recorded.").dark_gray());
        }
        Some(summary) => {
            lines.push(Line::from(vec![
                Span::from(duration(summary.total_ms)).bold(),
                Span::from(" active"),
            ]));
            lines.push(Line::default());
            let room = usize::from(inner.height).saturating_sub(lines.len());
            lines.extend(app_lines(summary, names, inner, room));
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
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
        .map(|a| (a.ms, names.name(&a.class).to_owned(), false))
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
            error: None,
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
            error: None,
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
            error: None,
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
                "└─────── ←/→ day · t today · r refresh · q quit ───────┘",
            ]
        );
    }
}

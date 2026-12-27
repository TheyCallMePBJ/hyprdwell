//! A column chart of active time per day.

use jiff::civil::Date;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};

use crate::duration;

/// Rows used besides the bars: a value above the tallest one, day labels.
pub const EXTRA_ROWS: u16 = 2;

/// Up to this many days, every bar has room for its own value.
const WEEK: usize = 7;

pub struct Day {
    pub date: Date,
    pub ms: i64,
    pub today: bool,
}

/// Draws one column per day into `area`, scaled to the busiest day. Weeks
/// label every bar with its time; months only the busiest.
pub fn render(buf: &mut Buffer, area: Rect, days: &[Day]) {
    let Ok(count) = u16::try_from(days.len()) else {
        return;
    };
    if count == 0 || area.width < count || area.height <= EXTRA_ROWS {
        return;
    }
    let week = days.len() <= WEEK;
    let cell = (area.width / count).min(if week { 12 } else { 4 });
    let bar_width = if week { cell / 2 } else { cell - 1 }.max(1);
    let rows = area.height - EXTRA_ROWS;
    let base = area.bottom() - 2; // the lowest bar row
    let max_ms = days.iter().map(|d| d.ms).max().unwrap_or(0).max(1);
    let busiest = days.iter().position(|d| d.ms == max_ms);

    let mut x = area.x;
    for (i, day) in days.iter().enumerate() {
        let eighths = eighths(day.ms, max_ms, rows);
        for row in 0..eighths.div_ceil(8) {
            let symbol = level(eighths - row * 8);
            for dx in 0..bar_width {
                buf.set_string(x + dx, base - row, symbol, Style::new().fg(Color::Cyan));
            }
        }

        let value_fits = week && cell >= 8;
        if day.ms > 0 && (value_fits || Some(i) == busiest) {
            let y = base - eighths.div_ceil(8);
            centered(buf, area, x, bar_width, y, &duration(day.ms), Style::new());
        }
        let style = if day.today {
            Style::new().bold()
        } else {
            Style::new().dark_gray()
        };
        if let Some(label) = label(day.date, week, cell) {
            centered(buf, area, x, bar_width, area.bottom() - 1, &label, style);
        }
        x += cell;
    }
}

/// The height of a bar in eighths of a row. Any time at all is visible.
fn eighths(ms: i64, max_ms: i64, rows: u16) -> u16 {
    if ms <= 0 {
        return 0;
    }
    let full = i64::from(rows) * 8;
    u16::try_from(((ms * full + max_ms / 2) / max_ms).max(1)).unwrap_or(0)
}

/// The block for a cell with `eighths` or more eighths filled from below.
fn level(eighths: u16) -> &'static str {
    match eighths {
        0 => " ",
        1 => "▁",
        2 => "▂",
        3 => "▃",
        4 => "▄",
        5 => "▅",
        6 => "▆",
        7 => "▇",
        _ => "█",
    }
}

fn label(date: Date, week: bool, cell: u16) -> Option<String> {
    match (week, cell) {
        (true, 7..) => Some(date.strftime("%a %-d").to_string()),
        (true, 4..) => Some(date.strftime("%a").to_string()),
        (true, _) => Some(date.strftime("%a").to_string().chars().take(1).collect()),
        (false, 3..) => Some(date.day().to_string()),
        // Too narrow for every number.
        (false, _) => (date.day() == 1 || date.day() % 5 == 0).then(|| date.day().to_string()),
    }
}

/// Writes `text` centered over the bar at `x`, kept inside `area`.
fn centered(buf: &mut Buffer, area: Rect, x: u16, bar: u16, y: u16, text: &str, style: Style) {
    let len = u16::try_from(text.chars().count()).unwrap_or(u16::MAX);
    if len > area.width {
        return;
    }
    let x = (x + bar / 2)
        .saturating_sub(len / 2)
        .clamp(area.x, area.right() - len);
    buf.set_string(x, y, text, style);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn month(ms: impl Fn(i8) -> i64, width: u16, height: u16) -> Vec<String> {
        let days: Vec<_> = (1..=31)
            .map(|d| Day {
                date: jiff::civil::date(2026, 12, d),
                ms: ms(d),
                today: d == 31,
            })
            .collect();
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        render(&mut buf, area, &days);
        (0..height)
            .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .map(|row| row.trim_end().to_owned())
            .collect()
    }

    const HOUR: i64 = 3_600_000;

    #[test]
    fn months_name_only_the_busiest_day() {
        let ms = |d| match d {
            2 => 4 * HOUR,
            30 => 8 * HOUR,
            31 => 1, // still visible
            _ => 0,
        };
        assert_eq!(
            month(ms, 62, 4),
            [
                "                                                       8h 00m",
                "                                                          █",
                "  █                                                       █ ▁",
                "1       5        10        15        20        25        30",
            ]
        );
    }

    #[test]
    fn does_not_draw_what_cannot_fit() {
        assert!(month(|_| HOUR, 30, 6).iter().all(String::is_empty));
        assert!(month(|_| HOUR, 62, 2).iter().all(String::is_empty));
        // Nothing recorded: labels only.
        assert!(month(|_| 0, 31, 4)[..3].iter().all(String::is_empty));
    }

    #[test]
    fn heights_are_exact_to_an_eighth() {
        assert_eq!(eighths(100, 100, 4), 32);
        assert_eq!(eighths(10, 100, 4), 3); // 3.2
        assert_eq!(eighths(1, 1_000_000, 4), 1);
        assert_eq!(eighths(0, 100, 4), 0);
    }
}

//! A heatmap of active time by weekday and hour.

use jiff::civil::Date;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};

/// Rows drawn: hours, seven weekdays, legend.
pub const ROWS: u16 = 9;

const HOURS: usize = 24;
const MINUTE: i64 = 60_000;

/// What fills an hour, from any time at all to (nearly) all of it. The scale
/// is fixed, so different weeks can be compared.
const LEVELS: [(i64, &str, &str); 4] = [
    (0, "░", "under 15m"),
    (15 * MINUTE, "▒", "15m+"),
    (30 * MINUTE, "▓", "30m+"),
    (45 * MINUTE, "█", "45m+"),
];

pub struct Heatmap {
    rows: Vec<Row>,
    /// What an hour's shade means.
    caption: &'static str,
}

struct Row {
    label: String,
    /// `None` for hours still to come.
    hours: Vec<Option<i64>>,
}

impl Heatmap {
    /// One row per day. `totals` has 24 entries per day, and `boundaries`
    /// their edges.
    pub fn of_days(days: &[Date], totals: &[i64], boundaries: &[i64], now_ms: i64) -> Self {
        let rows = days
            .iter()
            .zip(totals.chunks(HOURS).zip(boundaries.chunks(HOURS)))
            .map(|(day, (totals, starts))| Row {
                label: day.strftime("%a %-d").to_string(),
                hours: totals
                    .iter()
                    .zip(starts)
                    .map(|(&ms, &start)| (start <= now_ms).then_some(ms))
                    .collect(),
            })
            .collect();
        Self {
            rows,
            caption: "active per hour",
        }
    }

    /// One row per weekday: the average over its days with any time.
    pub fn of_weekdays(days: &[Date], totals: &[i64]) -> Self {
        let mut rows: Vec<Row> = Vec::with_capacity(7);
        for offset in 0..7 {
            let same_weekday = days
                .iter()
                .zip(totals.chunks(HOURS))
                .filter(|(day, _)| day.weekday().to_monday_zero_offset() == offset);
            let mut sums = vec![0; HOURS];
            let mut used = 0;
            let mut label = String::new();
            for (day, hours) in same_weekday {
                label = day.strftime("%a").to_string();
                if hours.iter().any(|&ms| ms > 0) {
                    used += 1;
                }
                for (sum, ms) in sums.iter_mut().zip(hours) {
                    *sum += ms;
                }
            }
            rows.push(Row {
                label,
                hours: sums.into_iter().map(|ms| Some(ms / used.max(1))).collect(),
            });
        }
        Self {
            rows,
            caption: "average per hour",
        }
    }

    pub fn render(&self, buf: &mut Buffer, area: Rect) {
        let label_width = self.rows.iter().map(|r| r.label.len()).max().unwrap_or(0);
        let label_width = u16::try_from(label_width).unwrap_or(u16::MAX);
        let left = label_width.saturating_add(1);
        let cell = (area.width.saturating_sub(left) / 24).min(4);
        if cell == 0 || area.height < ROWS {
            return;
        }
        // Leave a gap between hours where there's room for one.
        let filled = usize::from(if cell >= 3 { cell - 1 } else { cell });
        let dim = Style::new().fg(Color::DarkGray);

        let step = if cell == 1 { 6 } else { 3 };
        for hour in (0..24_u16).step_by(step) {
            let x = area.x + left + hour * cell;
            buf.set_string(x, area.y, hour.to_string(), dim);
        }
        for (row, y) in self.rows.iter().zip(area.y + 1..) {
            buf.set_string(area.x, y, &row.label, dim);
            for (ms, x) in row
                .hours
                .iter()
                .zip((area.x + left..).step_by(usize::from(cell)))
            {
                match ms {
                    None => {}
                    Some(0) => buf.set_string(x, y, "·", dim),
                    Some(ms) => {
                        let style = Style::new().fg(Color::Cyan);
                        buf.set_string(x, y, shade(*ms).repeat(filled), style);
                    }
                }
            }
        }
        self.render_legend(buf, area, dim);
    }

    fn render_legend(&self, buf: &mut Buffer, area: Rect, dim: Style) {
        let y = area.y + ROWS - 1;
        let long: usize = LEVELS.iter().map(|(_, _, text)| text.len() + 5).sum();
        let fits = self.caption.len() + long <= usize::from(area.width);
        let mut x = area.x;
        if fits {
            (x, _) = buf.set_stringn(x, y, self.caption, usize::from(area.width), dim);
            x += 2;
        }
        for (_, symbol, text) in LEVELS {
            let room = usize::from(area.right().saturating_sub(x));
            let text = if fits {
                text
            } else {
                text.trim_start_matches("under ")
            };
            let prefix = if fits || symbol != "░" { "" } else { "<" };
            let block = symbol.repeat(if fits { 2 } else { 1 });
            (x, _) = buf.set_stringn(x, y, block, room, Style::new().fg(Color::Cyan));
            let room = usize::from(area.right().saturating_sub(x));
            (x, _) = buf.set_stringn(x, y, format!(" {prefix}{text}  "), room, dim);
        }
    }
}

fn shade(ms: i64) -> &'static str {
    LEVELS
        .iter()
        .rev()
        .find(|(from, _, _)| ms >= *from)
        .map_or(" ", |(_, symbol, _)| symbol)
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    const HOUR: i64 = 60 * MINUTE;

    fn draw(map: &Heatmap, width: u16, height: u16) -> Vec<String> {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        map.render(&mut buf, area);
        (0..height)
            .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .map(|row| row.trim_end().to_owned())
            .collect()
    }

    /// Monday 21 December 2026 and the 13 days after it.
    fn fortnight() -> Vec<Date> {
        let mut days = vec![date(2026, 12, 21)];
        while days.len() < 14 {
            days.push(days.last().unwrap().tomorrow().unwrap());
        }
        days
    }

    #[test]
    fn shades_have_a_fixed_scale() {
        let shades: Vec<_> = [1, 14, 15, 29, 30, 44, 45, 60, 120]
            .map(|minutes| shade(minutes * MINUTE))
            .into();
        assert_eq!(shades.concat(), "░░▒▒▓▓███");
    }

    #[test]
    fn days_show_past_zeros_but_not_the_future() {
        let days = &fortnight()[..7];
        let edges: Vec<i64> = (0..=7 * 24).map(|h| h * HOUR).collect();
        let mut totals = vec![0; 7 * 24];
        totals[9] = 10 * MINUTE; // Monday 09:00
        totals[24 + 10] = 50 * MINUTE; // Tuesday 10:00
        // It's Tuesday, 10:55.
        let now = 34 * HOUR + 55 * MINUTE;
        let map = Heatmap::of_days(days, &totals, &edges, now);
        assert_eq!(
            draw(&map, 31, ROWS),
            [
                "       0     6     12    18",
                "Mon 21 ·········░··············",
                "Tue 22 ··········█",
                "Wed 23",
                "Thu 24",
                "Fri 25",
                "Sat 26",
                "Sun 27",
                "░ <15m  ▒ 15m+  ▓ 30m+  █ 45m+",
            ]
        );
        assert!(draw(&map, 30, ROWS).iter().all(String::is_empty));
    }

    #[test]
    fn weekdays_average_only_days_with_time() {
        let mut totals = vec![0; 14 * 24];
        // Both Mondays: 60 and 0 minutes at 09:00, but the second had time
        // later, so it counts: 30 minutes on average.
        totals[9] = HOUR;
        totals[7 * 24 + 20] = 20 * MINUTE;
        // Only one Tuesday had any time: it isn't halved.
        totals[24 + 9] = HOUR;
        let rows = draw(&Heatmap::of_weekdays(&fortnight(), &totals), 28, ROWS);
        assert_eq!(rows[1], "Mon ·········▓··········░···");
        assert_eq!(rows[2], "Tue ·········█··············");
        assert_eq!(rows[7], "Sun ························");
    }
}

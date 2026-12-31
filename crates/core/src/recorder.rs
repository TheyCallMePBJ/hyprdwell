//! The event → interval state machine.
//!
//! Pure: feed it timestamped [`Input`]s and apply the [`Op`]s it returns to
//! the database. No I/O and no clock, so behaviour is fully scriptable.
//!
//! # Model
//!
//! The recorder mirrors Hyprland's windows (address → class, title,
//! workspace), the focused window and the focused monitor. After every input
//! it derives the [`Focus`]: what would be recorded right now. Whenever that,
//! or whether the user is idle, changes, the current *segment* ends and a new
//! one starts. A segment with no focus (nothing focused) is never written.
//!
//! An interval's workspace is that of the focused *window*, looked up in the
//! window map. It isn't the "active workspace" from `workspacev2`, because
//! Hyprland sends `activewindow` *before* `workspacev2` when focus crosses
//! workspaces, and special workspaces don't send `workspacev2` at all.
//!
//! # Settling
//!
//! One user action arrives as a burst of events (`closewindow`,
//! `activewindow`, `activewindowv2`, `focusedmon`, …) whose order isn't
//! guaranteed. So a segment younger than [`Config::settle_ms`] is *amended* in
//! place instead of ended. As a result:
//! - bursts never produce sliver rows or brief "nothing focused" gaps;
//! - focus that lasts less than the settle time (alt-tabbing past windows) is
//!   merged into whatever comes next;
//! - a quick detour A → B → A reopens the original A row instead of starting
//!   a second one.
//!
//! A young segment is never written, so amending it needs no database
//! operation.
//!
//! # Idle
//!
//! The compositor reports idleness only once the idle timeout has passed, as
//! [`Input::Idle`] carrying when the user actually stopped. By then that time
//! has been written as active, possibly split over several rows by title
//! changes, so the recorder rewrites it: rows that started before the idle
//! moment are trimmed back to it and continue as idle copies, rows that
//! started after it are marked idle. To make that possible it remembers the
//! rows of the last [`Config::memory_ms`]. Idle time is still recorded, with
//! `idle` set, until [`Input::Active`].
//!
//! While the focused window is fullscreen ([`Input::Fullscreen`]) the user
//! counts as active even without input: they're watching a video or playing
//! with a controller. Idleness then starts when fullscreen ends.
//!
//! # Heartbeat and gaps
//!
//! [`Input::Heartbeat`] (every [`HEARTBEAT_MS`]) writes the open interval's
//! progress, so a crash loses at most one heartbeat of time. If inputs stop
//! for longer than [`Config::max_gap_ms`] (suspend, a stalled daemon), the
//! open interval ends at the last sign of life and a new one starts, so the
//! gap isn't counted.
//!
//! Wall-clock time can jump backwards (NTP); input times are clamped so they
//! never decrease, and no interval ever ends before it starts.

use std::collections::{HashMap, VecDeque};

use crate::hyprland::{ActiveWindow, Event, Snapshot, WindowAddress};
use crate::privacy;

/// How often the daemon should send [`Input::Heartbeat`].
pub const HEARTBEAT_MS: i64 = 30_000;

/// How many of its most recently inserted rows the recorder may still change,
/// whatever their age. A database writer must be able to find at least this
/// many by [`Key`]. An hour of a new title every second fits.
pub const RECENT_ROWS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Segments younger than this are amended instead of ended.
    pub settle_ms: i64,
    /// Longest silence between inputs that still counts as continuous.
    pub max_gap_ms: i64,
    /// How far back idleness may be reported: at least the idle timeout.
    pub memory_ms: i64,
    /// Whether to record window titles.
    pub store_titles: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            settle_ms: 500,
            max_gap_ms: 3 * HEARTBEAT_MS,
            memory_ms: 10 * 60_000,
            store_titles: true,
        }
    }
}

/// What is being recorded: the focused window's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Focus {
    pub class: String,
    /// `None` when withheld for privacy (see [`crate::privacy`]) or when
    /// titles are turned off.
    pub title: Option<String>,
    /// `None` if the window's workspace was never reported.
    pub workspace: Option<String>,
    pub monitor: Option<String>,
}

/// A row in the `intervals` table. Times are unix milliseconds, UTC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interval {
    pub start_ms: i64,
    pub end_ms: i64,
    pub focus: Focus,
    /// The user was away: the window had focus but nobody was using it.
    pub idle: bool,
}

/// Identifies a row across [`Op`]s. Assigned by the recorder; the writer maps
/// it to the database row id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Key(pub u64);

/// A database operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// Write a new row.
    Insert { key: Key, interval: Interval },
    /// Move an existing row's end forward.
    Extend { key: Key, end_ms: i64 },
    /// Move an existing row's end back: the rest turned out to be idle.
    Trim { key: Key, end_ms: i64 },
    /// The whole row turned out to be idle.
    MarkIdle { key: Key },
}

#[derive(Debug, Clone)]
pub enum Input {
    /// Full window and focus state, after connecting to Hyprland.
    Snapshot(Snapshot),
    Event(Event),
    /// The user has been idle since `since_ms`: the moment of their last
    /// input, not when this was reported.
    Idle {
        since_ms: i64,
    },
    /// The user is back.
    Active,
    /// Whether the focused window is fullscreen.
    Fullscreen(bool),
    /// Periodic tick, see [`HEARTBEAT_MS`].
    Heartbeat,
    /// Recording stops: shutdown, or the connection to Hyprland was lost.
    /// Ends the open interval and forgets the window model and idle state;
    /// the next [`Input::Snapshot`] starts afresh.
    Stop,
}

#[derive(Debug, Clone)]
struct Window {
    class: String,
    title: String,
    workspace: Option<String>,
}

#[derive(Debug, Clone)]
struct Segment {
    focus: Option<Focus>,
    idle: bool,
    start_ms: i64,
    /// Set once the segment has been written to the database.
    key: Option<Key>,
}

impl Segment {
    fn new(focus: Option<Focus>, idle: bool, start_ms: i64) -> Self {
        Self {
            focus,
            idle,
            start_ms,
            key: None,
        }
    }
}

#[derive(Debug, Clone)]
struct Ended {
    segment: Segment,
    end_ms: i64,
}

/// What the recorder has written: key allocation and a mirror of the recent
/// rows as they are in the database.
#[derive(Debug, Default)]
struct Rows {
    /// Rows that ended longer ago than this are forgotten.
    memory_ms: i64,
    next_key: u64,
    recent: VecDeque<(Key, Interval)>,
}

impl Rows {
    /// Writes `segment` up to `end_ms`: inserts it the first time, extends it
    /// after that. Unfocused and zero-length segments aren't written.
    fn write(&mut self, segment: &mut Segment, end_ms: i64) -> Option<Op> {
        let focus = segment.focus.as_ref()?;
        if let Some(key) = segment.key {
            if let Some((_, row)) = self.recent.iter_mut().rev().find(|(k, _)| *k == key) {
                row.end_ms = end_ms;
            }
            return Some(Op::Extend { key, end_ms });
        }
        if end_ms <= segment.start_ms {
            return None;
        }
        let (key, op) = self.insert(Interval {
            start_ms: segment.start_ms,
            end_ms,
            focus: focus.clone(),
            idle: segment.idle,
        });
        segment.key = Some(key);
        Some(op)
    }

    fn insert(&mut self, interval: Interval) -> (Key, Op) {
        let key = Key(self.next_key);
        self.next_key += 1;
        let keep_from = interval.end_ms - self.memory_ms;
        while self.recent.len() >= RECENT_ROWS
            || self
                .recent
                .front()
                .is_some_and(|(_, r)| r.end_ms < keep_from)
        {
            self.recent.pop_front();
        }
        self.recent.push_back((key, interval.clone()));
        (key, Op::Insert { key, interval })
    }

    /// Rewrites the rows written past `since` as idle. Returns, for each row
    /// that was split, its key and the key of its new idle remainder.
    fn idle_since(&mut self, since: i64, ops: &mut Vec<Op>) -> Vec<(Key, Key)> {
        let mut remainders = Vec::new();
        for (key, row) in &mut self.recent {
            if row.idle || row.end_ms <= since {
                continue;
            }
            if row.start_ms >= since {
                row.idle = true;
                ops.push(Op::MarkIdle { key: *key });
            } else {
                let remainder = Interval {
                    start_ms: since,
                    idle: true,
                    ..row.clone()
                };
                row.end_ms = since;
                ops.push(Op::Trim {
                    key: *key,
                    end_ms: since,
                });
                remainders.push((*key, remainder));
            }
        }
        remainders
            .into_iter()
            .map(|(old, remainder)| {
                let (new, op) = self.insert(remainder);
                ops.push(op);
                (old, new)
            })
            .collect()
    }

    fn get(&self, key: Key) -> Option<&Interval> {
        self.recent
            .iter()
            .rev()
            .find(|(k, _)| *k == key)
            .map(|(_, r)| r)
    }
}

#[derive(Debug)]
pub struct Recorder {
    config: Config,
    windows: HashMap<WindowAddress, Window>,
    focused: Option<WindowAddress>,
    monitor: Option<String>,
    /// From `activewindow`, waiting for the `activewindowv2` that names its window.
    pending: Option<ActiveWindow>,
    /// No input, as reported by the compositor.
    away: bool,
    /// The focused window is fullscreen.
    fullscreen: bool,
    /// When `fullscreen` last ended; idleness can't start before that.
    fullscreen_end_ms: Option<i64>,
    /// What is recorded: `away` and not `fullscreen`.
    idle: bool,
    /// `None` before the first input and after [`Input::Stop`].
    segment: Option<Segment>,
    /// The segment that ended most recently, for merging quick detours back.
    last_ended: Option<Ended>,
    last_ms: Option<i64>,
    rows: Rows,
}

impl Recorder {
    #[must_use]
    pub fn new(config: Config) -> Self {
        Self {
            config,
            windows: HashMap::new(),
            focused: None,
            monitor: None,
            pending: None,
            away: false,
            fullscreen: false,
            fullscreen_end_ms: None,
            idle: false,
            segment: None,
            last_ended: None,
            last_ms: None,
            rows: Rows {
                memory_ms: config.memory_ms.max(config.max_gap_ms),
                ..Rows::default()
            },
        }
    }

    /// Processes one input received at `at_ms` (unix ms) and returns the
    /// database operations it causes, in order.
    pub fn handle(&mut self, at_ms: i64, input: Input) -> Vec<Op> {
        let mut ops = Vec::new();
        let now = self.last_ms.map_or(at_ms, |last| at_ms.max(last));

        if let Some(last) = self.last_ms
            && now - last > self.config.max_gap_ms
            && let Some(segment) = self.segment.take()
        {
            // Nothing arrived for too long: end at the last sign of life and
            // resume now, without merging across the gap.
            let (focus, idle) = (segment.focus.clone(), segment.idle);
            self.end_segment(segment, last, &mut ops);
            self.last_ended = None;
            self.segment = Some(Segment::new(focus, idle, now));
        }
        self.last_ms = Some(now);

        match input {
            Input::Snapshot(snapshot) => {
                let fullscreen = snapshot.window.as_ref().is_some_and(|w| w.fullscreen);
                self.load(snapshot);
                self.refocus(now, &mut ops);
                self.set_fullscreen(fullscreen, now, &mut ops);
            }
            Input::Event(event) => {
                self.apply(event);
                self.refocus(now, &mut ops);
            }
            Input::Idle { since_ms } => {
                self.away = true;
                if !self.fullscreen {
                    let since = since_ms.max(self.fullscreen_end_ms.unwrap_or(since_ms));
                    self.go_idle(since.min(now), &mut ops);
                }
            }
            Input::Fullscreen(fullscreen) => self.set_fullscreen(fullscreen, now, &mut ops),
            Input::Active => {
                self.away = false;
                self.idle = false;
                self.refocus(now, &mut ops);
            }
            Input::Heartbeat => self.heartbeat(now, &mut ops),
            Input::Stop => {
                if let Some(segment) = self.segment.take() {
                    self.end_segment(segment, now, &mut ops);
                }
                self.last_ended = None;
                self.windows.clear();
                self.focused = None;
                self.monitor = None;
                self.pending = None;
                self.away = false;
                self.fullscreen = false;
                self.fullscreen_end_ms = None;
                self.idle = false;
                // What's written is final.
                self.rows.recent.clear();
            }
        }
        ops
    }

    /// Forgets which rows were written: the open interval continues as a new
    /// row from the last input's time. Call when the ops from the last
    /// [`handle`](Self::handle) couldn't be applied. Rows already in the
    /// database keep their last written end, as after a crash, so nothing is
    /// counted twice.
    pub fn resync(&mut self) {
        self.last_ended = None;
        self.rows.recent.clear();
        if let (Some(segment), Some(now)) = (&mut self.segment, self.last_ms) {
            *segment = Segment::new(segment.focus.take(), segment.idle, now);
        }
    }

    fn load(&mut self, snapshot: Snapshot) {
        self.windows = snapshot
            .clients
            .into_iter()
            .map(|c| {
                let window = Window {
                    class: c.class,
                    title: c.title,
                    workspace: Some(c.workspace.name),
                };
                (c.address, window)
            })
            .collect();
        self.focused = snapshot.window.map(|w| {
            let window = Window {
                class: w.class,
                title: w.title,
                workspace: Some(w.workspace.name),
            };
            self.windows.insert(w.address, window);
            w.address
        });
        self.monitor = snapshot.monitor;
        self.pending = None;
    }

    fn apply(&mut self, event: Event) {
        match event {
            Event::ActiveWindow(info) => self.pending = info,
            Event::ActiveWindowAddress(address) => {
                let info = self.pending.take();
                self.focused = address;
                if let (Some(address), Some(info)) = (address, info) {
                    let window = self.windows.entry(address).or_insert_with(|| Window {
                        class: String::new(),
                        title: String::new(),
                        workspace: None,
                    });
                    window.class = info.class;
                    window.title = info.title;
                }
            }
            Event::WindowTitle { address, title } => {
                if let Some(window) = self.windows.get_mut(&address) {
                    window.title = title;
                }
            }
            Event::OpenWindow {
                address,
                workspace,
                class,
                title,
            } => {
                let window = Window {
                    class,
                    title,
                    workspace: Some(workspace),
                };
                self.windows.insert(address, window);
            }
            Event::MoveWindow { address, workspace } => {
                if let Some(window) = self.windows.get_mut(&address) {
                    window.workspace = Some(workspace.name);
                }
            }
            Event::CloseWindow(address) => {
                self.windows.remove(&address);
                // Addresses get reused; don't let a future window inherit focus.
                if self.focused == Some(address) {
                    self.focused = None;
                }
            }
            Event::FocusedMonitor { monitor, .. } => self.monitor = Some(monitor),
            Event::Workspace(_) | Event::Fullscreen(_) | Event::Other { .. } => {}
        }
    }

    fn current_focus(&self) -> Option<Focus> {
        let window = self.windows.get(&self.focused?)?;
        Some(Focus {
            class: window.class.clone(),
            title: (self.config.store_titles && !privacy::is_private_title(&window.title))
                .then(|| window.title.clone()),
            workspace: window.workspace.clone(),
            monitor: self.monitor.clone(),
        })
    }

    /// Reconciles the open segment with the current focus and idle state.
    fn refocus(&mut self, now: i64, ops: &mut Vec<Op>) {
        let (focus, idle) = (self.current_focus(), self.idle);
        let Some(mut segment) = self.segment.take() else {
            self.segment = Some(Segment::new(focus, idle, now));
            return;
        };

        if segment.focus == focus && segment.idle == idle {
            // Unchanged.
        } else if segment.key.is_none() && now - segment.start_ms < self.config.settle_ms {
            segment.focus = focus;
            segment.idle = idle;
            if let Some(prev) = self.last_ended.take_if(|prev| {
                prev.end_ms == segment.start_ms
                    && prev.segment.focus == segment.focus
                    && prev.segment.idle == segment.idle
            }) {
                // A → B → A within the settle time: continue A's row.
                segment = prev.segment;
            }
        } else {
            self.end_segment(segment, now, ops);
            segment = Segment::new(focus, idle, now);
        }
        self.segment = Some(segment);
    }

    fn set_fullscreen(&mut self, fullscreen: bool, now: i64, ops: &mut Vec<Op>) {
        if fullscreen == self.fullscreen {
            return;
        }
        self.fullscreen = fullscreen;
        if fullscreen {
            self.idle = false;
            self.refocus(now, ops);
            return;
        }
        // Leaving fullscreen by focusing another window is reported just after
        // the focus change, so it ended when that window's segment started.
        let end = match &self.segment {
            Some(s) if s.key.is_none() && now - s.start_ms < self.config.settle_ms => s.start_ms,
            _ => now,
        };
        self.fullscreen_end_ms = Some(end);
        if self.away {
            self.go_idle(end, ops);
        }
    }

    /// The user went idle at `since`: everything recorded after that becomes
    /// idle, and so does the open segment.
    fn go_idle(&mut self, since: i64, ops: &mut Vec<Op>) {
        if self.idle {
            return;
        }
        self.idle = true;
        self.last_ended = None;
        let split = self.rows.idle_since(since, ops);
        let Some(segment) = &mut self.segment else {
            return;
        };
        if let Some(key) = segment.key {
            if let Some(&(_, remainder)) = split.iter().find(|(old, _)| *old == key) {
                // Its row was cut at `since`; carry on with the idle part.
                segment.key = Some(remainder);
                segment.start_ms = since;
            } else if self.rows.get(key).is_some_and(|row| row.idle) {
                // Its row started after `since` and is idle as a whole.
            } else {
                // Written only up to `since` or earlier: active until then.
                ops.extend(self.rows.write(segment, since));
                *segment = Segment::new(segment.focus.take(), true, since);
            }
        } else if segment.start_ms < since {
            ops.extend(self.rows.write(segment, since));
            *segment = Segment::new(segment.focus.take(), true, since);
        }
        segment.idle = true;
    }

    fn heartbeat(&mut self, now: i64, ops: &mut Vec<Op>) {
        let Some(segment) = &mut self.segment else {
            return;
        };
        // Settling segments may still be amended, so they must not be written.
        if now - segment.start_ms >= self.config.settle_ms {
            ops.extend(self.rows.write(segment, now));
        }
    }

    fn end_segment(&mut self, mut segment: Segment, end_ms: i64, ops: &mut Vec<Op>) {
        ops.extend(self.rows.write(&mut segment, end_ms));
        self.last_ended = Some(Ended { segment, end_ms });
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::hyprland::{Client, FocusedWindow, Workspace, parse_event};

    /// `"10:05"`, `"10:05:30"` or `"10:05:30.250"` → ms since the epoch.
    fn t(s: &str) -> i64 {
        let (hms, frac) = s.split_once('.').unwrap_or((s, "0"));
        let mut parts = hms.split(':').map(|p| p.parse::<i64>().unwrap());
        let h = parts.next().unwrap();
        let m = parts.next().unwrap();
        let sec = parts.next().unwrap_or(0);
        ((h * 60 + m) * 60 + sec) * 1000 + frac.parse::<i64>().unwrap()
    }

    fn fmt_t(ms: i64) -> String {
        let (s, frac) = (ms / 1000, ms % 1000);
        let base = format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60);
        if frac == 0 {
            base
        } else {
            format!("{base}.{frac:03}")
        }
    }

    /// Windows used throughout: address, class, title, workspace.
    const A: (u64, &str, &str, &str) = (0xa, "kitty", "tmux", "1");
    const B: (u64, &str, &str, &str) = (0xb, "firefox", "Docs", "2");
    const C: (u64, &str, &str, &str) = (0xc, "zed", "main.rs", "1");

    fn snapshot(focused: Option<(u64, &str, &str, &str)>, monitor: &str) -> Snapshot {
        let client = |(addr, class, title, ws): (u64, &str, &str, &str)| Client {
            address: WindowAddress(addr),
            class: class.into(),
            title: title.into(),
            workspace: Workspace {
                id: ws.parse().unwrap(),
                name: ws.into(),
            },
        };
        Snapshot {
            window: focused.map(|w| {
                let c = client(w);
                FocusedWindow {
                    address: c.address,
                    class: c.class,
                    title: c.title,
                    workspace: c.workspace,
                    fullscreen: false,
                }
            }),
            workspace: None,
            monitor: Some(monitor.into()),
            clients: [A, B, C].into_iter().map(client).collect(),
        }
    }

    /// The `activewindow` + `activewindowv2` pair Hyprland sends on focus.
    fn focus((addr, class, title, _): (u64, &str, &str, &str)) -> String {
        format!("activewindow>>{class},{title}\nactivewindowv2>>{addr:x}")
    }

    /// Drives a recorder like the daemon does, including a heartbeat every
    /// [`HEARTBEAT_MS`] while connected, and applies its ops to an in-memory
    /// table, checking invariants a real database would rely on.
    struct Harness {
        rec: Recorder,
        rows: BTreeMap<Key, Interval>,
        /// When the daemon's heartbeat timer fires next; `None` when stopped.
        next_beat: Option<i64>,
    }

    impl Harness {
        fn new() -> Self {
            Self {
                rec: Recorder::new(Config::default()),
                rows: BTreeMap::new(),
                next_beat: None,
            }
        }

        /// Feeds `input` at `at`, after any heartbeats due before then.
        /// Returns only the ops caused by `input` itself.
        fn feed(&mut self, at: &str, input: Input) -> Vec<Op> {
            let at = t(at);
            while let Some(beat) = self.next_beat.filter(|&b| b < at) {
                self.next_beat = Some(beat + HEARTBEAT_MS);
                self.handle(beat, Input::Heartbeat);
            }
            match input {
                Input::Snapshot(_) | Input::Heartbeat => self.next_beat = Some(at + HEARTBEAT_MS),
                Input::Stop => self.next_beat = None,
                Input::Event(_) | Input::Idle { .. } | Input::Active | Input::Fullscreen(_) => {}
            }
            self.handle(at, input)
        }

        /// The machine sleeps: no heartbeats until the next explicit one.
        fn suspend(&mut self) {
            self.next_beat = None;
        }

        fn handle(&mut self, at: i64, input: Input) -> Vec<Op> {
            let ops = self.rec.handle(at, input);
            for op in &ops {
                match op {
                    Op::Insert { key, interval } => {
                        assert!(interval.start_ms < interval.end_ms, "empty insert: {op:?}");
                        let old = self.rows.insert(*key, interval.clone());
                        assert!(old.is_none(), "key reused: {op:?}");
                    }
                    Op::Extend { key, end_ms } => {
                        let row = self.rows.get_mut(key).expect("extend of unknown key");
                        assert!(*end_ms >= row.end_ms, "row shrank: {op:?}");
                        row.end_ms = *end_ms;
                    }
                    Op::Trim { key, end_ms } => {
                        let row = self.rows.get_mut(key).expect("trim of unknown key");
                        assert!(*end_ms < row.end_ms, "trim didn't shrink: {op:?}");
                        assert!(*end_ms > row.start_ms, "trimmed to nothing: {op:?}");
                        row.end_ms = *end_ms;
                    }
                    Op::MarkIdle { key } => {
                        let row = self.rows.get_mut(key).expect("mark of unknown key");
                        assert!(!row.idle, "already idle: {op:?}");
                        row.idle = true;
                    }
                }
            }
            let mut sorted: Vec<_> = self.rows.values().collect();
            sorted.sort_by_key(|r| r.start_ms);
            for pair in sorted.windows(2) {
                assert!(pair[0].end_ms <= pair[1].start_ms, "overlap: {pair:?}");
            }
            ops
        }

        fn snap(&mut self, at: &str, s: Snapshot) -> Vec<Op> {
            self.feed(at, Input::Snapshot(s))
        }

        /// Feeds newline-separated event lines, all at the same instant.
        fn ev(&mut self, at: &str, lines: &str) -> Vec<Op> {
            lines
                .lines()
                .flat_map(|l| self.feed(at, Input::Event(parse_event(l).unwrap())))
                .collect()
        }

        fn beat(&mut self, at: &str) -> Vec<Op> {
            self.feed(at, Input::Heartbeat)
        }

        fn stop(&mut self, at: &str) -> Vec<Op> {
            self.feed(at, Input::Stop)
        }

        /// The compositor reports at `at` that the user stopped at `since`.
        fn idle(&mut self, at: &str, since: &str) -> Vec<Op> {
            self.feed(at, Input::Idle { since_ms: t(since) })
        }

        fn active(&mut self, at: &str) -> Vec<Op> {
            self.feed(at, Input::Active)
        }

        fn fullscreen(&mut self, at: &str, on: bool) -> Vec<Op> {
            self.feed(at, Input::Fullscreen(on))
        }

        /// Rows as `start-end class "title" @workspace [idle]` (`<no title>`
        /// when withheld), in time order.
        fn rows(&self) -> Vec<String> {
            let mut rows: Vec<_> = self.rows.values().collect();
            rows.sort_by_key(|r| r.start_ms);
            rows.iter()
                .map(|r| {
                    format!(
                        "{}-{} {} {} @{}{}",
                        fmt_t(r.start_ms),
                        fmt_t(r.end_ms),
                        r.focus.class,
                        r.focus
                            .title
                            .as_ref()
                            .map_or("<no title>".into(), |t| format!("{t:?}")),
                        r.focus.workspace.as_deref().unwrap_or("?"),
                        if r.idle { " idle" } else { "" },
                    )
                })
                .collect()
        }
    }

    #[test]
    fn records_focus_changes() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.ev("10:05", &focus(B));
        h.stop("10:07");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:05:00 kitty "tmux" @1"#,
                r#"10:05:00-10:07:00 firefox "Docs" @2"#,
            ]
        );
    }

    #[test]
    fn title_change_of_focused_window_splits() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        // Order as captured from Hyprland 0.57.
        h.ev(
            "10:02",
            "windowtitlev2>>a,vim\nactivewindow>>kitty,vim\nactivewindowv2>>a",
        );
        // Background windows changing title don't matter.
        h.ev("10:03", "windowtitlev2>>b,Inbox (3)");
        h.stop("10:04");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:02:00 kitty "tmux" @1"#,
                r#"10:02:00-10:04:00 kitty "vim" @1"#,
            ]
        );
    }

    #[test]
    fn activewindow_waits_for_its_address() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        assert_eq!(h.ev("10:05", "activewindow>>firefox,Docs"), []);
        let ops = h.ev("10:05", "activewindowv2>>b");
        assert!(
            matches!(ops[..], [Op::Extend { end_ms, .. }] if end_ms == t("10:05")),
            "{ops:?}"
        );
    }

    #[test]
    fn workspace_comes_from_the_window_not_event_order() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        // Hyprland sends the focus pair *before* the workspace change.
        h.ev(
            "10:05",
            &format!("{}\nworkspace>>2\nworkspacev2>>2,2", focus(B)),
        );
        h.stop("10:06");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:05:00 kitty "tmux" @1"#,
                r#"10:05:00-10:06:00 firefox "Docs" @2"#,
            ]
        );
    }

    #[test]
    fn moving_the_focused_window_splits_on_workspace() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.ev("10:03", "movewindowv2>>a,-98,special:scratch");
        h.stop("10:04");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:03:00 kitty "tmux" @1"#,
                r#"10:03:00-10:04:00 kitty "tmux" @special:scratch"#,
            ]
        );
    }

    #[test]
    fn new_window_gets_its_workspace_from_openwindow() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.ev(
            "10:01",
            "openwindow>>d,4,mpv,video.mkv\nactivewindow>>mpv,video.mkv\nactivewindowv2>>d",
        );
        h.stop("10:02");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:01:00 kitty "tmux" @1"#,
                r#"10:01:00-10:02:00 mpv "video.mkv" @4"#,
            ]
        );
    }

    #[test]
    fn closing_the_focused_window_leaves_no_gap() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.ev("10:05", &format!("closewindow>>a\n{}", focus(B)));
        h.stop("10:06");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:05:00 kitty "tmux" @1"#,
                r#"10:05:00-10:06:00 firefox "Docs" @2"#,
            ]
        );
    }

    #[test]
    fn brief_focus_merges_into_the_next() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.ev("10:05", &focus(B));
        h.ev("10:05:00.300", &focus(C)); // B only had focus for 300 ms
        h.stop("10:06");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:05:00 kitty "tmux" @1"#,
                r#"10:05:00-10:06:00 zed "main.rs" @1"#,
            ]
        );
    }

    #[test]
    fn quick_detour_continues_the_original_row() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.beat("10:00:30");
        h.ev("10:05", &focus(B));
        h.ev("10:05:00.200", &focus(A));
        h.beat("10:05:30");
        h.stop("10:06");
        assert_eq!(h.rows(), [r#"10:00:00-10:06:00 kitty "tmux" @1"#]);
    }

    #[test]
    fn nothing_focused_is_not_recorded() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.ev("10:05", "activewindow>>,\nactivewindowv2>>");
        h.ev("10:20", &focus(B));
        h.stop("10:21");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:05:00 kitty "tmux" @1"#,
                r#"10:20:00-10:21:00 firefox "Docs" @2"#,
            ]
        );
    }

    #[test]
    fn snapshot_with_nothing_focused_records_nothing() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(None, "DP-4"));
        h.beat("10:00:30");
        h.stop("10:01");
        assert_eq!(h.rows(), Vec::<String>::new());
    }

    #[test]
    fn heartbeat_writes_progress() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        assert_eq!(
            h.beat("10:00:00.200"),
            [],
            "a settling segment isn't written"
        );
        let ops = h.beat("10:00:30");
        assert!(matches!(ops[..], [Op::Insert { .. }]), "{ops:?}");
        let ops = h.beat("10:01");
        assert!(matches!(ops[..], [Op::Extend { .. }]), "{ops:?}");
        // No Stop: as after a crash, the row ends at the last heartbeat.
        assert_eq!(h.rows(), [r#"10:00:00-10:01:00 kitty "tmux" @1"#]);
    }

    #[test]
    fn a_long_silence_is_not_counted() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.beat("10:00:30");
        h.beat("10:01");
        h.suspend();
        h.beat("12:00"); // two hours later

        h.beat("12:00:30");
        h.stop("12:00:45");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:01:00 kitty "tmux" @1"#,
                r#"12:00:00-12:00:45 kitty "tmux" @1"#,
            ]
        );
    }

    #[test]
    fn clock_going_backwards_never_makes_negative_intervals() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.ev("10:05", &focus(B));
        h.beat("10:06");
        h.ev("10:03", &focus(C)); // clock stepped back 3 minutes
        h.stop("10:10");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:05:00 kitty "tmux" @1"#,
                r#"10:05:00-10:06:00 firefox "Docs" @2"#,
                r#"10:06:00-10:10:00 zed "main.rs" @1"#,
            ]
        );
    }

    #[test]
    fn stop_ends_the_interval_and_reconnect_starts_a_new_one() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.stop("10:01");
        h.snap("10:01:00.250", snapshot(Some(A), "DP-4"));
        h.stop("10:01:00.400"); // short, but real: still recorded
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:01:00 kitty "tmux" @1"#,
                r#"10:01:00.250-10:01:00.400 kitty "tmux" @1"#,
            ]
        );
    }

    #[test]
    fn monitor_change_in_the_same_burst_is_folded_in() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.ev("10:05", &format!("{}\nfocusedmon>>DP-6,2", focus(B)));
        h.stop("10:06");
        let monitors: Vec<_> = h
            .rows
            .values()
            .map(|r| (r.focus.class.as_str(), r.focus.monitor.as_deref()))
            .collect();
        assert_eq!(
            monitors,
            [("kitty", Some("DP-4")), ("firefox", Some("DP-6"))]
        );
    }

    #[test]
    fn identical_windows_share_a_row() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.ev("10:01", "openwindow>>e,1,kitty,tmux");
        h.ev("10:02", "activewindow>>kitty,tmux\nactivewindowv2>>e");
        h.stop("10:03");
        assert_eq!(h.rows(), [r#"10:00:00-10:03:00 kitty "tmux" @1"#]);
    }

    #[test]
    fn records_from_events_alone_if_the_snapshot_failed() {
        let mut h = Harness::new();
        h.ev("10:00", "activewindow>>kitty,tmux\nactivewindowv2>>a");
        h.beat("10:01");
        assert_eq!(h.rows(), [r#"10:00:00-10:01:00 kitty "tmux" @?"#]);
    }

    #[test]
    fn after_a_failed_write_recording_resumes_as_a_new_row() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.beat("10:00:30");
        // The writer fails to apply the 10:01 heartbeat's ops.
        let _lost = h.rec.handle(t("10:01"), Input::Heartbeat);
        h.next_beat = Some(t("10:01:30"));
        h.rec.resync();
        h.stop("10:02");
        // Had the old row been extended, the harness would report an overlap.
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:00:30 kitty "tmux" @1"#,
                r#"10:01:00-10:02:00 kitty "tmux" @1"#,
            ]
        );
    }

    #[test]
    fn private_windows_are_recorded_without_titles() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.ev(
            "10:01",
            "openwindow>>f,2,app.zen_browser.zen,Zen Browser Private Browsing\n\
             activewindow>>app.zen_browser.zen,Zen Browser Private Browsing\n\
             activewindowv2>>f",
        );
        // Switching tabs inside the private window doesn't split the row, so
        // even the timing of tab switches isn't kept.
        h.ev(
            "10:02",
            "windowtitlev2>>f,Secret — Zen Browser Private Browsing\n\
             activewindow>>app.zen_browser.zen,Secret — Zen Browser Private Browsing\n\
             activewindowv2>>f",
        );
        h.stop("10:03");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:01:00 kitty "tmux" @1"#,
                "10:01:00-10:03:00 app.zen_browser.zen <no title> @2",
            ]
        );
    }

    #[test]
    fn idle_starts_when_the_user_stopped_not_when_reported() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        // Three minutes after the last input; heartbeats wrote them as active.
        h.idle("10:08", "10:05");
        h.active("10:20");
        h.stop("10:21");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:05:00 kitty "tmux" @1"#,
                r#"10:05:00-10:20:00 kitty "tmux" @1 idle"#,
                r#"10:20:00-10:21:00 kitty "tmux" @1"#,
            ]
        );
    }

    #[test]
    fn rows_written_during_the_timeout_become_idle() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        // The terminal keeps changing its title after the user walked away.
        h.ev(
            "10:06",
            "windowtitlev2>>a,make\nactivewindow>>kitty,make\nactivewindowv2>>a",
        );
        h.ev(
            "10:07",
            "windowtitlev2>>a,done\nactivewindow>>kitty,done\nactivewindowv2>>a",
        );
        h.idle("10:08", "10:05");
        h.active("10:10");
        h.stop("10:11");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:05:00 kitty "tmux" @1"#,
                r#"10:05:00-10:06:00 kitty "tmux" @1 idle"#,
                r#"10:06:00-10:07:00 kitty "make" @1 idle"#,
                r#"10:07:00-10:10:00 kitty "done" @1 idle"#,
                r#"10:10:00-10:11:00 kitty "done" @1"#,
            ]
        );
    }

    #[test]
    fn focus_changes_while_idle_are_idle() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.idle("10:05", "10:02");
        // A window steals focus while nobody is there.
        h.ev("10:06", &focus(B));
        h.active("10:07");
        h.stop("10:08");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:02:00 kitty "tmux" @1"#,
                r#"10:02:00-10:06:00 kitty "tmux" @1 idle"#,
                r#"10:06:00-10:07:00 firefox "Docs" @2 idle"#,
                r#"10:07:00-10:08:00 firefox "Docs" @2"#,
            ]
        );
    }

    #[test]
    fn idle_after_the_last_heartbeat_extends_to_it() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        // Short timeout: the last write (10:05:00) is before the idle start.
        h.idle("10:05:10", "10:05:05");
        h.active("10:06");
        h.stop("10:07");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:05:05 kitty "tmux" @1"#,
                r#"10:05:05-10:06:00 kitty "tmux" @1 idle"#,
                r#"10:06:00-10:07:00 kitty "tmux" @1"#,
            ]
        );
    }

    #[test]
    fn idle_from_before_recording_started_covers_everything() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.idle("10:00:40", "09:58");
        h.active("10:02");
        h.stop("10:03");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:02:00 kitty "tmux" @1 idle"#,
                r#"10:02:00-10:03:00 kitty "tmux" @1"#,
            ]
        );
    }

    #[test]
    fn brief_activity_while_idle_still_counts() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.idle("10:05", "10:02");
        h.active("10:10");
        h.idle("10:10:20", "10:10:10");
        h.active("10:15");
        h.stop("10:16");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:02:00 kitty "tmux" @1"#,
                r#"10:02:00-10:10:00 kitty "tmux" @1 idle"#,
                r#"10:10:00-10:10:10 kitty "tmux" @1"#,
                r#"10:10:10-10:15:00 kitty "tmux" @1 idle"#,
                r#"10:15:00-10:16:00 kitty "tmux" @1"#,
            ]
        );
    }

    #[test]
    fn sleeping_while_idle_is_not_recorded() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.idle("10:05", "10:02");
        h.suspend();
        h.beat("11:00");
        h.active("11:00:05");
        h.stop("11:01");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:02:00 kitty "tmux" @1"#,
                r#"10:02:00-10:05:00 kitty "tmux" @1 idle"#,
                r#"11:00:00-11:00:05 kitty "tmux" @1 idle"#,
                r#"11:00:05-11:01:00 kitty "tmux" @1"#,
            ]
        );
    }

    #[test]
    fn reconnecting_forgets_idleness() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.idle("10:05", "10:02");
        h.stop("10:06");
        // A new compositor connection starts out active.
        h.snap("10:07", snapshot(Some(A), "DP-4"));
        h.stop("10:08");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:02:00 kitty "tmux" @1"#,
                r#"10:02:00-10:06:00 kitty "tmux" @1 idle"#,
                r#"10:07:00-10:08:00 kitty "tmux" @1"#,
            ]
        );
    }

    #[test]
    fn fullscreen_is_never_idle() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.fullscreen("10:01", true);
        h.idle("10:05", "10:02");
        h.active("11:00");
        h.stop("11:01");
        assert_eq!(h.rows(), [r#"10:00:00-11:01:00 kitty "tmux" @1"#]);
    }

    #[test]
    fn fullscreen_in_the_snapshot_counts() {
        let mut h = Harness::new();
        let mut s = snapshot(Some(A), "DP-4");
        s.window.as_mut().unwrap().fullscreen = true;
        h.snap("10:00", s);
        h.idle("10:05", "10:02");
        h.stop("10:30");
        assert_eq!(h.rows(), [r#"10:00:00-10:30:00 kitty "tmux" @1"#]);
    }

    #[test]
    fn idle_starts_when_fullscreen_ends() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.fullscreen("10:01", true);
        h.idle("10:05", "10:02");
        // The film ends and the player leaves fullscreen; nobody's there.
        h.fullscreen("11:00:10", false);
        h.active("11:30");
        h.stop("11:31");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-11:00:10 kitty "tmux" @1"#,
                r#"11:00:10-11:30:00 kitty "tmux" @1 idle"#,
                r#"11:30:00-11:31:00 kitty "tmux" @1"#,
            ]
        );
    }

    #[test]
    fn idle_does_not_reach_back_into_fullscreen() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.fullscreen("10:01", true);
        // Ends within the idle timeout, before idleness is reported.
        h.fullscreen("10:04", false);
        h.idle("10:05", "10:02");
        h.stop("10:10");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:04:00 kitty "tmux" @1"#,
                r#"10:04:00-10:10:00 kitty "tmux" @1 idle"#,
            ]
        );
    }

    #[test]
    fn closing_a_fullscreen_player_leaves_no_active_sliver() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.fullscreen("10:01", true);
        h.idle("10:05", "10:02");
        // The player exits; the window behind it gets focus, and the daemon
        // learns a moment later that this one isn't fullscreen.
        h.ev("11:00", &focus(B));
        h.fullscreen("11:00:00.020", false);
        h.stop("11:10");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-11:00:00 kitty "tmux" @1"#,
                r#"11:00:00-11:10:00 firefox "Docs" @2 idle"#,
            ]
        );
    }

    #[test]
    fn entering_fullscreen_ends_idleness() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.idle("10:05", "10:02");
        h.fullscreen("10:10", true);
        h.stop("10:20");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:02:00 kitty "tmux" @1"#,
                r#"10:02:00-10:10:00 kitty "tmux" @1 idle"#,
                r#"10:10:00-10:20:00 kitty "tmux" @1"#,
            ]
        );
    }

    #[test]
    fn reconnecting_forgets_fullscreen() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.fullscreen("10:01", true);
        h.stop("10:02");
        h.snap("10:03", snapshot(Some(A), "DP-4"));
        h.idle("10:07", "10:04");
        h.stop("10:10");
        assert_eq!(
            h.rows(),
            [
                r#"10:00:00-10:02:00 kitty "tmux" @1"#,
                r#"10:03:00-10:04:00 kitty "tmux" @1"#,
                r#"10:04:00-10:10:00 kitty "tmux" @1 idle"#,
            ]
        );
    }

    #[test]
    fn idleness_reaches_back_over_any_number_of_title_changes() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        // A spinner in the terminal's title, long after the user left.
        for i in 0..170 {
            let at = format!("10:{:02}:{:02}", 5 + i / 60, i % 60);
            h.ev(&at, &format!("activewindow>>kitty,{i}\nactivewindowv2>>a"));
        }
        h.idle("10:08", "10:05");
        h.stop("10:09");
        let rows = h.rows();
        assert_eq!(rows[0], r#"10:00:00-10:05:00 kitty "tmux" @1"#);
        assert_eq!(rows.len(), 171);
        assert!(rows[1..].iter().all(|r| r.ends_with(" idle")), "{rows:#?}");
    }

    #[test]
    fn old_rows_are_forgotten() {
        let mut h = Harness::new();
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        for minute in 1..50 {
            h.ev(
                &format!("10:{minute}"),
                &focus(if minute % 2 == 0 { A } else { B }),
            );
        }
        // Ten minutes' worth, plus the open row's predecessor.
        assert!(h.rec.rows.recent.len() <= 12, "{}", h.rec.rows.recent.len());
    }

    #[test]
    fn without_titles_a_title_change_is_no_change() {
        let mut h = Harness::new();
        h.rec = Recorder::new(Config {
            store_titles: false,
            ..Config::default()
        });
        h.snap("10:00", snapshot(Some(A), "DP-4"));
        h.ev(
            "10:02",
            "windowtitlev2>>a,vim\nactivewindow>>kitty,vim\nactivewindowv2>>a",
        );
        h.ev("10:05", &focus(B));
        h.stop("10:06");
        assert_eq!(
            h.rows(),
            [
                "10:00:00-10:05:00 kitty <no title> @1",
                "10:05:00-10:06:00 firefox <no title> @2",
            ]
        );
    }
}

//! `hyprdwelld`: the background recorder.
//!
//! Attaches to Hyprland, feeds the snapshot, events, idle changes and a
//! heartbeat into the [`Recorder`], writes the resulting intervals to SQLite,
//! and keeps reconnecting across Hyprland restarts.
//!
//! Settings come from `config.toml` (see [`hyprdwell_core::config`]), read
//! once at startup. For testing, `HYPRDWELL_CONFIG` overrides its path and
//! `HYPRDWELL_DB` that of the database.

mod idle;
mod ipc;

use std::future::Future;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use clap::Parser;
use hyprdwell_core::config::{self, Settings};
use hyprdwell_core::db::{self, Writer};
use hyprdwell_core::hyprland::{Event, parse_event};
use hyprdwell_core::recorder::{Config, HEARTBEAT_MS, Input, Op, Recorder};
use tokio::time::MissedTickBehavior;
use tracing::{debug, error, info, warn};

use crate::ipc::Instance;

/// Exit status for startup errors a restart can't fix (another instance is
/// running, the database is from a newer version, …). The systemd unit's
/// `RestartPreventExitStatus=` matches it.
const EXIT_NO_RESTART: u8 = 2;

/// Records which Hyprland window has focus, and for how long, to a local
/// database. Meant to run as a systemd user service; view the data with
/// `hyprdwell`.
#[derive(Parser)]
#[command(version)]
struct Args {}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    // Handles --help and --version, and rejects anything else.
    let Args {} = Args::parse();
    init_logging();
    info!(version = env!("CARGO_PKG_VERSION"), "hyprdwelld starting");
    // The settings first: with a mistake in them, nothing may be recorded.
    let (settings, writer) = match load_settings().and_then(|s| Ok((s, open_database()?))) {
        Ok(setup) => setup,
        Err(e) => {
            error!("{e:#}");
            return ExitCode::from(EXIT_NO_RESTART);
        }
    };
    match run(writer, &settings).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn open_database() -> Result<Writer> {
    let path = match std::env::var_os("HYPRDWELL_DB") {
        Some(path) => PathBuf::from(path),
        None => db::default_path()?,
    };
    let writer = Writer::open(&path).with_context(|| format!("database {}", path.display()))?;
    info!(path = %path.display(), "recording to database");
    Ok(writer)
}

fn load_settings() -> Result<Settings> {
    let path = match std::env::var_os("HYPRDWELL_CONFIG") {
        Some(path) => PathBuf::from(path),
        None => config::default_path()?,
    };
    let settings = Settings::load(&path).with_context(|| format!("config {}", path.display()))?;
    if path.exists() {
        info!(path = %path.display(), "using config");
    }
    if !settings.store_titles {
        info!("not storing window titles");
    }
    Ok(settings)
}

async fn run(writer: Writer, settings: &Settings) -> Result<()> {
    let idle_timeout = Duration::from_secs(settings.idle_timeout_secs.into());
    let mut shutdown = std::pin::pin!(shutdown_signal()?);
    let mut recording = Recording::new(writer, settings);
    let mut backoff = Backoff::new();
    // Discovery fails the same way every few seconds while Hyprland is down;
    // warn once per distinct error instead of flooding the journal.
    let mut last_discover_error = None;

    loop {
        match Instance::discover() {
            Ok(instance) => {
                last_discover_error = None;
                let connected_at = Instant::now();
                let shutting_down = tokio::select! {
                    () = &mut shutdown => true,
                    res = listen(&instance, idle_timeout, &mut recording) => {
                        match res {
                            Ok(()) => warn!("event socket closed (Hyprland exited or restarted?)"),
                            Err(e) => warn!("lost Hyprland connection: {e:#}"),
                        }
                        false
                    }
                };
                // Either way, close the open interval now rather than leaving
                // it to end at the last heartbeat.
                recording.feed(Input::Stop);
                if shutting_down {
                    break;
                }
                // A connection that lasted a while means things were healthy;
                // retry quickly instead of carrying an old long delay.
                if connected_at.elapsed() > Backoff::MAX {
                    backoff.reset();
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if last_discover_error.as_ref() == Some(&msg) {
                    debug!("{msg}");
                } else {
                    warn!("{msg}");
                    last_discover_error = Some(msg);
                }
            }
        }
        let delay = backoff.next_delay();
        debug!(?delay, "reconnecting after delay");
        tokio::select! {
            () = &mut shutdown => break,
            () = tokio::time::sleep(delay) => {}
        }
    }
    info!("shutting down");
    Ok(())
}

async fn listen(
    instance: &Instance,
    idle_timeout: Duration,
    recording: &mut Recording,
) -> Result<()> {
    // Connect to the event socket *before* taking the snapshot: an event that
    // lands in between is then buffered rather than missed. Replaying it on top
    // of the snapshot is harmless because it describes the same state.
    let mut events = instance.events().await?;
    info!(signature = %instance.signature, "connected to Hyprland");

    match instance.snapshot().await {
        Ok(snapshot) => {
            debug!(?snapshot, "initial state");
            recording.feed(Input::Snapshot(snapshot));
        }
        Err(e) => warn!("couldn't read initial state, continuing from events: {e:#}"),
    }

    let mut idle = watch_idle(instance, idle_timeout);
    let idle_timeout_ms = i64::try_from(idle_timeout.as_millis()).unwrap_or(i64::MAX);

    let period = Duration::from_millis(HEARTBEAT_MS.unsigned_abs());
    let mut heartbeat = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);

    // The window last checked for fullscreen; `None` before the first check.
    let mut checked = None;

    loop {
        tokio::select! {
            line = events.next_line() => {
                let Some(line) = line? else {
                    return Ok(());
                };
                match parse_event(&line) {
                    Ok(Event::Other { name, .. }) => debug!(event = %name, "ignored event"),
                    Ok(event) => {
                        debug!(?event);
                        // Title changes repeat the focused address: skip those.
                        let recheck = match &event {
                            Event::ActiveWindowAddress(address) => {
                                checked.replace(*address) != Some(*address)
                            }
                            Event::Fullscreen(_) => true,
                            _ => false,
                        };
                        recording.feed(Input::Event(event));
                        if recheck {
                            match instance.is_fullscreen().await {
                                Ok(on) => recording.feed(Input::Fullscreen(on)),
                                Err(e) => debug!("couldn't check for fullscreen: {e:#}"),
                            }
                        }
                    }
                    Err(e) => warn!("{e}"),
                }
            }
            change = next_idle_change(&mut idle) => match change {
                Ok(idle::Change::Idle) => {
                    debug!("idle");
                    let since_ms = now_ms().saturating_sub(idle_timeout_ms);
                    recording.feed(Input::Idle { since_ms });
                }
                Ok(idle::Change::Active) => {
                    debug!("active");
                    recording.feed(Input::Active);
                }
                Err(e) => {
                    warn!("idle detection stopped, counting all focused time: {e:#}");
                    idle = None;
                    recording.feed(Input::Active);
                }
            },
            _ = heartbeat.tick() => recording.feed(Input::Heartbeat),
        }
    }
}

/// Starts idle detection for `instance`. Without it, everything focused
/// counts as active, as before idle detection existed.
fn watch_idle(instance: &Instance, timeout: Duration) -> Option<idle::Watcher> {
    let Some(socket) = &instance.wayland_socket else {
        warn!("Hyprland's Wayland display is unknown, idle detection unavailable");
        return None;
    };
    match idle::Watcher::connect(socket, timeout) {
        Ok(watcher) => {
            info!(?timeout, "watching for idle");
            Some(watcher)
        }
        Err(e) => {
            warn!("idle detection unavailable, counting all focused time: {e:#}");
            None
        }
    }
}

/// The next idle change, or never without a watcher.
async fn next_idle_change(watcher: &mut Option<idle::Watcher>) -> Result<idle::Change> {
    match watcher {
        Some(watcher) => watcher.next().await,
        None => std::future::pending().await,
    }
}

/// The recorder, the wall clock and the database writer.
struct Recording {
    recorder: Recorder,
    writer: Writer,
}

impl Recording {
    fn new(writer: Writer, settings: &Settings) -> Self {
        let config = Config::default();
        let idle_timeout_ms = i64::from(settings.idle_timeout_secs) * 1000;
        Self {
            recorder: Recorder::new(Config {
                // Some slack, as idleness is reported a little late.
                memory_ms: idle_timeout_ms + config.max_gap_ms,
                store_titles: settings.store_titles,
                ..config
            }),
            writer,
        }
    }

    fn feed(&mut self, input: Input) {
        let ops = self.recorder.handle(now_ms(), input);
        for op in &ops {
            match op {
                Op::Insert { key, interval } => debug!(
                    key = key.0,
                    secs = (interval.end_ms - interval.start_ms) / 1000,
                    class = %interval.focus.class,
                    title = ?interval.focus.title,
                    workspace = interval.focus.workspace.as_deref().unwrap_or("?"),
                    monitor = interval.focus.monitor.as_deref().unwrap_or("?"),
                    idle = interval.idle,
                    "insert interval",
                ),
                Op::Extend { key, end_ms } => debug!(key = key.0, end_ms, "extend interval"),
                Op::Trim { key, end_ms } => debug!(key = key.0, end_ms, "trim interval"),
                Op::MarkIdle { key } => debug!(key = key.0, "mark interval idle"),
            }
        }
        if let Err(e) = self.writer.apply(&ops) {
            // Like a crash: what's written stays, recording resumes afresh.
            error!("database write failed, continuing with a new interval: {e}");
            self.recorder.resync();
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Resolves on SIGTERM or SIGINT. Handlers are installed immediately, so a
/// signal that arrives before the future is first polled isn't lost.
fn shutdown_signal() -> Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    })
}

/// Exponential reconnect delay: 250 ms doubling up to 5 s.
struct Backoff {
    next: Duration,
}

impl Backoff {
    const MIN: Duration = Duration::from_millis(250);
    const MAX: Duration = Duration::from_secs(5);

    fn new() -> Self {
        Self { next: Self::MIN }
    }

    fn reset(&mut self) {
        self.next = Self::MIN;
    }

    fn next_delay(&mut self) -> Duration {
        let d = self.next;
        self.next = (self.next * 2).min(Self::MAX);
        d
    }
}

/// Logs to stderr. Under systemd, stderr goes to the journal, which adds its
/// own timestamps, so drop ours there. Colors only on a terminal.
fn init_logging() {
    use std::io::IsTerminal;
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal());
    if stderr_is_journal() {
        builder.without_time().init();
    } else {
        builder.init();
    }
}

/// `JOURNAL_STREAM` is inherited by every child of a service, so it's only
/// trustworthy if it names the device and inode our stderr actually points to.
fn stderr_is_journal() -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(value) = std::env::var_os("JOURNAL_STREAM") else {
        return false;
    };
    let Ok(meta) = std::fs::metadata("/proc/self/fd/2") else {
        return false;
    };
    value.to_string_lossy() == format!("{}:{}", meta.dev(), meta.ino())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        let mut b = Backoff::new();
        let delays: Vec<_> = (0..7).map(|_| b.next_delay().as_millis()).collect();
        assert_eq!(delays, [250, 500, 1000, 2000, 4000, 5000, 5000]);
        b.reset();
        assert_eq!(b.next_delay(), Backoff::MIN);
    }
}

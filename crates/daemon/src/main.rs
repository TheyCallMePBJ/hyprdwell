//! `hyprdwelld`: the background recorder.
//!
//! Milestone 0: attach to Hyprland, log the focus snapshot and every parsed
//! event, and keep reconnecting across Hyprland restarts. Nothing is recorded
//! yet.

mod ipc;

use std::time::{Duration, Instant};

use anyhow::Result;
use hyprdwell_core::hyprland::{Event, parse_event};
use tracing::{debug, info, warn};

use crate::ipc::Instance;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    init_logging();
    info!(version = env!("CARGO_PKG_VERSION"), "hyprdwelld starting");
    tokio::select! {
        () = run() => unreachable!("run() never returns"),
        res = shutdown_signal() => {
            res?;
            info!("shutting down");
            Ok(())
        }
    }
}

/// Attach, listen until the connection drops, back off, repeat.
async fn run() {
    let mut backoff = Backoff::new();
    // Discovery fails the same way every few seconds while Hyprland is down;
    // warn once per distinct error instead of flooding the journal.
    let mut last_discover_error = None;
    loop {
        match Instance::discover() {
            Ok(instance) => {
                last_discover_error = None;
                let connected_at = Instant::now();
                match listen(&instance).await {
                    Ok(()) => warn!("event socket closed (Hyprland exited or restarted?)"),
                    Err(e) => warn!("lost Hyprland connection: {e:#}"),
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
        tokio::time::sleep(delay).await;
    }
}

async fn listen(instance: &Instance) -> Result<()> {
    // Connect to the event socket *before* taking the snapshot: an event that
    // lands in between is then buffered rather than missed. Replaying it on top
    // of the snapshot is harmless because it describes the same state.
    let mut events = instance.events().await?;
    info!(signature = %instance.signature, "connected to Hyprland");

    match instance.snapshot().await {
        Ok(snapshot) => info!(?snapshot, "initial focus"),
        Err(e) => warn!("couldn't read initial focus, waiting for the next event: {e:#}"),
    }

    while let Some(line) = events.next_line().await? {
        match parse_event(&line) {
            Ok(Event::Other { name, .. }) => debug!(event = %name, "ignored event"),
            Ok(event) => info!(?event),
            Err(e) => warn!("{e}"),
        }
    }
    Ok(())
}

async fn shutdown_signal() -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    Ok(())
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

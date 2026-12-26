//! Idle detection with the Wayland `ext-idle-notify-v1` protocol, the one
//! hypridle uses.
//!
//! The notification respects Wayland idle inhibitors, so a player that holds
//! one also keeps you counted as active. Apps that inhibit over D-Bus aren't
//! seen here; the recorder's fullscreen rule covers most of those.

use std::collections::VecDeque;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::Interest;
use wayland_client::backend::WaylandError;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::ext::idle_notify::v1::client::ext_idle_notification_v1::{
    self, ExtIdleNotificationV1,
};
use wayland_protocols::ext::idle_notify::v1::client::ext_idle_notifier_v1::ExtIdleNotifierV1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// No input for the whole timeout.
    Idle,
    /// Input again after [`Change::Idle`].
    Active,
}

/// A Wayland connection with one idle notification.
pub struct Watcher {
    queue: EventQueue<State>,
    state: State,
    /// A duplicate of the connection's socket, only to wait until it's
    /// readable; all reads go through the connection.
    readiness: tokio::net::UnixStream,
    _connection: Connection,
    _notification: ExtIdleNotificationV1,
}

#[derive(Default)]
struct State {
    changes: VecDeque<Change>,
}

impl Watcher {
    /// Connects to the compositor at `socket` and asks to be told when the
    /// seat has had no input for `timeout`.
    pub fn connect(socket: &Path, timeout: Duration) -> Result<Self> {
        let stream = UnixStream::connect(socket)
            .with_context(|| format!("connect to {}", socket.display()))?;
        let connection = Connection::from_socket(stream)?;
        let (globals, queue) = registry_queue_init::<State>(&connection)?;
        let qh = queue.handle();
        let notifier: ExtIdleNotifierV1 = globals
            .bind(&qh, 1..=1, ())
            .context("the compositor doesn't support ext-idle-notify-v1")?;
        let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=1, ()).context("no seat")?;
        let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        let notification = notifier.get_idle_notification(timeout_ms, &seat, &qh, ());
        connection.flush()?;
        let readiness = UnixStream::from(connection.backend().poll_fd().try_clone_to_owned()?);
        // The connection itself reads and writes with MSG_DONTWAIT, so the
        // shared blocking flag doesn't affect it.
        readiness.set_nonblocking(true)?;
        let readiness = tokio::net::UnixStream::from_std(readiness)?;
        Ok(Self {
            queue,
            state: State::default(),
            readiness,
            _connection: connection,
            _notification: notification,
        })
    }

    /// Waits for the next change. Cancel-safe: changes that were read but
    /// not yet returned are kept for the next call.
    pub async fn next(&mut self) -> Result<Change> {
        loop {
            self.queue.dispatch_pending(&mut self.state)?;
            if let Some(change) = self.state.changes.pop_front() {
                return Ok(change);
            }
            self.queue.flush()?;
            // `None` means events are already queued: dispatch them first.
            let Some(guard) = self.queue.prepare_read() else {
                continue;
            };
            self.readiness.readable().await?;
            // `try_io` clears the readiness if the read would block.
            let read = self.readiness.try_io(Interest::READABLE, || {
                guard.read().map_err(|e| match e {
                    WaylandError::Io(e) => e,
                    e @ WaylandError::Protocol(_) => io::Error::other(e),
                })
            });
            match read {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e).context("Wayland connection"),
            }
        }
    }
}

impl Dispatch<ExtIdleNotificationV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => state.changes.push_back(Change::Idle),
            ext_idle_notification_v1::Event::Resumed => state.changes.push_back(Change::Active),
            _ => {}
        }
    }
}

/// Globals coming and going after startup don't matter.
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(State: ignore wl_seat::WlSeat);
delegate_noop!(State: ExtIdleNotifierV1);

//! Hyprland IPC transport: finding the running instance, reading the event
//! socket and querying the command socket. Parsing lives in
//! `hyprdwell_core::hyprland`.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use std::{env, fs, io};

use anyhow::{Context, Result, anyhow};
use hyprdwell_core::hyprland::{Snapshot, parse_active_window};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

const QUERY_TIMEOUT: Duration = Duration::from_secs(2);

/// A running Hyprland instance and its socket directory
/// (`$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE`).
#[derive(Debug, Clone)]
pub struct Instance {
    pub signature: String,
    pub dir: PathBuf,
    /// The instance's Wayland socket, from `hyprland.lock`.
    pub wayland_socket: Option<PathBuf>,
}

impl Instance {
    /// Finds the Hyprland instance to attach to.
    ///
    /// `HYPRLAND_INSTANCE_SIGNATURE` goes stale when Hyprland restarts, and a
    /// long-running service can't pick up the new value, so instead of trusting
    /// the variable we scan `$XDG_RUNTIME_DIR/hypr/` for live instances (see
    /// [`choose`]) and only use the variable as a tie-breaker.
    pub fn discover() -> Result<Self> {
        let runtime = env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
        let hypr_dir = Path::new(&runtime).join("hypr");
        let candidates =
            scan(&hypr_dir).with_context(|| format!("can't read {}", hypr_dir.display()))?;
        let env_sig = env::var("HYPRLAND_INSTANCE_SIGNATURE").ok();
        let env_display = env::var("WAYLAND_DISPLAY").ok();
        let chosen = choose(&candidates, env_sig.as_deref(), env_display.as_deref())
            .ok_or_else(|| anyhow!("no running Hyprland instance in {}", hypr_dir.display()))?;
        let wayland_socket = chosen
            .wayland_display
            .as_ref()
            .or(env_display.as_ref())
            .map(|display| Path::new(&runtime).join(display));
        Ok(Self {
            signature: chosen.signature.clone(),
            dir: chosen.dir.clone(),
            wayland_socket,
        })
    }

    fn event_socket(&self) -> PathBuf {
        self.dir.join(".socket2.sock")
    }

    fn command_socket(&self) -> PathBuf {
        self.dir.join(".socket.sock")
    }

    /// Sends one request (e.g. `j/activewindow`) to the command socket and
    /// returns the reply. Hyprland closes the connection after replying.
    pub async fn query(&self, request: &str) -> Result<String> {
        let path = self.command_socket();
        let fut = async {
            let mut stream = UnixStream::connect(&path).await?;
            stream.write_all(request.as_bytes()).await?;
            let mut reply = String::new();
            stream.read_to_string(&mut reply).await?;
            io::Result::Ok(reply)
        };
        tokio::time::timeout(QUERY_TIMEOUT, fut)
            .await
            .map_err(|_| anyhow!("timed out"))
            .and_then(|r| r.map_err(Into::into))
            .with_context(|| format!("query {request:?} on {}", path.display()))
    }

    /// Reads the current window and focus state.
    pub async fn snapshot(&self) -> Result<Snapshot> {
        let active = self.query("j/activewindow").await?;
        let monitors = self.query("j/monitors").await?;
        let clients = self.query("j/clients").await?;
        Snapshot::from_replies(&active, &monitors, &clients).context("parse focus snapshot")
    }

    /// Whether the focused window is fullscreen right now. Asked for rather
    /// than tracked from events: `fullscreen` doesn't tell fullscreen from
    /// maximized or name its window, and isn't sent when focus moves.
    pub async fn is_fullscreen(&self) -> Result<bool> {
        let active = parse_active_window(&self.query("j/activewindow").await?)?;
        Ok(active.is_some_and(|w| w.fullscreen))
    }

    /// Connects to the event socket.
    pub async fn events(&self) -> Result<EventStream> {
        let path = self.event_socket();
        let stream = UnixStream::connect(&path)
            .await
            .with_context(|| format!("connect to {}", path.display()))?;
        Ok(EventStream {
            reader: BufReader::new(stream),
            buf: Vec::with_capacity(256),
        })
    }
}

/// Line reader over `.socket2.sock`.
pub struct EventStream {
    reader: BufReader<UnixStream>,
    buf: Vec<u8>,
}

impl EventStream {
    /// Returns the next event line without its newline, or `None` once
    /// Hyprland closes the socket. Window titles aren't guaranteed to be valid
    /// UTF-8, so invalid bytes are replaced rather than failing the stream.
    ///
    /// Cancel-safe, for use in `select!`: bytes of a partly read line stay in
    /// `buf` and the next call completes the line.
    pub async fn next_line(&mut self) -> io::Result<Option<String>> {
        let n = self.reader.read_until(b'\n', &mut self.buf).await?;
        if n == 0 && self.buf.is_empty() {
            return Ok(None);
        }
        let line = self.buf.strip_suffix(b"\n").unwrap_or(&self.buf);
        let line = String::from_utf8_lossy(line).into_owned();
        self.buf.clear();
        Ok(Some(line))
    }
}

/// What we know about one directory under `$XDG_RUNTIME_DIR/hypr/`.
#[derive(Debug, Clone)]
struct Candidate {
    signature: String,
    dir: PathBuf,
    /// The PID in `hyprland.lock` belongs to a running Hyprland process.
    alive: bool,
    has_event_socket: bool,
    /// Second line of `hyprland.lock`.
    wayland_display: Option<String>,
    /// mtime of `hyprland.lock`, i.e. roughly when the instance started.
    started: Option<SystemTime>,
}

fn scan(hypr_dir: &Path) -> io::Result<Vec<Candidate>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(hypr_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir = entry.path();
        let lock_path = dir.join("hyprland.lock");
        let lock = fs::read_to_string(&lock_path).unwrap_or_default();
        let mut lines = lock.lines();
        let pid = lines.next().and_then(|l| l.trim().parse::<u32>().ok());
        let wayland_display = lines
            .next()
            .map(|l| l.trim().to_owned())
            .filter(|l| !l.is_empty());
        out.push(Candidate {
            signature: entry.file_name().to_string_lossy().into_owned(),
            alive: pid.is_some_and(is_hyprland_process),
            has_event_socket: dir.join(".socket2.sock").exists(),
            wayland_display,
            started: fs::metadata(&lock_path).and_then(|m| m.modified()).ok(),
            dir,
        });
    }
    Ok(out)
}

/// Checks `/proc/PID/comm`, so a stale lock whose PID was reused by another
/// process doesn't count as a live instance.
fn is_hyprland_process(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .is_ok_and(|comm| comm.trim().eq_ignore_ascii_case("hyprland"))
}

/// Picks the instance to attach to, among live ones with an event socket:
/// 1. the one named by `HYPRLAND_INSTANCE_SIGNATURE`, if it's still alive;
/// 2. otherwise the newest on our `WAYLAND_DISPLAY` (a restarted Hyprland
///    usually reuses the display name, while nested test instances don't);
/// 3. otherwise the newest of all.
fn choose<'a>(
    candidates: &'a [Candidate],
    env_sig: Option<&str>,
    env_display: Option<&str>,
) -> Option<&'a Candidate> {
    let live: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| c.alive && c.has_event_socket)
        .collect();
    if let Some(c) = live.iter().find(|c| Some(c.signature.as_str()) == env_sig) {
        return Some(c);
    }
    let newest = |it: &mut dyn Iterator<Item = &'a Candidate>| it.max_by_key(|c| c.started);
    newest(
        &mut live
            .iter()
            .copied()
            .filter(|c| env_display.is_some() && c.wayland_display.as_deref() == env_display),
    )
    .or_else(|| newest(&mut live.iter().copied()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(sig: &str, alive: bool, display: &str, started_secs: u64) -> Candidate {
        Candidate {
            signature: sig.into(),
            dir: PathBuf::from(sig),
            alive,
            has_event_socket: true,
            wayland_display: Some(display.into()),
            started: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(started_secs)),
        }
    }

    fn pick<'a>(c: &'a [Candidate], sig: Option<&str>, disp: Option<&str>) -> Option<&'a str> {
        choose(c, sig, disp).map(|c| c.signature.as_str())
    }

    #[test]
    fn prefers_env_signature_when_alive() {
        let c = [
            cand("old", true, "wayland-1", 1),
            cand("new", true, "wayland-1", 2),
        ];
        assert_eq!(pick(&c, Some("old"), Some("wayland-1")), Some("old"));
    }

    #[test]
    fn after_restart_falls_back_to_same_display() {
        // Hyprland restarted: env still names the dead instance.
        let c = [
            cand("dead", false, "wayland-1", 1),
            cand("nested", true, "wayland-2", 3),
            cand("restarted", true, "wayland-1", 2),
        ];
        assert_eq!(pick(&c, Some("dead"), Some("wayland-1")), Some("restarted"));
    }

    #[test]
    fn without_env_picks_newest_live() {
        let c = [
            cand("a", true, "wayland-1", 1),
            cand("b", true, "wayland-2", 5),
            cand("c", false, "wayland-3", 9),
        ];
        assert_eq!(pick(&c, None, None), Some("b"));
    }

    #[test]
    fn ignores_instances_without_event_socket() {
        let mut c = [cand("a", true, "wayland-1", 1)];
        c[0].has_event_socket = false;
        assert_eq!(pick(&c, Some("a"), Some("wayland-1")), None);
    }

    #[test]
    fn none_alive() {
        let c = [cand("a", false, "wayland-1", 1)];
        assert_eq!(pick(&c, None, None), None);
    }
}

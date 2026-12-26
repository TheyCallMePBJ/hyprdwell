//! Hyprland IPC protocol: parsing of event lines from `.socket2.sock` and of
//! JSON replies from the command socket `.socket.sock`.
//!
//! Formats were checked against Hyprland 0.57. Quirks worth knowing:
//! - Events print window addresses as bare hex (`560930f83450`), JSON replies
//!   print them with a `0x` prefix. [`WindowAddress`] normalizes both.
//! - `activewindow` fires both on focus change *and* when the focused window's
//!   title changes. It is always followed by `activewindowv2` with the address.
//! - Titles and workspace names may contain commas, so multi-field payloads
//!   are split on the *first* comma only, after fields that can't contain one.

use std::fmt;
use std::str::FromStr;

use serde::Deserialize;

/// Unique address of a Hyprland window, stable for the window's lifetime.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WindowAddress(pub u64);

impl FromStr for WindowAddress {
    type Err = ParseAddressError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        let hex = s
            .strip_prefix("0x")
            .or_else(|| s.strip_prefix("0X"))
            .unwrap_or(s);
        u64::from_str_radix(hex, 16)
            .map(Self)
            .map_err(|_| ParseAddressError(s.to_owned()))
    }
}

impl fmt::Display for WindowAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:x}", self.0)
    }
}

impl fmt::Debug for WindowAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid window address {0:?}")]
pub struct ParseAddressError(String);

/// A workspace as Hyprland identifies it. Special workspaces have negative ids.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Workspace {
    pub id: i64,
    pub name: String,
}

/// Class and title of the focused window, from an `activewindow` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveWindow {
    pub class: String,
    pub title: String,
}

/// A parsed line from the event socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// `activewindow>>CLASS,TITLE`: focus changed, or the focused window's
    /// title changed. `None` when focus moved to nothing (`activewindow>>,`).
    ActiveWindow(Option<ActiveWindow>),
    /// `activewindowv2>>ADDRESS`: address of the newly focused window, `None`
    /// when nothing is focused.
    ActiveWindowAddress(Option<WindowAddress>),
    /// `windowtitlev2>>ADDRESS,TITLE`: some window's title changed (not
    /// necessarily the focused one).
    WindowTitle {
        address: WindowAddress,
        title: String,
    },
    /// `workspacev2>>ID,NAME`: the active workspace changed.
    Workspace(Workspace),
    /// `focusedmon>>MONITOR,WORKSPACE_NAME`: focus moved to another monitor.
    FocusedMonitor { monitor: String, workspace: String },
    /// `openwindow>>ADDRESS,WORKSPACE_NAME,CLASS,TITLE`
    OpenWindow {
        address: WindowAddress,
        workspace: String,
        class: String,
        title: String,
    },
    /// `movewindowv2>>ADDRESS,WORKSPACE_ID,WORKSPACE_NAME`: a window moved to
    /// another workspace.
    MoveWindow {
        address: WindowAddress,
        workspace: Workspace,
    },
    /// `closewindow>>ADDRESS`
    CloseWindow(WindowAddress),
    /// `fullscreen>>0|1`: the active workspace entered or left fullscreen.
    /// Also sent for maximizing, so it only hints that something changed.
    Fullscreen(bool),
    /// Any event hyprdwell doesn't use. Kept so callers can log it.
    Other { name: String, data: String },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseEventError {
    #[error("event line has no `>>` separator: {0:?}")]
    MissingSeparator(String),
    #[error("malformed `{event}` event data: {data:?}")]
    Malformed { event: String, data: String },
}

/// Parses one line from `.socket2.sock` (`EVENT>>DATA`, trailing newline
/// optional).
pub fn parse_event(line: &str) -> Result<Event, ParseEventError> {
    let line = line.trim_end_matches(['\n', '\r']);
    let (name, data) = line
        .split_once(">>")
        .ok_or_else(|| ParseEventError::MissingSeparator(line.to_owned()))?;
    let malformed = || ParseEventError::Malformed {
        event: name.to_owned(),
        data: data.to_owned(),
    };
    let address = |s: &str| s.parse::<WindowAddress>().map_err(|_| malformed());

    let event = match name {
        "activewindow" => match data {
            "" | "," => Event::ActiveWindow(None),
            _ => {
                // Window classes don't contain commas; titles may.
                let (class, title) = data.split_once(',').ok_or_else(malformed)?;
                Event::ActiveWindow(Some(ActiveWindow {
                    class: class.to_owned(),
                    title: title.to_owned(),
                }))
            }
        },
        "activewindowv2" => match data {
            "" | "," => Event::ActiveWindowAddress(None),
            _ => Event::ActiveWindowAddress(Some(address(data)?)),
        },
        "windowtitlev2" => {
            let (addr, title) = data.split_once(',').ok_or_else(malformed)?;
            Event::WindowTitle {
                address: address(addr)?,
                title: title.to_owned(),
            }
        }
        "workspacev2" => {
            let (id, ws_name) = data.split_once(',').ok_or_else(malformed)?;
            Event::Workspace(Workspace {
                id: id.parse().map_err(|_| malformed())?,
                name: ws_name.to_owned(),
            })
        }
        "focusedmon" => {
            // Monitor connector names don't contain commas; workspace names may.
            let (monitor, workspace) = data.split_once(',').ok_or_else(malformed)?;
            Event::FocusedMonitor {
                monitor: monitor.to_owned(),
                workspace: workspace.to_owned(),
            }
        }
        "openwindow" => {
            // Four fields with only the title allowed to contain commas, so a
            // workspace *name* with a comma would misparse. That only skews the
            // class/title until the window's next title or focus event.
            let mut f = data.splitn(4, ',');
            let (Some(addr), Some(workspace), Some(class), Some(title)) =
                (f.next(), f.next(), f.next(), f.next())
            else {
                return Err(malformed());
            };
            Event::OpenWindow {
                address: address(addr)?,
                workspace: workspace.to_owned(),
                class: class.to_owned(),
                title: title.to_owned(),
            }
        }
        "movewindowv2" => {
            let mut f = data.splitn(3, ',');
            let (Some(addr), Some(id), Some(ws_name)) = (f.next(), f.next(), f.next()) else {
                return Err(malformed());
            };
            Event::MoveWindow {
                address: address(addr)?,
                workspace: Workspace {
                    id: id.parse().map_err(|_| malformed())?,
                    name: ws_name.to_owned(),
                },
            }
        }
        "closewindow" => Event::CloseWindow(address(data)?),
        "fullscreen" => match data {
            "0" => Event::Fullscreen(false),
            "1" => Event::Fullscreen(true),
            _ => return Err(malformed()),
        },
        _ => Event::Other {
            name: name.to_owned(),
            data: data.to_owned(),
        },
    };
    Ok(event)
}

/// The focused window as reported by `j/activewindow`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusedWindow {
    pub address: WindowAddress,
    pub class: String,
    pub title: String,
    pub workspace: Workspace,
    /// Covers the whole screen. Merely maximized windows don't count.
    pub fullscreen: bool,
}

/// A window as reported by `j/clients`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub address: WindowAddress,
    pub class: String,
    pub title: String,
    pub workspace: Workspace,
}

/// Window and focus state at a point in time, read from the command socket.
/// Used on startup and after reconnecting, so the first interval isn't lost
/// while waiting for the next event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// `None` when no window has focus (e.g. an empty workspace).
    pub window: Option<FocusedWindow>,
    /// Workspace of the focused window, else the focused monitor's active one.
    pub workspace: Option<Workspace>,
    /// Name of the focused monitor (e.g. `DP-4`).
    pub monitor: Option<String>,
    /// All open windows, so later focus events can be resolved to a workspace.
    pub clients: Vec<Client>,
}

#[derive(Debug, thiserror::Error)]
pub enum ParseReplyError {
    #[error("invalid JSON reply: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Address(#[from] ParseAddressError),
}

impl Snapshot {
    /// Builds a snapshot from the replies to `j/activewindow`, `j/monitors`
    /// and `j/clients`.
    pub fn from_replies(
        active_window: &str,
        monitors: &str,
        clients: &str,
    ) -> Result<Self, ParseReplyError> {
        let window = parse_active_window(active_window)?;
        let monitor = parse_focused_monitor(monitors)?;
        let workspace = window
            .as_ref()
            .map(|w| w.workspace.clone())
            .or_else(|| monitor.as_ref().map(|m| m.active_workspace.clone()));
        Ok(Self {
            window,
            workspace,
            monitor: monitor.map(|m| m.name),
            clients: parse_clients(clients)?,
        })
    }
}

/// Parses the reply to `j/clients`.
pub fn parse_clients(json: &str) -> Result<Vec<Client>, ParseReplyError> {
    #[derive(Deserialize)]
    struct Raw {
        address: String,
        #[serde(default)]
        class: String,
        #[serde(default)]
        title: String,
        workspace: Workspace,
    }

    let raw: Vec<Raw> = serde_json::from_str(json)?;
    raw.into_iter()
        .map(|r| {
            Ok(Client {
                address: r.address.parse()?,
                class: r.class,
                title: r.title,
                workspace: r.workspace,
            })
        })
        .collect()
}

/// Parses the reply to `j/activewindow`. Hyprland replies `{}` when nothing
/// has focus.
pub fn parse_active_window(json: &str) -> Result<Option<FocusedWindow>, ParseReplyError> {
    #[derive(Deserialize)]
    struct Raw {
        address: Option<String>,
        #[serde(default)]
        class: String,
        #[serde(default)]
        title: String,
        workspace: Option<Workspace>,
        // Bit flags: 1 = maximized, 2 = fullscreen.
        #[serde(default)]
        fullscreen: u8,
    }

    let raw: Raw = serde_json::from_str(json)?;
    let (Some(address), Some(workspace)) = (raw.address, raw.workspace) else {
        return Ok(None);
    };
    Ok(Some(FocusedWindow {
        address: address.parse()?,
        class: raw.class,
        title: raw.title,
        workspace,
        fullscreen: raw.fullscreen & 2 != 0,
    }))
}

/// A monitor from `j/monitors`, reduced to what hyprdwell needs.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Monitor {
    pub name: String,
    pub focused: bool,
    #[serde(rename = "activeWorkspace")]
    pub active_workspace: Workspace,
}

/// Parses the reply to `j/monitors` and returns the focused monitor, if any.
pub fn parse_focused_monitor(json: &str) -> Result<Option<Monitor>, ParseReplyError> {
    let monitors: Vec<Monitor> = serde_json::from_str(json)?;
    Ok(monitors.into_iter().find(|m| m.focused))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(line: &str) -> Event {
        parse_event(line).unwrap_or_else(|e| panic!("{line:?}: {e}"))
    }

    #[test]
    fn address_accepts_both_spellings() {
        let a: WindowAddress = "560930f83450".parse().unwrap();
        let b: WindowAddress = "0x560930f83450".parse().unwrap();
        assert_eq!(a, b);
        assert_eq!(a.to_string(), "0x560930f83450");
        assert!("zz".parse::<WindowAddress>().is_err());
        assert!("".parse::<WindowAddress>().is_err());
    }

    // Lines below were captured from Hyprland 0.57.2.
    #[test]
    fn focus_change() {
        assert_eq!(
            ok("activewindow>>com.mitchellh.ghostty,tmux\n"),
            Event::ActiveWindow(Some(ActiveWindow {
                class: "com.mitchellh.ghostty".into(),
                title: "tmux".into(),
            }))
        );
        assert_eq!(
            ok("activewindowv2>>560930f6b910"),
            Event::ActiveWindowAddress(Some(WindowAddress(0x5609_30f6_b910)))
        );
    }

    #[test]
    fn title_keeps_commas_and_arrows() {
        assert_eq!(
            ok("activewindow>>app.zen_browser.zen,Hello, world >> foo — Zen Browser"),
            Event::ActiveWindow(Some(ActiveWindow {
                class: "app.zen_browser.zen".into(),
                title: "Hello, world >> foo — Zen Browser".into(),
            }))
        );
        assert_eq!(
            ok("windowtitlev2>>560930f83450,All workflows, again — Zen Browser"),
            Event::WindowTitle {
                address: WindowAddress(0x5609_30f8_3450),
                title: "All workflows, again — Zen Browser".into(),
            }
        );
    }

    #[test]
    fn nothing_focused() {
        assert_eq!(ok("activewindow>>,"), Event::ActiveWindow(None));
        assert_eq!(ok("activewindowv2>>"), Event::ActiveWindowAddress(None));
        assert_eq!(ok("activewindowv2>>,"), Event::ActiveWindowAddress(None));
    }

    #[test]
    fn empty_class_with_title_is_still_a_window() {
        assert_eq!(
            ok("activewindow>>,Untitled"),
            Event::ActiveWindow(Some(ActiveWindow {
                class: String::new(),
                title: "Untitled".into(),
            }))
        );
    }

    #[test]
    fn workspaces_and_monitors() {
        assert_eq!(
            ok("workspacev2>>2,2"),
            Event::Workspace(Workspace {
                id: 2,
                name: "2".into()
            })
        );
        assert_eq!(
            ok("workspacev2>>-98,special:scratch,pad"),
            Event::Workspace(Workspace {
                id: -98,
                name: "special:scratch,pad".into(),
            })
        );
        assert_eq!(
            ok("focusedmon>>DP-6,web, misc"),
            Event::FocusedMonitor {
                monitor: "DP-6".into(),
                workspace: "web, misc".into(),
            }
        );
    }

    #[test]
    fn open_and_move_window() {
        assert_eq!(
            ok("openwindow>>55aeb70c6be0,2,com.mitchellh.ghostty,vim a, b"),
            Event::OpenWindow {
                address: WindowAddress(0x55ae_b70c_6be0),
                workspace: "2".into(),
                class: "com.mitchellh.ghostty".into(),
                title: "vim a, b".into(),
            }
        );
        assert_eq!(
            ok("movewindowv2>>55aeb70c6be0,-98,special:scratch,pad"),
            Event::MoveWindow {
                address: WindowAddress(0x55ae_b70c_6be0),
                workspace: Workspace {
                    id: -98,
                    name: "special:scratch,pad".into(),
                },
            }
        );
        assert!(matches!(
            parse_event("openwindow>>55aeb70c6be0,2,class"),
            Err(ParseEventError::Malformed { .. })
        ));
        assert!(matches!(
            parse_event("movewindowv2>>55aeb70c6be0,x,2"),
            Err(ParseEventError::Malformed { .. })
        ));
    }

    #[test]
    fn maximized_is_not_fullscreen() {
        for (mode, expected) in [(0, false), (1, false), (2, true), (3, true)] {
            let json = format!(
                r#"{{"address":"0xa","workspace":{{"id":1,"name":"1"}},"fullscreen":{mode}}}"#
            );
            let window = parse_active_window(&json).unwrap().unwrap();
            assert_eq!(window.fullscreen, expected, "mode {mode}");
        }
    }

    #[test]
    fn close_and_fullscreen() {
        assert_eq!(
            ok("closewindow>>560930f83450"),
            Event::CloseWindow(WindowAddress(0x5609_30f8_3450))
        );
        assert_eq!(ok("fullscreen>>1"), Event::Fullscreen(true));
        assert_eq!(ok("fullscreen>>0"), Event::Fullscreen(false));
    }

    #[test]
    fn unknown_events_pass_through() {
        assert_eq!(
            ok("windowtitle>>560930f83450"),
            Event::Other {
                name: "windowtitle".into(),
                data: "560930f83450".into(),
            }
        );
    }

    #[test]
    fn errors() {
        assert!(matches!(
            parse_event("garbage"),
            Err(ParseEventError::MissingSeparator(_))
        ));
        assert!(matches!(
            parse_event("workspacev2>>notanumber,x"),
            Err(ParseEventError::Malformed { .. })
        ));
        assert!(matches!(
            parse_event("activewindowv2>>nothex"),
            Err(ParseEventError::Malformed { .. })
        ));
        assert!(matches!(
            parse_event("fullscreen>>maybe"),
            Err(ParseEventError::Malformed { .. })
        ));
    }

    // Trimmed reply to `j/activewindow` from Hyprland 0.57.2.
    const ACTIVE_WINDOW: &str = r#"{
        "address": "0x560930f83450",
        "mapped": true,
        "workspace": { "address": "1", "id": 1, "type": "normal", "name": "1" },
        "floating": false,
        "monitor": 0,
        "class": "app.zen_browser.zen",
        "title": "All workflows — Zen Browser",
        "fullscreen": 0,
        "stableId": "18000128"
    }"#;

    const MONITORS: &str = r#"[
        { "id": 0, "name": "DP-4", "focused": true,
          "activeWorkspace": { "id": 1, "name": "1" } },
        { "id": 1, "name": "DP-6", "focused": false,
          "activeWorkspace": { "id": 6, "name": "6" } }
    ]"#;

    // Trimmed reply to `j/clients` from Hyprland 0.57.2.
    const CLIENTS: &str = r#"[
        { "address": "0x560930f83450", "mapped": true, "hidden": false,
          "workspace": { "address": "1", "id": 1, "type": "normal", "name": "1" },
          "monitor": 0, "class": "app.zen_browser.zen",
          "title": "All workflows — Zen Browser", "fullscreen": 0 },
        { "address": "0x55aeb70c6be0", "mapped": true, "hidden": false,
          "workspace": { "address": "2", "id": 2, "type": "normal", "name": "2" },
          "monitor": 0, "class": "com.mitchellh.ghostty", "title": "tmux",
          "fullscreen": 0 }
    ]"#;

    #[test]
    fn clients() {
        let clients = parse_clients(CLIENTS).unwrap();
        assert_eq!(clients.len(), 2);
        assert_eq!(
            clients[1],
            Client {
                address: WindowAddress(0x55ae_b70c_6be0),
                class: "com.mitchellh.ghostty".into(),
                title: "tmux".into(),
                workspace: Workspace {
                    id: 2,
                    name: "2".into()
                },
            }
        );
    }

    #[test]
    fn snapshot_with_focused_window() {
        let snap = Snapshot::from_replies(ACTIVE_WINDOW, MONITORS, CLIENTS).unwrap();
        assert_eq!(snap.clients.len(), 2);
        let w = snap.window.unwrap();
        assert_eq!(w.address, WindowAddress(0x5609_30f8_3450));
        assert_eq!(w.class, "app.zen_browser.zen");
        assert_eq!(w.title, "All workflows — Zen Browser");
        assert!(!w.fullscreen);
        assert_eq!(
            snap.workspace,
            Some(Workspace {
                id: 1,
                name: "1".into()
            })
        );
        assert_eq!(snap.monitor.as_deref(), Some("DP-4"));
    }

    #[test]
    fn snapshot_with_nothing_focused_uses_monitor_workspace() {
        let snap = Snapshot::from_replies("{}", MONITORS, "[]").unwrap();
        assert_eq!(snap.window, None);
        assert_eq!(
            snap.workspace,
            Some(Workspace {
                id: 1,
                name: "1".into()
            })
        );
        assert_eq!(snap.monitor.as_deref(), Some("DP-4"));
    }

    #[test]
    fn snapshot_with_no_monitors() {
        let snap = Snapshot::from_replies("{}", "[]", "[]").unwrap();
        assert_eq!(snap.window, None);
        assert_eq!(snap.workspace, None);
        assert_eq!(snap.monitor, None);
    }
}

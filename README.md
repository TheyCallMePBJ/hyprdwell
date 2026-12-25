# hyprdwell

A lightweight screen-time tracker for **Hyprland**. A small background process
listens to Hyprland's own event stream and records which app has focus, and
for how long. A terminal UI shows where your time went.

Everything stays local: one SQLite file, no network, no telemetry.

> **Status:** early development. The daemon records focus time and `hyprdwell`
> shows it day by day, but idle time isn't detected yet, so totals include
> time away from the keyboard. See the [roadmap](#roadmap).

## Why

ActivityWatch is the usual answer, but it's heavy (several processes, a web
UI) and its Wayland support depends on the compositor. hyprdwell does one
thing: it reads Hyprland's IPC events, so focus tracking is exact and costs
almost nothing. No polling.

## Features

- **Exact focus tracking** from Hyprland's IPC events
- **Idle-aware**: time away from the keyboard, on the lock screen or asleep
  isn't counted
- **TUI dashboard**: today, week and month views, top apps and categories,
  an hour-by-hour heatmap, and a per-app drill-down into window titles
- **Categories** from regex rules on window class and title
- **Privacy controls**: private and incognito browser windows never have
  their titles stored; you can also turn titles off entirely, or strip them
  for specific apps
- **Scriptable**: `hyprdwell summary --json` for status bars, plus
  CSV/JSON export

## How it works

```
 Hyprland ──(socket2 events)──► hyprdwelld ──► SQLite ◄── hyprdwell (TUI / CLI)
 Wayland  ──(ext-idle-notify)──►     ▲
 logind   ──(sleep/lock, D-Bus)─────┘
```

- **`hyprdwelld`** runs as a systemd user service and is the only writer.
- **`hyprdwell`** only reads, so it can be opened at any time while recording
  continues.

## Install

From source (Rust 1.89+):

```bash
cargo install --path crates/daemon
cargo install --path crates/tui
```

Then enable the service. The unit in `dist/` expects the binary in `/usr/bin`;
for a `cargo install`, point `ExecStart` at `~/.cargo/bin/hyprdwelld`:

```bash
install -Dm644 dist/hyprdwelld.service ~/.config/systemd/user/hyprdwelld.service
systemctl --user edit hyprdwelld.service     # override ExecStart if needed
systemctl --user enable --now hyprdwelld.service
```

The service needs `WAYLAND_DISPLAY` and `HYPRLAND_INSTANCE_SIGNATURE` from your
session. [uwsm](https://github.com/Vladimir-csp/uwsm) handles this; otherwise
run this at Hyprland startup:

```bash
systemctl --user import-environment WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE
```

## Usage

```bash
hyprdwell                     # dashboard: ←/→ to change day, q to quit
hyprdwell summary             # today's time per app (--yesterday, --json)
```

### Popup keybind (optional)

```lua
hl.bind("SUPER + T", hl.dsp.exec_cmd("ghostty --title=hyprdwell -e hyprdwell"))

hl.window_rule({
  match  = { title = "^hyprdwell$" },
  float  = true,
  center = true,
  size   = { 1100, 700 },
})
```

## Configuration

`~/.config/hyprdwell/config.toml`:

```toml
idle_timeout_secs = 180
store_titles = true
count_fullscreen_as_active = true   # watching a video isn't idle

[[category]]
name = "Coding"
class = "^(com\\.mitchellh\\.ghostty|code|zed)$"

[[privacy]]
class = "^(org\\.keepassxc\\.KeePassXC|Bitwarden)$"
strip_title = true

[[privacy]]
title = "(?i)private browsing"
strip_title = true
```

Categories are applied when you view your data, so changing a rule also
recategorizes the past. Data lives in `~/.local/share/hyprdwell/hyprdwell.db`.

## Roadmap

- [x] **Listen**: follow Hyprland events, survive restarts, read focus at startup
- [x] **Record**: focus intervals in SQLite, systemd service
- [ ] **Look**: `summary` command, TUI views, heatmap, drill-down
- [ ] **Correctness**: idle, lock and sleep handling; midnight and DST splits
- [ ] **Polish**: categories, privacy rules, export, retention, AUR package

Later: daily goals with notifications, a status-bar widget, and other
compositors (sway and niri have similar event streams).

## Non-goals

- Cloud sync or multi-device dashboards
- Keystroke or mouse logging: hyprdwell only knows which window has focus
- Productivity scoring

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT](LICENSE-MIT), at your option.

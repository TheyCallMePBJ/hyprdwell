# hyprdwell

A lightweight screen-time tracker for **Hyprland**. A small background process
listens to Hyprland's own event stream and records which app has focus, and
for how long. A terminal UI shows where your time went.

Everything stays local: one SQLite file, no network, no telemetry.

> **Status:** early development. The daemon records focus time, leaving out
> time away from the keyboard, and `hyprdwell` shows it by day, week or month.
> See the [roadmap](#roadmap).

## Why

ActivityWatch is the usual answer, but it's heavy (several processes, a web
UI) and its Wayland support depends on the compositor. hyprdwell does one
thing: it reads Hyprland's IPC events, so focus tracking is exact and costs
almost nothing. No polling.

## Features

- **Exact focus tracking** from Hyprland's IPC events
- **Idle-aware**: time away from the keyboard isn't counted, from the moment
  you stopped rather than when the idle timeout ran out. Fullscreen videos
  and games always count as active. Suspend is detected too.
- **TUI dashboard**: time per app by day, week or month, with a chart of
  your days or a heatmap of your hours
- **Readable names** from desktop entries, and Steam game names instead of
  `steam_app_<id>`
- **Private browsing stays private**: private and incognito windows never
  have their titles stored, and you can turn titles off entirely
- **Scriptable**: `hyprdwell summary --json` for status bars

A per-app drill-down and categories are on the [roadmap](#roadmap).

## How it works

```
 Hyprland ──(socket2 events)──► hyprdwelld ──► SQLite ◄── hyprdwell (TUI / CLI)
 Wayland  ──(ext-idle-notify)───────┘
```

- **`hyprdwelld`** runs as a systemd user service and is the only writer.
- **`hyprdwell`** only reads, so it can be opened at any time while recording
  continues.

## Install

From source, with Rust 1.89 or newer:

```bash
git clone https://github.com/TheyCallMePBJ/hyprdwell
cd hyprdwell
cargo install --locked --path crates/daemon
cargo install --locked --path crates/tui
```

Then install and start the service. The unit in `dist/` expects the binary in
`/usr/bin`, so point it at `~/.cargo/bin` instead:

```bash
mkdir -p ~/.config/systemd/user
sed 's|/usr/bin/|%h/.cargo/bin/|' dist/hyprdwelld.service \
  > ~/.config/systemd/user/hyprdwelld.service
systemctl --user enable --now hyprdwelld.service
```

No session setup is needed: the daemon finds the running Hyprland on its
own, waits for it if it isn't running yet, and follows it across restarts.

## Usage

```bash
hyprdwell                     # dashboard: d/w/m for day, week or month,
                              # tab for the heatmap (week and month),
                              # ←/→ to move, t for today, q to quit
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

Optional, in `~/.config/hyprdwell/config.toml`. These are the defaults:

```toml
idle_timeout_secs = 180   # time without input before you count as away
store_titles = true       # false: never store window titles
```

Restart the daemon to apply changes:

```bash
systemctl --user restart hyprdwelld
```

If there's a mistake in the file, the daemon doesn't start, so nothing is
recorded with settings you didn't ask for. `systemctl --user status hyprdwelld`
shows what's wrong.

You never go idle while the focused window is fullscreen. Video in a normal
window only keeps you active if the player asks Hyprland to stay awake (a
Wayland idle inhibitor). mpv does; apps that ask over D-Bus instead, such as
Jellyfin Desktop, don't.

## Data

Everything is in one file, `~/.local/share/hyprdwell/hyprdwell.db` (under
`$XDG_DATA_HOME` if set). To erase your history, stop the service and delete
it.

For each stretch of focus it stores the app, the **window title**, the
workspace, the monitor and the times. Titles can be revealing: they include
page names, file names and chat names. Windows with a private or incognito
marker in their title are always stored without it. The file is readable
only by your user, but it isn't encrypted.

Turning titles off affects new records only. To remove titles already stored,
erase your history. Games that Proton runs without a Steam id are named by
their title, so without titles they all show as `steam_proton`.

## Roadmap

- [x] **Listen**: follow Hyprland events, survive restarts, read focus at startup
- [x] **Record**: focus intervals in SQLite, systemd service
- [ ] **Look**: ~~`summary` command, day, week and month views, heatmap~~;
  per-app drill-down
- [ ] **Correctness**: ~~idle detection, splitting at midnight and hour
  boundaries~~; exact suspend times via logind
- [ ] **Polish**: ~~config file~~; categories, privacy rules per app, export,
  retention, AUR package

Later: daily goals with notifications, a status-bar widget, and other
compositors (sway and niri have similar event streams).

## Non-goals

- Cloud sync or multi-device dashboards
- Keystroke or mouse logging: hyprdwell only knows which window has focus
- Productivity scoring

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT](LICENSE-MIT), at your option.

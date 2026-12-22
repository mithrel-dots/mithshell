# mithshell

`mithshell` is a small native layer-shell surface for Hyprland. It rests as a
top-center workspace pill and expands into a focused dashboard with system
controls. It includes workspaces, active window and media state, automatic
volume OSD feedback, brightness and battery state, desktop notifications,
Material You colors, and a local IPC command line.

The visual structure takes inspiration from the projects under `reference/`,
while the implementation uses native Rust services rather than Quickshell.

The frontend is written with [Rune](https://github.com/anomalyco/rune), a
GPU-rendered Rust UI framework. Two earlier ones remain in the history: GPUI up
to commit `ec55f8d` ([notes](docs/gpui-port.md)) and GTK4 up to `e816bbb`.

## Requirements

On Arch Linux:

```sh
sudo pacman -S wayland libxkbcommon mesa fontconfig gdk-pixbuf2 pam \
  pipewire pipewire-pulse wireplumber libpulse cava
```

Mithshell renders with Vulkan, so also install the driver for your GPU
(`vulkan-radeon`, `vulkan-intel` or `nvidia-utils`). It finds installed fonts
with fontconfig's `fc-list` and `fc-match`.

`wpctl` from WirePlumber provides volume reads and writes. Mithshell listens to
`pactl subscribe` for immediate default-sink volume and mute changes, including
changes made outside Mithshell.

`cava` provides the media pill's live seven-band spectrum. If it is not
available, media metadata still works and the visualizer remains at rest.

`brightnessctl` is optional. The example Hyprland keybinds use it. When it is
available, the daemon reads `/sys/class/backlight` for brightness state and OSD
feedback.

KDE Connect is optional. While `kdeconnectd` is running, paired phones and tablets
appear below NET in both the hover preview and expanded dashboard. Each row
shows battery/charging status (or Offline), cellular signal bars when available,
and a Ring button when the device's Find My Phone plugin is available.
Pair devices in KDE Connect first; Mithshell
listens for changes automatically without starting the daemon. Missing battery
data is shown as unavailable, and disconnected devices never show stale charge.
Device state is also available under `phones` in `mithshell status --json`.
Hover the four signal bars for the strength and network type (such as LTE or 5G).
No-service reports leave all bars dim; unavailable reports hide the indicator.

Steam Controller batteries appear alongside KDE Connect devices in the hover
preview and dashboard. Each connected controller shows its percentage and,
when reported, Charging or Full. Mithshell reads Linux's `hid-steam` power
supplies under `/sys/class/power_supply`. When Steam takes over a
controller and the supply disappears, Mithshell can read battery reports from
the same `hidraw` device if Steam already has it open and your user has read
access. It sends no controller commands. Readings are available under
`steam_controllers` in `mithshell status --json`, separate from `system.battery`.

[TarraGon](https://github.com/iMithrellas/tarragon) is optional. When its user
service is running, Mithshell exposes its configured search plugins through an
independent launcher window.

`ffmpeg` and `ffmpegthumbnailer` are optional rich-preview dependencies. They
provide video metadata and cached thumbnails; image and highlighted text
previews work without them.

## Workspace overview

Run `mithshell overview` to open the live workspace overview on the focused
output. Run it again to close it. `mithshell overview toggle` does the same
thing. Add `--monitor DP-1` to target a specific output. Up and Down switch
workspaces. Left and Right move the focus in scrolling layouts. Escape or
Enter closes the overview. Inactive workspaces are visible while it is open.
Use `mithshell overview --probe` for the previous offscreen capture. See the
[overview guide](docs/overview.md) for capture requirements, configuration
and offscreen benchmarks.

## Build

Building needs Git, a C compiler (`base-devel` on Arch), and `rustup`, which
installs the Rust version pinned in `rust-toolchain.toml` by itself. The first
build downloads Rune from GitHub at the revision pinned in `Cargo.toml`. On
distributions with separate development packages, install those of GBM, GLib,
gdk-pixbuf and PAM.

```sh
cargo build --release
sudo install -Dm755 target/release/mithshell /usr/bin/mithshell
```

With [`just`](https://github.com/casey/just), run `just` to list the project
recipes. The complete local user-service deployment is:

```sh
just run
```

This builds the release binary, symlinks it to `~/.local/bin/mithshell`, keeps
any existing config (or installs the example on first use), symlinks the
systemd user unit, and restarts `mithshell.service`. Useful development recipes
include `just check`, `just daemon`, `just search`, `just status`, and
`just service-logs`.

Start it from Hyprland:

```conf
exec-once = mithshell daemon
```

Alternatively, install `contrib/mithshell.service` as a systemd user service.
Do not use both startup methods.

## Configuration

The default configuration path is
`$XDG_CONFIG_HOME/mithshell/config.toml`, normally
`~/.config/mithshell/config.toml`. Missing configuration uses safe defaults.
Copy `config/mithshell.example.toml` as a starting point.

Monitor selection uses exact Wayland connector names from
`hyprctl monitors -j`:

```toml
[shell]
monitors = ["DP-1", "DP-2"]
workspace_monitor = "local"
top_margin = 6
exclusive_zone = 48
scale = 0
```

`scale = 0` automatically scales the island up on wide, unscaled outputs. Set
an explicit value such as `1.25` or `1.45` to override it.

Use `[shell.monitor_scales]` to override `[shell].scale` by connector name.
Unlisted monitors keep the global setting. A value of `0` selects automatic
sizing for that monitor. Each surface uses the scale of the monitor it appears
on, including the launcher on monitors without a pill. Following another
monitor's workspaces leaves the pill's scale unchanged.

```toml
[shell.monitor_scales]
DP-1 = 1.6
DP-2 = 1.25
```

Use `monitors = ["*"]` to display one island on every connected output. Run
`mithshell reload` after changing the file. Unknown output names are logged and
do not silently fall back to another monitor.

Set `workspace_monitor = "focused"` to show the focused monitor's workspaces on
every pill. The dots, dashboard, and workspace controls follow Hyprland focus.
The default `"local"` uses each pill's own monitor, which is also the fallback
when Hyprland reports no focus.

The resting pill uses the Top layer. Expanded dashboard, weather and search
views use Overlay so their controls can receive input above other panels.

### Desktop widgets

Run `mithshell toggle-widgets` to fade all configured desktop widgets out or
back in together. Hidden widgets pass pointer input through to the desktop.
The toggle lasts until the daemon restarts and survives config reloads.

Enable the widgets you want in `[desktop_widgets]`. They appear over the
compositor's wallpaper and under normal windows on the outputs in
`[shell].monitors`. The desktop surface reserves no workspace and receives
pointer input only over active task and playback controls.

```toml
[desktop_widgets]
clock = true
weather = true
tasks = true
ginkgo_notes = false
agenda = true
system = true
now_playing = true
lyrics = true
github = true
tasks_file = "tasks.md"
agenda_file = "agenda.toml"
disk_path = "/"
github_user = "octocat"
```

- **Clock** uses the local timezone. **Weather** uses the same provider and city
  as the island's `[weather]` section.
- **Tasks** reads a Markdown checklist with one `- [ ] Title` or `- [x] Title`
  per line. Clicking a row writes its new state back into the checklist.
- **Ginkgo notes** replaces the Tasks panel when `ginkgo_notes = true`. It shows
  the five newest note titles from the active Ginkgo namespace. The list is
  read-only and requires a working `ginkgo-cli` on the daemon’s `PATH`.
- **Agenda** reads upcoming events from a TOML file. Use one `[[events]]` block per
  event with a title and an ISO 8601 start time. A timestamp without an offset
  is interpreted in the local timezone. Events appear in local time.

  ```toml
  [[events]]
  starts_at = "2027-01-15T15:00:00+01:00"
  title = "Project review"
  ```

- **System** uses shell hardware telemetry and reports disk usage for the
  filesystem containing `disk_path`, which defaults to `/`. To show a meter per
  drive, set `disks = [{ name = "System SSD", mount_point = "/" }, { name = "Home SSD", mount_point = "/home" }]`
  in `[desktop_widgets]`. Each row shows used space on that mounted filesystem.
  An unavailable mount shows a dash. An empty list uses `disk_path`.
- **Now playing** uses the active MPRIS player's track, artwork, and available
  playback controls. When Spotify and its embedded Chromium both report the
  same track, Mithshell uses the native Spotify player.
- **Lyrics** follows the active MPRIS player's position, including pause and
  seek. It reads time-tagged LRC from `xesam:asText` or from a sibling
  `.lrc` file for a local track, such as `Night Transit.lrc` next to
  `Night Transit.flac`. It can display plain lyrics as unsynced text.
- **GitHub** shows the selected user's recent public authored commits, including
  the repository and commit subject. Public events fill the list when commit
  search has no results. The contributions calendar uses
  `MITHSHELL_GITHUB_TOKEN` from the daemon's environment or, when unset, the
  daemon user's existing `gh` login for github.com.

For Spotify on Linux and other MPRIS players that supply track metadata
without lyrics, enable the optional [LRCLIB](https://lrclib.net/docs) lookup.
Add these keys to your existing `[desktop_widgets]` section and run
`mithshell reload`.

```toml
[desktop_widgets]
lyrics = true
lyrics_remote = true
now_playing = true # Optional playback controls and artwork.
```

By default, lyrics make no network requests. With `lyrics_remote = true`,
Mithshell sends the current track's title, artist, duration, and album when
available to LRCLIB over HTTPS if local timed lyrics are unavailable. For
multi-artist tracks, an unmatched credit can fall back to the primary
artist. Availability depends on a matching LRCLIB entry. The shell keeps
recent results in memory and pauses lookups while locked.

Relative paths are resolved beside the selected shell config file. Absolute
paths and `~/` also work. Run `mithshell reload` to apply config changes.
Edits to the checklist and agenda files appear automatically.

To verify the layer, input, and reload on a private 3840×2160 Hyprland output,
build the debug binary, then run the nested harness with `awww` installed.
The check compares clock and task regions against a compositor capture of the
wallpaper and verifies that glyphs and the separator follow two image palettes.
The optional screenshot uses local task and agenda fixtures. Add
`--wallpaper /absolute/path/to/image` to replace the test backdrop.

```sh
cargo build --locked
python3 scripts/run-outside-dismiss-hyprland.py --private-client \
  python3 scripts/check-desktop-widgets.py "$PWD/target/debug/mithshell" \
  --screenshot /tmp/mithshell-desktop-widgets.png
```

For populated captures, build the separate screenshot fixture after each
renderer revision. The private daemon fetches synthetic Open-Meteo, GitHub,
and LRCLIB responses over HTTPS, reads local checklist and agenda files,
and discovers a Spotify-shaped MPRIS player with generated artwork. The fixture
build uses its own CA, and the proxy and daemon share a network namespace
with only loopback access. The regular daemon build keeps its usual trust
store. This also requires OpenSSL and the Python dependencies for
`scripts/check-native-parity.py`. Run `cargo fetch --locked` first if the Cargo
cache is empty.

```sh
python3 scripts/capture-desktop-widgets.py build
python3 scripts/run-outside-dismiss-hyprland.py --private-client \
  python3 scripts/capture-desktop-widgets.py capture /tmp/mithshell-widget-gallery \
  --wallpaper /absolute/path/to/image --verify-lyrics
```

`--wallpaper` uses the image as both the compositor background (via `awww`)
and the daemon's Material You theme source. Omit it to use the compositor
background and default palette. The gallery includes 3840×2160, 1920×1080,
1280×720, 960×900, and 700×950 captures, the loaded palette, and HTTPS request
receipts. The optional `--verify-lyrics` check requires Tesseract. It reads
the emphasized line from native frames after progression, pause, a backward
seek, and a track switch, verifies the missing-track state, and exercises the
combined player's controls.

### Animation settings

Use a global duration multiplier to make transitions slower or faster while
preserving their relative timings. Optional named overrides let you tune a
particular transition:

```toml
[shell.motion]
duration_scale = 1.25 # 25% longer/slower; 1.0 = normal, 0 = instant

[shell.motion.peek_enter]
duration_ms = 400
easing = "standard"

[shell.motion.peek_exit]
duration_ms = 300
easing = "standard"

[shell.motion.peek]
lift = 8.0        # density-scaled logical pixels; 0 removes the downward offset
width_scale = 1.0 # reference peek width multiplier, bounded by content fit
```

The effective duration is **override-or-default × duration_scale**. In this
example peek takes 500 ms to enter and 375 ms to exit. Fade delays scale too;
`daemon --no-animations` always disables transitions. The new peek defaults use
standard easing at 400/300 ms, half the old lift, and no extra 10% width boost.

Adding `[shell.motion]` (even an empty table or just one nested override) opts
into named defaults and supersedes `shell.animation_ms` completely. Existing
configs without it retain the legacy behavior: `280` selects profile defaults,
other values force a shared absolute duration, and `0` disables animations.

Other override tables include `island_open`/`island_close`,
`launcher_open`/`launcher_close` (both presentation modes),
`circle_enter`/`circle_exit`, and shared content tracks. See
[the motion reference](docs/motion.md#configuration) for every name, easing,
default, and geometry constraint. Run `mithshell reload` after saving.

Media width is content-driven and capped as a multiple of compact width:

```toml
[media]
visualizer = true # main-island audio bars, including when media is in a circle
max_width_factor = 1.8
```

The factor is clamped to the available dashboard canvas. Short titles only
expand as far as needed; longer titles use the maximum and are ellipsized.

The compact pill can show battery charge as a moving wave:

```toml
[battery]
wave = true
tint = true
orientation = "horizontal"
```

The divider moves with the battery level behind the text and workspace dots.
`orientation = "horizontal"` fills from bottom to top; `"vertical"` fills
from left to right. At 99% the wave is almost at the top/right edge and barely
visible; at 100% the divider disappears and the fill covers the pill.

The color transitions from green at full charge through yellow and orange to
red at empty. With `tint = true`, a subtle translucent gradient blends those
colors with the active theme; set it to `false` for an opaque battery color.
The feature is disabled by default and hidden when battery data is unavailable.
`daemon --no-animations` keeps the divider static. Run `mithshell reload` after
changing these settings.

### Test battery indication on a desktop

Start a test daemon with a fixed simulated battery, even without a physical one:

```sh
mithshell daemon --test-battery 50
```

`--test-battery <PERCENT>` is a **daemon launch option** accepting whole numbers
from **0 through 100**, inclusive. It reports a present battery with status
`Discharging` below 100%, or `Full` at 100%; it does not simulate charging.
The percentage stays fixed for that process, including across hardware polls,
`mithshell reload`, and monitor additions or recreation. All normal system-state
consumers receive it (including `mithshell status --json`); no device state or
configuration is written. Launch without the flag to use real battery readings.

Enable `[battery] wave = true` in the configuration to see the background wave.
Use an intermediate value such as `50` with animations enabled for a moving
divider, `0` for no fill, or `100` for a full fill with no moving divider. The same
state feeds the compact and playing-media presentations. Existing `--config`,
`--no-animations`, and global `--socket` options work as usual; for example:

```sh
mithshell daemon --config ./test.toml --test-battery 50
```

This launches a shell; it is not an IPC command to change an existing daemon.
A daemon already using the selected socket causes the usual "another mithshell
daemon is already running" error. Use the option on your next manual/test-session
launch when that daemon is not running, or add it to your chosen startup command
for a test session. Remove it afterward. `mithshell reload` cannot enable,
disable, or change the simulated percentage; launch a new test run to change it.

### Circle and launcher configuration

The following options are parsed, validated, and wired into the island. Omitting them preserves the existing layout and launcher behavior.

```toml
[circles]
left = "none"
right = "none"

[launcher]
presentation = "independent"

[tray]
compact_style = "count"
max_compact_icons = 4
max_expanded_icons = 8 # visible icons; overflow icons remain scrollable

[notifications]
hover_preview_count = 3
```

Each circle slot accepts exactly `"none"`, `"tray"`, `"media"`, or
`"notifications"`. Both default to `"none"`. A real module can occupy only one
side: for example, `left = "tray"` and `right = "media"` is valid, while assigning
`"media"` to both sides is rejected during config loading, before reload replaces
any windows. Unknown fields and enum values are also rejected. Add these keys to
existing TOML sections rather than declaring a section twice.

The slots are independent: either side may be used, or both may be assigned to
different modules. For example, `left = "notifications"` and
`right = "media"` places those modules beside the island; `left = "tray"` and
`right = "none"` places only the tray on the left. Circle geometry follows the
animated central island and is constrained to the usable monitor area.

The circle presentation contract is:

* Assignment moves a module into its circle. Unassigned tray keeps its existing
  pill-hover access; unassigned media and notification history stay in the
  dashboard. Media assignment also removes the central playing-media view,
  leaving the central island in its normal compact presentation during playback.
* An assigned module with no content has no visible circle or reserved spacing;
  it remains assigned and does not move back into the dashboard or pill.
* Tray circles show the total in the default `compact_style = "count"` mode.
  With `"count-with-icons"`, up to `max_compact_icons` previews surround the
  count (default **4**). When some icons are previewed and others are hidden,
  **+N** gives the number hidden. A preview limit of **0** shows just the total.
  The expanded tray fits up to `max_expanded_icons` (default **8**, minimum
  effective value **1**). A horizontal scroll indicator appears when the icons
  exceed the available width. Scroll with the wheel or trackpad to see the rest.
  Disabled or empty trays have no circle; missing icons use a fallback.
* Media circles remain available for a valid titled selected player, including
  paused and stopped players, so controls remain reachable. The compact view and
  expanded controls use the same player. With multiple sources, the compact
  badge counts the other sources and the expanded footer shows the selected
  position. Scroll over the circle to switch sources. Application or fallback icons are
  sufficient when artwork is unavailable. No valid titled player means no circle.
* Notification circles show a bell and the **retained history count**, including
  expired popups until removed. Viewing history neither marks it read nor clears
  it. Hover previews the latest `hover_preview_count` entries (default **3**);
  clicking opens the full scrollable history. **0** previews is valid: hover still
  offers a minimal header and access to full history. This limit does not change
  `max_history`, popup routing, or history retention. Empty history has no circle.

`launcher.presentation` accepts `"independent"` (the default, separate launcher
surface with the island still present) or `"integrated"` (a launcher replacing the
island, emerging from it and merging back when closed). Search works on every
connected output, even when `[shell].monitors` lists only one. On outputs
without a pill, either setting opens a separate launcher.

In either mode, press **Ctrl+Shift+O** in the launcher or click **Open as regular
window** beside the reload button. Your query, results, and selection move to a
resizable window managed by the compositor. Close it to end the search; the
next launch uses your configured presentation again.

### Lock screen

`mithshell lock` locks the session through the
[`ext-session-lock-v1`](https://wayland.app/protocols/ext-session-lock-v1)
Wayland protocol. mithshell speaks the protocol on its own Wayland connection. This is a compositor-enforced lock, not a
window mithshell merely draws on top of everything: the protocol requires
the compositor to blank every other client's surface (the island included)
the instant the lock is acquired, and explicitly states that if the locking
client dies, "the compositor must not unlock the session in response... it
is acceptable for the session to be permanently locked if this happens."
That guarantee is the compositor's job, not mithshell's; killing or crashing
the daemon while locked does not expose the desktop. Hyprland has supported
this protocol since 0.52.1.

On an ordinary lock request, Mithshell can capture a cursor-free image of
each output's active workspace and its desktop layers. This requires
Hyprland's workspace image capture and lock-state protocols. The capture
uses a short-lived connection verified against the primary Wayland peer;
the workspace renderer cannot sample a lock surface. Startup and release
must be at least two seconds in the past. Sleep, recovery and rapid
relock skip capture. An unavailable or late image uses opaque black.

Capture and image preparation can add up to about 100 ms before the lock
request is issued. This is a client-side budget; the event loop must be
scheduled to send the request, and the shared compositor may still be busy
with a readback. The budget does not cap request-to-acknowledgement latency.
Images are kept only in memory for the lock's lifetime. `[lock]` sets the downsample factor
(`blur_downscale`, default 6; 0 disables capture), the radius in downsampled
pixels (`blur_radius`, default 6; 0 disables blur), and the black overlay
opacity (`dim`, default 0.55).

The first Mithshell lock frame uses the sharp image. The compositor can
blank an output before that frame arrives; only the compositor's lock
acknowledgement confirms protection.

The card reuses the island's surface, typography and `@ms_*` palette roles. It
shows the hostname, operating system and uptime, plus battery and current
weather when those pollers have data. The card fades in as the capture blurs
and dims, and fades out while the compositor lock is still held. The desktop
reduced-motion preference, global duration scale (or legacy
`shell.animation_ms`), and `daemon --no-animations` apply to these transitions.

A new CLI or logind lock request during the exit fade cancels that exit and
restores the prompt. If an authorized release has already gone to the
compositor, reacquisition is a separate protocol operation, not an atomic relock.

#### logind integration

The daemon also locks on request from systemd-logind, so `loginctl
lock-session`, `loginctl lock-sessions`, an idle daemon, and systemd's own
`IdleAction=lock` all reach the same lock screen as `mithshell lock` --
nothing extra to configure. The session object is resolved at startup
(`GetSessionByPID`, falling back to `auto` and then `$XDG_SESSION_ID`, which
between them cover the daemon being started outside the session's cgroup),
and `Lock` from the resolved session requests protection. The daemon's
environment is used only for lock requests. For recovery, if logind cannot map
the verified compositor PID (for example under uwsm), Mithshell checks the
compositor's own `XDG_SESSION_ID` against a live, local Wayland user session
with matching UID and, when provided, seat. A daemon PID mapped to a
different session still prevents recovery. The verified session is pinned
for the acquisition and checked again before release.

`LockedHint` is kept in sync in the other direction, so `loginctl
show-session -p LockedHint` reports the truth to anything else on the system.
It follows the compositor's own `locked`/`unlocked` signals rather than the
request that triggered them, so a lock the compositor refuses is never
reported as taken.

Recovery via logind uses logind's authorization, not a same-UID IPC request.
Stock logind lets the session's owner unlock it, so any process running as
your user, including one in another session such as SSH, can release the lock
with `loginctl unlock-session`. A scoped recovery grant is checked again before release. If
login1 is unavailable, the bridge retries with a backoff up to five minutes;
`mithshell status --json` reports the session and errors under `logind`.
If an established sleep subscription is lost, the bridge requests protection
rather than treating a later awake snapshot as proof that no sleep occurred.

#### Authentication

Passwords are checked against PAM on a dedicated worker thread, never the UI
main thread, because modules can block for a long time -- `pam_unix` sleeps
for seconds after a wrong password, and hardware token modules wait for a
physical touch. The service is resolved once at startup:

* `/etc/pam.d/mithshell` when an administrator has written one;
* otherwise `/etc/pam.d/login`, which every distribution ships. Whatever
  that stack does, the lock screen does too -- including multi-factor
  setups. For example:

  ```
  # /etc/pam.d/login
  auth       sufficient pam_u2f.so cue
  auth       required   pam_google_authenticator.so
  auth       requisite  pam_nologin.so
  account    include    system-local-login
  session    include    system-local-login
  password   include    system-local-login
  ```

  Here the lock screen will wait for a YubiKey touch first (the `cue`
  option's "Please touch the device" message appears live on the card),
  falling through to a TOTP code from `pam_google_authenticator` typed into
  the same field if needed.

Type a password or TOTP up front to answer the first hidden prompt, or press
Enter on a blank field to start a hardware check. If PAM needs more input,
the card shows one question at a time and masks answers when PAM requests it.
The lock authenticates the passwd account for the session's real UID. If
that account cannot be resolved, authentication fails closed and the next
attempt looks it up again.

Set `pam_service` to override the choice. Authentication additionally runs
`pam_acct_mgmt`, so expired and disabled accounts cannot unlock, and passes
`PAM_DISALLOW_NULL_AUTHTOK`, so an empty password never unlocks regardless of
what the inherited stack permits.

#### Behavior

Every output stays locked. The login card follows `[shell].monitors` and uses
each output's `[shell.monitor_scales]` override or the global `[shell].scale`.
Other outputs show only the lock backdrop. If no selected output is available,
the card appears on all remaining outputs until a selected one returns.
Typing on any output updates the shared password field.

`Escape` clears the field instead
of dismissing the lock, and a Caps Lock warning appears while the modifier is
active. `mithshell reload` is refused while locked, since reloading rebuilds
every window, and so are `toggle`, `open` and `search` -- the launcher can
start applications and must not be reachable from a locked session, visible
or not.

Power off, suspend and reboot controls invoke `systemctl` on a worker thread.
They remain subject to the host's logind and Polkit policy; a rejected request
is reported on the card instead of opening an authentication dialog behind the
compositor-enforced lock.

**Recovery.** Mithshell deliberately refuses same-UID IPC `unlock`: use PAM at the
lock screen or system-authorized login1 recovery for the same verified
session. While a lock is pending or releasing, shell controls remain blocked.

Restarting the daemon *while locked* does not re-establish mithshell's own lock
screen: the compositor keeps enforcing the old lock object, so the new process
starts with no memory of being locked. Request a lock to restore the lock
screen; the new process cannot release the previous lock or authorize an unlock.

### Theming

Mithshell's stylesheet (`src/rune_shell/style.css`) references 15 `@ms_*` role colors
(`ms_primary`, `ms_on_surface`, `ms_outline`, ...). Where those colors come
from is controlled by `theme.engine`, and can always be overridden with a
`colors.css` file.

The dashboard, compact bar, media popup, OSD, notification popup, and
weather popup use
[Monocraft](https://github.com/IdreesInc/Monocraft) as their display font,
falling back to `JetBrainsMono Nerd Font` and the system monospace font if
it isn't installed. Install `ttf-monocraft-git` (AUR) or the upstream release
for the intended pixel-art look; TarraGon's search UI keeps its own
`Inter`/`JetBrains Mono` pairing and is unaffected.

Chrome icons are drawn from a separate font stack that mithshell emits into
the stylesheet itself, so it always matches the font the glyph-availability
check probes. See [Icons](#icons).

#### Material You

The default engine. Current Matugen releases are binary-only; mithshell
embeds the same `material-colors` engine Matugen uses, so it can generate and
consume a scheme without requiring the `matugen` executable.

Generate from a color:

```toml
[theme]
engine = "material"
mode = "dark"
variant = "tonal-spot"

[theme.source]
kind = "color"
value = "#9aa7ff"
```

Or extract a source color from an image:

```toml
[theme.source]
kind = "image"
path = "/home/you/Pictures/wallpaper.jpg"
```

Image decoding and quantization run outside the UI thread. The active palette
is exported atomically to `$XDG_STATE_HOME/mithshell/palette.json`.

#### `engine = "gtk"`: palette from gtk.css

`engine = "gtk"` takes the palette from the `@define-color` roles in
`$XDG_CONFIG_HOME/gtk-4.0/gtk.css` (`accent_color`, `window_bg_color`, ...),
the file matugen and wallust write for a wallpaper. No GTK library, python or
GSettings theme lookup is involved. The file is watched, including atomic
replacement, so the palette follows the wallpaper live; `theme.source`,
`variant` and `mode` are ignored (light/dark follows the window background).
If the file is missing or has no usable colours, mithshell logs one warning
and uses the Material palette.

#### Custom CSS

Place a `colors.css` file next to `config.toml` (e.g.
`$XDG_CONFIG_HOME/mithshell/colors.css`) and mithshell loads it as an
additional stylesheet at a higher priority than the engine palette. It
can override `@ms_*` colors or selectors in the built-in stylesheet, using
a [documented subset of widget styles and selectors](docs/theme.md);
there is no GTK CSS engine. See
[`config/colors.example.css`](config/colors.example.css) for the full list of
overridable color names. Changes are picked up by `mithshell reload`.

## IPC CLI

The daemon listens on a user-only Unix socket at
`$XDG_RUNTIME_DIR/mithshell/ipc.sock`. To use a custom socket, set
`MITHSHELL_SOCKET` or pass `--socket PATH` to both the daemon and the CLI.
A relative path is resolved from each process's working directory; use an
absolute path if they start in different directories. The daemon creates missing
directories privately and leaves existing permissions alone. The socket's
parent must be owned by the daemon user and not writable by group or others.
Ancestor directories must be owned by that user or root; writable ancestors
must be sticky (like `/tmp`). Directory symlinks are refused.
The daemon keeps a private `.<socket-name>.mithshell-lock` file in the socket
directory to serialize startup.

IPC protocol version 1 uses one newline-terminated JSON request and response
per connection. Both sides use fixed frame limits (including the newline):
64 KiB per request and 1 MiB per response. An oversized CLI request fails
locally. If daemon output would exceed the response limit, the daemon sends
an explicit error and no partial data. The daemon handles up to 16 clients
at once. The CLI and daemon verify that the other endpoint has their same
effective user ID before exchanging messages.

The CLI's five-second deadline starts before connecting. On the same host,
the daemon honors that deadline or its own five-second limit from accepting
the connection, whichever comes first. Before dispatching any command, the
daemon drops expired requests and requests whose peer has already disconnected.
Asynchronous theme saves and resets check the deadline and connection again
just before replacing or removing `theme.toml`. If the request is no longer
valid at that check, the override and active palette are left intact. A timeout
does not undo a committed change or interrupt other commands already in progress.
Older clients omit the deadline, so the daemon uses its acceptance deadline and
still checks for disconnects. Older daemons ignore the additional deadline field
and do not provide the same protection against dispatch after a client timeout.

```sh
mithshell toggle --monitor focused
mithshell open --monitor DP-2
mithshell search --monitor focused
mithshell close --monitor all

mithshell osd volume --value 60
mithshell osd brightness --value 45 --timeout 1200

mithshell lock
mithshell unlock  # refused; see Lock screen

mithshell status --json
mithshell reload

mithshell theme set --image ~/Pictures/wallpaper.jpg --persist
mithshell theme set --color '#8aadf4'
mithshell theme mode dark --persist
mithshell theme current --json
mithshell theme palette
mithshell theme reset
```

Targets can be `focused`, `all`, or an exact configured output. For `search`,
these targets include all connected outputs. You can also use `close` to dismiss
a launcher on an output without a pill. Persistent
theme commands write an override to `$XDG_STATE_HOME/mithshell/theme.toml`;
`theme reset` removes it and reapplies the main configuration.

`theme palette` prints each `@ms_*` role as a color swatch next to its name
and hex value (colored when stdout is a terminal, plain text otherwise) --
handy for eyeballing a scheme without parsing JSON.

See `contrib/hyprland.conf` for bind examples.

### Shell completions

```sh
mkdir -p ~/.zsh/completions
mithshell completions zsh > ~/.zsh/completions/_mithshell
# Or use `just install-completions` from the source tree.
```

Generated directly from the `clap` command definitions, so it never drifts
from the actual CLI. The `just run` development install refreshes the active
Zsh script whenever the binary is rebuilt. Bash, Fish, Elvish, and PowerShell
scripts are also available by replacing the shell argument above.

## Development

See [the repository map](docs/architecture.md) for module responsibilities and
[the interactive design reference](docs/design/island-reference-m3.html) for
the island's idle, peek, and open presentations.

Run `just check` before release. It checks formatting, runs Clippy and the
regular Cargo tests, and builds the release binary.

The checks in `scripts/` drive a built binary with a real pointer and keyboard in
a private, headless Hyprland, and never touch your session. They need Hyprland,
Weston, `bubblewrap`, `grim`, `wtype`, `wev`, `tesseract` (English) and Python with Pillow,
NumPy, `dbus-python` and PyGObject. Each script's docstring has its exact command:

```sh
export MITHSHELL_TEST_CLIENT_TIMEOUT=300  # debug builds need more than the default 90 s
python3 scripts/run-outside-dismiss-hyprland.py --private-client \
  python3 scripts/smoke-shell.py "$PWD/target/debug/mithshell"
python3 scripts/check-native-parity.py --rune "$PWD/target/debug/mithshell"
```

`MITHSHELL_TEST_WESTON` selects another Weston. If Hyprland fails to connect to
it, set `MITHSHELL_TEST_NESTED_COMPAT=1`.

Set `RUST_LOG=mithshell=debug` for IPC and service diagnostics. The daemon also
accepts `--no-animations` for debugging or reduced-motion setups.

### Rendering

The daemon renders with Rune's Vulkan renderer on its own Wayland layer-shell
surfaces. `status --json` reports it per window as `"renderer": "Rune/Vulkan"`. Closed launcher windows release their native buffers, and
closing the launcher releases its result rows and display-sized preview pixels.

On glibc builds, the daemon pins the allocator's large-allocation threshold at
128 KiB and its heap-trimming threshold at 256 KiB. This helps release temporary
GPU-initialization and image buffers instead of retaining them in the heap;
small-object caches remain available for animation. Explicit `MALLOC_*` or
`GLIBC_TUNABLES=glibc.malloc.…` settings take precedence. Memory comparisons
should use the same shader-cache state: cold GPU startup can load substantially
more compiler code and scratch memory than a warm start.

### Benchmarking

Search latency is instrumented behind an environment variable, so it costs
nothing unless you ask for it:

```sh
just trace-on        # restart the service with MITHSHELL_TRACE_LATENCY=1
just bench-latency   # drive the launcher with wtype, then print percentiles
just bench-memory    # RSS, PSS, private dirty, largest mappings, surfaces
just trace-off       # restart without tracing
```

`mithshell latency` prints the collected report on demand and
`mithshell latency --reset` clears it. Six spans are measured from the real key
event through to the frame that paints the results: `debounce` (keystroke to
query dispatched), `write` (dispatch to transport send), `backend` (TarraGon
round trip), `build` (main-thread widget update), `paint` (frame presented),
and `total`.

Reading the numbers: `backend` is TarraGon's own cost, `build` is the shell's
rendering work, and `paint` is mostly waiting for the next vsync, so it has a
floor of roughly one frame interval.

To compare two builds of the daemon, see [the frontend benchmark](docs/benchmarks/README.md).

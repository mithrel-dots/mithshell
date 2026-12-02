# mithshell

`mithshell` is a small GTK4 layer-shell surface for Hyprland. It rests as a
top-center workspace pill and expands into a focused dashboard with system
controls. It includes workspaces, active window and media state, automatic
volume OSD feedback, brightness and battery state, desktop notifications,
Material You colors, and a local IPC command line.

The visual structure takes inspiration from the projects under `reference/`,
while the implementation uses native Rust services rather than Quickshell.

## Requirements

On Arch Linux:

```sh
sudo pacman -S gtk4 gtk4-layer-shell pipewire pipewire-pulse wireplumber libpulse cava
```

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

[TarraGon](https://github.com/iMithrellas/tarragon) is optional. When its user
service is running, Mithshell exposes its configured search plugins through an
independent launcher window.

`ffmpeg` and `ffmpegthumbnailer` are optional rich-preview dependencies. They
provide video metadata and cached thumbnails; image and highlighted text
previews work without them.

## Build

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
top_margin = 6
exclusive_zone = 48
scale = 0
```

`scale = 0` automatically scales the island up on wide, unscaled outputs. Set
an explicit value such as `1.25` or `1.45` to override it.

Use `monitors = ["*"]` to display one island on every connected output. Run
`mithshell reload` after changing the file. Unknown output names are logged and
do not silently fall back to another monitor.

The island uses the top layer in every view, matching Quickshell's default for
panels and keeping it visible across regular and special workspaces.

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

The following options are parsed, validated, and wired into the production GTK
island. Omitting them preserves the existing layout and launcher behavior.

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
* Tray circles count all tracked items. `compact_style = "count"` (the default)
  shows only the count; `"count-with-icons"` adds up to `max_compact_icons` tiny
  icons around it (default **4**). A limit of **0** is valid and leaves just the
   count. Hover expansion must expose every item regardless of the compact limit.
   The expanded tray fits its contents up to `max_expanded_icons` (default **8**
   visible icons; **0** uses **1**). Its width follows icon size and shell scale.
   Use the mouse wheel or horizontal scrolling to reach overflow icons.
  Disabled or empty trays have no circle; missing icons use a fallback.
* Media circles remain available for a valid titled selected player, including
  paused and stopped players, so controls remain reachable. The compact view and
  expanded controls use the same player. Application or fallback icons are
  sufficient when artwork is unavailable. No valid titled player means no circle.
* Notification circles show a bell and the **retained history count**, including
  expired popups until removed. Viewing history neither marks it read nor clears
  it. Hover previews the latest `hover_preview_count` entries (default **3**);
  clicking opens the full scrollable history. **0** previews is valid: hover still
  offers a minimal header and access to full history. This limit does not change
  `max_history`, popup routing, or history retention. Empty history has no circle.

`launcher.presentation` accepts `"independent"` (the default, separate launcher
surface with the island still present) or `"integrated"` (a launcher replacing the
island, emerging from it and merging back when closed).

In either mode, press **Ctrl+Shift+O** in the launcher or click **Open as regular
window** beside the reload button. Your query, results, and selection move to a
resizable window managed by the compositor. Close it to end the search; the
next launch uses your configured presentation again.

The production GTK integration path is covered by the project-local Broadway
test runner (`scripts/run-ui-regressions-gtk.py`), including page commits,
snapshot invalidation, media selection, notification inhibition, and legacy
visibility. Broadway does not implement the compositor's layer-shell protocol;
final monitor placement, shell input-region forwarding, and multi-monitor
compositor behavior still require a real compositor session.

Run the Broadway suite with `just test-gtk` or `python3 scripts/run-ui-regressions-gtk.py`.
To run selected regressions, pass their fully qualified Rust test names as
arguments to the script. Each regression gets a fresh Broadway display,
headless Chromium renderer, and activation-free D-Bus session. The runner
uses GTK's built-in Adwaita theme, waits for the Broadway WebSocket handshake,
and enforces a 120-second deadline per test.

Stock Broadway tests render the Canvas subtree through GSK to a texture to
avoid GTK 4.24's node-reuse failure; Wayland rendering, layout, and input are
unchanged. The release gate rejects tests if the Broadway server or Chromium
exits before completion.

### Automatic OSD and media

Volume and mute changes are detected through PipeWire's PulseAudio-compatible
service. The selected monitor's pill becomes the volume OSD automatically and
returns to its previous state after the timeout. The example Hyprland volume
binds therefore only run `wpctl`; they do not invoke `mithshell osd`.

```toml
[osd]
follow_notifications = true
```

By default, volume, brightness, and workspace OSDs share the
[notification monitor-selection rules](#notifications): `fullscreen_strategy`,
`fallback_monitors`, and `overlay_over_fullscreen`. OSDs count as **normal
urgency**, so an overlay threshold of `low` or `normal` keeps them above a
fullscreen window in a dedicated OSD surface. Otherwise fullscreen feedback
uses the configured fallback outputs, including `all-non-fullscreen`.
Automatic volume feedback and `mithshell osd --monitor focused` start from the
focused output; workspace feedback starts from the output being switched.

Set `follow_notifications = false` to keep OSDs on their original output on the
Top layer. Explicit `mithshell osd --monitor DP-1` or `--monitor all` always
select exactly those outputs. OSDs use the pill location and their own timeout;
notification inhibition and `notifications.enabled` do not suppress them.
Run `mithshell reload` after changing these settings.

Mithshell discovers MPRIS players directly on the session D-Bus, without
requiring `playerctl`. While a player reports `Playing` and provides a title,
the compact pill keeps its workspace indicators and clock while adding the
player's desktop icon, title, and Cava's live PipeWire spectrum in the middle.
Paused or stopped players return the pill to its normal compact state, and
`playerctld` mirrors are ignored. MPRIS queries run on a dedicated GLib context
so an unresponsive player cannot block GTK rendering.

### System tray

Mithshell hosts a `org.kde.StatusNotifierItem` tray itself -- no external
tray/watcher process is needed, and if another one is already running (a
previous mithshell instance, another bar), mithshell simply attaches to it
as a host instead of competing for the watcher role.

Tray icons are hidden by default and only reveal themselves while hovering
the pill; the pill's width grows to fit them and shrinks back once the
pointer leaves. Left click activates an item, middle click sends its
secondary activation, and right click opens its context menu (built from
the item's own DBusMenu when it has one, or the item's own `ContextMenu`
otherwise). Scrolling over an icon forwards the wheel delta to the item too.

```toml
[tray]
enabled = true
```

Set `enabled = false` to turn this off entirely; mithshell then neither
hosts nor watches for tray items, and the pill never grows a tray section.

### Icons

Mithshell's own controls -- media transport, volume, brightness, battery,
window buttons, the lock screen's power row -- are drawn as Nerd Font glyphs
rather than themed icons, so the shell looks the same regardless of which GTK
icon theme happens to be installed.

```toml
[icons]
style = "glyph"
```

Set `style = "symbolic"` to use themed icons everywhere instead.

Only the codepoints in the Font Awesome block are used. Nerd Fonts v3 moved
the Material Design Icons block but left that one alone, so any patched font
works whether it predates the v3 migration or not, and fontconfig finds it
without mithshell having to know its name. Installing
[Symbols Nerd Font](https://github.com/ryanoasis/nerd-fonts) gives the most
consistent result: with it every glyph is drawn from one family instead of
from whichever font fontconfig ranks first for each individual codepoint.

No font is strictly required. At startup mithshell checks each glyph against
the installed fonts and falls back to a themed icon for any it cannot draw --
per icon, not all-or-nothing -- so a missing font degrades a single control
rather than the whole shell. Run with `RUST_LOG=info` to see what was resolved.

Icons that belong to *other* programs -- tray items, notification `app_icon`
hints, MPRIS player icons, and TarraGon search results -- are always drawn
from the icon theme, since only the sending application knows what they
should be. Those still need a reasonably complete icon theme installed.

### Notifications

Mithshell implements `org.freedesktop.Notifications` itself -- no external
notification daemon (dunst, mako, ...) is needed, and running one alongside
mithshell means whichever process claims the D-Bus name first wins; only one
can own it at a time.

```toml
[notifications]
fullscreen_strategy = "fallback"
fallback_monitors = []
overlay_over_fullscreen = "off"
position = "pill"
timeout_ms = 5000
max_visible = 5
max_history = 50
gap = 8
margin = 12
```

`fullscreen_strategy` controls notifications that would otherwise land on a
fullscreen focused monitor:

* `"fallback"` (the default) uses the first configured, connected,
  non-fullscreen output in `fallback_monitors`. If none of those outputs are
  usable, it continues to any configured non-fullscreen output in Hyprland
  monitor-id order. The default empty list uses that automatic order
  immediately.
* `"all-non-fullscreen"` shows one view of the notification on every configured,
  connected, non-fullscreen output.
* `"ignore"` keeps using the focused output.

If no non-fullscreen output is available, `fallback` and
`all-non-fullscreen` log a warning and use the focused output. Fullscreen
detection includes both a monitor's normal active workspace and any visible
special workspace.

`overlay_over_fullscreen` can be `"off"` (the default), `"low"`, `"normal"`,
or `"critical"`. The urgency value is a minimum threshold: `"normal"` includes
normal and critical notifications. A qualifying notification stays on the
focused output and uses the Wayland Overlay layer, but only while that output
is fullscreen. Critical notifications otherwise remain on the normal Top
layer.

For `pill`, qualifying notifications use a dedicated Overlay window at the
pill's normal location rather than changing the layer of the entire island.
The surface is selected when each queued notification starts displaying and
does not migrate between surfaces if fullscreen starts or ends mid-display.

Toast positions use one dynamically layered window per output. If a
qualifying toast promotes that window to Overlay, lower-urgency rows are hidden
so they remain effectively occluded by the fullscreen window. Their timers
continue and they still count toward `max_visible`; an unexpired row becomes
visible again if the toast window returns to Top before it expires.

`position` controls where an incoming notification appears:

* `"pill"` (the default) -- reuses the island's own surface exactly like the
  OSD does: one notification at a time, in place of the compact pill,
  auto-advancing through a queue if more arrive while one is showing.
* `"below-pill"` -- a separate small popup centered directly under the
  island, holding up to `max_visible` stacked toasts.
* `"top-left"`, `"top-right"`, `"bottom-left"`, `"bottom-right"` -- the same
  popup, anchored to a screen corner instead of following the island.

`timeout_ms` is the fallback shown-for duration when a sender doesn't
request an explicit one. A sender that explicitly asks for persistence
(`expire_timeout = 0`) is honored in `below-pill`/corner positions, which
have a close button; in `pill` position it instead falls back to
`timeout_ms`, since the pill has no interactive dismiss control and a
persistent entry would otherwise block the queue forever.

Every notification is also kept in the dashboard's notification card
(up to `max_history`), independent of `position` and of whether its popup
has already timed out, with its own dismiss button.
Only the history list scrolls: its header/actions and the other dashboard
sections stay fixed. The notification card grows with its content up to one-third
of the monitor's logical height, or less when needed to keep the dashboard on-screen.

Notification layout and fullscreen settings take effect after running
`mithshell reload` or restarting the daemon.

### TarraGon search

The dashboard's search button opens a larger keyboard-focused TarraGon frontend
around 20% down the monitor, clamped to remain on-screen. It includes the
complete ranked result list, path-based
image previews, Tree-sitter highlighted and scrollable source previews, cached
video thumbnails, file/media metadata, score and frecency metadata, every
result action, aggregate plugin progress/errors/timings, and daemon reload.
Use TarraGon's `@plugins` query to browse the plugin inventory. Result and plugin metadata come
directly from TarraGon, so newly installed plugins work without Mithshell
changes.

Mithshell connects to native NATS at `127.0.0.1:4222` and displays connection
or authentication errors in the launcher. Install the backend with:

```sh
mithshell setup tarragon
```

This clones and builds TarraGon (unless a `tarragon` binary is already on
PATH), generates a default config through TarraGon's own binary, and
installs and enables its systemd user service. It requires `git` and a Go
toolchain and is safe to run more than once. Enable `nats_tcp = true` and restart
TarraGon before opening `mithshell search`. No token is needed by default.
See [connection setup](docs/tarragon.md#connect-mithshell)
for service environment settings and the explicit Unix NDJSON option.

The current TarraGon checkout provides applications, files, calculator, web
search, and other installed plugins. Wallpaper and clipboard history will
appear in the same UI once corresponding TarraGon plugins are installed.

See [`docs/tarragon.md`](docs/tarragon.md) for controls, every represented
protocol field, plugin lifecycle semantics, previews, reload/detach behavior,
and current backend limitations.

### Ginkgo voice notes

Mithshell subscribes to ginkgo's read-only voice event socket
(`$XDG_RUNTIME_DIR/ginkgo-voice.sock`, or `GINKGO_VOICE_SOCKET`) and
reconnects automatically with a bounded 1–16 second backoff. The NDJSON v1
subscription never writes to the socket or starts capture. A bubble shows
initialization, helper renewal, stopping, and capture failures distinctly. Once
the trigger word arms a note it follows the microphone level, spins while work
is pending, and shows saved/appended, canceled, or failed outcomes. Ambient
captions never show the bubble.

Transcript revisions replace earlier text by utterance ID. Delayed transcripts
and results retain their originating session ID, even while another session is
recording. Search, read, summary, cancellation responses, and prominent
clarification questions are displayed separately from transcripts; they are
never saved by Mithshell. Responses remain until another selected session or
outcome replaces them. Text stays on one line, with long text ellipsized so the
bubble does not grow vertically. Live captions update while recording, and
canceled capture dismisses the bubble. The bubble shows only
status and main text, including saved-result acknowledgments. Session and note
IDs, namespace, mode, and processing/image metadata are kept internal.

Helper renewal preserves the conversation while resetting audio-meter state
when the capture epoch changes. A new stream, daemon epoch, or reconnect
snapshot clears stale local history and pending work. Snapshots contain only
current capture state: missed transcripts and outcomes cannot be recovered from
this socket. Durable results must be retrieved through Ginkgo's note APIs;
the bubble does not fetch note contents or provide a history browser. Older
servers may omit lifecycle and conversational metadata. No TTS is provided.

```toml
[voice]
enabled = true
position = "top-left"   # top-left, top-right, bottom-left, bottom-right
animation = "fade"      # fade, slide
margin = 12
```

The animation timing follows `[shell.motion]`: `fade` uses the island fade
profiles and `slide` the peek profiles. Restart the daemon after changing
these settings.

### Lock screen

`mithshell lock` locks the session through the
[`ext-session-lock-v1`](https://wayland.app/protocols/ext-session-lock-v1)
Wayland protocol, using [`gtk4-session-lock`](https://github.com/wmww/gtk4-layer-shell)
-- the sibling crate to `gtk4-layer-shell`, wrapping the same C library and
already an installed dependency. This is a compositor-enforced lock, not a
window mithshell merely draws on top of everything: the protocol requires
the compositor to blank every other client's surface (the island included)
the instant the lock is acquired, and explicitly states that if the locking
client dies, "the compositor must not unlock the session in response... it
is acceptable for the session to be permanently locked if this happens."
That guarantee is the compositor's job, not mithshell's; killing or crashing
the daemon while locked does not expose the desktop. Hyprland has supported
this protocol since 0.52.1.

Mithshell requests the compositor lock immediately, with no screenshot helper
on the lock path. Each output gets an opaque black lock surface with a centred
card. There is no safe pre-lock snapshot source available without delaying the
lock, so `blur_radius`, `blur_downscale`, and `dim` are accepted for compatibility
but have no effect.

The card reuses the island's surface, typography and `@ms_*` palette roles. It
shows the hostname, operating system and uptime, plus battery and current
weather when those pollers have data. The card fades in and out using the global
motion duration scale (or legacy `shell.animation_ms`); `daemon --no-animations`
disables those transitions as it does for the island.

A new CLI or logind lock request during the exit fade cancels that exit and
restores the prompt; the compositor stays locked.

#### logind integration

The daemon also locks on request from systemd-logind, so `loginctl
lock-session`, `loginctl lock-sessions`, an idle daemon, and systemd's own
`IdleAction=lock` all reach the same lock screen as `mithshell lock` --
nothing extra to configure. The session object is resolved at startup
(`GetSessionByPID`, falling back to `auto` and then `$XDG_SESSION_ID`, which
between them cover the daemon being started outside the session's cgroup),
and the `Lock` and `Unlock` signals on that exact session are followed
thereafter.

`LockedHint` is kept in sync in the other direction, so `loginctl
show-session -p LockedHint` reports the truth to anything else on the system.
It follows the compositor's own `locked`/`unlocked` signals rather than the
request that triggered them, so a lock the compositor refuses is never
reported as taken.

Note that `Unlock` bypasses PAM, exactly as `mithshell unlock` does. logind
only forwards it after its own Polkit check, which is the same trust boundary
the IPC socket's peer-credential check provides; both are recovery paths for
a stuck prompt, not a second authentication method. If the bus or logind is
unavailable -- an elogind-less system, or a bus that goes away -- the bridge
retries with a backoff up to five minutes and the rest of the shell is
unaffected; `mithshell status` reports the resolved session path or the last
error under `logind`.

#### Authentication

Passwords are checked against PAM on a dedicated worker thread, never the GTK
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

Every output gets its own card and they share one input buffer, so it does
not matter which screen has keyboard focus. `Escape` clears the field instead
of dismissing the lock, and a Caps Lock warning appears while the modifier is
active. `mithshell reload` is refused while locked, since reloading rebuilds
every window, and so are `toggle`, `open` and `search` -- the launcher can
start applications and must not be reachable from a locked session, visible
or not.

Power off, suspend and reboot controls invoke `systemctl` on a worker thread.
They remain subject to the host's logind and Polkit policy; a rejected request
is reported on the card instead of opening an authentication dialog behind the
compositor-enforced lock.

`mithshell unlock` force-unlocks without authenticating, as a same-user,
same-machine escape hatch: run it from a different TTY or an SSH session
logged in as the same user as the locked one. The IPC socket already only
accepts connections from this user's uid (filesystem permissions plus an
`SO_PEERCRED` check), so reaching the daemon with it at all already proves
that; this command exists for when the lock screen itself is unusable
(broken PAM config, unresponsive hardware token) rather than as a second
authentication method.

**Caveat.** `mithshell unlock` only reaches a `LockSession` held by the
*currently running* daemon process. Because the fail-locked guarantee comes
from the compositor continuing to enforce a lock whose client has
disappeared, restarting the mithshell daemon (`systemctl restart`, a
crash-and-respawn, `just run`) *while locked* does not automatically
re-establish mithshell's own lock screen -- the new process starts with no
memory of being locked, while the compositor is still blanking every output
from the old, now-dead lock object, and `mithshell unlock` against the new
process correctly reports "session is not locked" without being able to
touch that stale state. Recovery in that case is whatever secure recovery
mechanism the compositor itself offers (see its documentation), not
mithshell. This is an inherent tradeoff of the fail-locked model, not
specific to mithshell -- any session-lock client has it if killed uncleanly,
which is exactly why restarting a lock client while it is actively locking
the screen is best avoided.

### Theming

Mithshell's stylesheet (`src/ui/style.css`) references 15 `@ms_*` role colors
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

Image decoding and quantization run outside the GTK thread. The active palette
is exported atomically to `$XDG_STATE_HOME/mithshell/palette.json`.

#### Inheriting the GTK theme

Set `engine = "gtk"` to skip generation entirely and resolve the `@ms_*`
roles from the active GTK theme's standard named colors instead
(`@accent_color`, `@window_bg_color`, `@borders`, ...) -- the same convention
libadwaita, matugen's `gtk4` template, wallust, and virtually every modern
GTK4 theme all use:

```toml
[theme]
engine = "gtk"
```

`mode`/`variant`/`source` are ignored in this mode. `mithshell theme current`
and `palette.json` report the resolved hex values.

Mithshell reads and watches `$XDG_CONFIG_HOME/gtk-4.0/gtk.css` directly for
this (parsing `@define-color` lines itself, including simple `@other-name`
aliases) rather than relying on GTK's own cascade, and regenerates the
palette whenever that file changes on disk. This is what makes tools like
matugen/wallust rewriting it after a wallpaper change take effect live,
with no `mithshell reload` or restart needed -- GTK itself only parses that
file once per process, so nothing else watching the display's style
cascade could ever pick up edits to it live.

If that file is absent or doesn't define any of the roles mithshell needs,
it falls back to a live GTK style context lookup against whatever theme is
currently active, refreshed whenever `Gtk.Settings`' theme name or dark/light
preference changes (e.g. through a theme switcher going through the
XSETTINGS/portal mechanism). Note an explicit
`gtk-application-prefer-dark-theme=`/`gtk-theme-name=` line in
`~/.config/gtk-4.0/settings.ini` is a hard pin that GTK won't override from a
live portal/XSETTINGS change; remove it if you want that fallback path to
follow live light/dark switches too.

#### Custom CSS

Place a `colors.css` file next to `config.toml` (e.g.
`$XDG_CONFIG_HOME/mithshell/colors.css`) and mithshell loads it as an
additional stylesheet at a higher priority than everything above. It can
override just a few `@ms_*` colors, or any other selector in the built-in
stylesheet -- it's plain GTK CSS layered on top, so nothing about it is
color-specific. See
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
Automatic GTK/CSS refreshes wait for a pending theme save or reset to finish.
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
mithshell unlock

mithshell status --json
mithshell reload

mithshell theme set --image ~/Pictures/wallpaper.jpg --persist
mithshell theme set --color '#8aadf4'
mithshell theme mode dark --persist
mithshell theme current --json
mithshell theme palette
mithshell theme reset
```

Targets can be `focused`, `all`, or an exact configured output. Persistent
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
regular Cargo tests, runs the ignored GTK regressions through the Broadway
runner, and builds the release binary. A failing GTK regression fails the check.

In addition to the Rust build tools and `just`, the release check requires
Python 3.10+, `gtk4-broadwayd`, `chromium`, `dbus-run-session`, and `dbus-daemon`
on `PATH`, plus a readable `/proc/net/tcp` to verify the Broadway renderer
connection. On Arch Linux, the tools come from `python`, `gtk4`, `chromium`, and
`dbus`. Cargo dependencies must already be cached for the Broadway runner's
offline build. The native Wayland regression has its own runner,
`scripts/run-outside-dismiss-hyprland.py`.

Set `RUST_LOG=mithshell=debug` for IPC and service diagnostics. The daemon also
accepts `--no-animations` for debugging or reduced-motion setups.

### Rendering

The daemon uses GTK's automatic renderer selection, allowing Vulkan or OpenGL
to accelerate compositing, clipping, textures, and CSS shadows during animation.
GTK falls back to an available renderer if the preferred backend cannot be
initialized. GPU rendering uses additional driver and graphics memory in
exchange for lower CPU rendering cost.

Set `GSK_RENDERER=gl` or `GSK_RENDERER=vulkan` to request a particular GPU
backend, or `GSK_RENDERER=cairo` for software rendering. These are startup
options, so restart the daemon after changing them. `mithshell status --json`
reports the actual `renderer` for each island under `data.windows`.

With Cairo, each island canvas caches static CSS shadows and converted texture
pixels (at most 8 MiB / 128 entries), evicting content when it leaves the render
tree. The spectrum still runs at 30 Hz and visible media progress at 20 Hz;
unchanged spectrum frames, unknown-duration rings, and hidden time labels do
not trigger redundant redraws. The logical and native canvases remain fixed-size
throughout hover and page transitions: only child widgets animate, avoiding
compositor scaling of the entire layer surface when its buffer size changes.
Closed launcher/click-catcher windows release their native buffers, and closing
the launcher releases its result rows and display-sized preview pixels.
The full-screen click catcher uses a one-pixel transparent Cairo node to avoid
allocating and uploading a monitor-sized CPU image just to receive input.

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

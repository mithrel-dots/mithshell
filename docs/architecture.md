# Repository map

Mithshell is one Rust crate with a thin binary entry point. Backend workers send
plain state over channels; the [Rune](https://github.com/anomalyco/rune) shell owns
UI-thread state and routes updates to its surfaces. Keep blocking I/O out of UI
callbacks.

## Application and configuration

- `src/main.rs`: logging, argument parsing, and exit status.
- `src/cli.rs`: command definitions and argument validation.
- `src/rune_shell/mod.rs`: daemon startup, shell state, IPC dispatch, and
  cross-service coordination; `services.rs`, `routing.rs`, `memory.rs` and
  `tray_runtime.rs` hold the workers, notification routing, allocator policy and
  tray bridge.
- `src/command_client.rs`: CLI-to-IPC translation, completions, and terminal output.
- `src/ipc.rs`: socket transport, peer checks, and serialized request/response types.
- `src/config/mod.rs`: configuration schema, defaults, and load-time validation.
- `src/config/motion.rs`: motion schema and numeric validation.
- `src/config/paths.rs`: XDG paths and home expansion.
- `src/state.rs`: snapshots shared by backends and UI; preserve serialized shapes
  when changing their internal construction.

## Desktop integrations

- `src/hyprland.rs`: compositor snapshots, events, and workspace dispatch.
- `src/system.rs`: audio mutations, battery/backlight reads, system information,
  and the controller's cached system snapshot.
- `src/telemetry.rs`: sampled CPU, memory, network, and temperature measurements.
- `src/media/mod.rs`: MPRIS discovery, metadata, and playback controls.
- `src/media/visualizer.rs`: Cava process and spectrum frames.
- `src/notifications.rs`: freedesktop notification D-Bus server.
- `src/tray.rs`: StatusNotifier watcher/host and DBusMenu integration.
- `src/weather.rs`, `src/weather/`: polling policy and provider-specific parsing.
- `src/lock.rs`, `src/lock/`: PAM worker, authentication conversations, and logind bridge.

The controller decides where service results appear. Backends should not depend
on particular island pages or circle placement.

## Search and appearance

- `src/tarragon.rs`: launcher protocol, connection management, and active-query
  filtering. Its socket resolution follows TarraGon's own contract.
- `src/preview/mod.rs`: coalesced preview requests, file metadata, text/image/video
  loading, and thumbnail caching.
- `src/preview/syntax.rs`: language detection and Tree-sitter grammar setup.
- `src/setup.rs`: local installation of the optional TarraGon integration.
- `src/latency.rs`: opt-in launcher timing.
- `src/theme.rs`: Material palettes, `theme.toml` overrides; `theme/css.rs` parses `colors.css`; `theme/desktop.rs` reads the reduced-motion preference.
- `src/http.rs`: shared HTTP client configuration.

## Rune UI

- `src/motion.rs`: named transition profiles and easing.
- `src/rune_shell/ui.rs`: the runtime. The UI thread owns the shell, a shared
  model and one view per surface. Handlers borrow only their own view and queue
  everything else, and `ui::post`, `ui::ask` and `ui::spawn` bring work back from
  other threads. A view's `poll` returns `Frame::Moving` while something
  animates; an idle surface draws no frames.
- `src/rune_shell/layers.rs`: layer, keyboard and dismissal policy, by surface
  role. `outputs.rs` tracks monitors.
- `src/rune_shell/kit.rs`, `icons/`: controls, geometry and icons the surfaces share.
- `src/rune_shell/styles/`: the [supported CSS subset](theme.md). Paints are
  looked up by CSS path, since Rune text inherits nothing. `style.css` and
  `island.css` are the built-in stylesheet.
- `island/`, `launcher.rs`, `circles.rs`, `notices/`, `tray_ui/`, `voice/`,
  `desktop_widgets/` and `lock.rs` under `src/rune_shell/` own the presentations;
  `desktop/` loads the widgets' notes, lyrics, GitHub and file data.
- `src/circle/`: generic circle host geometry and state.

## Tests and supporting files

Most unit tests live beside their implementation.

`just check` runs formatting, Clippy, regular Cargo tests and the release build.
The gates in `scripts/` run through
`scripts/run-outside-dismiss-hyprland.py --private-client`, which starts a
headless compositor of its own; layer ordering, input and session locking
can't be checked without one.

- `config/`: installable configuration examples.
- `contrib/`: systemd unit and Hyprland bindings.
- `scripts/`: private-compositor gates and benchmarks.
- `docs/benchmarks/README.md`: how to compare two builds of the daemon.
- `docs/`: architecture, theming, motion, and TarraGon references. `gpui-*.md` are history.
- `docs/design/`: standalone visual reference assets.
- `reference/`: ignored local upstream checkouts.
- `.worktrees/`, `target/`: ignored development/build artifacts.

# Mithshell: GPUI experiment

**Parity is still being verified.** The captures and measurements below are
historical results for the incomplete `74ba29f` frontend, not a comparison
of feature-equivalent shells. The [acceptance ledger](gpui-parity.md) tracks
what has passed on private compositors and what remains open.

GPUI is now the only frontend: a native Wayland layer-shell client. The GTK4
frontend was removed from this branch; the frozen reference lives on `main` and
at `e816bbb`, and the parity scripts keep driving a prebuilt GTK binary of it.
The comparisons below are historical.
The port pins [`gpui-unofficial` 1.30.2](https://crates.io/crates/gpui-unofficial/1.30.2).
The [patched libraries](../vendor/README.md) are in-tree; the build does not
require applying the standalone prototype's patches by hand.

[![Six native GPUI shell views from a private headless Hyprland session](renders/gpui/overview.png)](renders/gpui/overview.png)

**Native PNGs:** [Dashboard](renders/gpui/dashboard.png) ·
[Workspace pill](renders/gpui/compact.png) · [Volume OSD](renders/gpui/volume-osd.png) ·
[Notification](renders/gpui/notification.png) · [Launcher](renders/gpui/launcher.png) ·
[Detached launcher](renders/gpui/launcher-detached.png).
These are compositor captures of the measured release binary, cropped at native
resolution. The launcher kept the same query and selection when detached.
Search results, notification, battery and OSD value are fixture data; the
CPU/RAM card is real system telemetry. No user desktop was captured.

See also [focused artwork in the two releases](renders/focused/README.md):
the same live anime result and the same playing track, showing GTK's full
poster preview and album-art circle alongside the earlier GPUI text views.

**In the historical partial-port runs:** GPUI saved about 11–12 MiB of proportional RAM and
143 MiB of dashboard VRAM. Neither implementation had a measurable CPU
advantage in the three workloads; both recorded about 0.137 GPU workload
ms/s while redrawing the OSD at 8 Hz. GPUI's median island appeared 121 ms
sooner, but its clean release build took 74 s longer.

## Release build results — 2026-11-28

| Wall time / size | GTK baseline `e816bbb` | GPUI `74ba29f` |
|---|---:|---:|
| Clean release build | 82.02 s | 155.81 s |
| Rebuild only Mithshell, dependencies warm | 55.05 s | 117.06 s |
| No-change Cargo invocation | 0.16 s | 2.46 s |
| Stripped `mithshell` executable | 20.51 MiB | 25.32 MiB |

The GPUI build took **1.90× as long clean** and **2.13×** with only the
application being rebuilt. The two clean build logs reported 283 and 538
`Compiling` lines respectively; `ldd` on the GPUI binary confirmed it did not
link GTK4. [Raw build measurements](benchmarks/2026-11-28-gpui/builds.json).

## Runtime results

Three fresh starts per binary, in order GTK/GPUI, GPUI/GTK, GTK/GPUI.
Each phase had a 2-second warmup and 12 measured seconds. The numbers below
are medians across starts, not estimates from a static scene or the lock probe.

| Startup after launching | GTK | GPUI |
|---|---:|---:|
| First successful IPC `status` response | 226 ms | 17 ms |
| First compositor-observed mapped island | 486 ms | 365 ms |
| Mapped island, **all three trials** | 518 / 486 / 486 ms | 365 / 365 / 350 ms |

GPUI's median mapped time was **121 ms shorter** (25%). Its IPC times were
18 / 17 / 17 ms versus GTK's 248 / 222 / 226 ms. An early status response
does not guarantee that an island is visible. In an earlier three-pair set,
one GPUI start took 713 ms to map (other two: 350 ms). These are not
cold-boot or tail-latency measurements.

| Workload | Daemon CPU, GTK / GPUI | RSS, GTK / GPUI | PSS, GTK / GPUI | GPU framebuffer, GTK / GPUI |
|---|---:|---:|---:|---:|
| Compact idle | 0.08% / 0.08% | 226.8 / 187.8 MiB | 125.9 / 115.2 MiB | 51 / 31 MiB |
| Dashboard with telemetry | 0.17% / 0.17% | 228.8 / 188.6 MiB | 127.7 / 116.0 MiB | 179 / 36 MiB |
| Repainting volume OSD, 8 Hz | 0.58% / 0.58% | 230.6 / 190.6 MiB | 129.5 / 118.0 MiB | 51 / 31 MiB |

On this machine GPUI saved **11–12 MiB of proportional system RAM**. Its
largest advantage was dashboard framebuffer allocation: **143 MiB less**
(80%). Daemon CPU was indistinguishable at the precision of this test on
**all three workloads**, including six sets of 96 acknowledged OSD updates at
8.0 Hz. CPU was sampled in 10 ms ticks: one tick over 12 s is roughly
0.08 percentage points.

**Withdrawn OSD comparison:** GTK acknowledged all the volume commands in the
original trials, but in a separate trace it committed **0** updated island
buffers for 64 changes; GPUI committed 64. That first set cannot compare
the CPU or GPU cost of rendering the OSD. Showing and dismissing the OSD once,
unmeasured on **both** backends, produced [64 damaged buffer commits and 64 frame callbacks](benchmarks/2026-11-28-gpui/osd-frames.json)
for 64 requests on **each**. GTK also received 64 explicit presentation
events; no such events were observed for GPUI.
The revised harness additionally requires a reversibly changed patch of
pixels at 10% → 90% → 10% volume on every run, before any timed samples:
**1,817 GTK pixels and 1,335 GPUI pixels** changed back and forth in exactly
the same 320×44 crop on every trial. The table above uses only that revised
set. [Original unprimed samples](benchmarks/2026-11-28-gpui/runtime-unprimed.json.gz);
[original trace coverage](benchmarks/2026-11-28-gpui/gpu-osd-unprimed.json).

GTK reported `GskVulkanRenderer`; GPUI/wgpu reported the NVIDIA GeForce
RTX 4090, driver 620.70.06. On the 3840×2160 output both painted a 186×46
compact pill and a 423×52 OSD. GTK's visible dashboard was 704×559, GPUI's
704×580. The GTK main layer surface stayed at **1247×1305** for all three
views; the GPUI layer matched the visible page. GTK also promotes the open
dashboard to overlay; GPUI kept its top layer. These are real design and
feature differences, not proof that GPUI intrinsically uses less memory.

**GPU utilization in the uninstrumented run:** no reliable per-PID busy
percentage. NVIDIA `pmon` provided no SM readings in compact/dashboard mode
(0/78 per backend). On the OSD it produced only 3/39 readings for GTK
(6%, 11%, 5%) and 1/39 for GPUI (3%), all in the last pair. These are
**not** workload averages. The DRM client files had no attributable engine-time
counter. The framebuffer column above is measured allocation, not GPU time;
whole-board utilization was not substituted.

[Raw samples, startup probes, binary hashes and medians (gzipped JSON)](benchmarks/2026-11-28-gpui/runtime.json.gz).
To inspect: `gzip -dc docs/benchmarks/2026-11-28-gpui/runtime.json.gz | jq .medians`.

### GPU execution during the changing OSD

Four separate Nsight Systems 2026.5.2 traces, GTK → GPUI → GTK → GPUI. Each
run passed the pixel check and recorded 64 acknowledged updates and **64
Vulkan presents in 8 seconds**. These traces are separate from the CPU,
startup and memory measurements above.

| Recorded GPU workload, 8 Hz OSD | GTK | GPUI |
|---|---:|---:|
| GPU milliseconds per elapsed second, trial 1 | 0.1591 | 0.1360 |
| GPU milliseconds per elapsed second, trial 2 | 0.1144 | 0.1381 |
| Pooled GPU ms/s (16 seconds per backend) | **0.1368** | **0.1370** |
| Daemon queue submits / presents, both trials | 128 / 128 | 256 / 128 |

No clear GPU-time winner for this workload. These are **observed execution
intervals on the GPU** from `VULKAN_WORKLOAD`, correlated to submissions by
the socket-verified daemon and clipped to the warmed window. They are not
CPU time inside `vkQueueSubmit`, board utilization, or end-to-end frame
latency. Overlapping intervals add; Nsight also warned that not all Vulkan
events might have been collected in all four captures. Do not read the small
pooled difference as a toolkit-level performance difference. Compact and
dashboard GPU utilization remain unavailable.

[Per-trial trace results and coverage](benchmarks/2026-11-28-gpui/gpu-osd.json) ·
[890 individual GPU intervals (gzipped TSV)](benchmarks/2026-11-28-gpui/gpu-periods.tsv.gz).

## Try it without installing

```sh
cargo build --release --locked --target-dir target/gpui \
  --no-default-features --features gpui-shell --bin mithshell
```

For an on-screen preview **in Hyprland**, give the experiment its own socket
and writable XDG directories. This adds an island to your session; it does
not restart the installed service. Stop it with Ctrl-C.

```sh
export GPUI_BIN="$PWD/target/gpui/release/mithshell"
export GPUI_TRIAL="$(mktemp -d "$XDG_RUNTIME_DIR/mithshell-gpui.XXXXXX")"
XDG_CONFIG_HOME="$GPUI_TRIAL/config" XDG_STATE_HOME="$GPUI_TRIAL/state" \
XDG_CACHE_HOME="$GPUI_TRIAL/cache" \
  "$GPUI_BIN" --socket "$GPUI_TRIAL/shell.sock" daemon --no-global-services
```

From another terminal, pass the same absolute `--socket` path to `open`,
`weather`, `osd`, `close`, or `status --json`. No session-wide bus names are
claimed in this mode; the launcher/notifications are intentionally disabled.
Passive workers (for example, weather and audio) still run. The completely
private, headless compositor fixture used for the measurements below is the
better choice if you don't want an additional island on the real desktop.
It renders actual Wayland surfaces without a physical screen, rather than
substituting a no-draw or mocked GPUI backend.

**Do not replace your screen locker with the preview.** `--no-global-services`
disables locking. In the normal GPUI candidate, `lock` uses the native
session-lock protocol; same-UID IPC `unlock` is intentionally refused.
See the [private acceptance ledger](gpui-parity.md#session-lock) for its
review status. The older passwordless prototype is not a fallback.

## Port coverage

The port has one top-layer island per configured output, workspace switching,
compact/media pills, the dashboard and weather pages, timed OSDs, audio/transport
controls, hardware telemetry, KDE Connect devices, tray activation, notifications
and theme IPC. The TarraGon launcher takes real text input and result selections.
Its **Detach** button (or Ctrl+Shift+O inside the launcher) moves the same
search session into a normal tiled window; it needs no Hyprland keybind.

The measured `74ba29f` release was **not** at visual or feature parity. Among other differences, it omitted
GTK's motion/hover and circle presentations, production lock and voice UI,
tray icons/full menus, the weather calendar, fullscreen OSD promotion,
rich launcher previews, history and action menus. Its launcher started as an
independent layer, not an integrated dashboard page. Toasts did not show app
icons; pill-positioned notifications were separate top-center surfaces.
GTK CSS supplied named palette colors but not widget styling or a live
GTK style-context fallback. At that revision, changing tray or notification
enablement also required a restart. The current branch reloads both settings:
`scripts/smoke-gpui-shell.py` checks name ownership and notification expiry on
a private bus across a live reload. The current [acceptance ledger](gpui-parity.md)
also records the native tray-menu, embedded notification and output-discovery
checks that have passed since that measurement.

### Native theme support

Colours use the [documented palette roles](../config/colors.example.css) and
come from the Material engine, which accepts a colour or a wallpaper.
`theme.engine = "gtk"` reads the `@define-color` roles from
`$XDG_CONFIG_HOME/gtk-4.0/gtk.css` (as written by matugen) and live-reloads
when the file changes, including atomic replacement; a missing or colourless
file falls back to Material with one warning. The python3/PyGObject probe and
GTK theme-name/GSettings palette lookup are gone. The reduced-motion
preference follows GSettings, the settings portal and `settings.ini`.

`mithshell reload` replaces the `colors.css` beside the selected config.
`@define-color` overrides affect paint; `theme current` and `palette.json`
still describe the engine result. Rules can target native controls such as
`.compact-pill .compact-clock`, `.workspace-dot.active`,
`progressbar.osd-progress trough`, `.search-result:selected`,
`.search-preview-title` and `.notification-toast.urgency-critical .notification-toast-summary`.
Matching supports type, class, ID and exposed state names, `*`, lists,
descendant and child selectors. User rules take
priority over the shipped sheets. Supported declarations include solid
foreground/background/borders, opacity, font family/weight/style/size,
`-gtk-icon-size`, and pixel padding, radius and minimum dimensions. Text
stacks select installed faces; generic families use fontconfig.

A top-level `@import` can name a `file:///` URI beneath the config directory.
Relative imports work inside such a file, not directly in the entry sheet.
Imports cannot cross a symlink or mount, use the network, or recurse without
limit. `linear-gradient()` supports directions and angles, up to 64 stops,
pixel or percentage positions, hard edges and transparent colors.
`box-shadow` supports offset and inset shadows. The [paired paint check](../scripts/check-css-contract.py)
exercises these on native controls and checks that reload removes stale paint.

The GPUI lock card exposes the GTK `.island-surface.lock-card` and its
descendant styling hooks. The backdrop uses the in-memory pre-lock capture
and `[lock]` blur and dim settings, or opaque black when capture is unavailable.
CSS cannot alter the protective full-output surface.

The compact header exposes preceding siblings for `+` and `~` selectors.
For example, `.compact-content > box + label.compact-battery` targets the
battery after the clock box. Top-level `@media (prefers-color-scheme: light)`
matches the GTK user stylesheet's default, even with a dark engine palette.
On both frontends that provider does not switch to the dark media branch
when the Material palette mode changes.

Dashboard workspace buttons support solid `background-color` hover
transitions when animations are enabled. The `transition` shorthand accepts
one duration in `ms` or `s`, `background-color` or `all`, and `linear` or
`ease` (the default). `none` disables the transition. Other properties,
delays, transition lists and custom timing functions are outside this subset.
The shared GTK/GPUI pixel fixture is
[`scripts/check-css-dynamic.py`](../scripts/check-css-dynamic.py).

Side circles expose `.circle-surface` and `.circle-expanded` as well as
media title, artist, time, progress and transport controls; tray counts and
items; and retained notification rows, badges, and history buttons. For
example, `.circle-surface.circle-expanded .media-circle-title` styles the
title in the open media circle. The
[`check-circle-styles.py`](../scripts/check-circle-styles.py) gate checks a
populated media circle on both frontends, including CSS replacement and removal.
Native circle placement, input regions, and artwork clipping still use the
shared circle geometry. The media progress canvas consumes the matched
foreground color. The circle rim uses the shipped `border-color 150ms ease`
transition and restarts from its current color when reversed. A user rule can
replace the timing or set `transition: none`. Reduced motion in GPUI suppresses
the tween; `--no-animations` disables shell geometry motion and leaves the CSS
transition enabled, as observed in GTK. The paired gate checks the shipped
endpoints and uses a longer user timing to capture intermediate expand,
collapse and reversal colors. CSS reshaping of the artwork clip is outside
this support.

The mounted compact pill uses the shipped 150 ms `ease` border transition
when opening or closing the dashboard. The paired
[`check-pill-transition.py`](../scripts/check-pill-transition.py) gate also
lengthens the same-duration list to capture intermediate colors and a reversal.
The fill stays constant and the incompatible outset/inset shadow lists switch
immediately, as on GTK. Reduced motion skips the border tween.

On the voice bubble, recording → processing → saved changes the same native
surface's rim over 200 ms. The [separate voice gate](../src/gpui_shell/voice/private_smoke.py)
checks painted intermediate colors on both frontends with and without shell
motion. The bubble does not take input.

On the OSD, launcher detach button and toast close button, `[icons].style = "glyph"`
uses a font that contains the requested codepoint; a missing glyph uses the
corresponding themed image. `"symbolic"` forces the themed image. Target
`label.icon-glyph.osd-icon` with `font-size` or `image.osd-icon` with
`-gtk-icon-size`; both accept `color`. Application-supplied icons keep their
own names and artwork: `.search-result-icon` can resize an app icon in the
launcher without tinting a full-color image.

This subset applies to nodes exposed by each native painter. It is not a
general GTK layout or CSS engine. Arbitrary selectors, nested at-rules,
`!important`, radial and repeating gradients, interpolation color spaces and
general CSS transitions are outside it. The [native theme check](../scripts/test-gpui-theme.py)
also covers palette roles, fonts and icon fallback.

## What the comparison measures

- **Baseline:** `e816bbb`, the GTK implementation from `882a953` plus the
  existing detachable GTK launcher and the standalone lock probe. The probe
  is not a dependency of either shell binary.
- **Machine:** Ryzen 9 7900 (12 cores / 24 threads, performance governor),
  62 GiB RAM, GeForce RTX 4090 (driver 620.70.06), Arch Linux,
  `7.3.4-zen2-2-zen`, Hyprland 0.57.2, GTK 4.24.1 and gtk4-layer-shell 1.3.0.
- **Build:** Rust/Cargo 1.95.0, the repository's release profile (fat LTO,
  one codegen unit, stripped, abort on panic), 12 Cargo jobs. “Clean” means
  an absent target directory, dependencies already downloaded, offline build,
  and no compiler wrapper. “Warm dependencies” removes just Mithshell with
  `cargo clean --release -p mithshell` before rebuilding. Neither is the same
  as running Cargo with nothing changed. System GTK, Vulkan, fonts and driver
  libraries were installed beforehand; the GTK time does not include building
  GTK itself. GPUI and wgpu are Rust dependencies built by Cargo.
- **Runtime:** a fresh private Weston → Hyprland session and empty XDG caches
  for each daemon launch. One 3840×2160 output, scale 1, automatic shell UI
  scale. No window appears on the user's desktop. One activation-free session
  bus, no live music player or audio server, weather HTTP refused locally,
  and the same `--no-animations --no-global-services` and config for both.
  The real Hyprland, system, audio, media, telemetry and weather workers run.
- **Workloads:** collapsed pill; telemetry dashboard held open; and a changing
  volume OSD driven by IPC at 8 Hz (display only, no hardware writes).
  The harness checks the view, the compositor's layer geometry and the OSD
  pixels (private output only; no screenshot capture during timing). Startup
  is measured from just before launching the process, separately to the first
  successful status response and to a mapped top-layer island. Mapping is an
  observable readiness signal, **not** a physical display's first-pixel time.
- **Scope:** CPU is daemon user+system time, 100% = one logical CPU. RSS
  includes shared pages at full size; PSS divides shared pages among the
  processes using them on this workstation. VRAM is a separate allocation,
  not extra system RSS. The compositors, driver services, short-lived CLI
  clients and helper subprocesses are excluded from both PID totals.

One important implementation difference: GTK draws the pill and expanded
views into a larger layer surface and may add an outside-click catcher. GPUI
resizes the actual layer surface and its input region when the page changes.
That can change framebuffer allocations even for a visually similar pill.
The comparison is between **these two implementations**, not an isolated
measurement of either graphics toolkit.

## Reproduce

These commands belong to `ec55f8d` and earlier. The GTK side has since been dropped from the build timer, the runtime
benchmark (now [`benchmark-frontends.py`](benchmarks/README.md)) and the Nsight script.

Use separate targets: both frontends produce a binary named `mithshell`.
From the experiment checkout:

```sh
git worktree add --detach ../mithshell-gtk-baseline e816bbb
# Prime the registry beforehand if needed; the measured builds are offline.
python3 scripts/time-shell-build.py gtk ../mithshell-gtk-baseline target/timed-gtk
python3 scripts/time-shell-build.py gpui . target/timed-gpui

python3 scripts/benchmark-gpui.py \
  --gtk target/timed-gtk/release/mithshell --gpui target/timed-gpui/release/mithshell \
  --runs 3 --seconds 12 --warmup 2 --output comparison.json
```

The timing script requires **new** target directories. The runtime fixture
needs Hyprland, Weston with its headless GL backend, D-Bus, `grim`, `wayland-scanner`
and a C compiler. `MITHSHELL_TEST_WESTON` can select an extracted Weston;
on this host `MITHSHELL_TEST_NESTED_COMPAT=1` is needed for Hyprland's
connection to its Weston parent, not for either measured client.

For separate, process-attributed Vulkan execution timings on NVIDIA, install
Nsight Systems and rerun just the OSD workload with the same frozen binaries:

```sh
python3 scripts/profile-vulkan-osd.py --nsys "$(command -v nsys)" \
  --gtk target/timed-gtk/release/mithshell --gpui target/timed-gpui/release/mithshell \
  --output /tmp/mithshell-osd-traces
```

The output directory must not exist yet. This writes four native `.nsys-rep`
captures and SQLite exports plus a path-free `summary.json`. Neither compositor
is profiled; CPU sampling, context switching and device-wide metrics are off.
To independently check actual frame delivery without Nsight, run:

```sh
python3 scripts/check-gpui-osd-frames.py \
  --gtk target/timed-gtk/release/mithshell --gpui target/timed-gpui/release/mithshell
```

This needs `grim` and Pillow. Pixel checks run separately from the Wayland
protocol trace, so screencopy cannot generate the 64 frames being counted.

For a separate, non-timed interaction check (also requires bubblewrap,
Pillow, `grim`, `wtype` and `gdbus`):

```sh
python3 scripts/run-outside-dismiss-hyprland.py --private-client \
  python3 scripts/smoke-gpui-shell.py "$PWD/target/timed-gpui/release/mithshell"
```

The measured GPUI release binary passed this check: the pill and dashboard
changed actual pixels, OSD expired, a hotplugged output was addressed by its
connector, detaching preserved a selectable search result, and timed-out
notifications remained in history. Lock requests failed as expected.
Strict Clippy passed on both variants. The library suites passed 215 GPUI
and 317 GTK tests; 35 opt-in GTK tests were not part of the standard run.

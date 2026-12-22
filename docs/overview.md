# Native overview capture experiment

Install the system GBM development library (provided by Mesa here). Build with `cargo build -j2`. Workspace capture runs in the CLI. The widget column needs a running daemon built from the same revision.

```sh
# Toggle the live overview on the focused output
target/debug/mithshell overview

# Explicit toggle on a named output
target/debug/mithshell overview toggle --monitor DP-1

# Five-second offscreen benchmarks
target/debug/mithshell overview --monitor DP-1 --live
target/debug/mithshell overview --monitor DP-1 --live --shm

# One-shot offscreen probe, optionally with each window
target/debug/mithshell overview --monitor DP-1 --probe
target/debug/mithshell overview --monitor DP-1 --probe --windows
```

`mithshell overview` and `mithshell overview toggle` both open the live overview or close the one already on that output. Omit `--monitor` to use the focused output. The first command runs until the overview closes, so you can bind it to a single shortcut. `--show` opens it without closing one that is already open, and `--live --show` also prints capture statistics. For scripts that previously ran a bare `overview` to collect statistics offscreen, add `--probe`.

**Showing the overlay exposes inactive workspace contents to anyone viewing the output.** The opening zoom shrinks the current workspace from full output size into its overview row, revealing neighboring rows. The center workspace defaults to 58% of the output dimensions, with partial rows above and below when neighbors exist. A scrolling workspace continues beyond it on both sides, see [Scrolling workspaces](#scrolling-workspaces). The overlay requests exclusive layer-shell keyboard focus. By default it closes after five seconds without arrow input, or immediately on Enter, Escape or focus loss. Mouse input passes through the preview layer. The widget column accepts pointer input. The compositor retains control of global shortcuts. Offscreen probes never request keyboard focus.

The overview reads the output’s static wallpaper from Skwd Wall v2’s cached `outputs.json`, decodes it at up to 1920 × 1080 and uses a dimmed center crop behind the previews. This keeps full-size desktop windows and desktop widgets hidden. Missing images and unsupported wallpaper types use a dark backdrop. The wallpaper is loaded once per opening and does not follow animated wallpapers. No images are written to disk. The daemon runs no capture loop for the overview.

## Overview configuration

Add this section to `~/.config/mithshell/config.toml`, then run `mithshell reload` and reopen the overview. The CLI uses the running daemon’s settings, including a custom config path. Standalone previews fall back to the default config path. Values outside the listed ranges are clamped within their integer types.

```toml
[overview]
animations = "builtin"    # builtin, hyprland, custom, off
# Center workspace size as a percentage of the output (50–70).
workspace_percent = 58
# Close after this many seconds without arrow input (1–600).
idle_seconds = 5
highlight_special = true
widgets = true
# Logical pixels before the column scales to the available space.
widget_width = 460        # 420–640
notification_height = 160 # 48–400, maximum history list height
```

Special workspaces have a thin amber outline with diamond markers along the right edge. The outline brightens when centered. Set `highlight_special = false` for standard row styling, or `widgets = false` to hide the whole overview column. The offscreen benchmark still runs for five seconds.

## Scrolling workspaces

A workspace with Hyprland's `scrolling` layout can be wider than the output. It keeps the size of the other workspaces, and its windows continue to the left and right of it up to the edges of the output, below the widget column. **Left** and **Right** move the focus. The windows glide along, by as little as it takes to have the focused one completely in the workspace. A layout that scrolls vertically shows only the part on the output.

Hyprland 0.57.2 only captures a window that touches its output. There is no exception for the scrolling layout. A few pixels are enough, so the neighbors of a wide window usually have a live picture. For other windows in view, the overview scrolls the workspace behind its own surface during the animation, takes their pictures and scrolls back. That takes one or two frames per stop, and the focus stays. These pictures do not update until the window touches the output. Windows out of view cost nothing. In a neighboring row, windows that do not touch the output show their application's icon until you go there.

## Overview widgets

The daemon places a scrollable column in the left margin of the selected output. It slides in from the left edge with the opening zoom, and out again with the closing one. It shows the dashboard, weather and calendar, then the expanded left and right modules from `[circles]` in configuration order. All cards have the same width. An unassigned side is omitted. Empty tray and media cards display their idle state.

Notification history scrolls inside its card and shrinks to leave room for the other widgets. When notifications occupy a circle, its list is capped at 180 logical pixels plus its header. The desktop dashboard keeps its own sizing.

The column shares the daemon’s live data and controls. It has its own calendar month, player selection, and scroll positions, and works even on outputs excluded from `shell.monitors`. It reserves no space and leaves keyboard navigation with the preview. The keyboard inactivity timeout still applies while using the mouse.

If you are upgrading from a version without the widget column, restart the daemon with the new binary. A config reload alone cannot add the IPC command to an older process. For a daemon using a custom socket, run `target/debug/mithshell --socket "$socket" overview`. If the connection fails, the previews continue alone. The connection stays open across workspace changes. Disconnecting, locking, reloading the configuration or removing the output closes the column. Offscreen benchmarks never request widgets.

## Animation options

Set `animations = "hyprland"` under `[overview]` to follow the compositor every time. The `--animations` flag overrides that choice for a single invocation.

```sh
target/debug/mithshell overview --animations hyprland
```

The flag does not reach the widget column, which belongs to the daemon and always follows the configuration.

- `builtin` (default) zooms out over 330 ms, slides vertically over 220 ms and zooms back in over 210 ms.
- `hyprland` reads the compositor's animation settings once per opening. The opening and regular slides follow `workspacesIn`, closing follows `workspacesOut`, and entering or leaving a special workspace uses the respective special workspace setting. Inherited settings resolve through the parent and global rules. Mithshell follows the enabled flags, speed and named Bézier control points. Durations are capped at two seconds and easing is bounded to the visible range. Unavailable settings or curves fall back to built-in motion.
- `custom` uses the overrides in `[overview.motion]`.
- `off` skips the overview's transitions, including the widget column's. Hyprland still controls its own desktop and scrolling window animations.

For a custom profile, edit the existing `[overview]` section and add the motion table below it.

```toml
[overview]
animations = "custom"

[overview.motion]
open = { duration_ms = 280, bezier = [0.2, 0.0, 0.0, 1.0] }
slide = { duration_ms = 180, bezier = [0.3, 0.0, 0.2, 1.0] }
close = { duration_ms = 170 }
special_in = { duration_ms = 250 }
special_out = { duration_ms = 200 }
```

Each field is optional. Opening, closing and sliding use built-in values for omitted fields. The two special transitions inherit the custom slide settings. A duration of zero skips that transition. Durations above 2,000 ms are capped. Cubic Bézier coordinates follow `[x1, y1, x2, y2]` with finite values and both x coordinates between 0 and 1. Progress stays between 0 and 1.

The overview keeps its zoom and vertical direction regardless of the desktop's configured animation style. Workspace slides translate the latest captured frames on one animation clock. Each workspace uses the full buffer at a constant destination size throughout a slide. Hyprland 0.57.2 cuts a subsurface off at the left and top edge of the output, but squeezes one that reaches beyond the right or bottom edge. The overview crops it there itself, and attaches the buffer again with every new size, because Hyprland ignores a size that comes without one. Focus loss dismisses the overlay without a closing transition.

## Keyboard navigation

- **Up / Down** switch immediately to the previous or next workspace on the displayed monitor, following the preview order and stopping at either end. The special workspace is included when present.
- **Left / Right** move the focus to the previous or next window of a scrolling layout, stopping at either end. An outline marks it. Other layouts ignore these keys.
- **Enter / Escape** dismiss the overview. It zooms into the workspace and the window with the outline.

Hyprland gives no window the focus while the overview has the keyboard. The window with the outline gets it on closing. Offscreen runs never move focus.

## Live workspaces

The overview starts one windows-only image-copy session for the current workspace and each available immediate neighbor, or one per window in view for a workspace that scrolls beyond the output. It negotiates ARGB8888 DMA-BUF modifiers with Hyprland and uses GBM on the advertised GPU's render node. Each session alternates between two full-resolution buffers. The preview attaches the completed Wayland buffer directly to its own subsurface, waits for compositor release before reuse and scales via `wp_viewporter`. Mithshell never maps DMA-BUF pixels into CPU memory. The backdrop and panel decorations use small shared-memory buffers.

The opening zoom uses the first batch of frames. While the overview is open the center requests up to 60 FPS and each neighbor up to 15 FPS. A slow or unchanged row may remain pending while others refresh. Vertical navigation retains capture sessions, DMA-BUF pairs and Wayland surfaces for shared workspaces. Only an entering neighbor needs a first capture before the slide begins. The wallpaper, widget column and keyboard layer stay in place. Reopen after a monitor or capture format change. `--shm` selects the same live scheduling with shared memory if GBM is unavailable at runtime. Both modes require normal transforms.

Without `--show`, live mode reports capture throughput offscreen. Row 1 is current, row 0 is above, row 2 is below. First-batch time includes negotiation, buffer allocation and initial capture. FPS and request-to-ready p50/p95 exclude that first batch. Pixel buffer sizes assume four bytes per pixel, excluding padding, driver allocations and compositor intermediates. Captured frames may contain identical pixels. Results measure capture completion, not display refresh or application redraw rate.

## Live benchmark

Hyprland 0.57.2, RTX 4090, debug binary, one output at a time. Each value is the median of three five-second offscreen runs per backend and output, varying run order. DP-1 had three rows including the hidden special workspace. DP-2 had two. Every neighbor delivered 15.0 FPS.

| Output | Backend | First batch | Current FPS | Current p50 | Current p95 | GPU use | Client CPU time |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| DP-1 · 3840 × 2160 | DMA-BUF | 7.3 ms | 58.0 | 6.55 ms | 10.05 ms | 21.4% | 34 ms |
| DP-1 · 3840 × 2160 | SHM | 52.8 ms | 57.6 | 8.60 ms | 13.91 ms | 37.3% | 32 ms |
| DP-2 · 5120 × 1440 | DMA-BUF | 4.3 ms | 57.8 | 2.37 ms | 3.28 ms | 23.6% | 32 ms |
| DP-2 · 5120 × 1440 | SHM | 29.2 ms | 57.8 | 4.12 ms | 5.95 ms | 34.6% | 30 ms |

The full-resolution double buffers account for about 189.8 MiB on DP-1 and 112.5 MiB on DP-2. Peak client RSS was 41–43 MiB across runs. CPU time and RSS came from wait4 and exclude Hyprland. GPU use is the whole GPU's mean utilization sampled by nvidia-smi every 500 ms per run. It includes other desktop activity, with a pre-run sample of 15%. Offscreen timings exclude zoom and presentation. A separate transparent layer test confirmed three rows repeatedly presented and recycled DMA-BUFs on empty workspaces.

## Snapshot probe

`--probe` captures the current workspace and all occupied ones once, sorted by numeric ID (missing IDs sort as zero), and prints how each capture went. `--windows` adds up to 16 mapped, non-hidden windows across the output in ascending horizontal position. Offscreen means the entire client rectangle misses the logical monitor bounds.

The probe accepts normal-transform ARGB8888 shared memory frames up to 128 MiB. A 500 ms deadline applies separately to constraints and frame delivery. A failed current workspace fails the command. Individual window failures are diagnostic. There is no HDR color conversion or guarantee that inactive content is fresh.

## Snapshot observations

On Hyprland 0.57.2, a debug run took 103 ms for three DP-1 frames and 63 ms for two empty DP-2 frames. Peak client RSS was about 40 MiB, excluding compositor allocations. A 3840 × 2160 buffer requires 31.6 MiB and a 5120 × 1440 buffer requires 28.1 MiB. The inactive special workspace and active workspace both yielded varied pixels. All six foreign toplevel identifiers matched Hyprland stable IDs. The three fully offscreen windows timed out while all three intersecting the monitor returned images. The optional probe therefore took 1.69 s. A window with only 163 pixels on the output returned a complete image, which the scrolling workspaces rely on.

Run `cargo test -j2 --lib overview::` for geometry and navigation. Add `-- --include-ignored --test-threads=1` on Hyprland to test layer configuration, zoom and live buffer recycling. The live test needs three empty workspaces on the first output and uses transparent surfaces.

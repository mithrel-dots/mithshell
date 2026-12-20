# Frontend benchmark

`scripts/benchmark-frontends.py` compares two release builds of the daemon, normally GPUI against Rune. Every run gets a
fresh private Weston → Hyprland session, empty XDG caches, a private D-Bus and one 3840×2160 output. Nothing touches the
real desktop. It writes the raw samples as JSON and a table beside it as Markdown.

```sh
export MITHSHELL_TEST_WESTON=/path/to/weston MITHSHELL_TEST_NESTED_COMPAT=1   # as for the other private gates
pin="taskset -c 6-11,18-23"

# 1. Builds: empty target, dependencies warm, and with --dev a clean and an incremental dev build
$pin python3 scripts/time-shell-build.py gpui ../gpui-checkout target/timed-gpui --dev --install bin/gpui > gpui-build.json
$pin python3 scripts/time-shell-build.py rune . target/timed-rune --dev --install bin/rune > rune-build.json

# 2. Noise floor of this machine, today: the GPUI binary against itself
$pin python3 scripts/benchmark-frontends.py --gpui bin/gpui --aa --output aa.json

# 3. The comparison
$pin python3 scripts/benchmark-frontends.py --gpui bin/gpui --rune bin/rune --noise aa.json \
    --gpui-build gpui-build.json --rune-build rune-build.json --output results.json
```

A full run takes about 50 minutes. `--smoke` takes under two and only shows that the plumbing works. It needs
Hyprland 0.55 or newer, Weston with its headless GL backend, D-Bus, `grim`, `wtype`, `gdbus`, `wayland-scanner`, a C
compiler, and Python with Pillow, NumPy, dbus-python and PyGObject.

A phase that fails (no repaint, wrong view, missing surface) loses its numbers, is listed under `failures` and makes the
exit status 1. The other phases still count. The daemon's `status` must report the expected `backend`, or the run fails.

## What is measured

| Metric | Source |
|---|---|
| Startup | Launch to the first `status` reply, and to the first painted buffer on `mithshell-island`; once with an empty shader cache, then the median of five warm starts |
| CPU | The process's CPU clock in nanoseconds, including threads that already exited; 100% is one logical core |
| Switches | Voluntary and forced context switches of the live threads; voluntary ones are the wakeups |
| Waiting for a CPU | Run-queue delay of the daemon's threads: anything but zero means other work was in the way |
| Memory | RSS, PSS and USS from `smaps_rollup`, after startup, after the workout and after a rest. The growth per cycle covers the second half of the workout, when caches are warm |
| VRAM, GPU busy | `nvidia-smi` per process, or DRM `fdinfo`. A dash means the driver gave no sample, not zero |
| Latency | Input to the presentation time of the first output frame whose pixels differ |
| Pacing | Intervals between output frames that changed, between painted commits, and between all output frames |

Workloads: compact pill, dashboard with live telemetry, an 8 Hz volume OSD, the spectrum fed by a fixed 30 Hz pattern,
launcher with six results, and the dashboard opening or closing every 0.8 s. The workout opens and closes the dashboard,
weather, three OSDs, launcher, a notification and the media circle. Compact idle must not commit at all, except for one
commit when the clock's minute changes; the table counts anything beyond that.

GPU time per process needs Nsight Systems: `scripts/profile-vulkan-osd.py --gpui … --rune …`.

## Traps, and what the script does about them

- **An acknowledged command is not a frame.** The first GTK comparison timed an OSD that answered every request and
  never repainted ([write-up](../gpui-port.md#runtime-results)). Every workload here must show painted commits (buffer
  and damage) in the measured window, and pixels that change. Driven workloads must repaint after each command.
- **A commit is not a changed frame.** GPUI commits an unchanged first frame about 1 ms after most commands. Latency
  therefore uses captured pixels, never the first commit.
- **An advertised refresh rate is not the real one.** The nested `WAYLAND-1` output reports 240 Hz and is paced by its
  parent at 60. The script uses a headless output and times its frames before trusting it.
- **Tracing costs the traced process.** `WAYLAND_DEBUG` is set on the compositor, not on the daemon, so the
  commits can be counted while the daemon's CPU time is measured. The compositor's own CPU time is not reported.
- **Eased motion rests on the same pixel near its ends**, for several frames at 240 Hz. Shown-frame pacing covers the
  middle 90% of the travel. "Compositor over 1.5x" tells hitches of the compositor apart from those of the daemon.
- **Capturing makes the compositor draw every refresh.** Pacing and latency are captured; CPU, memory and VRAM are not.
- **A difference below the noise floor means nothing.** The floor is the largest difference of medians among all ways
  to split the runs of one binary into two groups. Measure it on the same day and under the same load as the comparison.
  With several GPUI-against-GPUI metrics on one page, expect a few to sit right at their floor.
- **Busy cores.** The script warns if the pinned CPUs or the GPU were in use before a run, or if the daemon
  had to wait for a CPU during one. Pin it, and don't build at the same time.

Not covered: the workspace overview (a separate process), the lock screen, physical scan-out and real audio.

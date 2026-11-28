#!/usr/bin/env python3
r"""Native dashboard volume drag on a private 1.25x output and a disposable sink.

    python3 scripts/run-outside-dismiss-hyprland.py --private-client \
        python3 scripts/test-volume-drag.py /absolute/path/to/mithshell
"""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import runpy
import select
import subprocess
import sys
import time

from PIL import ImageChops


smoke = runpy.run_path(str(Path(__file__).with_name("smoke-gpui-shell.py")))
output, wait = smoke["output"], smoke["wait"]
SINK = "@DEFAULT_AUDIO_SINK@"
DEBOUNCE_NS = 70_000_000


@contextmanager
def held_pointer(runtime, x, y, extent):
    with subprocess.Popen([runtime / "pointer", *map(str, (x, y, *extent)), "drag"],
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as pointer:
        def ack(expected):
            assert select.select([pointer.stdout], [], [], 3)[0], f"no pointer {expected} acknowledgement"
            assert pointer.stdout.readline().strip() == expected, f"pointer failed during {expected}"

        def burst(positions):
            previous = None
            for x in positions:
                time.sleep(.018)
                sent = time.monotonic_ns()
                if previous is not None:
                    assert sent - previous < DEBOUNCE_NS, "input stalled across the debounce window"
                pointer.stdin.write(f"{x} {y}\n")
                pointer.stdin.flush()
                ack("moved")
                previous = sent
            return sent

        ack("down")
        try:
            yield burst
        finally:
            pointer.stdin.close()  # Release at the final position, on this same device.
            assert pointer.wait(timeout=3) == 0, "native release failed"


def check_paint(actual, expected, repeated, controls):
    def difference(a, b):
        return ImageChops.difference(a, b)

    stable = difference(expected, repeated).point(lambda d: 255 if d <= 4 else 0)
    matched = difference(actual, expected).point(lambda d: 255 if d <= 4 else 0)
    for label, control in controls.items():
        changed = difference(expected, control).point(lambda d: 255 if d >= 20 else 0)
        mask = ImageChops.darker(changed, stable)
        total = mask.histogram()[255]
        hits = ImageChops.darker(mask, matched).histogram()[255]
        assert total >= 24 and hits >= .95 * total, f"external OSD {label}: {hits}/{total} pixels"
        print(f"External volume 80 OSD: {label} {hits}/{total} pixels.")


def check(binary, _config, connector, _server, process):
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    root = runtime / "test-audio"
    state, attempts = root / "state", root / "timed-attempts"

    def status():
        data = json.loads(output(binary, "status", "--json"))["data"]
        return data["windows"][connector]["view"], data["system"]["audio"]

    def dashboard():
        view, audio = status()
        assert view == "dashboard", f"expected dashboard on {connector}, got {view}"
        return audio

    wait("private IPC socket", lambda: Path(os.environ["MITHSHELL_SOCKET"]).is_socket(), 25, process)
    wait("synthetic pactl subscription", (root / "subscribed").exists, process=process)
    assert state.read_text() == "25 0\n" and not (root / "mutations").exists()
    if (runtime / "hyprland.lua").is_file():
        output("hyprctl", "eval", f'hl.monitor({{output={json.dumps(connector)}, '
               'mode="2560x1440@60", position="0x0", scale=1.25})')
    else:
        output("hyprctl", "keyword", "monitor", f"{connector},2560x1440@60,0x0,1.25")

    def fractional_output():
        m, = json.loads(output("hyprctl", "-j", "monitors"))
        return m if (m["name"], m["x"], m["y"], m["scale"]) == (connector, 0, 0, 1.25) else None

    monitor = wait("private fractional output", fractional_output)
    extent = tuple(round(monitor[k] / monitor["scale"]) for k in ("width", "height"))
    output(binary, "open", "--monitor", connector)
    wait("dashboard view", lambda: status()[0] == "dashboard")
    panel = wait("mapped dashboard", lambda: next((layer for ns in ("mithshell", smoke["ISLAND"])
                 for name, layer in smoke["mapped_layers"](ns) if name == connector and layer["h"] > 100), None))
    x, y, w, h = (panel[k] for k in ("x", "y", "w", "h"))

    def frame():
        return smoke["capture"]("-g", f"{x},{y} {w}x{h}")

    def external(percent):
        output(root / "bin/wpctl", "set-volume", SINK, f"{percent}%")
        wait(f"external {percent}% OSD", lambda: status() == ("osd", {"percent": percent, "muted": False}))
        time.sleep(.3)
        osd = frame()
        wait("external OSD restores dashboard", lambda: status()[0] == "dashboard")
        time.sleep(.3)
        return osd, frame()

    # The 20->80->20 fill is in logical pixels (grim -s 1), just like the pointer.
    low, high, again = [external(p)[1] for p in (20, 80, 20)]
    left, right, row_y = smoke["volume_track"](low, high, again)

    def at(percent):
        return x + left + round((right - left) * (percent - 20) / 60)

    print(f"{connector} scale {monitor['scale']}, {extent} logical; reversible 20..80% "
          f"track x={x + left}..{x + right}, y={y + row_y}.", flush=True)
    attempts.touch()
    mutations = root / "mutations"
    mutations.write_text("")

    def worker_value(aim):
        value, muted = map(int, state.read_text().split())
        audio = dashboard()
        if abs(value - aim) <= 3 and not muted and audio == {"percent": value, "muted": False}:
            return value

    def stationary(value):
        deadline = time.monotonic() + .30
        while time.monotonic() < deadline:
            assert worker_value(value) == value, f"stationary pointer did not keep {value}%"
            time.sleep(.03)

    values = []
    with held_pointer(runtime, at(28), y + row_y, extent) as burst:
        for aim, moves in [(50, (31, 35, 39, 43, 47, 50)), (70, (53, 57, 61, 65, 68, 70))]:
            sent = burst(at(p) for p in moves)
            value = wait(f"held drag reaches {aim}% on the sink", lambda: worker_value(aim), seconds=3)
            values.append(value)
            records = [line.split() for line in attempts.read_text().splitlines()]
            end = next(i for i, (stamp, *args) in enumerate(records) if int(stamp) >= sent
                       and args == ["set-volume", SINK, f"{value}%"])
            assert end > 0 and records[end - 1][1:] == ["set-mute", SINK, "0"], records
            unmute, write = (int(record[0]) - sent for record in records[end - 1:end + 1])
            assert DEBOUNCE_NS <= unmute <= write, f"early or reordered writes: {unmute}, {write} ns"
            print(f"Held at x={at(aim)}: set-mute 0 +{unmute / 1e6:.1f} ms, "
                  f"set-volume {value}% +{write / 1e6:.1f} ms after last move; dashboard.", flush=True)
            stationary(value)
        before_release = mutations.read_text().splitlines()

    assert json.loads(output("hyprctl", "-j", "cursorpos")) == {"x": at(70), "y": y + row_y}
    stationary(values[-1])
    expected = [op for v in values for op in ("set-mute 0", f"set-volume {v}%")]
    local = mutations.read_text().splitlines()
    attempt_count = len(attempts.read_text().splitlines())
    print(f"Release: sink {state.read_text().strip()} (percent, mute); {local}; "
          f"{len(local) - len(before_release)} additional calls after release, dashboard on {connector}.", flush=True)

    incoming, enabled = external(80)
    assert mutations.read_text().splitlines() == local + ["set-volume 80%"], "external feedback wrote back"
    logged = attempts.read_bytes()
    state.rename(root / "disconnected")
    wait("poller observes missing default sink", lambda: dashboard() is None, seconds=14)
    row = (0, row_y - 8, w, row_y + 9)
    wait("unavailable row repainted", lambda:
         sum(ImageChops.difference(enabled.crop(row), frame().crop(row)).histogram()[24:]) >= 24)
    with held_pointer(runtime, at(28), y + row_y, extent) as burst:
        burst(at(p) for p in (37, 47, 57, 67, 70))
    time.sleep(.35)
    assert dashboard() is None and attempts.read_bytes() == logged, "unavailable row accepted a mutation"
    assert (root / "disconnected").read_text() == "80 0\n" and not state.exists()
    print(f"Unavailable: dashboard on {connector}, audio=null; same drag sent zero worker calls.")

    # Compare the saved external frame to independent kind/value paints.
    def reference(kind, percent):
        output(binary, "osd", kind, "--monitor", connector, "--value", str(percent), "--timeout", "5000")
        time.sleep(.45)
        return frame()

    volume = reference("volume", 80)
    controls = {"value": reference("volume", 20), "kind": reference("brightness", 80)}
    check_paint(incoming, volume, reference("volume", 80), controls)
    # Preserve the rest of the evidence even if the frozen frontend repeated a write.
    assert local == before_release == expected and attempt_count == len(expected), (
        f"expected exactly {expected} before release, saw {before_release}; final {local} ({attempt_count} attempts)")
    print(f"PASS: native volume drag, debounce, echo and unavailable row on {connector}.")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not __debug__:
        sys.exit(__doc__)
    main = smoke["main"]
    main.__globals__["offline_commands"] = check
    sys.argv.insert(1, "--offline-commands")
    main()

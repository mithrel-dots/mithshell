#!/usr/bin/env python3
r"""Tap a rendered workspace button in private Weston -> Hyprland (requires wev).

    python3 scripts/run-outside-dismiss-hyprland.py --private-client \
        python3 scripts/test-workspace-input.py /absolute/path/to/mithshell

The acceptance gate requires the tap to paint the first OSD. --prime-osd is a
separate diagnostic: it repeats the tap after an unrelated brightness OSD has
expired. Its result does not change the unprimed verdict.
"""
import argparse
from contextlib import ExitStack
from functools import partial
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import time

from PIL import ImageChops, ImageFilter


smoke = runpy.run_path(str(Path(__file__).with_name("smoke-gpui-shell.py")))
output, wait, capture = smoke["output"], smoke["wait"], smoke["capture"]
TARGET = "TAP-2"
WORKSPACE = 82


def hypr(query):
    return json.loads(output("hyprctl", "-j", query))


def workspaces(monitors):
    return {m["name"]: (m["activeWorkspace"]["id"], m["focused"]) for m in monitors}


def add_output(left, modern):
    # Separate the overlapping outputs and keep compositor resize animations
    # from translating the glyphs during the 900 ms tap OSD.
    assert (left["x"], left["y"], left["scale"]) == (0, 0, 1)
    edge = left["width"]
    if modern:
        output("hyprctl", "eval", f'hl.monitor({{output="{TARGET}", mode="1920x1080@60", '
               f'position="{edge}x0", scale=1}}); hl.config({{animations={{enabled=false}}}})')
    else:
        output("hyprctl", "keyword", "monitor", f"{TARGET},1920x1080@60,{edge}x0,1")
        output("hyprctl", "keyword", "animations:enabled", "0")
    output("hyprctl", "output", "create", "headless", TARGET)
    return wait("separate second output", lambda: next((m for m in hypr("monitors")
                if m["name"] == TARGET and (m["x"], m["y"], m["scale"]) == (edge, 0, 1)), None))


def button_position(before, active, after):
    # A button-sized patch that brightens only while 82 is selected. Averaging
    # the mask keeps thin changing glyphs and the small header dots from winning.
    rise = ImageChops.subtract(active, ImageChops.lighter(before, after))
    mask = rise.point(lambda p: 255 if p >= 40 else 0)
    density = mask.filter(ImageFilter.BoxBlur(8))
    peak = density.getextrema()[1]
    assert peak >= 160, f"no reversible active button tint (peak coverage {peak}/255)"
    y, x = divmod(density.tobytes().index(peak), density.width)
    return x, y


def check_pixels(frames, expected, repeated, controls):
    masks = {}
    for label, control in controls.items():
        mask = [i for i, (a, b, c) in enumerate(zip(expected, repeated, control))
                if abs(a - b) <= 4 and abs(a - c) >= 20]
        assert len(mask) >= 24, f"only {len(mask)} {label}-specific reference pixels"
        masks[label] = mask

    def score(frame):
        hits = {label: sum(abs(frame[i] - expected[i]) <= 4 for i in mask)
                for label, mask in masks.items()}
        detail = ", ".join(f"{label} {hits[label]}/{len(mask)}" for label, mask in masks.items())
        return min(hits[label] / len(mask) for label, mask in masks.items()), detail

    best, detail = max(score(target) for target, _ in frames)
    assert best >= .95, (f"{TARGET} entered osd but no tap frame painted workspace {WORKSPACE}: "
                         f"best of {len(frames)} frames: {detail} pixels")
    assert all(score(other)[0] < .95 for _, other in frames), "workspace OSD painted on both outputs"
    return detail


def check(binary, config, other, _server, process, *, prime_osd):
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    modern = (runtime / "hyprland.lua").is_file()

    def status():
        return json.loads(output(binary, "status", "--json"))["data"]

    def views():
        return {name: w["view"] for name, w in status()["windows"].items()}

    def focus(kind, value):
        if modern:
            output("hyprctl", "dispatch", f"hl.dsp.focus({{ {kind} = {json.dumps(str(value))} }})")
        else:
            output("hyprctl", "dispatch", "focusmonitor" if kind == "monitor" else kind, str(value))

    wait("private shell socket", lambda: Path(os.environ["MITHSHELL_SOCKET"]).is_socket(), 25, process)
    wait("first island", lambda: other in views(), process=process)
    left, = hypr("monitors")
    right = add_output(left, modern)
    wait("shell sees second connector", lambda: TARGET in workspaces(status()["hyprland"]["monitors"]))
    smoke["configure"](config, "*", notifications=False)
    output(binary, "reload")
    wait("two compact islands", lambda: views() == {other: "compact", TARGET: "compact"})
    old = right["activeWorkspace"]["id"]
    untouched = left["activeWorkspace"]["id"]
    assert len({old, untouched, WORKSPACE}) == 3

    with ExitStack() as clients:
        focus("monitor", TARGET)
        for ws in (old, WORKSPACE):
            focus("workspace", ws)
            client = clients.enter_context(subprocess.Popen(["wev"], stdout=subprocess.DEVNULL))
            clients.callback(client.terminate)
            wait(f"private wev on {TARGET}:{ws}", lambda: any(c["pid"] == client.pid and c["mapped"]
                 and c["monitor"] == right["id"] and c["workspace"]["id"] == ws
                 for c in hypr("clients")), process=client)
        if prime_osd:
            output(binary, "osd", "brightness", "--monitor", TARGET, "--value", "33", "--timeout", "900")
            wait("brightness OSD", lambda: views()[TARGET] == "osd")
            wait("brightness OSD expired", lambda: views()[TARGET] == "compact")
        output(binary, "open", "--monitor", TARGET)
        wait("target dashboard", lambda: views().get(TARGET) == "dashboard")

        def dashboard_layer():
            levels = hypr("layers")[TARGET]["levels"]
            return next((layer for layers in levels.values() for layer in layers
                         if layer["namespace"] in ("mithshell", smoke["ISLAND"]) and layer.get("mapped", True)
                         and layer["h"] > 100), None)

        panel = wait("mapped target dashboard", dashboard_layer)
        x, y, w, h = (panel[k] for k in ("x", "y", "w", "h"))

        def dashboard(ws):
            focus("workspace", ws)
            wait(f"shell sees workspace {ws}", lambda: workspaces(status()["hyprland"]["monitors"])
                 .get(TARGET) == (ws, True))
            time.sleep(.35)  # The snapshot can precede presentation of its buffer.
            return capture("-g", f"{x},{y} {w}x{h}")

        bx, by = button_position(dashboard(old), dashboard(WORKSPACE), dashboard(old))
        point = (x + bx, y + by)
        assert right["x"] <= point[0] < right["x"] + right["width"] and 0 <= point[1] < right["height"], point
        extent = (right["x"] + right["width"], max(left["height"], right["height"]))
        focus("monitor", other)
        initial = {other: (untouched, True), TARGET: (old, False)}
        assert workspaces(hypr("monitors")) == initial, "wrong focus or workspace before tapping"
        wait("shell sees other output focused", lambda: workspaces(status()["hyprland"]["monitors"]) == initial)
        assert views() == {other: "compact", TARGET: "dashboard"}

        frames = []

        def osd_frame(monitor):
            # Use the mapped dashboard's extent on both top-centered islands;
            # only pixels that track the OSD kind or value count in check_pixels.
            start = monitor["x"] + (monitor["width"] - w) // 2
            return capture("-g", f"{start},{monitor['y']} {w}x{y + h}").tobytes()

        def sample_view():
            state = views()
            assert state[other] == "compact", f"tap feedback also appeared on {other}: {state}"
            if state[TARGET] == "osd":
                frames.append((osd_frame(right), osd_frame(left)))
            return state[TARGET]

        with subprocess.Popen([runtime / "pointer", *map(str, (*point, *extent))]) as tap:
            switched = {other: (untouched, False), TARGET: (WORKSPACE, True)}
            wait("tap switches only the target workspace", lambda: workspaces(hypr("monitors")) == switched)
            print(f"Tap at {point}: Hyprland focus {other}->{TARGET}; "
                  f"{TARGET} workspace {old}->{WORKSPACE}; {other} stayed on {untouched}.", flush=True)
            wait(f"tap-triggered OSD on {TARGET}", lambda: sample_view() == "osd", seconds=2)
            wait("tap OSD expires back to the dashboard", lambda: sample_view() == "dashboard")
            assert tap.wait(timeout=3) == 0, "native pointer failed"

        # Only now request explicit workspace OSDs, as paint references for
        # the saved frames. Vary kind and value independently.
        def reference(kind, value):
            output(binary, "osd", kind, "--monitor", TARGET, "--value", str(value), "--timeout", "5000")
            time.sleep(.45)
            return osd_frame(right)

        expected = reference("workspace", WORKSPACE)
        controls = {"value": reference("workspace", old), "kind": reference("brightness", WORKSPACE)}
        evidence = check_pixels(frames, expected, reference("workspace", WORKSPACE), controls)
        result = "DIAGNOSTIC (--prime-osd)" if prime_osd else "PASS"
        print(f"{result}: workspace {WORKSPACE} OSD painted only on {TARGET} ({evidence} pixels).")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--prime-osd", action="store_true",
                        help="diagnostic only: show and expire a brightness OSD first")
    parser.add_argument("binary", help="absolute path to the GTK or GPUI executable")
    args = parser.parse_args()
    if not __debug__:
        sys.exit("run without Python optimization: the workspace gate requires assertions")
    # Reuse the smoke runner's peer-checked compositor, sandbox and daemon teardown.
    main = smoke["main"]
    main.__globals__["offline_commands"] = partial(check, prime_osd=args.prime_osd)
    sys.argv[1:] = ["--offline-commands", args.binary]
    main()

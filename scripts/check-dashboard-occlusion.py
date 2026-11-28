#!/usr/bin/env python3
"""Require an interrupted hover to open over a fullscreen DP-1 client."""
import argparse
from contextlib import contextmanager
import io
import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import time

from PIL import Image

hover = runpy.run_path(str(Path(__file__).with_name("check-hover-rollout.py")))
native = hover["native"]
output, wait, require = (native[key] for key in ("output", "wait", "require"))


def probe(ctx, destination, repeats):
    log = ctx.runtime / "shell.log"
    os.environ.pop("WAYLAND_DEBUG", None)
    def point(y):
        output(ctx.pointer, "4800", str(300 + y), "5760", "2160", "move-only")

    def state():
        return ctx.status()["windows"]["DP-1"]

    def dispatch(action):
        require(output("hyprctl", "dispatch", action).strip() == b"ok", action)

    def dashboard_painted():
        # The dashboard cards reach this band; the hover CPU/RAM row does not.
        image = Image.open(io.BytesIO(output("grim", "-g", "4500,460 600x95", "-t", "ppm", "-")))
        return sum(g > 100 and r < 30 and b < 50 for r, g, b in image.get_flattened_data()) > 1000

    def overlay():
        levels = json.loads(output("hyprctl", "-j", "layers"))["DP-1"]["levels"]
        return any(item["namespace"] == "mithshell-island" for item in levels.get("3", []))

    report = []
    dispatch('hl.dsp.focus({monitor="DP-1"})')
    with native["running"](["wev"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as client:
        def window():
            return next((w for w in json.loads(output("hyprctl", "-j", "clients")) if w["pid"] == client.pid), None)

        witness = wait("DP-1 fullscreen witness", window)
        monitor = next(m["id"] for m in hover["monitors"]() if m["name"] == "DP-1")
        require(witness["monitor"] == monitor, "fullscreen witness mapped on the wrong output")
        dispatch(f'hl.dsp.focus({{window="address:{witness["address"]}"}})')
        prefix = log.read_bytes()
        connector = re.search(rb'wl_output#(\d+)\.name\("DP-1"\)', prefix)[1]
        role, surface = re.search(rb'get_layer_surface\(new id zwlr_layer_surface_v1#(\d+), '
                                  rb'wl_surface#(\d+), wl_output#' + connector + rb', \d+, "mithshell-island"', prefix).groups()
        for index in range(repeats):
            point(700)
            ctx.cli("close", "--monitor", "DP-1")
            wait("compact baseline", lambda: state()["height"] <= 40 and not state()["transition_active"])
            point(25)
            wait("hover animation", lambda: state()["transition_active"])
            dispatch("hl.dsp.window.fullscreen({})")
            wait("covering fullscreen client", lambda: window()["fullscreen"] > 0)
            require(not overlay(), "hover should still use the covered Top layer")
            # Try both a hot interruption and one where the logical hover timer has settled.
            time.sleep(.06 if index % 2 else .65)
            offset = log.stat().st_size
            start = time.monotonic()
            ctx.cli("open", "--monitor", "DP-1")
            try:
                wait("painted overlay dashboard", lambda: overlay() and dashboard_painted(), seconds=2)
            except RuntimeError:
                painted = False
            else:
                painted = True
            elapsed = time.monotonic() - start
            wire = log.read_bytes()[offset:]
            (destination / f"fullscreen-{index + 1}.wire").write_bytes(wire)
            layer = wire.find(b"zwlr_layer_surface_v1#" + role + b".set_layer(3)")
            keyboard = wire.find(b"zwlr_layer_surface_v1#" + role + b".set_keyboard_interactivity(1)", max(layer, 0))
            commit = wire.find(b"wl_surface#" + surface + b".commit()", max(keyboard, 0))
            previous = wire.rfind(b"wl_surface#" + surface + b".commit()", 0, max(layer, 0))
            independent = 0 <= layer < keyboard < commit and (
                not re.search(rb'wl_surface#' + surface + rb'\.(attach|set_input_region)\(',
                              wire[max(previous, 0):commit])
            )
            report.append({"painted_overlay": painted, "overlay_role_committed": 0 <= layer < keyboard < commit,
                           "independent_role_commit": independent,
                           "fullscreen_retained": window()["fullscreen"] > 0, "elapsed_ms": round(elapsed * 1000),
                           "view": state()["view"]})
            dispatch(f'hl.dsp.focus({{window="address:{witness["address"]}"}})')
            dispatch("hl.dsp.window.fullscreen({})")
            wait("fullscreen dismissed", lambda: window()["fullscreen"] == 0)
    (destination / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report))
    require(all(row["view"] == "dashboard" and row["painted_overlay"]
                and row["independent_role_commit"] and row["fullscreen_retained"]
                for row in report), "dashboard did not commit and paint over fullscreen")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--repeats", type=int, default=5)
    args = parser.parse_args()
    require(args.repeats > 0, "at least one fullscreen attempt is required")
    args.destination.mkdir(parents=True, exist_ok=True)

    @contextmanager
    def setup():
        with hover["second_output"](True, True, True, False, False):
            runtime = Path(os.environ["XDG_RUNTIME_DIR"])
            (runtime / "colors.css").write_text(".hardware-stat { background-color: #107a20; }\n")
            yield

    native["GATES"]["dashboard-occlusion"] = lambda ctx: probe(ctx, args.destination, args.repeats)
    native["inside"]("gpui", args.binary.resolve(strict=True), "dashboard-occlusion",
                     animations=True, desktop=setup, monitor="DP-1")

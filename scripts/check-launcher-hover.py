#!/usr/bin/env python3
"""After the launcher closes, the pill must settle by where the pointer is, not stay hovered."""
import argparse
import json
import os
from pathlib import Path
import runpy
import socket
import time
from contextlib import contextmanager

here = Path(__file__).resolve().parent
hover = runpy.run_path(str(here / "check-hover-rollout.py"))
native = hover["native"]
output, wait, require = (native[k] for k in ("output", "wait", "require"))
DP = "DP-1"


def probe(ctx, args):
    os.environ.pop("WAYLAND_DEBUG", None)
    out = next(m for m in hover["monitors"]() if m["name"] == DP)
    displays = hover["monitors"]()
    left, top = (min(m[p] for m in displays) for p in ("x", "y"))
    span = [max(m["x"] + m["width"] for m in displays) - left, max(m["y"] + m["height"] for m in displays) - top]
    w, h = out["width"], out["height"]

    def point(x, y):
        output(ctx.pointer, *map(str, (out["x"] + x - left, out["y"] + y - top, *span)), "move")

    def command(verb):
        request = {"version": 1, "command": {"command": verb, "monitor": {"named": DP}}}
        with socket.socket(socket.AF_UNIX) as stream, stream.makefile("rb") as response:
            stream.settimeout(5)
            stream.connect(os.environ["MITHSHELL_SOCKET"])
            stream.sendall(json.dumps(request).encode() + b"\n")
            require(json.loads(response.readline())["ok"], verb)

    def window():
        return ctx.status()["windows"][DP]

    report = {}
    # (name, pointer while the launcher is open, expected hover after close)
    for name, spot, expected in (("pointer-in-launcher", (w // 2, 500), False),
                                 ("pointer-on-pill", (w // 2, 22), True),
                                 ("pointer-away", (w // 2, h - 40), False)):
        point(w // 2, h - 40)
        time.sleep(.6)
        command("search")
        time.sleep(1.2)
        point(*spot)
        time.sleep(.5)
        during = window()
        command("close")
        time.sleep(1.5)
        report[name] = {"during": during, "after_close": window(), "expected_hover": expected}
        output("grim", "-o", DP, "-s", "1", args.destination / f"{name}.png")
    (args.destination / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    bad = {n: r["after_close"]["pointer_in_hover_region"] for n, r in report.items()
           if r["after_close"]["pointer_in_hover_region"] != r["expected_hover"]}
    require(not bad, f"hover mismatch after close: {bad}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--config", type=Path)
    args = parser.parse_args()
    args.destination.mkdir(parents=True, exist_ok=True)

    @contextmanager
    def setup():
        with hover["second_output"](True, False, True, False, False, width=1920, height=1080, hz=60):
            if args.config:
                native["configure_from_file"](Path(os.environ["XDG_RUNTIME_DIR"]) / "gate.toml", args.config)
            yield

    native["GATES"]["launcher-hover"] = lambda ctx: probe(ctx, args)
    native["inside"]("gpui", args.binary.resolve(), "launcher-hover", animations=True, desktop=setup, monitor=DP)

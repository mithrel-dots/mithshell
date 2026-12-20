#!/usr/bin/env python3
"""Capture interrupted dashboard toggles on a private offset second output."""
import argparse
import json
import os
import re
import runpy
from pathlib import Path
import subprocess
import time

import numpy as np
from PIL import Image

hover = runpy.run_path(str(Path(__file__).with_name("check-hover-rollout.py")))
native = hover["native"]
output, wait = native["output"], native["wait"]
parser = argparse.ArgumentParser()
parser.add_argument("backend", choices=("gtk", "gpui", "rune"))
parser.add_argument("binary", type=Path)
parser.add_argument("protocol", type=Path)
parser.add_argument("dest", type=Path)
parser.add_argument("--no-compositor-motion", action="store_true")
parser.add_argument("--observe-only", action="store_true")
parser.add_argument("--click", action="store_true")
args = parser.parse_args()
args.dest.mkdir(parents=True, exist_ok=True)


def second_header(image):
    changed = np.max(np.abs(image.astype(np.int16) - image[-1, 0]), axis=2) > 9
    widths = np.convolve(changed.sum(axis=1), [1, 1, 1], mode="valid") // 3
    # Below the first header's shoulder, a second header widens the silhouette.
    return any(widths[y] >= 100 and max(widths[3:y - 12]) >= 100
               and widths[y] - min(widths[y - 13:y - 6]) >= 24 for y in range(44, 145))


def exercise(ctx):
    os.environ.pop("WAYLAND_DEBUG", None)
    capture = hover["pixels"]["build_capture"](ctx.runtime, args.protocol)
    log = ctx.runtime / "shell.log"
    report = []

    def info():
        return ctx.status()["windows"]["DP-1"]

    def command(verb):
        ctx.cli(verb, "--monitor", "DP-1")

    def pointer(x, y, mode="move"):
        output(ctx.pointer, str(3840 + x), str(300 + y), "5760", "2160", mode)

    def toggle(verb):
        if args.click:
            pointer(960, 30, "tap")
        else:
            command(verb)

    for initial in ("close", "open"):
        for delay in (.045, .18, .34, .58):
            label = f"{initial}-{round(delay * 1000)}"
            command("open" if initial == "close" else "close")
            pointer(960, 30)
            time.sleep(.8)
            offset = log.stat().st_size
            raw = ctx.runtime / "reversal.raw"
            with raw.open("wb") as sink, subprocess.Popen(
                    [capture, "85", "460", "0", "1000", "640", "DP-1"], stdout=sink) as proc:
                wait("first reversal capture", lambda: raw.stat().st_size > 0, 5, proc)
                before = info()
                started = time.monotonic_ns()
                toggle(initial)
                first_view = info()["view"]
                time.sleep(max(0, delay - (time.monotonic_ns() - started) / 1e9))
                reversed_at = time.monotonic_ns()
                toggle("open" if initial == "close" else "close")
                assert proc.wait(timeout=10) == 0
            with log.open("rb") as trace:
                trace.seek(offset)
                wire = trace.read()
                (args.dest / f"{label}.wire").write_bytes(wire)
            frames = []
            double_headers = []
            with raw.open("rb") as f:
                while line := f.readline():
                    w, h, _, arrival = map(int, line.split())
                    raw_pixels = f.read(w * h * 4)
                    assert len(raw_pixels) == w * h * 4, "truncated screencopy"
                    image = np.frombuffer(raw_pixels, dtype=np.uint8).reshape(h, w, 4)[:, :, 2::-1]
                    if second_header(image):
                        double_headers.append(len(frames))
                    Image.fromarray(image).save(args.dest / f"{label}-{len(frames):02}.png")
                    frames.append(round((arrival - started) / 1e6, 2))
            assert len(frames) == 85
            raw.unlink()
            island_remounts = len(re.findall(rb'get_layer_surface\([^\n]*"mithshell-island"', wire))
            keyboard_enters = len(re.findall(rb'wl_keyboard#\d+\.enter\(', wire))
            keyboard_leaves = len(re.findall(rb'wl_keyboard#\d+\.leave\(', wire))
            report.append({"label": label, "reverse_ms": (reversed_at-started)/1e6, "frames_ms": frames,
                           "before": before, "first_view": first_view, "after": info(),
                           "island_remounts": island_remounts, "double_headers": double_headers,
                           "keyboard_enters": keyboard_enters, "keyboard_leaves": keyboard_leaves})
            pointer(960, 700)
    (args.dest / "report.json").write_text(json.dumps(report, indent=2))
    if not args.observe_only:
        for case in report:
            closing = case["label"].startswith("close-")
            first, last = ("compact", "dashboard") if closing else ("dashboard", "compact")
            assert case["first_view"] == first and case["after"]["view"] == last, case["label"]
            assert not case["island_remounts"], f"{case['label']} retired a painted island layer"
            assert not case["double_headers"], f"{case['label']} painted two headers"
            if args.backend != "gtk":
                assert case["keyboard_enters"] and case["keyboard_leaves"], case["label"]


def probe(ctx):
    try:
        exercise(ctx)
    finally:
        for name in ("shell.log", "hyprland.log"):
            (args.dest / name).write_bytes((ctx.runtime / name).read_bytes())


native["GATES"]["reversal"] = probe
native["inside"](args.backend, args.binary.resolve(strict=True), "reversal", animations=True, monitor="DP-1",
                 desktop=lambda: hover["second_output"](True, not args.no_compositor_motion, True, False, False))

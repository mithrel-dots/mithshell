#!/usr/bin/env python3
"""Check hover, dashboard open, and close for stale-size buffers in private Hyprland.

Run with scripts/run-outside-dismiss-hyprland.py --private-client, then
python3 scripts/check-layer-resize-pixels.py BACKEND BINARY SCREENCOPY_XML OUTPUT.
SCREENCOPY_XML is wlr-screencopy-unstable-v1.xml from wayland-protocols-wlr.
Use --check-close-pacing with optimized binaries to also check visible frame intervals.
"""
import argparse
import json
from pathlib import Path
import runpy
from statistics import median
import subprocess
import time

import numpy as np
from PIL import Image


HERE = Path(__file__).resolve().parent
native = runpy.run_path(str(HERE / "check-native-parity.py"))


def build_capture(runtime, protocol):
    header = runtime / "wlr-screencopy.h"
    source = runtime / "wlr-screencopy.c"
    capture = runtime / "capture"
    for mode, path in (("client-header", header), ("private-code", source)):
        subprocess.run(["wayland-scanner", mode, protocol, path], check=True)
    subprocess.run(["cc", "-O2", "-I", runtime, HERE / "test-rollout-screencopy.c",
                    source, "-lwayland-client", "-o", capture], check=True)
    return capture


def stretched_slab(image, changed):
    # A stale buffer expands its edge into many identical scanlines and
    # finishes at a square edge. Rounded panels and diffuse shadows do not.
    rows = np.flatnonzero(changed.any(axis=1))
    if not rows.size or rows[-1] < 115:
        return False
    bottom = int(rows[-1])
    top_row = np.flatnonzero(changed[bottom - 30])
    last_row = np.flatnonzero(changed[bottom - 1])
    if not top_row.size or not last_row.size:
        return False
    left, right = last_row[0] + 4, last_row[-1] - 3
    return (right - left > 75
            and abs(top_row[0] - last_row[0]) < 3
            and abs(top_row[-1] - last_row[-1]) < 3
            and bool(np.all(image[bottom - 29:bottom, left:right] == image[bottom - 1, left:right])))


def probe(ctx, protocol, destination, check_close_pacing):
    width, height = ctx.size
    center = width // 2
    native["output"]("hyprctl", "eval", "hl.config({misc={background_color=0xff526f85},"
                     "decoration={blur={enabled=false},shadow={enabled=false}}})")
    capture = build_capture(ctx.runtime, protocol)
    ctx.point(25, height // 2)
    time.sleep(.55)
    destination.mkdir(parents=True, exist_ok=True)
    steps = (
        ("hover", lambda: ctx.point(center, 29), "compact"),
        ("click-open", lambda: ctx.point(center, 29, click=True), "dashboard"),
        ("outside-close", lambda: ctx.point(center - 650, 220, click=True), "compact"),
        ("open", lambda: ctx.cli("open", "--monitor", ctx.monitor), "dashboard"),
        ("close", lambda: ctx.cli("close", "--monitor", ctx.monitor), "compact"),
    )
    report = {}
    close_changes = []
    for label, action, view in steps:
        if label == "open":
            ctx.point(25, height // 2)
        raw = ctx.runtime / "capture.bin"
        with raw.open("wb") as output, subprocess.Popen(
                [capture, "64", str(center - 700), "0", "1400", "850"], stdout=output) as process:
            # Start capture before sending input, including the first resize commit.
            native["wait"]("first output sample", lambda: raw.stat().st_size > 0, 5, process)
            start = time.monotonic_ns()
            action()
            native["require"](process.wait(timeout=10) == 0, "screencopy capture failed")
        samples = 0
        bad = []
        previous_shape = None
        with raw.open("rb") as source:
            while header := source.readline():
                w, h, stamp, arrival = map(int, header.split())
                pixels = source.read(w * h * 4)
                native["require"](len(pixels) == w * h * 4, "truncated screencopy frame")
                image = np.frombuffer(pixels, dtype=np.uint8).reshape((h, w, 4))[:, :, 2::-1]
                silhouette = np.max(np.abs(image.astype(np.int16) - image[-1, 0]), axis=2) > 4
                if stretched_slab(image, silhouette):
                    Image.fromarray(image).save(destination / f"{label}-{samples:02}.png")
                    bad.append(round((arrival - start) / 1e6, 2))
                if label == "close" and check_close_pacing:
                    # Compare the outer contour so text updates inside the
                    # island cannot count as animation frames.
                    shape = np.stack(
                        (silhouette.argmax(axis=1), silhouette[:, ::-1].argmax(axis=1))
                    ).tobytes()
                    if previous_shape is not None and shape != previous_shape and arrival >= start:
                        close_changes.append(stamp)
                    previous_shape = shape
                samples += 1
        native["require"](samples == 64, f"{label}: incomplete capture")
        window = ctx.status()["windows"][ctx.monitor]
        native["require"](window["view"] == view, f"{label}: expected {view}, got {window['view']}")
        native["require"](label != "hover" or window["height"] > 100, "hover did not expand the hardware panel")
        report[label] = {"samples": samples, "slab_ms_after_input": bad, "view": view}
    if check_close_pacing:
        intervals = [round((b - a) / 1e6, 3) for a, b in zip(close_changes, close_changes[1:])]
        nominal = 1000 / ctx.monitors()[ctx.monitor]["refreshRate"]
        report["close"].update(visible_change_intervals_ms=intervals, output_refresh_interval_ms=nominal)
    (destination / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    native["require"](not any(step["slab_ms_after_input"] for step in report.values()),
                      f"stale-size frame captured: {report}")
    if check_close_pacing:
        native["require"](len(intervals) >= 8 and median(intervals) < 1.5 * nominal,
                          f"closing did not follow the output cadence: {intervals}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", choices=("gtk", "gpui", "rune"))
    parser.add_argument("binary", type=Path)
    parser.add_argument("protocol", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--check-close-pacing", action="store_true", help="check optimized close cadence")
    args = parser.parse_args()
    native["GATES"]["layer-resize-pixels"] = lambda ctx: probe(
        ctx, args.protocol, args.destination, args.check_close_pacing)
    native["inside"](args.backend, args.binary.resolve(strict=True), "layer-resize-pixels", animations=True)

#!/usr/bin/env python3
"""Exercise native hover entry/exit on a second, offset output in private Hyprland.

Run via run-outside-dismiss-hyprland.py --private-client:
  python3 scripts/check-hover-rollout.py BACKEND BINARY SCREENCOPY_XML OUTPUT
"""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import runpy
import subprocess
import time

import numpy as np
from PIL import Image


HERE = Path(__file__).resolve().parent
native = runpy.run_path(str(HERE / "check-native-parity.py"))
pixels = runpy.run_path(str(HERE / "check-layer-resize-pixels.py"))
output, wait, require = (native[key] for key in ("output", "wait", "require"))
SECOND = "DP-1"


def monitors():
    return json.loads(output("hyprctl", "-j", "monitors"))


@contextmanager
def second_output(all_outputs, compositor_motion, native_damage, left_output, no_layer_animation,
                  *, width=1920, height=1080, hz=60):
    output("hyprctl", "output", "create", "headless", SECOND)
    origin = -1920 if left_output else 3840
    output("hyprctl", "eval",
           f'hl.monitor({{output="DP-1",mode="{width}x{height}@{hz}",position="{origin}x300",scale=1}});'
           'hl.config({misc={background_color=0xff526f85},'
           'decoration={blur={enabled=false},shadow={enabled=false}}})')
    if compositor_motion:
        output("hyprctl", "eval", "hl.config({animations={enabled=true}})")
    if native_damage:
        output("hyprctl", "eval", "hl.config({debug={vfr=true,damage_tracking=2}})")
    if no_layer_animation:
        output("hyprctl", "eval", 'hl.layer_rule({name="test-island-no-anim",'
               'match={namespace="mithshell-island"},no_anim=true})')
    wait("offset DP-1", lambda: any(m["name"] == SECOND
                                    and (m["x"], m["y"], m["scale"], m["width"], m["height"]) ==
                                    (origin, 300, 1, width, height)
                                    and abs(m["refreshRate"] - hz) < 1
                                    for m in monitors()))
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    native["configure"](runtime / "gate.toml", "*" if all_outputs else SECOND, 1)
    os.environ["WAYLAND_DEBUG"] = "client"
    try:
        yield
    finally:
        os.environ.pop("WAYLAND_DEBUG", None)


def measure(image):
    mask = np.max(np.abs(image.astype(np.int16) - image[-1, -1]), axis=2) > 4
    center = image.shape[1] // 2
    # Use the pill fill, rather than the shadow or cursor, to measure its width.
    dark = image[:, :, 0] < 48
    rows = np.flatnonzero(dark[:70, center - 36:center + 36].sum(axis=1) >= 64)
    coords = np.flatnonzero(dark[rows[0] + 13]) if rows.size else []
    width = int(coords[-1] - coords[0] + 1) if len(coords) else 0
    ys, xs = np.where(mask)
    extent = [int(xs.min()), int(ys.min()), int(xs.max()) + 1, int(ys.max()) + 1] if ys.size else None
    return {"pill_width": width, "paint_box": extent, "slab": bool(pixels["stretched_slab"](image, mask))}


def probe(ctx, protocol, destination, observe_only):
    destination.mkdir(parents=True, exist_ok=True)
    try:
        exercise(ctx, protocol, destination, observe_only)
    finally:
        (destination / "daemon.wire").write_bytes((ctx.runtime / "shell.log").read_bytes())
        (destination / "hyprland.log").write_bytes((ctx.runtime / "hyprland.log").read_bytes())


def exercise(ctx, protocol, destination, observe_only):
    os.environ.pop("WAYLAND_DEBUG", None)
    capture = pixels["build_capture"](ctx.runtime, protocol)
    displays = monitors()
    display, = [m for m in displays if m["name"] == SECOND]
    require(len(displays) == 2, displays)
    width, height = display["width"], display["height"]
    x, y = display["x"], display["y"]
    left, top = (min(m[p] for m in displays) for p in ("x", "y"))
    span = [max(m["x"] + m["width"] for m in displays) - left,
            max(m["y"] + m["height"] for m in displays) - top]
    clip = (0, 0, width, min(height, 650))
    log = ctx.runtime / "shell.log"
    report = {"output": display, "layout": displays, "clip": clip, "runs": []}

    def point(px, py):
        output(ctx.pointer, *map(str, (x + px - left, y + py - top, *span)), "move")

    def state():
        return {"window": ctx.status()["windows"][SECOND],
                "layers": json.loads(output("hyprctl", "-j", "layers"))}

    def step(label, action):
        raw = ctx.runtime / "hover-capture.bin"
        before = state()
        with raw.open("wb") as out, subprocess.Popen(
                [capture, "120", *map(str, clip), SECOND], stdout=out) as process:
            wait("first DP-1 capture", lambda: raw.stat().st_size > 0, 5, process)
            offset = log.stat().st_size
            start = time.monotonic_ns()
            action()
            require(process.wait(timeout=12) == 0, "DP-1 screencopy failed")
        after = state()
        with log.open("rb") as stream:
            stream.seek(offset)
            (destination / f"{label}.wire").write_bytes(stream.read())
        frames = []
        with raw.open("rb") as stream:
            while header := stream.readline():
                w, h, timestamp, arrival = map(int, header.split())
                buffer = stream.read(w * h * 4)
                require(len(buffer) == w * h * 4 and (w, h) == clip[2:], "bad DP-1 capture size")
                image = np.frombuffer(buffer, dtype=np.uint8).reshape((h, w, 4))[:, :, 2::-1]
                index = len(frames)
                record = {"index": index, "ms_after_input": round((arrival - start) / 1e6, 3), **measure(image)}
                frames.append(record)
                if observe_only or record["slab"] or index in (0, 119):
                    Image.fromarray(image).save(destination / f"{label}-{index:03}.png")
        raw.unlink()
        require(len(frames) == 120 and frames[-1]["ms_after_input"] >= 1500, "incomplete hover capture")
        return {"label": label, "before": before, "after": after, "frames": frames}

    point(width // 2, 300)
    require(not state()["window"]["pointer_in_hover_region"], "transparent compact backing receives hover")
    point(width // 2, height - 40)
    time.sleep(.45)
    for label, hover_y in (("center", 22), ("top-edge", 9)):
        entering = step(f"{label}-enter", lambda: point(width // 2, hover_y))
        leaving = step(f"{label}-leave", lambda: point(width // 2, height - 40))
        output("grim", "-o", SECOND, "-s", "1", destination / f"{label}-settled.png")
        report["runs"].extend([entering, leaving])
    (destination / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    if not observe_only:
        for r in report["runs"]:
            entering = r["label"].endswith("-enter")
            before, after = (r[key]["window"] for key in ("before", "after"))
            require(after["pointer_in_hover_region"] == entering
                    and (after["height"] > before["height"]) == entering, f"hover did not settle: {r['label']}")
            require(not any(f["slab"] for f in r["frames"]), f"stale-size frame: {r['label']}")
            if entering:
                widths = [f["pill_width"] for f in r["frames"]]
                require(min(widths) > 0 and all(b >= a - 2 for a, b in zip(widths, widths[1:])),
                        f"hover entry shrank: {widths}")
        for entering, leaving in zip(report["runs"][::2], report["runs"][1::2]):
            first = entering["frames"][0]["paint_box"]
            settled = leaving["frames"][-1]["paint_box"]
            require(first and settled and all(abs(a - b) <= 2 for a, b in zip(first, settled)),
                    f"paint survived hover collapse: {first} -> {settled}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", choices=("gtk", "gpui", "rune"))
    parser.add_argument("binary", type=Path)
    parser.add_argument("protocol", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--observe-only", action="store_true", help="save all frames without pixel assertions")
    parser.add_argument("--all-outputs", action=argparse.BooleanOptionalAction, default=True)
    parser.add_argument("--compositor-motion", action=argparse.BooleanOptionalAction, default=True)
    parser.add_argument("--native-damage", action="store_true")
    parser.add_argument("--no-layer-animation", action="store_true")
    parser.add_argument("--left-output", action="store_true")
    args = parser.parse_args()
    native["GATES"]["hover-rollout"] = lambda ctx: probe(ctx, args.protocol, args.destination, args.observe_only)
    native["inside"](args.backend, args.binary.resolve(strict=True), "hover-rollout", animations=True,
                     desktop=lambda: second_output(args.all_outputs, args.compositor_motion, args.native_damage,
                                                   args.left_output, args.no_layer_animation),
                     monitor=SECOND)

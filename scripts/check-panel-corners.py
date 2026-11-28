#!/usr/bin/env python3
"""Check that a scrolled dashboard cannot paint through rounded panel corners."""
import argparse
from contextlib import contextmanager
import io
import json
import os
from pathlib import Path
import runpy

import numpy as np
from PIL import Image

hover = runpy.run_path(str(Path(__file__).with_name("check-hover-rollout.py")))
native = hover["native"]
output, wait, require = (native[key] for key in ("output", "wait", "require"))


def pixels(image):
    red, green, blue = image.astype(np.int16).transpose(2, 0, 1)
    panel = (red > 145) & (green < 75) & (blue > 60) & (blue < 125)
    header = (red > 190) & (green > 160) & (blue < 115)
    y, x = np.nonzero((green > 130) & (red < 50) & (blue < 85))
    py, px = np.nonzero(panel)
    hy = np.flatnonzero(header.sum(axis=1) > 100)
    require(px.size and hy.size, "missing painted panel or header reference")
    left, right = int(px.min()), int(px.max()) + 1
    top, bottom = (int(hy[0]) + int(hy[-1]) + 1) / 2, int(py.max()) + 1
    require(min(right - left, bottom - top) >= 360, "fixture clipped the 180 px radius")
    # Fit the known CSS radius to the panel's painted bounding box. The top
    # of the panel starts halfway down the independently painted header.
    radius = 180
    dx = np.maximum(0, np.maximum(left + radius - x - .5, x + .5 - (right - radius)))
    dy = np.maximum(0, np.maximum(top + radius - y - .5, y + .5 - (bottom - radius)))
    spill = dx * dx + dy * dy > radius * radius
    upper = y < (top + bottom) / 2
    left_half = x < (left + right) / 2
    return {
        "outside": int(spill.sum()),
        "corners": [int((spill & edge & side).sum()) for edge in (upper, ~upper)
                    for side in (left_half, ~left_half)],
        "card_top": int(y.min()) if y.size else None,
        "panel_width": right - left,
    }


def probe(ctx, args):
    os.environ.pop("WAYLAND_DEBUG", None)
    capture = hover["pixels"]["build_capture"](ctx.runtime, args.protocol)
    dest = args.destination
    def point(y, mode, x=960):
        output(ctx.pointer, str(3840 + x), str(300 + y), "5760", "2160", mode)

    def screenshot():
        return np.asarray(Image.open(io.BytesIO(
            output("grim", "-g", "4300,300 1000x925", "-t", "ppm", "-"))).convert("RGB"))

    def record(name, action, samples):
        raw = ctx.runtime / "corners.raw"
        with raw.open("wb") as sink, native["running"](
                [capture, str(samples), "460", "0", "1000", "925", "DP-1"], stdout=sink) as client:
            wait("first corner capture", lambda: raw.stat().st_size > 0)
            action()
            require(client.wait(timeout=8) == 0, "corner capture failed")
        result = []
        with raw.open("rb") as data:
            while line := data.readline():
                w, h, _, _ = map(int, line.split())
                image = np.frombuffer(data.read(w * h * 4), dtype=np.uint8).reshape(h, w, 4)[:, :, 2::-1]
                result.append(pixels(image))
                if result[-1]["outside"] or len(result) in (1, samples // 2, samples):
                    Image.fromarray(image).save(dest / f"{name}-{len(result):02}.png")
        raw.unlink()
        require(len(result) == samples, "incomplete corner capture")
        return result

    point(160, "move-only")
    ctx.cli("open", "--monitor", "DP-1")
    wait("settled tall dashboard", lambda: (state := ctx.status()["windows"]["DP-1"])["view"] == "dashboard"
         and state["height"] > 750 and not state["transition_active"])
    before = record("before-scroll", lambda: None, 1)[0]
    for _ in range(10):
        point(220, "wheel-down", x=830)
    wait("hardware row moved after native wheel input", lambda:
         (top := pixels(screenshot())["card_top"]) is not None and top < before["card_top"] - 20)
    settled = record("scrolled", lambda: None, 1)[0]
    closing = record("closing", lambda: point(30, "tap"), 57)
    report = {"before": before, "settled": settled, "closing": closing}
    (dest / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    require(settled["card_top"] < before["card_top"] - 20, "fixture did not retain the hardware scroll")
    require(len({row["panel_width"] for row in closing if row["card_top"] is not None}) > 8,
            "fixture missed the painted panel transition")
    require(args.observe_only or not any(row["outside"] for row in [settled, *closing]),
            "scrolled content painted outside the rounded silhouette")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("protocol", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--observe-only", action="store_true")
    args = parser.parse_args()
    args.destination.mkdir(parents=True, exist_ok=True)

    @contextmanager
    def setup():
        with hover["second_output"](True, True, True, False, False):
            runtime = Path(os.environ["XDG_RUNTIME_DIR"])
            (runtime / "colors.css").write_text(
                ".compact-pill { background: #e8c34c; border-color: #e8c34c; box-shadow: none; }\n"
                ".island-panel-viewport { border-radius: 180px; background: #b9325f; border-color: #b9325f; }\n"
                ".hardware-stat { min-height: 1080px; background: #18df43; }\n")
            yield

    native["GATES"]["panel-corners"] = lambda ctx: probe(ctx, args)
    native["inside"]("gpui", args.binary.resolve(strict=True), "panel-corners",
                     animations=True, desktop=setup, monitor="DP-1")

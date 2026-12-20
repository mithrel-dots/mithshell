#!/usr/bin/env python3
"""Capture the compact/dashboard rollout in the private Hyprland fixture."""

import argparse
import json
from pathlib import Path
import runpy
import time

import numpy as np
from PIL import Image

native = runpy.run_path(str(Path(__file__).with_name("check-native-parity.py")))


def measure(image):
    """Locate the dark pill and sample the desktop just outside both shapes."""
    center = image.shape[1] // 2
    backdrop = image[-1, 0]
    changed = np.max(np.abs(image - backdrop), axis=2) > 3
    rows = np.flatnonzero(np.min(image[:70, center - 36:center + 36, 0], axis=1) < 45)
    if not rows.size:
        return {"pill_width": 0}
    top = int(rows[0])
    pill = np.flatnonzero(image[top + 14, :, 0] < 45)
    if not pill.size:
        return {"pill_width": 0}
    left, right = int(pill[0]), int(pill[-1])
    bottom = int(np.flatnonzero(changed[:, center])[-1])
    return {
        "pill_width": right - left + 1,
        "paint_height": bottom - top + 1,
        # At scale 1 the panel is inset 22 px from the pill, with 30 px
        # bottom radii. These points fall beyond the arc but inside its box.
        "corner_pixels": int(changed[bottom - 5:bottom - 1, right - 29:right - 24].sum()
                             + changed[bottom - 5:bottom - 1, left + 24:left + 29].sum()),
        "shadow_pixels": int(changed[top + 8:top + 25, left - 12:left - 3].sum()
                             + changed[top + 8:top + 25, right + 4:right + 13].sum()),
        "pill_corner_shadow_pixels": int(changed[top:top + 2, left:left + 4].sum()
                                         + changed[top:top + 2, right - 3:right + 1].sum()),
    }


def probe(ctx, destination, expect_clean, no_pill_shadow):
    width, height = ctx.size
    native["output"]("hyprctl", "eval", "hl.config({misc={background_color=0xff526f85}})")
    ctx.point(25, height // 2)
    if no_pill_shadow:
        ctx.config.with_name("colors.css").write_text(".compact-pill { box-shadow: none; }\n")
        ctx.cli("reload")
    # Warm the dashboard before sampling so first-use rendering does not
    # consume most of the opening transition on debug builds.
    for command in ("open", "close"):
        ctx.cli(command, "--monitor", ctx.monitor)
        time.sleep(.65)
    crop = (width // 2 - 470, 0, 940, 700)
    destination.mkdir(parents=True, exist_ok=True)

    def snapshot(label):
        image = native["frame"](crop)
        Image.fromarray(image.astype("uint8")).save(destination / f"{label}.png")
        return measure(image)

    def state():
        return {"layers": native["mapped_layers"](ctx.island), "window": ctx.status()["windows"][ctx.monitor]}

    report = {"compact": {**state(), "pixels": snapshot("compact")}}
    for command in ("open", "close"):
        start = time.monotonic()
        ctx.cli(command, "--monitor", ctx.monitor)
        frames = []
        for _ in range(12):
            image = native["frame"](crop)
            frames.append((image, round((time.monotonic() - start) * 1000),
                           native["mapped_layers"](ctx.island)))
        samples = []
        for index, (image, elapsed, layers) in enumerate(frames):
            Image.fromarray(image.astype("uint8")).save(destination / f"{command}-{index:02}.png")
            samples.append({"capture_end_ms": elapsed, "layers": layers, **measure(image)})
        time.sleep(.5)
        report[command] = {**state(), "pixels": snapshot(f"{command}-settled"), "frames": samples}
    (destination / "state.json").write_text(json.dumps(report, indent=2) + "\n")

    if expect_clean:
        require = native["require"]
        expanded = report["open"]["pixels"]
        require(all(0 < report[stage]["pixels"]["paint_height"] < 50 for stage in ("compact", "close")),
                "expected a settled compact pill before and after the rollout")
        require(expanded["paint_height"] > 100 and expanded["corner_pixels"] == 0,
                "expected rounded settled dashboard")
        for command in ("open", "close"):
            moving = [f for f in report[command]["frames"]
                      if f.get("paint_height", 0) > 100 and f["pill_width"] < expanded["pill_width"] - 8]
            require(moving, f"did not capture dashboard mid-{command}")
            require(not any(f["corner_pixels"] for f in moving), f"square corners mid-{command}")
            require(not any(f["shadow_pixels"] or f["pill_corner_shadow_pixels"] for f in moving),
                    f"exterior shadow mid-{command}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", choices=("gtk", "gpui", "rune"))
    parser.add_argument("binary", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--expect-clean", action="store_true", help="check scale-1 geometry of the native shells")
    parser.add_argument("--no-pill-shadow", action="store_true", help="disable pill shadow as a control")
    args = parser.parse_args()
    native["GATES"]["squares"] = lambda ctx: probe(ctx, args.destination, args.expect_clean, args.no_pill_shadow)
    native["inside"](args.backend, args.binary.resolve(), "squares", animations=True)

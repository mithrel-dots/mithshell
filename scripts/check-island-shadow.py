#!/usr/bin/env python3
"""Measure island shadow alpha on private, offset DP-1."""
import argparse
from contextlib import contextmanager
import io
import json
import os
from pathlib import Path
import runpy
import subprocess
import time

import numpy as np
from PIL import Image

hover = runpy.run_path(str(Path(__file__).with_name("check-hover-rollout.py")))
native = hover["native"]
output, wait, require = (native[key] for key in ("output", "wait", "require"))
RED = (192, 119, 109)


def hard_edges(alpha):
    found = []
    for axis, pixels in enumerate((alpha, alpha.T)):
        for index in range(2, len(pixels) - 1):
            for outer, inner, next_inner in ((index - 1, index, index + 1), (index, index - 1, index - 2)):
                edge = (pixels[outer] <= 1) & (pixels[inner] >= 3) & (pixels[inner] <= 85) & (pixels[next_inner] <= 100)
                changes = np.flatnonzero(np.diff(np.r_[False, edge, False]))
                if changes.size:
                    length = int((changes[1::2] - changes[::2]).max())
                    if length >= 16 or (edge.sum() >= 18 and changes[-1] - changes[0] > 40):
                        found.append([axis, index, length])
    return found


def probe(ctx, args):
    os.environ.pop("WAYLAND_DEBUG", None)
    capture = hover["pixels"]["build_capture"](ctx.runtime, args.protocol)
    report = {}

    def wallpaper(rgb):
        color = "".join(f"{value:02x}" for value in rgb)
        output("hyprctl", "eval", f"hl.config({{misc={{background_color=0xff{color}}}}})")

    def point(y):
        output(ctx.pointer, "4800", str(300 + y), "5760", "2160", "move-only")

    def cmd(*args):
        ctx.cli(*args, "--monitor", "DP-1")

    def screenshot():
        return Image.open(io.BytesIO(output("grim", "-g", "4300,300 1000x930", "-t", "ppm", "-"))).convert("RGB")

    def settle(action):
        point(700)
        cmd("close")
        action()
        time.sleep(.7)

    states = {
        "compact": lambda: None, "hover": lambda: point(25), "dashboard": lambda: cmd("open"),
        "weather": lambda: cmd("weather"),
        **{kind: (lambda kind=kind: cmd("osd", kind, "--value", "41", "--timeout", "3000"))
           for kind in ("volume", "brightness", "workspace")},
        "notification": lambda: output("notify-send", "-t", "3000", "Shadow witness"),
    }
    for name, action in states.items():
        settle(action)
        state = ctx.status()["windows"]["DP-1"]
        expected = "osd" if name in ("volume", "brightness", "workspace") else "compact" if name == "hover" else name
        require(state["view"] == expected and (name != "hover" or state["height"] > 100),
                f"wrong settled view for {name}: {state['view']}")
        images = []
        for color in (RED, (0, 0, 0), (255, 255, 255)):
            wallpaper(color)
            time.sleep(.1)
            image = screenshot()
            require(image.getpixel((0, 929)) == color, f"wallpaper did not change: {color}")
            images.append(image)
        images[0].save(args.destination / f"{name}-red.png")
        dark, light = (np.asarray(image, dtype=np.int16) for image in images[1:])
        alpha = np.clip(255 - np.median(light - dark, axis=2), 0, 255).astype(np.uint8)
        Image.fromarray(alpha).save(args.destination / f"{name}-alpha.png")
        report[name] = hard_edges(alpha)
        if alpha[:, :8].max() > 1 or alpha[:, -8:].max() > 1 or alpha[-8:, :].max() > 1:
            report[name].append("nontransparent backing outside the shadow")
    time.sleep(3)
    wallpaper(RED)
    settle(lambda: point(25))
    for verb in ("open", "close"):
        raw = ctx.runtime / "shadow-roll.raw"
        with raw.open("wb") as sink, subprocess.Popen(
                [capture, "57", "460", "0", "1000", "600", "DP-1"], stdout=sink) as process:
            wait("shadow frame", lambda: raw.stat().st_size > 0, 5, process)
            cmd(verb)
            require(process.wait(timeout=8) == 0, "shadow capture failed")
        edges = []
        with raw.open("rb") as data:
            index = 0
            while line := data.readline():
                w, h, _, _ = map(int, line.split())
                rgb = np.frombuffer(data.read(w * h * 4), dtype=np.uint8).reshape(h, w, 4)[:, :, 2::-1]
                # Only neutral attenuation of the red wallpaper counts as shadow.
                ratio = rgb / np.array(RED)
                alpha = np.where(np.ptp(ratio, axis=2) < .018, np.maximum(0, 255 * (1 - ratio.mean(axis=2))), 255)
                if lines := hard_edges(alpha):
                    edges.append([index, lines])
                index += 1
        require(index == 57, "incomplete shadow capture")
        raw.unlink()
        report[verb] = edges
    (args.destination / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    failed = [name for name, edges in report.items() if edges]
    print(f"{args.backend}: hard shadow edges in {failed}")
    require(args.observe_only or not failed, "straight-edged shadow discontinuity")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", choices=("gtk", "gpui", "rune"))
    parser.add_argument("binary", type=Path)
    parser.add_argument("protocol", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--observe-only", action="store_true")
    parser.add_argument("--config", type=Path, help="copy a shell config into the private fixture")
    args = parser.parse_args()
    args.destination.mkdir(parents=True, exist_ok=True)

    @contextmanager
    def setup():
        with hover["second_output"](True, True, True, False, False):
            config = Path(os.environ["XDG_RUNTIME_DIR"]) / "gate.toml"
            if args.config:
                native["configure_from_file"](config, args.config)
            else:
                config.write_text(config.read_text() + '\n[notifications]\nposition="pill"\n')
            yield

    native["GATES"]["shadow"] = lambda ctx: probe(ctx, args)
    native["inside"](args.backend, args.binary.resolve(strict=True), "shadow",
                     animations=True, desktop=setup, monitor="DP-1")

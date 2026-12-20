#!/usr/bin/env python3
"""Check dynamic colors.css on a private compositor and activation-free bus.

Run via run-outside-dismiss-hyprland.py --private-client, passing
`python3 scripts/check-css-dynamic.py BACKEND /absolute/path/to/mithshell`.
"""
import argparse
import json
from pathlib import Path
import runpy

import numpy as np

suite = runpy.run_path(str(Path(__file__).with_name("check-native-parity.py")))


def bounds(image, color):
    ys, xs = np.where(np.max(np.abs(image - list(bytes.fromhex(color))), axis=2) <= 3)
    if len(xs) >= 12:
        return int(xs.min()), int(ys.min()), int(xs.max()), int(ys.max())


def exercise(ctx):
    wait = suite["wait"]
    user = ctx.config.with_name("colors.css")

    def capture():
        layer = wait("island", lambda: dict(suite["mapped_layers"](ctx.island)).get(ctx.monitor))
        return suite["frame"]([layer[k] for k in ("x", "y", "w", "h")]), layer

    def paint(css, marker):
        user.write_text(css + f"\n.compact-clock {{ background: #{marker}; }}\n")
        ctx.cli("reload")
        return wait("clock reload marker", lambda:
                    (image,) if bounds(image := capture()[0], marker) else None)[0]

    # Gtk.CssProvider's default scheme evaluates as light even when the shell
    # uses a dark Material palette. The dark rule is last to catch unconditional evaluation.
    media_css = """@media (prefers-color-scheme: light) {
        .compact-battery { background: #da2965; }
    }
    @media (prefers-color-scheme: dark) {
        .compact-battery { background: #23b7ad; }
    }"""
    modes = {}
    for mode, marker in [("light", "357890"), ("dark", "ad512a")]:
        ctx.cli("theme", "mode", mode, "--persist")
        wait(f"active {mode} palette", lambda: ctx.status()["palette"]["mode"] == mode)
        media = paint(media_css, marker)
        modes[mode] = bool(bounds(media, "da2965")) and not bounds(media, "23b7ad")
    adjacent = paint(".compact-content > box + label.compact-battery { background: #db7a22; }",
                     "9c5b19")
    sibling = paint(".compact-content > box ~ box ~ label.compact-battery { background: #25c985; }",
                    "7254d8")
    corners = {}
    for radius, marker in [(0, "025bb4"), (9, "a91565")]:
        color = "3d82b9"
        paint(f".compact-pill {{ border-radius: {radius}px; background: #{color}; "
              f"border-color: #{color}; box-shadow: none; }}", marker)
        def corner():
            image, _ = capture()
            box = bounds(image, color)
            if box:
                x, y, _, _ = box
                row = image[y + 1, x:x + 20]
                matching = np.flatnonzero(np.max(np.abs(row - list(bytes.fromhex(color))), axis=1) <= 3)
                if matching.size:
                    return (int(matching[0]),)
        corners[radius], = wait(f"compact pill corner with {radius}px CSS radius", corner)
    transition = """
        button.workspace-button.active {
            background-color: #e02864;
            transition: background-color 1200ms linear;
        }
        button.workspace-button.active:hover { background-color: #20d064; }
    """
    paint(transition, "127d9a")
    ctx.point(5, ctx.size[1] // 2)
    ctx.cli("open", "--monitor", ctx.monitor)
    previous = None

    def settled_button():
        nonlocal previous
        image, layer = capture()
        box = bounds(image, "e02864")
        current = box, layer
        stable = box and current == previous
        previous = current
        return current if stable else None

    box, layer = wait("settled unhovered workspace button", settled_button)
    x = layer["x"] + (box[0] + box[2]) // 2
    y = layer["y"] + (box[1] + box[3]) // 2
    region = [x - 8, y - 5, 16, 10]

    def sample():
        image = suite["frame"](region)
        colors, counts = np.unique(image.reshape(-1, 3), axis=0, return_counts=True)
        r, g, b = map(int, colors[counts.argmax()])
        # A solid patch near the RGB line segment, well away from both endpoints.
        if counts.max() >= 30 and 65 < r < 195 and abs(r + g - 264) <= 10 and abs(b - 100) <= 5:
            return [r, g, b]

    def hover(entered, target):
        # Leave the button without leaving the dashboard (which can dismiss it).
        ctx.point(x, y if entered else y + 32)
        try:
            middle = wait(f"intermediate {'enter' if entered else 'leave'}", sample, seconds=1.4)
        except RuntimeError:
            middle = None
        wait(f"settled #{target}", lambda: bounds(suite["frame"](region), target))
        return middle

    entered = hover(True, "20d064")
    left = hover(False, "e02864")
    return {
        "light_media": all(modes.values()),
        "light_media_by_palette": modes,
        "adjacent_sibling": bool(bounds(adjacent, "db7a22")),
        "general_sibling": bool(bounds(sibling, "25c985")),
        "hover_transition": bool(entered and left),
        "custom_pill_radius": corners[0] <= 1 and 3 <= corners[9] <= 6,
        "corner_insets_px": corners,
        "enter_rgb": entered,
        "leave_rgb": left,
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", choices=("gtk", "gpui", "rune"))
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    suite["GATES"]["css-dynamic"] = exercise
    evidence = suite["inside"](args.backend, args.binary.resolve(strict=True), "css-dynamic",
                               animations=True)
    ok = all(evidence[case] for case in
             ("light_media", "adjacent_sibling", "general_sibling", "hover_transition", "custom_pill_radius"))
    print(json.dumps({"backend": args.backend, "ok": ok, **evidence}), flush=True)
    raise SystemExit(int(not ok))

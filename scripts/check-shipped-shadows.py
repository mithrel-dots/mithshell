#!/usr/bin/env python3
"""Compare shipped box shadows with box-shadow:none in private native pixels.

    python3 scripts/run-outside-dismiss-hyprland.py --private-client \
        python3 scripts/check-shipped-shadows.py gtk /absolute/path/to/mithshell

Use rune for the candidate. Both binaries use the same pixel checks.
"""
import argparse
import json
from pathlib import Path
import runpy
import time

import numpy as np

suite = runpy.run_path(str(Path(__file__).with_name("check-native-parity.py")))
require, wait = suite["require"], suite["wait"]
DESKTOP = (48, 54, 69)
ANCHOR = (119, 46, 101)


def exercise(ctx):
    user = ctx.config.with_name("colors.css")
    with ctx.config.open("a") as config:
        config.write('\n[notifications]\nposition="bottom-right"\ntimeout_ms=30000\n')
    # Color identifies the sampled element without changing its radius,
    # padding, border or shadow. No user declaration is needed for the shadow.
    marker = f".compact-pill, .notification-toast {{ background-color: rgb{ANCHOR}; }}\n"
    w, h = ctx.size
    ctx.point(25, h // 2)

    def region(kind):
        if kind != "toast":
            return (w // 2 - 500, 0, 1000, 240 if kind == "compact" else 350)
        return (w - 900, h - 260, 900, 260)

    boxes = {}

    def capture(kind):
        frame = suite["frame"](region(kind))
        namespace = "mithshell-notifications" if kind == "toast" else ctx.island
        layer = dict(suite["mapped_layers"](namespace)).get(ctx.monitor)
        if not layer:
            return
        if kind in boxes:
            box = boxes[kind]
        else:
            ys, xs = np.where(np.all(frame == ANCHOR, axis=2))
            if xs.size <= 500:
                return
            box = int(xs.min()), int(ys.min()), int(xs.max()) + 1, int(ys.max()) + 1
        return frame, box, tuple(layer[k] for k in ("x", "y", "w", "h"))

    def settled(kind):
        previous = None
        start = time.monotonic()

        def painted():
            nonlocal previous
            current = capture(kind)
            if current is None:
                return
            stable = previous == current[1:]
            previous = current[1:]
            # GTK's shipped CSS has a 150 ms pill shadow transition.
            if stable and time.monotonic() - start >= .23:
                return current

        return wait(f"settled {kind} paint", painted)

    def view():
        return ctx.status()["windows"][ctx.monitor]["view"]

    def notice():
        response = suite["output"](
            "gdbus", "call", "--session", "--dest", "org.freedesktop.Notifications",
            "--object-path", "/org/freedesktop/Notifications", "--method",
            "org.freedesktop.Notifications.Notify", "Shadow fixture", "0", "",
            "Shadow fixture", "", "[]", "{}", "30000",
        ).decode()
        return response.split("uint32 ")[1].split(",")[0]

    def phase(css):
        if css:
            user.write_text(css)
        else:
            user.unlink(missing_ok=True)
        ctx.cli("reload")
        ctx.cli("close", "--monitor", ctx.monitor)
        wait("compact view", lambda: view() == "compact")
        compact = settled("compact")
        ctx.cli("open", "--monitor", ctx.monitor)
        wait("dashboard view", lambda: view() == "dashboard")
        expanded = settled("expanded")
        ctx.point(w // 2 - 480, 150, click=True)
        wait("outside click dismisses dashboard", lambda: view() == "compact")
        ctx.point(25, h // 2)
        ident = notice()
        toast = settled("toast")
        suite["output"]("gdbus", "call", "--session", "--dest", "org.freedesktop.Notifications",
                        "--object-path", "/org/freedesktop/Notifications", "--method",
                        "org.freedesktop.Notifications.CloseNotification", ident)
        wait("closed corner toast", lambda: not dict(suite["mapped_layers"]("mithshell-notifications")).get(ctx.monitor))
        return dict(zip(("compact", "expanded", "toast"), (compact, expanded, toast)))

    cleared = ".island-surface, .compact-pill, .notification-toast { box-shadow:none; }\n"
    calibration = phase(marker + cleared)
    boxes.update({kind: data[1] for kind, data in calibration.items()})
    baseline, bare, restored = phase(""), phase(cleared), phase("")
    evidence = {}
    for kind, (reference, box, layer) in bare.items():
        before, _, before_layer = baseline[kind]
        after, _, after_layer = restored[kind]
        # Ignore changing content; count repeatable A/B/A differences near
        # the edge, on an otherwise flat desktop or control fill.
        x0, y0, x1, y1 = box
        ys, xs = np.indices(reference.shape[:2])
        edge = (xs >= x0 - 32) & (xs < x1 + 32) & (ys >= y0 - 32) & (ys < y1 + 32)
        repeat = (np.max(np.abs(before - after), axis=2) <= 1) & edge
        dark = np.all(reference == DESKTOP, axis=2) & (before[:, :, 0] <= reference[:, :, 0] - 2)
        inner_edge = (xs - x0 < 20) | (x1 - xs <= 20) | (ys - y0 < 6) | (y1 - ys <= 6)
        fill = reference[y0 + 3, (x0 + x1) // 2]
        light = (np.max(np.abs(reference - fill), axis=2) <= 1) & (before[:, :, 0] >= reference[:, :, 0] + 2)
        light &= inner_edge
        dark = repeat & dark
        y, x = np.where(dark)
        evidence[kind] = {"calibrated_fill_box": box, "layer": layer,
                          "same_layer_geometry": layer == before_layer == after_layer,
                          "exterior_dark_box": [int(x.min()), int(y.min()), int(x.max()), int(y.max())] if x.size else None,
                          "exterior_dark_px": int(dark.sum()),
                          "inset_light_px": int((repeat & light).sum())}
    return evidence


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", choices=("gtk", "gpui", "rune"))
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    suite["GATES"]["shadows"] = exercise
    result = suite["inside"](args.backend, args.binary.resolve(strict=True), "shadows")
    okay = all(case["same_layer_geometry"] and case["inset_light_px"] >= 12 for case in result.values())
    okay &= all(result[kind]["exterior_dark_px"] >= 20 for kind in ("compact", "toast"))
    okay &= result["expanded"]["exterior_dark_px"] < 12
    print(json.dumps({"backend": args.backend, "ok": okay, **result}), flush=True)
    raise SystemExit(int(not okay))

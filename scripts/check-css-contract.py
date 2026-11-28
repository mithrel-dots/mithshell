#!/usr/bin/env python3
"""Real colors.css on the GTK or GPUI binary, in the existing private sandbox:

    python3 scripts/run-outside-dismiss-hyprland.py --private-client \
        python3 scripts/check-css-contract.py gtk /absolute/path/to/mithshell

Use gpui for the candidate. JSON reports each observation even on a mismatch.
"""
import argparse
import json
from pathlib import Path
import runpy

import numpy as np

suite = runpy.run_path(str(Path(__file__).with_name("check-native-parity.py")))


def mask(image, hex_color):
    rgb = list(bytes.fromhex(hex_color))
    return np.max(np.abs(image - rgb), axis=2) <= 3


def bounds(image, color):
    ys, xs = np.where(mask(image, color))
    if len(xs) >= 12:
        return int(xs.min()), int(ys.min()), int(xs.max()), int(ys.max())


def exercise(ctx):
    user = ctx.config.with_name("colors.css")
    parts = user.parent / "parts"
    parts.mkdir()
    ink = parts / "ink.css"
    ink.write_text("@define-color ink #da2965;\n")
    (parts / "clock.css").write_text('@import url("ink.css");\n.compact-clock { background: @ink; }\n')

    def capture():
        layer = suite["wait"]("remapped island", lambda: dict(suite["mapped_layers"](ctx.island)).get(ctx.monitor))
        return suite["frame"]([layer[k] for k in ("x", "y", "w", "h")]), layer

    def paint(css, marker):
        # The independent battery chip acknowledges *this* reload on the same surface.
        user.write_text(css + f"\n.compact-battery {{ background: #{marker}; }}\n")
        ctx.cli("reload")
        return suite["wait"]("battery reload marker #" + marker, lambda:
                             (frame,) if bounds(frame := capture()[0], marker) else None)[0]

    def color_present(color):
        return bool(bounds(capture()[0], color))

    result = {}
    frame = paint('@import "parts/clock.css";', "9c5b19")
    result["entry_relative_import"] = bool(bounds(frame, "da2965"))
    # The first import names a file inside bwrap; its own relative import
    # must use the directory of clock.css, not the config or working directory.
    frame = paint(f'@import "{(parts / "clock.css").as_uri()}";', "357890")
    result["file_uri_and_nested_relative_import"] = bool(bounds(frame, "da2965"))
    ink.write_text("@define-color ink #28bb72;\n")
    ctx.cli("reload")  # Only the transitive import changed.
    if result["file_uri_and_nested_relative_import"]:
        suite["wait"]("edited import repaints the clock", lambda: color_present("28bb72"))
    frame, _ = capture()
    result["transitive_import_edit"] = bool(bounds(frame, "28bb72")) and not bounds(frame, "da2965")

    css = """.compact-clock { min-width: 76px; color: transparent; background: #294869;
        background-image: linear-gradient(to right, #fa3149 20%, #17d1c3 80%);
        box-shadow: -5px 0 0 0 #b4e719; }"""
    frame = paint(css, "a935d1")
    a, b, shadow = (bounds(frame, c) for c in ("fa3149", "17d1c3", "b4e719"))
    result["linear_gradient"] = False
    if a and b and a[2] < b[0] and max(a[1], b[1]) <= min(a[3], b[3]):
        y = (max(a[1], b[1]) + min(a[3], b[3])) // 2
        r, g, _ = frame[y, (a[2] + b[0]) // 2]
        width = b[2] - a[0] + 1
        plateaus = (a[2] - a[0] + 1, b[2] - b[0] + 1)
        result["linear_gradient"] = bool(55 < r < 225 and 65 < g < 200 and
                                         all(.14 <= span / width <= .26 for span in plateaus))
    body = a or bounds(frame, "294869")
    result["offset_shadow"] = bool(body and shadow and 0 < body[0] - shadow[2] <= 3
                                   and max(body[1], shadow[1]) <= min(body[3], shadow[3]))

    frame = paint(""".compact-clock { min-width: 76px; color: transparent; background: #294869;
        background-image: linear-gradient(to right, #fa3149, #f1b820 40%, #f1b820 60%, #17d1c3);
        box-shadow: inset 5px 0 #b4e719; }""", "76a924")
    result["extra_gradient_stops"] = bool(bounds(frame, "f1b820"))
    result["inset_shadow"] = bool(bounds(frame, "b4e719"))

    clock_width = 80
    clock = f".compact-clock {{ min-width: {clock_width}px; min-height: 20px; color: transparent; border-radius: 6px; "
    frame = paint(clock + """background-image:
        linear-gradient(to right, #fa3149 0px, #fa3149 8px, #f1b820 24px, #f1b820, #17d1c3 72px); }""", "a14b82")
    start, plateau = (bounds(frame, c) for c in ("fa3149", "f1b820"))
    result["length_and_inferred_stops"] = bool(
        start and plateau and abs(plateau[0] - start[0] - 24) <= 2
        and abs(plateau[2] - start[0] - 48) <= 2
    )
    frame = paint(clock + """background-color: #294869;
        background-image: linear-gradient(45deg, #fa3149 0%, #fa3149 50%, #17d1c3 50%, #17d1c3 100%); }""",
                  "8e471d")
    a, b = (bounds(frame, c) for c in ("fa3149", "17d1c3"))
    result.update(hard_stop=False, diagonal_non_square=False, rounded_gradient=False)
    if a and b:
        x0, y0 = min(a[0], b[0]), min(a[1], b[1])
        x1, y1 = max(a[2], b[2]), max(a[3], b[3])
        if x1 - x0 > 3 * (y1 - y0) and y1 - y0 >= 14:
            rows = [y0 + 5, y1 - 5]
            cuts = []
            for y in rows:
                left = np.flatnonzero(mask(frame[y:y + 1], "fa3149")[0])
                right = np.flatnonzero(mask(frame[y:y + 1], "17d1c3")[0])
                if len(left) and len(right):
                    cuts.append((int(left[-1]), int(right[0])))
            if len(cuts) == 2:
                result["hard_stop"] = all(1 <= right - left <= 3 for left, right in cuts)
                # At 45 degrees the dividing line moves one pixel right per pixel down.
                result["diagonal_non_square"] = (
                    abs(cuts[1][0] - cuts[0][0] - (rows[1] - rows[0])) <= 2
                    and abs(sum(cuts[0] + cuts[1]) / 4 - (x0 + clock_width / 2)) <= 2
                )
            result["rounded_gradient"] = bool(not mask(frame[y0:y0 + 1, x0:x0 + 1], "fa3149").any()
                                              and mask(frame[y0 + 5:y0 + 6, x0 + 2:x0 + 3], "fa3149").any())

    translucent_css = clock + """background-color: #2a9748;
        background-image: linear-gradient(to right, rgba(240, 40, 20, .5) 20%, rgba(20, 80, 240, 0) 80%); }"""
    translucent = paint(translucent_css, "571ce3")
    frame = paint(clock + "background-color: #2a9748; background-image: none; }", "867421")
    base = bounds(frame, "2a9748")
    result["clear_gradient_preserves_color"] = bool(base and base[2] - base[0] >= clock_width - 6)
    result["translucent_over_background"] = False
    if result["clear_gradient_preserves_color"]:
        x0, y0, _, y1 = base
        y = (y0 + y1) // 2
        # The left plateau has 50% visible red; the midpoint has 25% visible
        # red and no blue tint from the fully transparent endpoint.
        result["translucent_over_background"] = all(
            np.max(np.abs(translucent[y, x0 + x] - expected)) <= tolerance
            for x, expected, tolerance in ((8, [141, 96, 46], 6),
                                           (40, [92, 123, 59], 8),
                                           (68, [42, 151, 72], 4))
        )
    # Delete the provider while its gradient is back on screen, not after clearing it.
    restored = paint(translucent_css, "867432")
    result["gradient_restored_on_reload"] = bool(bounds(restored, "8d602e"))
    user.unlink()
    ctx.cli("reload")

    def removed():
        frame, _ = capture()
        return not any(bounds(frame, color) for color in ("867432", "8d602e", "2a9748"))

    suite["wait"]("removed colors.css paint", removed)
    result["stylesheet_removal"] = True

    frame = paint(".compact-clock { background: #da2965; background: #fe9a26 !important; }", "934ab2")
    result["ignores_important"] = bool(bounds(frame, "da2965")) and not bounds(frame, "fe9a26")
    result["old_paint_cleared"] = not any(bounds(frame, c) for c in ("fa3149", "17d1c3", "b4e719", "28bb72"))

    paint("button.workspace-button.active { background: #563a23; "
          "background-image: linear-gradient(to right, #be5729, #ce392e 30%, #ce392e 70%, #ba4169); }\n"
          "button.workspace-button.active:hover { background: #29acdc; }", "127d9a")
    ctx.cli("open", "--monitor", ctx.monitor)

    def active_box():
        frame, _ = capture()
        return bounds(frame, "ce392e") or bounds(frame, "563a23")

    box = suite["wait"]("painted active workspace button", active_box)
    gradient_before_hover = color_present("ce392e")
    _, layer = capture()
    ctx.point(layer["x"] + (box[0] + box[2]) // 2, layer["y"] + (box[1] + box[3]) // 2)
    suite["wait"]("workspace hover replaces its background", lambda: color_present("29acdc") and not active_box())
    ctx.point(layer["x"] + (box[0] + box[2]) // 2, layer["y"] + box[1] - 45)
    suite["wait"]("workspace button hover clears", lambda: active_box() and not color_present("29acdc"))
    result["workspace_active_hover_leave"] = True
    result["workspace_gradient_returns"] = gradient_before_hover and color_present("ce392e")
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", choices=("gtk", "gpui"))
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    suite["GATES"]["css"] = exercise
    observed = suite["inside"](args.backend, args.binary.resolve(strict=True), "css")
    expected = dict.fromkeys(observed, True)
    expected["entry_relative_import"] = False
    print(json.dumps({"backend": args.backend, "ok": observed == expected, **observed}), flush=True)
    raise SystemExit(int(observed != expected))

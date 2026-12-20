#!/usr/bin/env python3
"""Sample the actual mounted pill in a private compositor:

    python3 scripts/run-outside-dismiss-hyprland.py --private-client \
        python3 scripts/check-pill-transition.py gtk /path/to/mithshell

Use rune for the candidate. Native geometry motion is disabled in both cases.
"""
import argparse
import json
import os
from pathlib import Path
import runpy

import numpy as np

suite = runpy.run_path(str(Path(__file__).with_name("check-native-parity.py")))
wait = suite["wait"]
ipc = runpy.run_path(str(Path(__file__).with_name("benchmark-frontends.py")))["ipc"]
FILL = (43, 71, 89)


def exercise(ctx):
    width, height = ctx.size
    ctx.point(20, height // 2)
    css = ctx.config.with_name("colors.css")

    def paint(transition=None):
        timing = f"transition: {transition};" if transition else ""
        css.write_text(f"""
            .compact-pill {{ background-color: rgb{FILL}; border-color: #dc3828;
                box-shadow: 0 3px 10px alpha(black, 0.35), inset 0 1px #47c272;
                {timing} }}
            .island-expanded .compact-pill {{ border-color: #2848dc;
                box-shadow: inset 0 1px #d1a532; }}
        """)
        ctx.cli("reload")

    def change(opened):
        ipc(Path(os.environ["MITHSHELL_SOCKET"]), ctx.daemon_peer[0],
            "open" if opened else "close", monitor={"named": ctx.monitor})

    def sample():
        # The center of the top edge is straight at both widths. Find the
        # first run of the unchanged fill, then read back the preceding rows.
        frame = suite["frame"]((width // 2 - 24, 0, 48, 54))
        matches = np.all(frame == FILL, axis=2).sum(axis=1)
        fills = np.flatnonzero(matches >= 40)
        if len(fills) and fills[0] > 3:
            y = int(fills[0])
            return [tuple(map(int, np.median(row, axis=0))) for row in frame[y - 3:y + 1]]

    endpoints = [[(220, 56, 40)] * 2 + [(71, 194, 114), FILL],
                 [(40, 72, 220)] * 2 + [(209, 165, 50), FILL]]

    def near(a, b, tolerance=5):
        return a is not None and bool(np.max(np.abs(np.array(a) - b)) <= tolerance)

    def target(index):
        return wait(f"pill endpoint {index}", lambda: (rows if near(rows := sample(), endpoints[index]) else None))

    def edge(index):
        return wait(f"pill inset edge {index}", lambda: (
            rows if (rows := sample()) and near(rows[2:], endpoints[index][2:]) else None
        ))

    def midway(label, index, low=70, high=185):
        def observed():
            rows = sample()
            if rows and near(rows[2:], endpoints[index][2:]) and low < rows[1][0] < high:
                return rows
        try:
            return wait(label, observed, seconds=1.55)
        except RuntimeError:
            return None

    paint()  # Same real endpoints using the shipped transition declaration.
    change(False)
    closed = target(0)
    change(True)
    opened = target(1)
    change(False)
    target(0)
    paint("background-color 1600ms linear, border-color 1600ms linear, box-shadow 1600ms linear")
    change(True)
    opening = midway("intermediate expanding pill", 1)
    target(1)
    change(False)
    closing = midway("intermediate collapsing pill", 0, 85, 130)
    change(True)
    reverse = edge(1)
    returning = midway("border turns back toward dashboard", 1, 50, reverse[1][0] - 18)
    target(1)
    paint("none")
    change(False)
    instant = edge(0)
    target(0)
    edges = (opening and near(opening[2:], endpoints[1][2:])
             and closing and near(closing[2:], endpoints[0][2:])
             and reverse and near(reverse[2:], endpoints[1][2:]))
    # Resizing can delay the first screencopy. Require that it is still
    # between endpoints and continues back toward blue, rather than comparing
    # it to a closing frame captured before IPC and remapping.
    reversal = bool(closing and 51 <= reverse[1][0] < 195 and returning)
    return {"compact": closed, "dashboard": opened, "opening": opening, "closing": closing,
            "reversed": reverse, "returning": returning, "edge_snaps_fill_unchanged": bool(edges),
            "continuous_reversal": reversal, "transition_none": near(instant, endpoints[0])}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", choices=("gtk", "gpui", "rune"))
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    suite["GATES"]["pill-transition"] = exercise
    result = suite["inside"](args.backend, args.binary.resolve(strict=True), "pill-transition")
    ok = all(result[key] for key in ("opening", "closing", "edge_snaps_fill_unchanged",
                                     "continuous_reversal", "transition_none"))
    print(json.dumps({"backend": args.backend, "ok": ok, **result}), flush=True)
    raise SystemExit(int(not ok))

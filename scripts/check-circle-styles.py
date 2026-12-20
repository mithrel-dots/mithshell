#!/usr/bin/env python3
"""Matched circle colors.css gate, run via run-outside-dismiss-hyprland.py
--private-client python3 scripts/check-circle-styles.py BACKEND BINARY.
Use --motion-preference settings for the startup pin or portal for live changes.
"""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import runpy
import time

import numpy as np
from native_parity.art import near

suite = runpy.run_path(str(Path(__file__).with_name("check-native-parity.py")))

REST = (208, 66, 188)
OVER = (48, 66, 252)
MOTION_ENABLED = ("enabled", "restored", "unpinned")


def border_css(timing):
    transition = f"transition: border-color {timing};" if timing else ""
    if timing == "none":
        transition = "transition: none;"
    return f"""
        .circle-surface {{ border-color: #d042bc; {transition} }}
        .circle-surface.circle-expanded {{ border-color: #3042fc; }}
    """


def check_border(ctx, painted, _track, _events, _open_transport, *, preference=None):
    user = ctx.config.with_name("colors.css")
    center, middle = (n // 2 for n in ctx.size)
    origin = center - 850
    wait = suite["wait"]
    result = {}

    def apply_css(timing):
        user.write_text(border_css(timing))
        ctx.cli("reload")

    cases = preference if preference is not None else [
        ("shipped", lambda: apply_css("")),
        ("override", lambda: apply_css("650ms linear")),
        ("none", lambda: apply_css("none")),
    ]
    for case, prepare in cases:
        ctx.point(center, middle)
        if prepare:
            prepare()
        (x, y, _, _), _ = wait("compact sleeve", lambda: painted(False))

        def compact_entry():
            (left, top, right, bottom), _ = wait("settled compact sleeve", lambda: painted(False))
            return origin + (left + right) // 2, (top + bottom) // 2
        # The right circle's top rim stays in this strip as its frame changes.
        region = (origin + x - 65, max(0, y - 12), 255, 58)

        def color():
            image = suite["frame"](region)
            # Only count a repeated color well inside the line between endpoints.
            red, green, blue = image.reshape(-1, 3).T
            t = (REST[0] - red) / (REST[0] - OVER[0])
            candidates = (t > .12) & (t < .88) & (abs(green - REST[1]) <= 5)
            candidates &= abs(blue - (REST[2] + t * (OVER[2] - REST[2]))) <= 8
            colors, counts = np.unique(image.reshape(-1, 3)[candidates], return_counts=True, axis=0)
            if counts.size and counts.max() >= 5:
                return tuple(map(int, colors[counts.argmax()]))
            for endpoint in (REST, OVER):
                if near(image, endpoint, 3).sum() >= 5:
                    return endpoint

        def travel(destination, target, *, reverse_at_middle=False):
            ctx.point(*destination)
            deadline = time.monotonic() + 2
            middle_color = None
            while time.monotonic() < deadline:
                sample = color()
                if sample == target:
                    return middle_color
                if sample and sample not in (REST, OVER):
                    middle_color = sample
                    if reverse_at_middle:
                        return sample
            raise AssertionError(f"{case}: never reached {target}; intermediate={middle_color}; last={sample}")

        wait("rest rim before hover", lambda: color() == REST)
        entered = left = None
        live_change = preference is not None and prepare is not None
        # A 150 ms ease can finish between a resize and the next screencopy.
        # Live desktop changes can also arrive between gestures.
        attempts = 3 if live_change else 2 if case == "shipped" else 1
        for _ in range(attempts):
            enter_sample = travel(compact_entry(), OVER)
            leave_sample = travel((center, middle), REST)
            if live_change:
                entered, left = enter_sample, leave_sample
                expected = case in MOTION_ENABLED
                if bool(entered) == bool(left) == expected:
                    break
                continue
            entered = entered or enter_sample
            left = left or leave_sample
            if entered and left:
                break
        result[case] = {"expand": entered, "collapse": left}
        if case == "override":
            reversing = travel(compact_entry(), OVER, reverse_at_middle=True)
            reversed_color = travel((center, middle), REST)
            result[case].update(before_reverse=reversing, after_reverse=reversed_color)
    return result


def check(ctx, painted, track, events, open_transport):
    user = ctx.config.with_name("colors.css")
    center, middle = (n // 2 for n in ctx.size)
    origin = center - 850  # capture origin of the shared media gate
    wait = suite["wait"]
    observed = {}

    def pixels(expanded, color):
        if found := painted(expanded):
            (x, y, r, b), _ = found
            image = suite["frame"]((origin + x, y, r - x, b - y))
            return int(near(image, list(bytes.fromhex(color)), 3).sum())

    def sample(key, expanded, color, present=True):
        def matched():
            count = pixels(expanded, color)
            return (count,) if count is not None and (count >= 12 if present else count == 0) else None

        try:
            observed[key] = wait(key, matched, seconds=2)[0]
        except RuntimeError:
            observed[key] = None

    initial = ctx.status()["palette"]
    for index, (rim, expanded, title, play) in enumerate([
        ("ff5eff", "2737ac", "26d0f1", "38bc4e"),
        ("ddf42b", "372871", "27d8b5", "b042da"),
    ]):
        ctx.point(center, middle)
        user.write_text(f"""
            .circle-surface {{ border-color: #{rim}; }}
            .circle-surface.circle-expanded {{ background: #{expanded}; }}
            .circle-surface.circle-expanded .media-circle-hover .media-circle-title {{
                background: #{title};
            }}
            .circle-surface .media-circle-control.media-circle-play {{ background: #{play}; }}
        """)
        ctx.cli("reload")
        sample(f"compact_{index}", False, rim)
        _, _, button = open_transport()
        sample(f"expanded_{index}", True, expanded)
        sample(f"title_{index}", True, title)
        sample(f"play_{index}", True, play)
        if index == 1:
            sample("old_title_cleared", True, "26d0f1", False)
            # Click the styled, real transport; the private peer must receive it.
            ctx.point(*button, click=True)
            wait("styled transport pauses the private player",
                 lambda: events.read_text().splitlines() == ["Paused"] and track("Paused"))
    ctx.point(center, middle)
    user.unlink()
    ctx.cli("reload")
    sample("compact_removed", False, rim, False)
    open_transport()
    sample("expanded_removed", True, expanded, False)
    sample("title_removed", True, title, False)
    sample("play_removed", True, play, False)
    observed["engine_palette_unchanged"] = ctx.status()["palette"] == initial
    return observed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", choices=("gtk", "gpui", "rune"))
    parser.add_argument("binary", type=Path)
    parser.add_argument("--border-transition", action="store_true")
    parser.add_argument("--no-animations", action="store_true")
    parser.add_argument("--motion-preference", choices=("portal", "settings"))
    args = parser.parse_args()
    cases = [("reduced_start", None)] if args.motion_preference else None

    @contextmanager
    def desktop():
        runtime = Path(os.environ["XDG_RUNTIME_DIR"])
        (runtime / "colors.css").write_text(border_css("650ms linear"))
        settings = Path(os.environ["XDG_CONFIG_HOME"]) / "gtk-4.0/settings.ini"
        settings.parent.mkdir(parents=True, exist_ok=True)

        def disable_animations():
            replacement = settings.with_suffix(".new")
            replacement.write_text("[Settings]\ngtk-enable-animations=false\n")
            replacement.replace(settings)

        if args.motion_preference == "portal":
            os.environ["GDK_DEBUG"] = "portals"
            portal = runpy.run_path(str(Path(__file__).with_name("test-theme.py")))["theme_portal"]
            with portal(enable_animations=False) as update:
                def change(enabled):
                    update("org.gnome.desktop.interface", "enable-animations", enabled)

                cases.extend([("enabled", lambda: change(True)), ("reduced_live", lambda: change(False)),
                              ("restored", lambda: change(True))])
                if args.backend != "gtk":
                    cases.extend([("pinned", disable_animations), ("unpinned", settings.unlink)])
                yield
        else:
            disable_animations()
            yield

    def probe(*values):
        return check_border(*values, preference=cases)

    observed = suite["inside"](args.backend, args.binary.resolve(strict=True), "media",
                               artwork=probe if args.border_transition or args.motion_preference else check,
                               animations=bool(args.border_transition or args.motion_preference) and not args.no_animations,
                               desktop=desktop if args.motion_preference else None)
    if args.motion_preference:
        ok = all(all(samples.values()) if case in MOTION_ENABLED else not any(samples.values())
                 for case, samples in observed.items())
    elif args.border_transition:
        # The 150 ms window is shorter than some nested resize/screencopy
        # sequences. Require its endpoints, and report any intermediate samples.
        # With the longer user timing, require both intermediate directions and reversal.
        ok = all(observed["override"].values()) and not any(observed["none"].values())
    else:
        ok = all(value is not None for value in observed.values()) and observed["engine_palette_unchanged"]
    print(json.dumps({"backend": args.backend, "ok": ok, **observed}), flush=True)
    raise SystemExit(int(not ok))


if __name__ == "__main__":
    main()

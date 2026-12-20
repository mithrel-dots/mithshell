#!/usr/bin/env python3
"""Measure private output refresh, painted frames, Wayland commits and main thread CPU."""
import argparse
from contextlib import contextmanager
import json
import math
import os
from pathlib import Path
import re
import runpy
import socket
from statistics import median
import subprocess
import sys
import time

here = Path(__file__).resolve().parent
hover = runpy.run_path(str(here / "check-hover-rollout.py"))
native = hover["native"]
output, wait, require = (native[k] for k in ("output", "wait", "require"))


def intervals(stamps, nominal=None):
    gaps = [round(b - a, 3) for a, b in zip(stamps, stamps[1:])]
    ordered = sorted(gaps)
    return {"count": len(stamps), "median_ms": median(gaps) if gaps else None,
            "p95_ms": ordered[math.ceil(.95 * len(ordered)) - 1] if ordered else None,
            "p99_ms": ordered[math.ceil(.99 * len(ordered)) - 1] if ordered else None,
            "max_ms": max(gaps, default=None),
            "dropped": sum(gap > 1.5 * nominal for gap in gaps) if nominal else None,
            "gaps_ms": gaps}


def check_cadence(report):
    hz = report["output"]["refreshRate"]
    nominal = 1000 / hz
    for label in ("hover-open", "hover-close", "dashboard-open", "dashboard-close",
                  "dashboard-reversal", "osd", "media-open", "media-close"):
        for metric in ("callbacks", "commits", "visual"):
            result = report["steps"][label][metric]
            require(result["count"] >= 5 and result["median_ms"] <= nominal * 1.25,
                    f"{label}: {metric} misses the {hz} Hz cadence: {result}")


def wire(data, namespace, nominal):
    role = re.compile(r'get_layer_surface\(new id zwlr_layer_surface_v1#\d+, wl_surface#(\d+), wl_output#(\d+), \d+, "([^"]+)"')
    outputs = set(re.findall(r'wl_output#(\d+)\.name\("DP-1"\)', data))
    surfaces, callbacks, attached = set(), {}, set()
    requests, commits, done = [], [], []
    ended = re.search(r"(?m)^-- END OF BASELINE --$", data)
    for match in re.finditer(r"(?m)^\[(\d+):(\d+):(\d+\.\d+)\]\s+(?:-> )?(.+)$", data):
        h, m, s, line = match.groups()
        stamp = ((int(h) * 60 + int(m)) * 60 + float(s)) * 1000
        active = not ended or match.start() > ended.end()
        if (found := role.search(line)) and found[2] in outputs and found[3] == namespace:
            surfaces.add(found[1])
        if found := re.search(r"wl_surface#(\d+)\.(frame|attach|commit)\(([^)]*)", line):
            surface, verb, arg = found.groups()
            if surface in surfaces:
                if verb == "frame":
                    callbacks[re.search(r"wl_callback#(\d+)", arg)[1]] = surface
                    if active:
                        requests.append(stamp)
                elif verb == "attach" and arg.startswith("wl_buffer"):
                    attached.add(surface)
                elif verb == "commit" and surface in attached:
                    attached.remove(surface)
                    if active:
                        commits.append(stamp)
        if (found := re.search(r"wl_callback#(\d+)\.done\(", line)) and callbacks.pop(found[1], None) and active:
            done.append(stamp)
    tail = data[ended.end():] if ended else data
    cpu = [int(ns) / 1e6 for surface, ns in re.findall(r"(?m)^gpui-frame-cpu (\d+) \w+ (\d+)$", tail)
           if surface in surfaces]
    return {"requests": intervals(requests, nominal), "commits": intervals(commits, nominal),
            "callbacks": intervals(done, nominal),
            "frame_cpu_ms": cpu, "frame_cpu_first_ms": cpu[0] if cpu else None,
            "frame_cpu_median_ms": median(cpu) if cpu else None,
            "frame_cpu_max_ms": max(cpu, default=None)}


def probe(ctx, args):
    os.environ.pop("WAYLAND_DEBUG", None)
    capture = hover["pixels"]["build_capture"](ctx.runtime, args.protocol)
    out = next(m for m in hover["monitors"]() if m["name"] == "DP-1")
    w, h = out["width"], out["height"]
    origin = out["x"], out["y"]
    nominal = 1000 / out["refreshRate"]
    extents = (origin[0] + w, max(2160, origin[1] + h))
    log = ctx.runtime / "shell.log"
    cpu_file = Path(f"/proc/{ctx.daemon_peer[0]}/schedstat")
    report = {"output": out, "steps": {}}

    def point(x, y):
        return int(subprocess.check_output(
            [ctx.pointer, *map(str, (origin[0] + round(x), origin[1] + round(y), *extents, "move-only"))],
            env=dict(os.environ, MITHSHELL_TEST_POINTER_TIMESTAMP="1"), timeout=5))

    def command(verb, **fields):
        request = {"version": 1, "command": {"command": verb, "monitor": {"named": "DP-1"}, **fields}}
        with socket.socket(socket.AF_UNIX) as stream, stream.makefile("rb") as response:
            stream.settimeout(5)
            stream.connect(os.environ["MITHSHELL_SOCKET"])
            require(native["peer_credentials"](stream) == ctx.daemon_peer, "unexpected shell IPC peer")
            payload = json.dumps(request).encode() + b"\n"
            at = time.monotonic_ns()
            stream.sendall(payload)
            reply = json.loads(response.readline())
            require(reply["ok"], reply["message"])
            return at

    def state():
        return ctx.status()["windows"]["DP-1"]

    def record(label, action, circle_left=None):
        # Two low-bandwidth clips: the centered island, or the right media lane.
        region = ((w // 2 - 825, 0, 1650, min(h, 1078)) if circle_left is None
                  else (circle_left, 0, min(820, w - circle_left), 360))
        prefix = log.read_text()
        with native["running"]([capture, str(round(args.hz * 1.25)), *map(str, region), "DP-1"],
                               env=dict(os.environ, MITHSHELL_TEST_CAPTURE_DIGEST="1"),
                               stdout=subprocess.PIPE, text=True) as process:
            first = process.stdout.readline()
            require(first, "no capture")
            offset = log.stat().st_size
            cpu_start = int(cpu_file.read_text().split()[0])
            start = time.monotonic_ns()
            inputs = action() or start
            data, _ = process.communicate(timeout=8)
            require(process.returncode == 0, "capture failed")
            cpu_ms = (int(cpu_file.read_text().split()[0]) - cpu_start) / 1e6
        samples = [tuple(map(int, line.split())) for line in (first + data).splitlines()]
        input_at = inputs[0] if isinstance(inputs, tuple) else inputs
        require(0 <= samples[0][1] - samples[0][0] < 1_000_000_000,
                "screencopy timestamp is not on the input's monotonic clock")
        frames = [a[0] / 1e6 for a, b in zip(samples[1:], samples) if a[0] >= input_at and a[2] != b[2]]
        pixels = [a[0] / 1e6 for a, b in zip(samples[1:], samples) if a[0] >= input_at and a[3] != b[3]]
        with log.open("rb") as file:
            file.seek(offset)
            tail = file.read().decode(errors="replace")
        (args.destination / f"{label}.wire").write_text(tail)
        timing = wire(prefix + "\n-- END OF BASELINE --\n" + tail,
                      "mithshell-circle-right" if circle_left is not None and args.backend != "gtk" else ctx.island,
                      nominal)
        report["steps"][label] = {**timing, "visual": intervals(frames, nominal), "paint": intervals(pixels, nominal),
                                  "input_ns": input_at,
                                  "first_visible_ms": round(frames[0] - input_at / 1e6, 3) if frames else None,
                                  "screencopy": intervals([v[0] / 1e6 for v in samples], nominal),
                                  "main_thread_cpu_ms": round(cpu_ms, 3),
                                  "cpu_ms_per_commit_window_average": round(cpu_ms / timing["commits"]["count"], 3)
                                  if timing["commits"]["count"] else None}
        if isinstance(inputs, tuple):
            reversed_at = inputs[1]
            report["steps"][label]["first_visible_after_reverse_ms"] = next(
                (round((current[0] - reversed_at) / 1e6, 3)
                 for previous, current in zip(samples, samples[1:])
                 if current[0] >= reversed_at and current[4] < previous[4]), None)
        (args.destination / "report.json").write_text(json.dumps(report, indent=2) + "\n")

    point(w // 2, h - 50)
    time.sleep(.65)
    record("idle", lambda: None)
    idle = report["steps"]["idle"]
    if args.backend != "gtk" and not state()["battery_wave_visible"] and not idle["paint"]["count"]:
        require(idle["requests"]["count"] == 0,
                "settled compact island requested frames without a battery wave")
    y = state()["y"] + round(16 * state()["scale"])
    record("hover-open", lambda: point(w // 2, y))
    record("hover-close", lambda: point(w // 2, h - 50))
    if args.second_hover:
        # A spike that only the first hover shows is a cold cache, not per-open work.
        record("hover-open-2", lambda: point(w // 2, y))
        record("hover-close-2", lambda: point(w // 2, h - 50))
    record("dashboard-open", lambda: command("open"))
    record("dashboard-close", lambda: command("close"))
    def reverse():
        opened = command("open")
        time.sleep(.21)
        return opened, command("close")
    record("dashboard-reversal", reverse)
    record("osd", lambda: command("osd", kind="volume", value=42, timeout_ms=720))
    wait("compact after feedback", lambda: state()["view"] == "compact")
    art = ctx.runtime / "pace-art.png"
    native["art"].sleeve().save(art)
    with native["running"]([sys.executable, here / "native_parity/player.py", art, str(ctx.bus_pid)],
                           stdout=subprocess.DEVNULL):
        def circle():
            return next((slot["frame"] for slot in state()["circles"]["slots"]
                         if slot["module"] == "media" and slot["mode"] == "compact"), None)
        box = wait("compact media circle", circle)
        # Leave the feedback-to-compact morph out of the circle-only sample.
        time.sleep(.60)
        box = wait("settled compact media circle", circle)
        x, y = box["x"] + box["width"] / 2, box["y"] + box["height"] / 2
        if args.backend == "gtk":
            layer = dict(native["mapped_layers"](ctx.island))["DP-1"]
            x, y = x + layer["x"] - origin[0], y + layer["y"] - origin[1]
        circle_left = round(x - box["width"] / 2) - 14
        record("media-open", lambda: point(x, y), circle_left)
        require(any(slot["module"] == "media" and slot["mode"] == "hoverexpanded"
                    for slot in state()["circles"]["slots"]), "media circle did not expand")
        record("media-close", lambda: point(w // 2, h - 50), circle_left)
        require(circle(), "media circle did not collapse")
    if args.check:
        check_cadence(report)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", choices=("gtk", "gpui", "rune"))
    parser.add_argument("binary", type=Path)
    parser.add_argument("protocol", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--config", type=Path)
    parser.add_argument("--hz", type=int, choices=(60, 120), required=True)
    parser.add_argument("--frame-cpu", action="store_true", help="GPUI builds only")
    parser.add_argument("--second-hover", action="store_true", help="repeat the hover to separate cold from warm cost")
    parser.add_argument("--check", action="store_true", help="require median cadence near the output refresh")
    args = parser.parse_args()
    args.destination.mkdir(parents=True, exist_ok=True)

    @contextmanager
    def setup():
        with hover["second_output"](True, False, True, False, False,
                                   width=3840, height=2160, hz=args.hz):
            if args.frame_cpu:
                os.environ["GPUI_WAYLAND_FRAME_CPU"] = "1"
            if args.config:
                native["configure_from_file"](Path(os.environ["XDG_RUNTIME_DIR"]) / "gate.toml", args.config)
            yield

    native["GATES"]["pacing"] = lambda ctx: probe(ctx, args)
    native["inside"](args.backend, args.binary.resolve(), "pacing", animations=True,
                     desktop=setup, monitor="DP-1")

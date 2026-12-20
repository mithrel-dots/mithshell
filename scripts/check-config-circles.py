#!/usr/bin/env python3
"""Replay the configured tray and media circles on private, offset DP-1."""
import argparse
from contextlib import contextmanager, ExitStack
import json
import os
from pathlib import Path
import queue
import runpy
import subprocess
import sys
import threading
import time

from gi.repository import GLib
import numpy as np
from PIL import Image

from tray_fixture import MENU_COLOR, Peer, WATCHER

HERE = Path(__file__).resolve().parent
hover = runpy.run_path(str(HERE / "check-hover-rollout.py"))
native = hover["native"]
output, wait, require = (native[key] for key in ("output", "wait", "require"))


def probe(ctx, args):
    os.environ.pop("WAYLAND_DEBUG", None)
    capture = hover["pixels"]["build_capture"](ctx.runtime, args.protocol)
    source = native["art"].sleeve()
    artwork = ctx.runtime / "circle-art.png"
    source.save(artwork)
    menu_icon = ctx.runtime / "circle-menu.png"
    Image.new("RGB", (32, 32), MENU_COLOR).save(menu_icon)
    report = {}

    def point(x, y, action="move-only"):
        output(ctx.pointer, str(3840 + round(x)), str(300 + round(y)), "5760", "2160", action)

    def outside(action="move-only"):
        point(60, 820, action)

    def command(*args):
        ctx.cli(*args, "--monitor", "DP-1")

    def island():
        return ctx.status()["windows"]["DP-1"]

    def slot(name):
        return next(row for row in island()["circles"]["slots"] if row["module"] == name)

    def mode(name, expected):
        entry = slot(name)
        return (entry["frame"] or True) if entry.get("mode") == expected else None

    def rect(name):
        box = slot(name)["frame"]
        x, y, w, h = (round(box[k]) for k in ("x", "y", "width", "height"))
        if args.backend == "gtk":
            layer = dict(native["mapped_layers"](ctx.island))["DP-1"]
            x += layer["x"] - 3840
            y += layer["y"] - 300
        return x, y, w, h

    def center(name):
        x, y, w, h = rect(name)
        point(x + w / 2, y + h / 2)

    def painted(box):
        x, y, w, h = box
        return native["frame"]((3840 + x, 300 + y, w, h))

    def check(label, action, expected):
        raw = ctx.runtime / "circle-frames"
        count = 48
        before = island()
        problem = None
        try:
            with raw.open("wb") as sink, native["running"](
                    [capture, str(count), "0", "0", "1920", "650", "DP-1"], stdout=sink) as rec:
                wait("first circle frame", lambda: raw.stat().st_size, process=rec)
                try:
                    action()
                    wait(label, expected, seconds=2)
                except (AssertionError, RuntimeError, KeyError, TypeError, queue.Empty) as error:
                    problem = str(error) or type(error).__name__
                require(rec.wait(timeout=8) == 0, "circle capture failed")
            strip = Image.new("RGB", (480 * 4, 163 * (count // 4)))
            frames = 0
            with raw.open("rb") as stream:
                while line := stream.readline():
                    w, h, _, _ = map(int, line.split())
                    data = stream.read(w * h * 4)
                    image = np.frombuffer(data, dtype=np.uint8).reshape(h, w, 4)[:, :, 2::-1]
                    tile = Image.fromarray(image).resize((480, 163), Image.Resampling.LANCZOS)
                    strip.paste(tile, (480 * (frames % 4), 163 * (frames // 4)))
                    frames += 1
            require(frames == count, "incomplete circle filmstrip")
            strip.save(args.destination / f"{label}-filmstrip.png")
        finally:
            raw.unlink(missing_ok=True)
        report[label] = {"result": "fail" if problem else "pass", "reason": problem,
                         "before": before["circles"], "after": island()["circles"]}
        (args.destination / "report.json").write_text(json.dumps(report, indent=2) + "\n")

    with ExitStack() as apps:
        outside()
        require(not slot("media")["present"] and not slot("tray")["present"], "fixture slots start populated")
        command_player = [sys.executable, HERE / "native_parity/player.py", artwork, str(ctx.bus_pid)]

        def start_media():
            apps.enter_context(native["running"](command_player, stdout=subprocess.DEVNULL))

        def media_painted():
            box = rect("media")
            _, _, w, h = box
            return native["art"].circular_art(painted(box), (0, 0, w, h), source)

        check("media-appear", start_media, lambda: mode("media", "compact") and media_painted())
        check("media-hover-expand", lambda: center("media"),
              lambda: mode("media", "hoverexpanded") and rect("media")[2] > 160 and media_painted())
        check("media-collapse", outside,
              lambda: mode("media", "compact") and rect("media")[2] < 90 and media_painted())

        def interrupt():
            center("media")
            wait("media entered hover before reversal", lambda: mode("media", "hoverexpanded"))
            time.sleep(.08)
            outside()

        check("media-interrupted", interrupt, lambda: mode("media", "compact") and media_painted())
        check("media-dashboard-open", lambda: command("open"), lambda: island()["view"] == "dashboard")
        check("media-dashboard-close", lambda: command("close"),
              lambda: island()["view"] == "compact" and mode("media", "compact") and media_painted())
        for kind in ("volume", "brightness", "workspace"):
            check(f"media-osd-{kind}", lambda: command("osd", kind, "--value", "41", "--timeout", "3000"),
                  lambda: island()["view"] == "osd")
            command("close")
            wait("compact after feedback", lambda: island()["view"] == "compact", seconds=4)

        output("gdbus", "wait", "--session", "--timeout=5", WATCHER)
        loop = GLib.MainLoop()
        thread = threading.Thread(target=loop.run, daemon=True)
        thread.start()
        apps.callback(thread.join, 2)
        apps.callback(loop.quit)
        events = queue.Queue()

        def start_tray():
            peer = Peer(os.environ["DBUS_SESSION_BUS_ADDRESS"], menu_icon, events)
            apps.callback(peer.close)

        check("tray-appear", start_tray, lambda: mode("tray", "compact"))
        check("tray-hover-expand", lambda: center("tray"), lambda: mode("tray", "hoverexpanded"))

        def open_menu():
            def pixels():
                image = painted(rect("tray"))
                ys, xs = np.where((np.abs(image - MENU_COLOR) <= 3).all(axis=2))
                return (float(np.mean(xs)), float(np.mean(ys))) if xs.size > 10 else None
            dx, dy = wait("visible private SNI menu icon", pixels, seconds=2)
            x, y, _, _ = rect("tray")
            point(x + dx, y + dy, "right")
            require(events.get(timeout=2)[:2] == ("/Menu", "AboutToShow"), "wrong tray input target")
            require(events.get(timeout=2)[:2] == ("/Menu", "GetLayout"), "menu did not fetch its rows")

        check("tray-menu-open", open_menu, lambda: island()["tray_menu_open"])
        check("tray-menu-close", lambda: outside("left"), lambda: not island()["tray_menu_open"])
        check("tray-collapse", outside, lambda: mode("tray", "compact"))
        check("notification-in-pill", lambda: output("notify-send", "-t", "5000", "Private circle matrix"),
              lambda: island()["view"] == "notification" and island()["notification_visible"])

    counts = {state: sum(case["result"] == state for case in report.values()) for state in ("pass", "fail")}
    require(len(report) == 15, "missing circle cases")
    print(args.backend, counts, flush=True)
    require(args.observe_only or not counts["fail"], "circle transition failures")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", choices=("gtk", "gpui", "rune"))
    parser.add_argument("binary", type=Path)
    parser.add_argument("protocol", type=Path)
    parser.add_argument("config", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--observe-only", action="store_true")
    args = parser.parse_args()
    args.destination.mkdir(parents=True, exist_ok=True)

    @contextmanager
    def setup():
        with hover["second_output"](True, True, True, False, False):
            native["configure_from_file"](Path(os.environ["XDG_RUNTIME_DIR"]) / "gate.toml", args.config)
            yield

    native["GATES"]["config-circles"] = lambda ctx: probe(ctx, args)
    native["inside"](args.backend, args.binary.resolve(strict=True), "config-circles",
                     animations=True, desktop=setup, monitor="DP-1")

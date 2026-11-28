#!/usr/bin/env python3
"""Filmstrips and invariants for the independent launcher's open, close and reopen-mid-close."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import base64
import json
import os
from pathlib import Path
import runpy
import socket
import subprocess
import time

from PIL import Image, ImageDraw

here = Path(__file__).resolve().parent
hover = runpy.run_path(str(here / "check-hover-rollout.py"))
native = hover["native"]
output, wait, require = (native[k] for k in ("output", "wait", "require"))
SEARCH = "mithshell-search"


def frames(data):
    images, at = [], 0
    while at < len(data):
        end = data.index(b"\n", at)
        w, h, stamp, _ = map(int, data[at:end].split())
        body = data[end + 1:end + 1 + w * h * 4]
        images.append((stamp / 1e6, Image.frombuffer("RGBA", (w, h), body, "raw", "BGRA", 0, 1).convert("RGB")))
        at = end + 1 + w * h * 4
    return images


def strip(images, path, label, step=2, scale=5):
    first = images[0][0]
    # Settled frames add nothing: keep only frames that differ from their predecessor.
    shots = [a for a, b in zip(images[1:], images) if a[1].tobytes() != b[1].tobytes()][::step]
    w, h = shots[0][1].width // scale, shots[0][1].height // scale
    columns = 5
    sheet = Image.new("RGB", (w * columns, (h + 14) * -(-len(shots) // columns)), "black")
    draw = ImageDraw.Draw(sheet)
    for n, (stamp, image) in enumerate(shots):
        x, y = n % columns * w, n // columns * (h + 14)
        sheet.paste(image.resize((w, h)), (x, y + 14))
        draw.text((x + 3, y + 1), f"{label} +{stamp - first:.0f}ms", fill="white")
    sheet.save(path)


def probe(ctx, args):
    os.environ.pop("WAYLAND_DEBUG", None)
    out = next(m for m in hover["monitors"]() if m["name"] == "DP-1")
    w, h = out["width"], out["height"]
    region = (0, 0, w, h)
    capture = hover["pixels"]["build_capture"](ctx.runtime, args.protocol)
    args.destination.mkdir(parents=True, exist_ok=True)
    report = {}

    def command(verb):
        request = {"version": 1, "command": {"command": verb, "monitor": {"named": "DP-1"}}}
        with socket.socket(socket.AF_UNIX) as stream, stream.makefile("rb") as response:
            stream.settimeout(5)
            stream.connect(os.environ["MITHSHELL_SOCKET"])
            stream.sendall(json.dumps(request).encode() + b"\n")
            require(json.loads(response.readline())["ok"], verb)

    def layers():
        return [layer for name, layer in native["mapped_layers"](SEARCH) if name == "DP-1"]

    def record(label, action, count=args.frames, step=2):
        with native["running"]([capture, str(count), *map(str, region), "DP-1"], stdout=subprocess.PIPE) as process:
            # Drain concurrently: a full pipe would stall the capture during a slow action.
            reader = ThreadPoolExecutor(1).submit(process.stdout.read)
            time.sleep(.25)
            action()
            data = reader.result(timeout=60)
            process.wait(timeout=20)
        images = frames(data)
        report[label] = {"first_ms": images[0][0]}
        strip(images, args.destination / f"{label}.png", label, step)
        report[label]["frames"] = len(images)
        report[label]["trace"] = [(round(a[0] - images[0][0]), int(sum(1 for x, y in zip(a[1].getdata(), b[1].getdata()) if x != y)))
                                  for a, b in zip(images[1:], images)][:400:1] if args.trace else None
        return images

    with ctx.server.accept()[0] as sock, sock.makefile("rb") as stream:
        sock.settimeout(6)

        def receive():
            return json.loads(stream.readline(65537))

        require(receive()["type"] == "status", "missing handshake")
        sock.sendall(json.dumps({"type": "status", "connected": ["anime"], "total": 1}).encode() + b"\n")
        time.sleep(.5)

        def typed(text):
            output("wtype", "-d", "12", "--", text)
            for _ in range(200):
                request = receive()
                if request["type"] == "query":
                    sock.sendall(json.dumps({"type": "ack", "query_id": "q"}).encode() + b"\n")
                    if request["text"] == text:
                        return
            raise AssertionError(f"query {text!r} never arrived")

        record("open", lambda: command("search"))
        require(len(layers()) == (0 if args.integrated else 1), "launcher host layer mismatch after open")
        # Keyboard focus is immediate, even though the animation just ended.
        typed("abc")
        record("close", lambda: command("close"))
        wait("launcher unmapped after close", lambda: not layers(), 3)

        def reopen():
            marks = report.setdefault("action_ms", [])
            for verb, pause in (("search", 1.3), ("close", .09), ("search", 0)):
                marks.append((verb, time.monotonic_ns() / 1e6))
                command(verb)
                marks.append((verb + " replied", time.monotonic_ns() / 1e6))
                time.sleep(pause)
                if verb == "close":
                    report["layers_mid_close"] = len(layers())

        record("reopen", reopen, args.frames + 100, 1)
        time.sleep(.3)
        report["layers_after_reopen"] = len(layers())
        require(report["layers_mid_close"] <= 1 and report["layers_after_reopen"] == (0 if args.integrated else 1), f"ghost surface: {report}")
        typed("xyz")
        output("wtype", "-k", "Escape")
        wait("launcher unmapped at end", lambda: not layers(), 3)
    (args.destination / "shell.log").write_text((ctx.runtime / "shell.log").read_text())
    (args.destination / "report.json").write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("protocol", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--config", type=Path)
    parser.add_argument("--no-animations", action="store_true")
    parser.add_argument("--integrated", action="store_true", help="expect no separate search layer")
    parser.add_argument("--trace", action="store_true")
    parser.add_argument("--frames", type=int, default=24)
    args = parser.parse_args()

    @contextmanager
    def setup():
        with hover["second_output"](True, False, True, False, False, width=1920, height=1080, hz=60):
            if args.config:
                native["configure_from_file"](Path(os.environ["XDG_RUNTIME_DIR"]) / "gate.toml", args.config)
            yield

    native["GATES"]["launcher-motion"] = lambda ctx: probe(ctx, args)
    native["inside"]("gpui", args.binary.resolve(), "launcher-motion", animations=not args.no_animations,
                     desktop=setup, monitor="DP-1")

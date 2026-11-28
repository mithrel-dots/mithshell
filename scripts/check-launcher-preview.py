#!/usr/bin/env python3
"""Filmstrips for the launcher preview pane: narrow open, widen on a previewable result, debounced collapse, close."""
import base64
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
    picture = ctx.runtime / "preview.png"
    Image.linear_gradient("L").resize((400, 300)).convert("RGB").save(picture)
    notes = ctx.runtime / "notes.txt"
    notes.write_text("".join(f"line {n}: preview text\n" for n in range(40)))
    rows = [{"id": f"r{n}", "plugin": "files", "category": "files", "label": label, "description": "fixture",
             "icon": "text-x-generic", "score": 1 - n * .01, "preview_path": path,
             "actions": [{"name": "open"}]}
            for n, (label, path) in enumerate([("With image", str(picture)), ("No preview", ""),
                                                ("With text", str(notes)), ("Also image", str(picture))])]

    def command(verb):
        request = {"version": 1, "command": {"command": verb, "monitor": {"named": "DP-1"}}}
        with socket.socket(socket.AF_UNIX) as stream, stream.makefile("rb") as response:
            stream.settimeout(5)
            stream.connect(os.environ["MITHSHELL_SOCKET"])
            stream.sendall(json.dumps(request).encode() + b"\n")
            require(json.loads(response.readline())["ok"], verb)

    def record(label, action, count=args.frames, step=2):
        with native["running"]([capture, str(count), *map(str, region), "DP-1"], stdout=subprocess.PIPE) as process:
            reader = ThreadPoolExecutor(1).submit(process.stdout.read)
            time.sleep(.25)
            action()
            data = reader.result(timeout=60)
            process.wait(timeout=20)
        images = frames(data)
        strip(images, args.destination / f"{label}.png", label, step)
        images[-1][1].save(args.destination / f"{label}-last.png")
        return images

    with ctx.server.accept()[0] as sock, sock.makefile("rb") as stream:
        sock.settimeout(6)

        def receive():
            return json.loads(stream.readline(65537))

        def send(**fields):
            sock.sendall(json.dumps(fields).encode() + b"\n")

        require(receive()["type"] == "status", "missing handshake")
        send(type="status", connected=["files"], total=1)
        time.sleep(.5)

        def typed(text):
            output("wtype", "-d", "12", "--", text)
            for n in range(200):
                request = receive()
                if request["type"] == "query":
                    query_id = f"q{n}"
                    send(type="ack", query_id=query_id)
                    if request["text"] == text:
                        snapshot = {"query_id": query_id, "input": text, "list": rows,
                                    "plugins": {"files": {"state": "done", "count": len(rows)}}}
                        send(type="update", query_id=query_id,
                             payload=base64.b64encode(json.dumps(snapshot).encode()).decode())
                        return
            raise AssertionError(f"query {text!r} never arrived")

        record("1-open", lambda: command("search"))
        record("2-widen", lambda: typed("ab"), args.frames + 20)
        record("3-collapse", lambda: output("wtype", "-k", "Down"), args.frames + 20)
        record("4-widen-again", lambda: output("wtype", "-k", "Down"), args.frames + 20)
        record("5-close", lambda: command("close"))
    (args.destination / "shell.log").write_text((ctx.runtime / "shell.log").read_text())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("protocol", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--config", type=Path)
    parser.add_argument("--no-animations", action="store_true")
    parser.add_argument("--frames", type=int, default=24)
    args = parser.parse_args()

    @contextmanager
    def setup():
        with hover["second_output"](True, False, True, False, False, width=1920, height=1080, hz=60):
            if args.config:
                native["configure_from_file"](Path(os.environ["XDG_RUNTIME_DIR"]) / "gate.toml", args.config)
            yield

    native["GATES"]["launcher-preview"] = lambda ctx: probe(ctx, args)
    native["inside"]("gpui", args.binary.resolve(), "launcher-preview", animations=not args.no_animations,
                     desktop=setup, monitor="DP-1")

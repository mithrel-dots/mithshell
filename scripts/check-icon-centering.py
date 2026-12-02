#!/usr/bin/env python3
"""Measure device-pixel ink centering against real button backgrounds.

Run each scale through the private compositor harness:
  scripts/run-outside-dismiss-hyprland.py --private-client \
    python3 scripts/check-icon-centering.py BINARY 1 OUT

Use --observe-only with the old binary for a baseline, then --before BASELINE
with the current binary to generate a side-by-side zoom.
"""
import argparse
import base64
from contextlib import contextmanager
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys

import numpy as np
from PIL import Image, ImageDraw, ImageFont


HERE = Path(__file__).resolve().parent
hover = runpy.run_path(str(HERE / "check-hover-rollout.py"))
native = hover["native"]
output, wait, require = (native[key] for key in ("output", "wait", "require"))


def box(mask):
    y, x = np.nonzero(mask)
    if not len(x):
        return None
    return x.min(), y.min(), x.max() + 1, y.max() + 1


def green(image):
    r, g, b = image.transpose(2, 0, 1)
    return (g - r > 35) & (g - b > 35)


def magenta(image):
    r, g, b = image.transpose(2, 0, 1)
    return (r - g > 30) & (b - g > 30)


def runs(pixels):
    indices = np.flatnonzero(pixels)
    return [run for run in np.split(indices, np.where(np.diff(indices) > 1)[0] + 1) if len(run)]


def measure(image, names, destination):
    # Green marks the container; magenta marks the ink. Use the same threshold
    # for the old and new builds; ignore faint anti-aliased fringes.
    background = green(image)
    columns = [run for run in runs(background.any(axis=0)) if len(run) >= 8]
    require(len(columns) == len(names), f"expected {names}; found {len(columns)} button backgrounds")
    offsets = {}
    for name, run in zip(names, columns):
        x, y, right, bottom = box(background & (np.arange(image.shape[1]) >= run[0])
                                  & (np.arange(image.shape[1]) <= run[-1]))
        crop = image[y:bottom, x:right]
        ink = box(magenta(crop))
        require(ink is not None, f"{name}: no glyph ink")
        x0, y0, x1, y1 = ink
        offsets[name] = [float((x0 + x1 - (right - x)) / 2),
                         float((y0 + y1 - (bottom - y)) / 2)]
        Image.fromarray(crop.astype(np.uint8)).save(destination / f"{name}.png")
    return offsets


def zoom(before, after, names):
    tiles = [[Image.open(folder / f"{name}.png") for name in names] for folder in (before, after)]
    width = max(tile.width for row in tiles for tile in row) * 4 + 16
    height = max(tile.height for row in tiles for tile in row) * 4 + 55
    columns = 6
    sheet = Image.new("RGB", (max(150, width) * columns, height * 2 * (-(-len(names) // columns))), "#181c26")
    draw = ImageDraw.Draw(sheet)
    font = ImageFont.load_default(size=15)
    for row, folder in enumerate((before, after)):
        offsets = json.loads((folder / "offsets.json").read_text())
        for col, (name, tile) in enumerate(zip(names, tiles[row])):
            x, y = col % columns * max(150, width), (2 * (col // columns) + row) * height
            draw.text((x + 8, y + 5), f"{'Before' if row == 0 else 'After'}: {name}",
                      font=font, fill="white")
            dx, dy = offsets[name]
            draw.text((x + 8, y + 25), f"{dx:+.2f}, {dy:+.2f} px", font=font, fill="#b9c9ed")
            sheet.paste(tile.resize((tile.width * 4, tile.height * 4), Image.Resampling.NEAREST),
                        (x + 8, y + 46))
    sheet.save(after / "zoom.png")


def probe(ctx, scale, destination):
    os.environ.pop("WAYLAND_DEBUG", None)
    monitors = hover["monitors"]()
    monitor = next(m for m in monitors if m["name"] == "DP-1")
    mx, my, mw, mh = (monitor[key] for key in ("x", "y", "width", "height"))
    width = max(m["x"] + m["width"] for m in monitors)
    height = max(m["y"] + m["height"] for m in monitors)

    def point(x, y):
        output(ctx.pointer, *map(str, (int(x), int(y), width, height)), "move-only")

    point(mx + mw // 2, my + mh - 50)
    with ctx.server.accept()[0] as sock, sock.makefile("rb") as stream:
        sock.settimeout(6)

        def send(**fields):
            sock.sendall(json.dumps(fields).encode() + b"\n")

        require(json.loads(stream.readline())["type"] == "status", "missing search handshake")
        send(type="status", connected=["files"], total=1)
        ctx.cli("search", "--monitor", "DP-1")
        layer = wait("detached launcher layer",
                     lambda: dict(native["mapped_layers"]("mithshell-search")).get("DP-1"))
        output("wtype", "--", "centering")
        for n, line in enumerate(stream):
            request = json.loads(line)
            if request["type"] == "query":
                query_id = f"q{n}"
                send(type="ack", query_id=query_id)
                if request["text"] == "centering":
                    send(type="update", query_id=query_id, payload=base64.b64encode(json.dumps(
                        {"query_id": query_id, "input": "centering", "list": [],
                         "plugins": {"files": {"state": "done", "count": 0}}}).encode()).decode())
                    break

        launcher = (layer["x"], layer["y"], layer["w"], min(layer["h"], round(100 * scale)))

        def cleared_header():
            header = native["frame"](launcher)
            r, g, b = header.transpose(2, 0, 1)
            # The clear image is the only yellow element in this palette.
            if ink := box((r - b > 80) & (g - b > 80)):
                return header, ink

        header, ink = wait("launcher with clear-query image", cleared_header)
        Image.fromarray(header.astype(np.uint8)).save(destination / "launcher.png")
        offsets = measure(header, ("back", "refresh", "expand"), destination)
        # Clear search is an unframed symbolic image. Its 16 px square is
        # right-aligned inside the entry, whose background marks its bounds.
        _, y, right, bottom = box((np.abs(header - [32, 73, 190]) <= 3).all(axis=2))
        end = right - int(14 * scale) - 1
        mid_y = (y + bottom) / 2
        x0, y0, x1, y1 = ink
        offsets["clear"] = [float((x0 + x1) / 2 - (end - 8)), float((y0 + y1) / 2 - mid_y)]
        Image.fromarray(header.astype(np.uint8)).crop(
            (int(end - 16), round(mid_y - 8), int(end), round(mid_y + 8))
        ).save(destination / "clear.png")

        ctx.cli("close", "--monitor", "DP-1")
    wait("launcher closed", lambda: not native["mapped_layers"]("mithshell-search"))

    with native["running"]([sys.executable, HERE / "native_parity/player.py", "", str(ctx.bus_pid)],
                           stdout=subprocess.DEVNULL) as player:
        def slot(module, mode):
            return next((s["frame"] for s in ctx.status()["windows"]["DP-1"]["circles"]["slots"]
                         if s["module"] == module and s["mode"] == mode), None)

        def expand(module):
            compact = wait(f"compact {module} circle", lambda: slot(module, "compact"), process=player)
            point(mx + compact["x"] + compact["width"] / 2, my + compact["y"] + compact["height"] / 2)
            expanded = wait(f"expanded {module} circle", lambda: slot(module, "hoverexpanded"), process=player)
            x, y, w, h = (round(expanded[k]) for k in ("x", "y", "width", "height"))
            return mx + x, my + y, w, h

        region = expand("media")

        def transport_frame(segments):
            image = native["frame"](region)
            columns = [run for run in runs(green(image).any(axis=0)) if len(run) >= 8]
            if len(columns) != 3:
                return None
            target = image[:, columns[1][0]:columns[1][-1] + 1]
            _, y0, _, y1 = box(green(target))
            scan = magenta(target)[(y0 + y1) // 2]
            if len(runs(scan)) == segments:
                return (image,)

        media, = wait("painted pause icon (two bars)", lambda: transport_frame(2))
        Image.fromarray(media.astype(np.uint8)).save(destination / "media.png")
        offsets.update(measure(media, ("previous", "pause", "next"), destination))
        # Exercise the actual Play button after the private fixture pauses.
        bus, path, method = "org.mpris.MediaPlayer2.turntable", "/org/mpris/MediaPlayer2", \
            "org.mpris.MediaPlayer2.Player.PlayPause"
        output("gdbus", "call", "--session", "--dest", bus, "--object-path", path, "--method", method)
        wait("private player paused", lambda: ctx.status()["media"]["status"] == "Paused")
        paused, = wait("painted play icon (one triangle)", lambda: transport_frame(1))
        offsets["play"] = measure(paused, ("previous", "play", "next"), destination)["play"]

        point(mx + mw // 2, my + mh - 50)
        output("notify-send", "--app-name=Icon centering check", "--expire-time=15000", "Example notification")
        region = expand("notifications")
        notice = native["frame"](region)
        offsets.update(measure(notice, ("dismiss",), destination))

        point(mx + mw // 2, my + mh - 50)
        ctx.config.write_text(ctx.config.read_text().replace('left="notifications"\n', ""))
        ctx.cli("reload")
        ctx.cli("open", "--monitor", "DP-1")
        wait("dashboard", lambda: ctx.status()["windows"]["DP-1"]["view"] == "dashboard")
        def painted_history():
            # Restrict to the panel so the separately mapped toast cannot
            # contribute any accent pixels. Its last two rows contain the
            # history heading buttons and the example notification's close.
            dashboard = native["frame"]((mx + mw // 4, my, mw // 2, mh))
            rows = [run for run in runs(green(dashboard).any(axis=1)) if len(run) >= 8]
            if len(rows) >= 3:
                return dashboard, rows[-2], rows[-1]

        dashboard, heading, notification = wait("painted dashboard history", painted_history)
        Image.fromarray(dashboard.astype(np.uint8)).save(destination / "dashboard.png")
        offsets.update(measure(dashboard[heading[0]:heading[-1] + 1], ("clear-history", "bell"), destination))
        offsets.update(measure(dashboard[notification[0]:notification[-1] + 1], ("close-notice",), destination))
    return offsets


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("scale", type=float, choices=(1., 1.9))
    parser.add_argument("destination", type=Path)
    parser.add_argument("--observe-only", action="store_true")
    parser.add_argument("--before", type=Path)
    args = parser.parse_args()
    args.destination.mkdir(parents=True, exist_ok=True)

    @contextmanager
    def setup():
        with hover["second_output"](True, False, True, False, False):
            gate = Path(os.environ["XDG_RUNTIME_DIR"]) / "gate.toml"
            native["configure"](gate, "DP-1", args.scale)
            gate.write_text(gate.read_text().replace('style="symbolic"', 'style="glyph"')
                            .replace('[circles]', '[circles]\nleft="notifications"')
                            + '\n[notifications]\nposition="top-right"\n')
            gate.with_name("colors.css").write_text("""
                @define-color ms_surface_high #15b645;
                @define-color ms_on_surface #ff38f8;
                .search-content .close-button,
                .circle-surface .notification-row-dismiss,
                .circle-surface .media-circle-control {
                    border-color: #15b645;
                    background: #15b645;
                    color: #ff38f8;
                }
                .search-content entry.tarragon-search {
                    border-color: #2049be;
                    background: #2049be;
                }
                .search-content entry.tarragon-search image {
                    color: #ffff12;
                    -gtk-icon-size: 16px;
                }
            """)
            yield

    native["GATES"]["icon-centering"] = lambda ctx: probe(ctx, args.scale, args.destination)
    offsets = native["inside"]("gpui", args.binary.resolve(strict=True), "icon-centering",
                               desktop=setup, monitor="DP-1")
    (args.destination / "offsets.json").write_text(json.dumps(offsets, indent=2) + "\n")
    print(json.dumps(offsets), flush=True)
    if args.before:
        zoom(args.before, args.destination, offsets)
    if not args.observe_only:
        require(all(max(map(abs, delta)) <= .75 for delta in offsets.values()),
                f"ink is more than 0.75 device px from the button centre: {offsets}")

#!/usr/bin/env python3
"""Render the GPUI shell's states headlessly and compose a poster.

  python3 scripts/render-poster.py BINARY OUTDIR [--user-config TOML] [--compose-only]

Outside a compositor this launches one private Weston -> nested Hyprland session per
config via run-outside-dismiss-hyprland.py (set MITHSHELL_TEST_WESTON and
MITHSHELL_TEST_NESTED_COMPAT=1; wrap the whole command in your own flock/taskset),
then composes OUTDIR/gpui-poster.png from OUTDIR/tiles/*.png. It reuses the
check-native-parity fixture (private bus, sandboxed daemon, fake battery), the
launcher-preview fake search backend, the tray fixture and the MPRIS player.
"""
import argparse
import base64
import io
import json
import os
from pathlib import Path
import queue
import runpy
import socket
import subprocess
import sys
import threading
import time

import numpy as np
from PIL import Image, ImageDraw, ImageFilter, ImageFont

HERE = Path(__file__).resolve().parent
MON = (3840, 300, 5760, 2160)  # DP-1 origin and the nested compositor's global size
CONFIGS = ("user", "default", "lock")
SHOWN_HOME = "/home/user"  # what the sandboxed daemon sees instead of the temp runtime
DEFAULT_CONFIG = '[shell]\nmonitors=["*"]\n'
TITLE = "Why I'm no longer using Docker (on this development machine)"
# (config, tile name, caption); the order is the poster's reading order.
TILES = [
    ("user", "compact", "Compact pill"), ("user", "hover", "Hover peek: CPU / RAM / NET"),
    ("user", "media-compact", "Media playing"), ("user", "media-hover", "Media circle hover card"),
    ("user", "dashboard", "Dashboard"), ("user", "weather", "Weather page"),
    ("user", "launcher-empty", "Launcher"), ("user", "launcher-results", "Launcher: results and preview"),
    ("user", "notification", "Notification toast"), ("user", "osd-volume", "OSD: volume"),
    ("user", "osd-brightness", "OSD: brightness"), ("user", "osd-workspace", "OSD: workspace"),
    ("user", "tray", "Tray circle"), ("user", "tray-menu", "Tray menu"),
    ("user", "lock", "Lock screen (private fixture user)"),
    ("default", "compact", "Compact pill"), ("default", "hover", "Hover peek"),
    ("default", "dashboard", "Dashboard"), ("default", "launcher-results", "Launcher: results and preview"),
    ("default", "notification", "Notification toast"), ("default", "osd-volume", "OSD: volume"),
]


# ---------------------------------------------------------------- inner: render
def render(ctx, out, cfg):
    native = runpy.run_path(str(HERE / "check-native-parity.py"))
    output, wait, require = (native[k] for k in ("output", "wait", "require"))
    scale = 1.9 if cfg == "user" else 1.0
    tiles = out / "tiles"
    tiles.mkdir(parents=True, exist_ok=True)

    at = [0, 0]

    def pointer(x, y, mode="move"):
        at[:] = x, y
        output(ctx.pointer, str(MON[0] + x), str(MON[1] + y), str(MON[2]), str(MON[3]), mode)

    def cli(*a):
        ctx.cli(*a, "--monitor", "DP-1")

    def grab():
        raw = output("grim", "-o", "DP-1", "-t", "ppm", "-")
        img = np.asarray(Image.open(io.BytesIO(raw)).convert("RGB"), dtype=np.int16).copy()
        if at[1] > 400:  # a parked pointer's cursor is not part of the state; paint it out
            x, y = int(at[0]), int(at[1])
            img[y - 4:y + 40, x - 4:x + 30] = img[0, 0]
        return img

    def bbox(img, pad=0):
        bg = np.median(img[[0, -1]][:, [0, -1]], axis=(0, 1))
        rows, cols = np.nonzero((np.abs(img - bg).sum(axis=2) > 24))
        if not rows.size:
            return None
        h, w = img.shape[:2]
        return (max(cols.min() - pad, 0), max(rows.min() - pad, 0),
                min(cols.max() + 1 + pad, w), min(rows.max() + 1 + pad, h))

    def settle(name, delay=.7):
        """Save a tight crop once two frames 0.35 s apart agree on the painted extent."""
        time.sleep(delay)
        for _ in range(12):
            a, b = grab(), None
            time.sleep(.35)
            b = grab()
            box = bbox(b)
            if box and box == bbox(a) and np.abs(a - b).mean() < .05:
                break
        box = bbox(b, 28)
        require(box, f"{name}: blank frame")
        crop = Image.fromarray(b.astype(np.uint8)).crop(box)
        crop.save(tiles / f"{cfg}-{name}.png")
        print(f"{cfg}-{name}", crop.size, flush=True)

    def reset():
        pointer(410, 700)
        ctx.cli("close", "--monitor", "DP-1")
        time.sleep(.5)
        pointer(1880, 900)  # parked in empty desktop, away from every surface
        time.sleep(.3)

    def slots():
        win = ctx.status()["windows"].get("DP-1", {})
        return {(s["module"], s["mode"]): s["frame"] for s in win.get("circles", {}).get("slots", [])
                if s["present"] and isinstance(s["frame"], dict)}

    def centre(frame):
        return frame["x"] + frame["width"] / 2, frame["y"] + frame["height"] / 2

    tray_peer = loop = None
    events = queue.Queue()
    if cfg == "user":
        from gi.repository import GLib
        sys.path.insert(0, str(HERE))
        from gpui_tray_fixture import Peer
        icon = ctx.runtime / "tray-menu.png"
        Image.new("RGB", (32, 32), (31, 216, 142)).save(icon)
        loop = GLib.MainLoop()
        threading.Thread(target=loop.run, daemon=True).start()
        output("gdbus", "wait", "--session", "--timeout=8", "org.kde.StatusNotifierWatcher")
        tray_peer = Peer(os.environ["DBUS_SESSION_BUS_ADDRESS"], icon, events)
        wait("tray circle", lambda: ("tray", "compact") in slots())

    # Fake search backend for the launcher (as check-launcher-preview.py).
    with ctx.server.accept()[0] as sock, sock.makefile("rb") as stream:
        sock.settimeout(6)

        def send(**f):
            sock.sendall(json.dumps(f).encode() + b"\n")

        require(json.loads(stream.readline(65537))["type"] == "status", "no search handshake")
        send(type="status", connected=["files"], total=1)
        # Real paths are shown in the preview header; the sandbox maps these to /home/user/...
        (ctx.runtime / "Pictures").mkdir(exist_ok=True)
        (ctx.runtime / "Documents").mkdir(exist_ok=True)
        pic = ctx.runtime / "Pictures/sunset.png"
        w, h = 640, 400
        yy, xx = np.mgrid[:h, :w]
        grad = np.stack([90 + 120 * xx / w, 60 + 140 * yy / h, 200 - 90 * xx / w], -1).astype(np.uint8)
        Image.fromarray(grad).save(pic)
        notes = ctx.runtime / "Documents/notes.txt"
        notes.write_text("".join(f"line {n}: preview text\n" for n in range(40)))
        rows = [{"id": f"r{n}", "plugin": "files", "category": "files", "label": label, "description": "fixture",
                 "icon": "text-x-generic", "score": 1 - n * .01, "preview_path": path, "actions": [{"name": "open"}]}
                for n, (label, path) in enumerate([("Sunset.png", str(pic).replace(str(ctx.runtime), SHOWN_HOME)), ("Shopping list", ""),
                                                    ("notes.txt", str(notes).replace(str(ctx.runtime), SHOWN_HOME)),
                                                    ("Sunrise.png", str(pic).replace(str(ctx.runtime), SHOWN_HOME))])]

        def type_query(text):
            output("wtype", "-d", "12", "--", text)
            for n in range(200):
                req = json.loads(stream.readline(65537))
                if req["type"] == "query":
                    qid = f"q{n}"
                    send(type="ack", query_id=qid)
                    if req["text"] == text:
                        snap = {"query_id": qid, "input": text, "list": rows,
                                "plugins": {"files": {"state": "done", "count": len(rows)}}}
                        send(type="update", query_id=qid, payload=base64.b64encode(json.dumps(snap).encode()).decode())
                        return
            raise AssertionError("query never arrived")

        reset()
        settle("compact")
        pointer(960, round(24 * scale) + 4)
        settle("hover")
        reset()
        cli("open")
        settle("dashboard")
        if cfg == "user":
            reset()
            cli("weather")
            settle("weather", 1.5)
        reset()
        cli("search")
        if cfg == "user":
            settle("launcher-empty")
        type_query("ab")
        settle("launcher-results", 1.0)
        reset()
        output("notify-send", "-t", "30000", "Build finished", "All checks passed")
        settle("notification", 1.0)
        output("gdbus", "call", "--session", "--dest", "org.freedesktop.Notifications", "--object-path",
               "/org/freedesktop/Notifications", "--method", "org.freedesktop.Notifications.CloseNotification", "1")
        reset()
        for kind, value in (("volume", "65"), ("brightness", "40"), ("workspace", "3")):
            if cfg != "user" and kind != "volume":
                continue
            cli("osd", kind, "--value", value, "--timeout", "20000")
            settle(f"osd-{kind}")
            reset()

        if cfg != "user":
            return
        # Tray circle and its native menu (right click on the menu-bearing icon).
        c = slots()[("tray", "compact")]
        pointer(*centre(c))
        row = wait("tray hover", lambda: slots().get(("tray", "hoverexpanded")))
        settle("tray", .5)
        shot = grab()
        # The fixture's menu icon is the green one; right-click it for the dbusmenu popup.
        x0, y0, w0, h0 = (int(row[k]) for k in ("x", "y", "width", "height"))
        ys, xs = np.nonzero((np.abs(shot[y0:y0 + h0, x0:x0 + w0] - (31, 216, 142)).sum(axis=2) < 12))
        require(xs.size, "menu icon not painted")
        pointer(x0 + xs.mean(), y0 + ys.mean(), "right")
        time.sleep(.8)
        pointer(x0 + xs.mean() + 38, y0 + ys.mean() + 55)
        settle("tray-menu")
        output("wtype", "-k", "Escape")
        reset()

        # Media: a private MPRIS player with generated sleeve art.
        art = ctx.runtime / "media-sleeve.png"
        native["art"].sleeve().save(art)
        with native["running"]([sys.executable, HERE / "native_parity" / "player.py", str(art), str(ctx.bus_pid)],
                               stdout=subprocess.DEVNULL, env=dict(os.environ, MITHSHELL_TEST_TRACK_TITLE=TITLE)):
            wait("playing track", lambda: (ctx.status().get("media") or {}).get("status") == "Playing", 15)
            time.sleep(1)
            reset()
            settle("media-compact", 1.0)
            media = wait("media circle", lambda: next((f for (m, _), f in slots().items() if m == "media"), None))
            pointer(*centre(media))
            time.sleep(1)
            settle("media-hover", 1.0)
            pointer(1880, 900)


def inner():
    # The harness rewrites os.environ; read our settings first.
    out, cfg, user_config = Path(os.environ["POSTER_OUT"]), os.environ["POSTER_CFG"], os.environ["POSTER_USER_CONFIG"]
    binary = Path(sys.argv[2]).resolve()
    native = runpy.run_path(str(HERE / "check-native-parity.py"))
    hover = runpy.run_path(str(HERE / "check-hover-rollout.py"))
    from contextlib import contextmanager

    @contextmanager
    def setup():
        with hover["second_output"](True, False, True, False, False, width=1920, height=1080, hz=60):
            gate = Path(os.environ["XDG_RUNTIME_DIR"]) / "gate.toml"
            if cfg == "user":
                native["configure_from_file"](gate, Path(user_config))
            else:
                gate.write_text(DEFAULT_CONFIG)
            # No mouse arrow in any tile; the virtual pointer still drives hover.
            native["output"]("hyprctl", "eval", "hl.config({cursor={invisible=true}})")
            yield

    # Fake the host's real uptime inside the daemon sandbox.
    real_sandbox = native["smoke"]["daemon_sandbox"]

    def sandbox(runtime, *a, **k):
        fake = runtime / "uptime"
        fake.write_text("7384.12 100000.00\n")
        for d in ("Pictures", "Documents"):
            (runtime / d).mkdir(exist_ok=True)
        return [*real_sandbox(runtime, *a, **k), "--ro-bind", str(fake), "/proc/uptime",
                *(x for d in ("Pictures", "Documents") for x in ("--ro-bind", str(runtime / d), f"{SHOWN_HOME}/{d}"))]

    native["smoke"]["daemon_sandbox"] = sandbox
    native["GATES"]["poster"] = lambda ctx: render(ctx, out, cfg)
    native["inside"]("gpui", binary, "poster", animations=False, desktop=setup, monitor="DP-1")


# --------------------------------------------------------------------- compose
def font(size, bold=False):
    for name in ("DejaVuSans-Bold.ttf" if bold else "DejaVuSans.ttf", "LiberationSans-Regular.ttf"):
        try:
            return ImageFont.truetype(name, size)
        except OSError:
            pass
    return ImageFont.load_default()


def compose(out):
    W, M, G, COLS = 3840, 90, 60, 3
    present = [(c, n, cap) for c, n, cap in TILES if (out / "tiles" / f"{c}-{n}.png").exists()]
    cw = (W - 2 * M - (COLS - 1) * G) // COLS
    cards = []
    for c, n, cap in present:
        im = Image.open(out / "tiles" / f"{c}-{n}.png").convert("RGB")
        k = min(1.6, (cw - 60) / im.width, 760 / im.height)  # small tiles are enlarged at most 1.6x
        im = im.resize((round(im.width * k), round(im.height * k)), Image.Resampling.LANCZOS)
        card = Image.new("RGB", (cw, im.height + 150), (0, 0, 0))
        d = ImageDraw.Draw(card)
        d.rounded_rectangle((0, 0, cw - 1, card.height - 1), 28, fill=im.getpixel((0, 0)))
        card.paste(im, ((cw - im.width) // 2, 30))
        label = "user config" if c == "user" else "default config"
        d.text((30, im.height + 52), cap, font=font(40, True), fill=(235, 240, 250))
        d.text((30, im.height + 102), label, font=font(30), fill=(170, 185, 210))
        cards.append(card)
    heights = [0] * COLS
    place = []
    for card in cards:
        i = heights.index(min(heights))
        place.append((M + i * (cw + G), 330 + heights[i]))
        heights[i] += card.height + G
    H = 330 + max(heights) + M - G
    yy, xx = np.mgrid[:H, :W]
    t = (xx / W * .6 + yy / H * .4)[..., None]
    sky = np.array([(24, 32, 66), (70, 52, 110), (120, 66, 110)], float)
    bg = np.where(t < .5, sky[0] + (sky[1] - sky[0]) * t * 2, sky[1] + (sky[2] - sky[1]) * (t - .5) * 2)
    poster = Image.fromarray(bg.astype(np.uint8))
    d = ImageDraw.Draw(poster)
    d.text((M, 100), "mithshell", font=font(150, True), fill=(245, 245, 255))
    d.text((M, 270), "GPUI frontend, headless renders of every shell state", font=font(44), fill=(200, 210, 235))
    for card, (x, y) in zip(cards, place):
        shadow = Image.new("RGBA", (cw + 120, card.height + 120), (0, 0, 0, 0))
        ImageDraw.Draw(shadow).rounded_rectangle((60, 70, cw + 60, card.height + 70), 28, fill=(0, 0, 0, 110))
        poster.paste(shadow.filter(ImageFilter.GaussianBlur(24)), (x - 60, y - 60), shadow.filter(ImageFilter.GaussianBlur(24)))
        mask = Image.new("L", card.size, 0)
        ImageDraw.Draw(mask).rounded_rectangle((0, 0, card.width - 1, card.height - 1), 28, fill=255)
        poster.paste(card, (x, y), mask)
    poster.save(out / "gpui-poster.png")
    print("poster", poster.size, len(cards), "tiles")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("binary", type=Path)
    ap.add_argument("outdir", type=Path)
    ap.add_argument("--user-config", type=Path, default=HERE.parent / "docs/poster/user-config.toml")
    ap.add_argument("--compose-only", action="store_true")
    # The lock tile needs the private fixture, which is not in the repository.
    default = [c for c in CONFIGS if c != "lock" or os.environ.get("MITHSHELL_LOCK_FIXTURE")]
    ap.add_argument("--configs", nargs="+", choices=CONFIGS, default=default)
    args = ap.parse_args()
    out = args.outdir.resolve()
    out.mkdir(parents=True, exist_ok=True)
    if not args.compose_only:
        for cfg in args.configs:
            if cfg == "lock":  # private lock fixture, fake passwd user
                (out / "tiles").mkdir(exist_ok=True)
                subprocess.run([sys.executable, HERE / "run-outside-dismiss-hyprland.py", "--private-client",
                                sys.executable, HERE / "render-poster-lock.py", str(args.binary.resolve()),
                                str(out / "tiles/user-lock.png")], check=True)
                continue
            env = dict(os.environ, POSTER_CFG=cfg, POSTER_OUT=str(out), POSTER_USER_CONFIG=str(args.user_config.resolve()))
            subprocess.run([sys.executable, HERE / "run-outside-dismiss-hyprland.py", "--private-client",
                            sys.executable, __file__, "--inside", str(args.binary.resolve())], env=env, check=True)
    compose(out)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--inside"]:
        inner()
    else:
        main()

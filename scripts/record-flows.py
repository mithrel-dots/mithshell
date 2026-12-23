#!/usr/bin/env python3
r"""Record every user-facing shell flow, composited by a private headless Hyprland, as a video.

    MITHSHELL_TEST_WESTON=/path/to/weston MITHSHELL_TEST_NESTED_COMPAT=1 \
        python3 scripts/record-flows.py BINARY --output flows.mp4
    python3 scripts/record-flows.py BINARY --output tray.mp4 --scene tray-menu --scene circle-tray
    python3 scripts/record-flows.py GPUI_BINARY --compare RUNE_BINARY --output side-by-side.mp4
    python3 scripts/record-flows.py --list
    python3 scripts/record-flows.py --check-pacing      # prove one video frame per compositor frame

Each scene runs in its own private compositor, bus and daemon (run-outside-dismiss-hyprland.py),
so one broken flow cannot take the others down: it is reported and left out of the video.
Next to VIDEO.mp4 this writes VIDEO/ with, per scene, the clip, a contact sheet, the daemon log
and SCENE.json (captions, pacing measured from compositor presentation times, errors).

Everything on screen is invented: tracks, notifications, files, weather, sensors and accounts.
Needs what the harness and smoke-shell.py need, plus ffmpeg with h264_nvenc and drawtext,
awww, wayland-protocols, GTK 4 for Python, NumPy, Pillow, dbus-python and python-cryptography.
"""
import argparse
import base64
from contextlib import ExitStack, contextmanager
from datetime import datetime, timedelta, timezone
import json
import math
import os
from pathlib import Path
import runpy
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import warnings

HERE = Path(__file__).resolve().parent
FPS = 60
SIZE = 2560, 1440
SCALE = 1.5
FONT = "/usr/share/fonts/Adwaita/AdwaitaSans-Regular.ttf"
HOME = "/home/alex"  # what the sandboxed shell calls the fixture's home
SECOND = "REC-2"
SHIFT, CTRL = 1, 4  # xkb modifier masks
# Linux key codes, on the US layout test-virtual-keyboard.c sets up.
KEYS = {"Escape": 1, "Return": 28, "Up": 103, "Left": 105, "Right": 106, "Down": 108}
KEYS |= {key: first + n for first, row in ((16, "qwertyuiop"), (30, "asdfghjkl"), (44, "zxcvbnm")) for n, key in enumerate(row)}
SCENES = {}


def scene(title, **config):
    """Register a flow. Keyword tables override the base shell configuration."""
    def register(function):
        SCENES[function.__name__.replace("_", "-")] = title, config, function
        return function
    return register


# ------------------------------------------------------------------ invented artwork and files
def gradient(size, stops, angle=35):
    import numpy as np
    from PIL import Image
    w, h = size
    yy, xx = np.mgrid[:h, :w]
    t = (xx * math.cos(math.radians(angle)) / w + yy * math.sin(math.radians(angle)) / h)
    t = (t - t.min()) / (t.max() - t.min()) * (len(stops) - 1)
    low = np.clip(t.astype(int), 0, len(stops) - 2)
    stops = np.array(stops, float)
    rgb = stops[low] + (stops[low + 1] - stops[low]) * (t - low)[..., None]
    # Dither: a wide 8-bit gradient bands visibly once the encoder has seen it.
    rgb += np.random.default_rng(7).uniform(-.8, .8, (h, w, 1))
    return Image.fromarray(np.clip(rgb, 0, 255).astype("uint8"))


def landscape(size, sky, sun, hills):
    from PIL import ImageDraw
    image = gradient(size, sky, 90)
    draw = ImageDraw.Draw(image)
    w, h = size
    x, y, r = w * .68, h * .42, h * .13
    draw.ellipse((x - r, y - r, x + r, y + r), fill=sun)
    for n, color in enumerate(hills):
        base = h * (.58 + .13 * n)
        points = [(px, base + h * .06 * math.sin(px / w * (5 + 2 * n) + n * 1.7)
                   + h * .03 * math.sin(px / w * 17 + n)) for px in range(0, w + 8, 8)]
        draw.polygon([(0, h), *points, (w, h)], fill=color)
    return image


ICONS = {"ring": [(255, 158, 110), (226, 84, 122)], "page": [(94, 122, 247), (58, 66, 164)],
         "drop": [(72, 200, 182), (30, 122, 160)], "bars": [(150, 118, 246), (92, 66, 190)],
         "cloud": [(96, 165, 250), (59, 91, 219)], "bell": [(252, 196, 86), (240, 136, 62)]}


def app_icon(path, colors, shape):
    from PIL import Image, ImageDraw
    n = 256
    face = gradient((n, n), colors, 60).convert("RGBA")
    mask = Image.new("L", (n, n))
    ImageDraw.Draw(mask).rounded_rectangle((8, 8, n - 9, n - 9), 62, fill=255)
    draw = ImageDraw.Draw(face)
    white = (255, 255, 255, 240)
    if shape == "cloud":
        for box in ((52, 112, 132, 186), (88, 76, 176, 164), (140, 108, 208, 186)):
            draw.ellipse(box, fill=white)
        draw.rounded_rectangle((60, 140, 204, 186), 23, fill=white)
    elif shape == "drop":
        draw.polygon([(128, 52), (80, 142), (176, 142)], fill=white)
        draw.ellipse((74, 98, 182, 206), fill=white)
    elif shape == "bell":
        draw.pieslice((72, 62, 184, 190), 180, 360, fill=white)
        draw.rectangle((72, 124, 184, 170), fill=white)
        draw.rounded_rectangle((56, 162, 200, 180), 9, fill=white)
        draw.ellipse((112, 178, 144, 208), fill=white)
    elif shape == "bars":
        for i, height in enumerate((60, 110, 84, 130)):
            draw.rounded_rectangle((58 + 38 * i, 194 - height, 84 + 38 * i, 194), 10, fill=white)
    elif shape == "page":
        draw.rounded_rectangle((74, 52, 182, 204), 16, fill=white)
        for y in (88, 116, 144):
            draw.rounded_rectangle((94, y, 162, y + 10), 5, fill=(*colors[0], 255))
    else:
        draw.ellipse((66, 66, 190, 190), outline=white, width=26)
    face.putalpha(mask)
    face.save(path)
    return str(path)


CODE = '''//! Tide tables for a small harbour, computed offline.
use std::f64::consts::TAU;

/// One harmonic: amplitude in metres, period in hours.
struct Constituent {
    amplitude: f64,
    period: f64,
    phase: f64,
}

const HARBOUR: [Constituent; 3] = [
    Constituent { amplitude: 1.84, period: 12.42, phase: 0.31 },
    Constituent { amplitude: 0.62, period: 12.00, phase: 1.12 },
    Constituent { amplitude: 0.21, period: 25.82, phase: 2.40 },
];

fn height(hours: f64) -> f64 {
    HARBOUR
        .iter()
        .map(|c| c.amplitude * (TAU * hours / c.period + c.phase).cos())
        .sum()
}

fn main() {
    for hour in 0..24 {
        println!("{hour:02}:00  {:+.2} m", height(f64::from(hour)));
    }
}
'''


def demo_client(kind, title):
    """A small real toplevel, so workspaces and the overview have live windows to show."""
    import cairo
    import gi
    gi.require_version("Gtk", "4.0")
    from gi.repository import Gio, Gtk
    started = time.monotonic()
    palettes = {"editor": ((.10, .11, .16), (.48, .64, .97)), "chart": ((.08, .13, .14), (.35, .82, .68)),
                "photos": ((.14, .11, .13), (.96, .62, .48)), "terminal": ((.07, .08, .09), (.62, .85, .42))}
    background, accent = palettes[kind]

    def draw(_area, cr, w, h):
        now = time.monotonic() - started
        cr.set_source_rgb(*background)
        cr.paint()
        cr.set_source_rgba(1, 1, 1, .05)
        cr.rectangle(0, 0, w, 52)
        cr.fill()
        cr.select_font_face("Adwaita Sans", cairo.FONT_SLANT_NORMAL, cairo.FONT_WEIGHT_BOLD)
        cr.set_font_size(24)
        cr.set_source_rgba(1, 1, 1, .85)
        cr.move_to(24, 34)
        cr.show_text(title)
        cr.select_font_face("Iosevka Nerd Font Mono" if kind in ("editor", "terminal") else "Adwaita Sans")
        if kind == "chart":
            for row in range(5):
                cr.set_source_rgba(1, 1, 1, .08)
                cr.rectangle(40, 90 + row * (h - 150) / 4, w - 80, 1)
                cr.fill()
            for wave, alpha in ((1, 1), (1.7, .45)):
                cr.set_source_rgba(*accent, alpha)
                cr.set_line_width(4)
                for x in range(40, w - 40, 6):
                    y = h * .55 + h * .2 * math.sin(x / 130 * wave + now * 2) * math.cos(x / 410 + wave)
                    cr.line_to(x, y)
                cr.stroke()
        elif kind == "photos":
            columns = max(2, w // 300)
            tile = (w - 40 - 16 * (columns - 1)) / columns
            for i in range(columns * (int((h - 60) / (tile * .7 + 16)) + 1)):
                x, y = 20 + i % columns * (tile + 16), 64 + i // columns * (tile * .7 + 16)
                hue = (i * .37) % 1
                fill = cairo.LinearGradient(x, y, x + tile, y + tile * .7)
                fill.add_color_stop_rgb(0, .5 + .45 * math.sin(6.28 * hue), .45, .75 - .3 * hue)
                fill.add_color_stop_rgb(1, .95, .55 + .3 * math.sin(6.28 * hue + 2), .4)
                cr.set_source(fill)
                cr.rectangle(x, y, tile, tile * .7)
                cr.fill()
        else:
            cr.set_font_size(24)
            lines = CODE.splitlines() if kind == "editor" else [
                "alex@studio ~/harbour $ cargo run --release", "   Compiling tides v0.3.0", "    Finished in 1.24s",
                *(f"{hour:02}:00  {1.84 * math.cos(hour / 2 + .3):+.2f} m" for hour in range(24))]
            for i, line in enumerate(lines[:int((h - 80) / 34)]):
                keyword = line.lstrip().split(" ")[0] in ("use", "struct", "const", "fn", "for", "impl", "alex@studio")
                cr.set_source_rgba(*(accent if keyword else (.82, .85, .9)), .55 if "//" in line else .95)
                cr.move_to(24, 96 + i * 34)
                cr.show_text(line)
            cr.set_source_rgba(*accent, .9 if int(now * 2) % 2 else 0)
            cr.rectangle(24, h - 34, 10, 20)
            cr.fill()

    def tick(area, _clock):
        area.queue_draw()
        return True

    def activate(app):
        window = Gtk.ApplicationWindow(application=app, title=title, decorated=False)
        window.set_default_size(1100, 760)
        area = Gtk.DrawingArea()
        area.set_draw_func(draw)
        if kind == "chart":
            area.add_tick_callback(tick)
        window.set_child(area)
        window.present()

    app = Gtk.Application(application_id="demo.alex." + kind, flags=Gio.ApplicationFlags.NON_UNIQUE)
    app.connect("activate", activate)
    app.run([])


def counter_client():
    """Shows its own frame count as 16 black or white columns, for --check-pacing."""
    import gi
    gi.require_version("Gtk", "4.0")
    from gi.repository import Gtk
    count = 0

    def draw(_area, cr, w, h):
        for bit in range(16):
            cr.set_source_rgb(*[count >> bit & 1] * 3)
            cr.rectangle(bit * w / 16, 0, w / 16 + 1, h)
            cr.fill()

    def tick(area, _clock):
        nonlocal count
        count = count + 1 & 0xffff
        area.queue_draw()
        return True

    def activate(app):
        window = Gtk.ApplicationWindow(application=app, decorated=False)
        area = Gtk.DrawingArea()
        area.set_draw_func(draw)
        area.add_tick_callback(tick)
        window.set_child(area)
        window.fullscreen()
        window.present()

    app = Gtk.Application(application_id="demo.alex.counter")
    app.connect("activate", activate)
    app.run([])


# ------------------------------------------------------------------------------ fake services
class Machine:
    """Sensors, battery, backlight and mixer the sandboxed shell reads instead of the host's."""

    def __init__(self, runtime):
        self.root = runtime / "machine"
        self.audio = runtime / "test-audio"
        supply, light, card = (self.root / p for p in ("power_supply/BAT0", "backlight/panel", "net/wlan0"))
        for path in (supply, light, card / "device", card / "statistics", self.root / "thermal/thermal_zone0",
                     self.root / "hwmon", self.root / "proc", self.root / "etc", self.audio / "bin"):
            path.mkdir(parents=True)
        self.battery(64, "Discharging")
        for path, text in {supply / "type": "Battery", light / "brightness": "0620", light / "max_brightness": "1000",
                           card / "ifindex": "2", self.root / "thermal/thermal_zone0/type": "x86_pkg_temp",
                           self.root / "etc/os-release": 'PRETTY_NAME="Tidepool Linux"',
                           self.root / "etc/passwd": f"alex:x:{os.getuid()}:{os.getgid()}:Alex:{HOME}:/bin/false",
                           self.root / "etc/group": f"alex:x:{os.getgid()}:",
                           self.root / "etc/nsswitch.conf": "passwd: files\ngroup: files\nhosts: files"}.items():
            path.write_text(text + "\n")
        updated = self.root / "etc/desc"
        updated.touch()
        os.utime(updated, (time.time() - 9 * 3600,) * 2)
        (self.audio / "state").write_text("35 0\n")
        os.mkfifo(self.audio / "events", 0o600)
        shutil.copyfile(HERE / "fixtures/audio-device.py", self.audio / "bin/wpctl")
        (self.audio / "bin/pactl").symlink_to("wpctl")
        (self.audio / "bin/brightnessctl").write_text("""#!/usr/bin/python3
import sys
if sys.argv[-2] == "set":
    with open("/fixture/machine/backlight/panel/brightness", "r+") as light:
        level = int(light.read()) + (-50 if "-" in sys.argv[-1] else 50)
        light.seek(0)
        light.write(f"{min(1000, max(10, level)):04}\\n")
""")
        # Seven bars at Cava's configured 30 frames a second, moving like a steady beat.
        (self.audio / "bin/cava").write_text("""#!/usr/bin/python3
import math, time
start = time.monotonic()
for n in range(10**9):
    t = n / 30
    beat = math.exp(-4 * (t * 1.9 % 1))
    print(";".join(str(int(min(100, 14 + 50 * beat * math.exp(-i / 3)
          + 32 * abs(math.sin(t * (2.1 + i * .7) + i))))) for i in range(7)) + ";", flush=True)
    time.sleep(max(0, start + t - time.monotonic()))
""")
        for tool in ("wpctl", "brightnessctl", "cava"):
            (self.audio / "bin" / tool).chmod(0o700)
        for tool in ("bwrap", "ffprobe", "ffmpegthumbnailer"):
            if path := shutil.which(tool):
                (self.audio / "bin" / tool).symlink_to(path)
        self.busy = self.idle = self.received = self.sent = 0.
        self.files = {}
        self.sample(0)
        threading.Thread(target=self.run, daemon=True).start()

    def battery(self, percent, status):
        for name, value in (("capacity", percent), ("status", status)):
            (self.root / "power_supply/BAT0" / name).write_text(f"{value}\n")

    def sample(self, t):
        load = .34 + .2 * math.sin(t / 2.3) + .08 * math.sin(t * 1.7)
        self.busy += 240 * load * .25
        self.idle += 240 * (1 - load) * .25
        self.received += (3.1e6 + 2.2e6 * math.sin(t / 1.9)) * .25
        self.sent += (4.2e5 + 2.5e5 * math.sin(t / 3.1)) * .25
        available = int(32e6 * (.56 + .03 * math.sin(t / 5)))
        for path, text in (("proc/stat", f"cpu  {int(self.busy):012} 0 0 {int(self.idle):012} 0 0 0 0 0 0"),
                           ("proc/meminfo", f"MemTotal: 32000000 kB\nMemAvailable: {available:09} kB"),
                           ("proc/uptime", f"{187384 + t:010.2f} 100000.00"),
                           ("net/wlan0/statistics/rx_bytes", f"{int(self.received):014}"),
                           ("net/wlan0/statistics/tx_bytes", f"{int(self.sent):014}"),
                           ("thermal/thermal_zone0/temp", f"{int(1000 * (48 + 9 * load)):06}")):
            # Fixed-width in-place writes: the bind mounts pin inodes and a reader never sees a short file.
            if path not in self.files:
                self.files[path] = os.open(self.root / path, os.O_CREAT | os.O_WRONLY)
            os.pwrite(self.files[path], text.encode() + b"\n", 0)

    def run(self):
        started = time.monotonic()
        while True:
            time.sleep(.25)
            self.sample(time.monotonic() - started)

    def brightness(self):
        return int((self.root / "backlight/panel/brightness").read_text())

    def volume(self, percent):
        """A volume key: change the sink and let the shell notice through its mixer subscription."""
        subprocess.run([self.audio / "bin/wpctl", "set-volume", "@DEFAULT_AUDIO_SINK@", f"{percent}%"], check=True)

    def mute(self):
        subprocess.run([self.audio / "bin/wpctl", "set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"], check=True)

    def sandbox(self):
        args = ["--ro-bind", str(self.root / "net"), "/sys/class/net"]
        for name in ("power_supply", "backlight", "thermal", "hwmon"):
            args += ["--ro-bind", str(self.root / name), f"/sys/class/{name}"]
        for name in ("stat", "meminfo", "uptime"):
            args += ["--ro-bind", str(self.root / "proc" / name), f"/proc/{name}"]
        package = "/var/lib/pacman/local/tides-0.3.0-1"
        args += ["--dir", package, "--ro-bind", str(self.root / "etc/desc"), package + "/desc"]
        for name in ("os-release", "passwd", "group", "nsswitch.conf"):
            args += ["--ro-bind", str(self.root / "etc" / name), os.path.realpath(f"/etc/{name}")]
        return [*args, "--unshare-uts", "--hostname", "studio"]


def trust_fixture_origin(binary, runtime):
    """Weather comes over HTTPS from fixtures/desktop-widget-https.py inside the shell's empty network
    namespace. The shell only trusts its built-in roots, so its private copy gets one root's public
    key swapped for a throwaway one of the same curve, which then signs the fixture's certificate."""
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import ec
    point = lambda key: key.public_bytes(serialization.Encoding.X962, serialization.PublicFormat.UncompressedPoint)
    data = binary.read_bytes()
    with warnings.catch_warnings(action="ignore"):  # some public roots have odd serial numbers
        roots = x509.load_pem_x509_certificates(Path("/etc/ssl/certs/ca-certificates.crt").read_bytes())
    for root in roots:
        key = root.public_key()
        if isinstance(key, ec.EllipticCurvePublicKey) and point(key) in data:
            break
    else:
        raise RuntimeError("the binary embeds no elliptic-curve root to stand in for the weather fixture's")
    authority = ec.generate_private_key(key.curve)
    copy = runtime / "mithshell-recorded"
    copy.write_bytes(data.replace(point(key), point(authority.public_key())))
    copy.chmod(0o700)
    server = ec.generate_private_key(ec.SECP256R1())
    now = datetime.now(timezone.utc)
    hosts = ["api.github.com", "api.open-meteo.com", "geocoding-api.open-meteo.com", "lrclib.net"]
    certificate = (x509.CertificateBuilder().issuer_name(root.subject)
                   .subject_name(x509.Name.from_rfc4514_string("CN=Recording fixture"))
                   .public_key(server.public_key()).serial_number(x509.random_serial_number())
                   .not_valid_before(now - timedelta(days=1)).not_valid_after(now + timedelta(days=2))
                   .add_extension(x509.SubjectAlternativeName([x509.DNSName(h) for h in hosts]), False)
                   .add_extension(x509.BasicConstraints(False, None), True)
                   .sign(authority, hashes.SHA256()))
    (runtime / "server.pem").write_bytes(certificate.public_bytes(serialization.Encoding.PEM))
    (runtime / "server.key").write_bytes(server.private_bytes(
        serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))
    shutil.copyfile(HERE / "fixtures/desktop-widget-https.py", runtime / "desktop-widget-https.py")
    return copy


class Search:
    """A TarraGon stand-in that answers every keystroke from a fixed, invented catalogue."""

    def __init__(self, runtime, files):
        self.rows = []
        icons = runtime / "icons"
        icons.mkdir()
        for name, colors in ICONS.items():
            app_icon(icons / f"{name}.png", colors, name)
        for label, description, look, path, words in [
                ("Harbour at dusk.png", "~/Pictures", "ring", "Pictures/Harbour at dusk.png", "harbour photo tide"),
                ("tides.rs", "~/harbour/src", "page", "harbour/src/tides.rs", "harbour code tide"),
                ("Tide Tables", "Harbour levels and moon phases", "drop", "", "harbour app tide"),
                ("Morning fog.png", "~/Pictures", "ring", "Pictures/Morning fog.png", "harbour photo tide"),
                ("Sailing checklist.md", "~/Documents", "page", "Documents/Sailing checklist.md", "harbour notes tide"),
                ("Harbour Monitor", "Live buoy readings", "bars", "", "harbour app tide")]:
            self.rows.append({
                "id": label, "label": label, "description": description, "icon": str(icons / f"{look}.png"), "words": words,
                "plugin": "files" if path else "apps", "category": "files" if path else "apps",
                "preview_path": f"{HOME}/{path}" if path else "", "score": 1 - len(self.rows) * .07,
                "actions": [{"name": "Open", "default": True, "description": "Open"},
                            {"name": "Reveal", "description": "Show in folder", "type": "keep_open"},
                            {"name": "Copy path", "description": "Copy path", "type": "keep_open"}]})
        for path, content in files.items():
            (runtime / "home" / path).parent.mkdir(parents=True, exist_ok=True)
            content.save(runtime / "home" / path) if hasattr(content, "save") else (
                runtime / "home" / path).write_text(content)
        self.server = socket.socket(socket.AF_UNIX)
        self.server.bind(os.environ["TARRAGON_UI_SOCKET"])
        self.server.listen(4)
        self.selected = []
        threading.Thread(target=self.serve, daemon=True).start()

    def serve(self):
        while True:
            peer = self.server.accept()[0]
            threading.Thread(target=self.session, args=(peer,), daemon=True).start()

    def session(self, peer):
        count = 0

        def send(**fields):
            peer.sendall(json.dumps(fields).encode() + b"\n")

        for line in peer.makefile("rb"):
            request = json.loads(line)
            if request["type"] == "status":
                send(type="status", connected=["apps", "files"], total=2)
            elif request["type"] == "reload":
                send(type="reload_response", success=True, message="Reloaded")
            elif request["type"] == "query":
                count += 1
                text = request["text"].strip().lower()
                send(type="ack", query_id=f"q{count}")
                rows = [{k: v for k, v in row.items() if k != "words"} for row in self.rows
                        if text and text in f"{row['label']} {row['words']}".lower()]
                plugins = {name: {"state": "done", "count": sum(r["plugin"] == name for r in rows)}
                           for name in ("apps", "files")}
                payload = {"query_id": f"q{count}", "input": request["text"], "list": rows, "plugins": plugins}
                send(type="update", query_id=f"q{count}",
                     payload=base64.b64encode(json.dumps(payload).encode()).decode())
            elif request["type"] == "select":
                self.selected.append((request["result_id"], request["action"]))
                send(type="select_response", request_id=request["request_id"], success=True, message="Done")


class TrayItem:
    """A StatusNotifierItem, optionally with a DBusMenu given as (label, properties, children) rows."""

    def __init__(self, stage, title, icon, menu=None):
        from gi.repository import Gio
        import tray_fixture as sni
        V = sni.V
        self.clicked = []
        self.rows = {}
        self.conn = Gio.DBusConnection.new_for_address_sync(
            os.environ["DBUS_SESSION_BUS_ADDRESS"], Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
            | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION, None, None)
        stage.stack.callback(self.conn.close_sync, None)

        def index(rows):
            ids = []
            for label, properties, children in rows:
                id_ = len(self.rows) + 1
                self.rows[id_] = None
                values = {"label": V("s", label), **{k: V("b" if isinstance(v, bool) else "i" if isinstance(v, int)
                                                          else "s", v) for k, v in properties.items()}}
                if children:
                    values["children-display"] = V("s", "submenu")
                self.rows[id_] = values, index(children)
                ids.append(id_)
            return ids

        top = index(menu or [])

        def node(id_, depth):
            values, children = self.rows[id_] if id_ else ({}, top)
            return V("(ia{sv}av)", (id_, values, [node(c, depth - 1) for c in children] if depth else []))

        def called(_conn, _sender, _path, _iface, method, params, reply):
            args = params.unpack()
            if method == "AboutToShow":
                reply.return_value(V("(b)", (True,)))
            elif method == "GetLayout":
                reply.return_value(V.new_tuple(V("u", 1), node(args[0], args[1])))
            else:
                self.clicked.append((method, args))
                reply.return_value(None)

        def property_(_conn, _sender, _path, _iface, name):
            text = {"Id": title, "Title": title, "Status": "Active", "IconName": icon}.get(name, "")
            return {"IconPixmap": V("a(iiay)", []), "ItemIsMenu": V("b", bool(menu)),
                    "Menu": V("o", "/Menu" if menu else "/")}.get(name) or V("s", text)

        for path, xml in ((sni.ITEM, sni.ITEM_XML), ("/Menu", sni.MENU_XML)):
            self.conn.register_object(path, Gio.DBusNodeInfo.new_for_xml(xml).interfaces[0], called, property_, None)
        # The shell sorts icons by bus name, and the bus's own names put 10 before 9.
        name = "org.kde.StatusNotifierItem-" + title.replace(" ", "")
        self.conn.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "RequestName",
                            V("(su)", (name, 0)), None, Gio.DBusCallFlags.NONE, 3000, None)
        self.conn.call_sync(sni.WATCHER, "/StatusNotifierWatcher", sni.WATCHER, "RegisterStatusNotifierItem",
                            V("(s)", (name,)), None, Gio.DBusCallFlags.NONE, 3000, None)


# ------------------------------------------------------------------------- the private desktop
def toml(tables):
    # JSON scalars and arrays are valid TOML values.
    return "".join(f"[{name}]\n" + "".join(f"{k} = {json.dumps(v)}\n" for k, v in table.items())
                   for name, table in tables.items())


class Stage:
    """One scene's private desktop: compositor, fixtures, daemon, input devices and recorder."""

    def __init__(self, binary, work, name, title, config, stack, tools):
        self.work, self.name, self.stack = work, name, stack
        self.runtime = Path(os.environ["XDG_RUNTIME_DIR"])
        parity = runpy.run_path(str(HERE / "check-native-parity.py"))
        smoke = parity["smoke"]
        self.run, self.running, self._wait, self.layers = (
            smoke["output"], parity["running"], smoke["wait"], smoke["mapped_layers"])
        smoke["private_environment"](self.runtime)
        os.environ["RECORD_FLOWS_TOOLS"] = tools
        self.report = {"scene": name, "title": title, "captions": [], "outputs": []}
        self.daemon = self.recorders = None
        self.config = {
            "shell": {"monitors": ["*"], "scale": SCALE},
            "shell.motion": {"duration_scale": 1.0},
            "battery": {"wave": True},
            "launcher": {"presentation": "integrated"},
            "notifications": {},
            "weather": {"provider": "open-meteo", "city": "Portland"},
            "lock": {"pam_service": "recording"},
            "theme": {"mode": "dark"},
        }
        self.prepare_output()
        self.pointer(*SIZE)
        self.keyboard = stack.enter_context(self.running([os.environ["RECORD_FLOWS_TOOLS"] + "/keyboard"],
                                                         stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True))
        if self.keyboard.stdout.readline() != "ok\n":
            raise RuntimeError("the private compositor refused the keyboard")
        self.machine = Machine(self.runtime)
        wallpaper = self.runtime / "wallpaper.png"
        gradient(SIZE, [(38, 52, 92), (92, 82, 140), (196, 118, 132), (242, 180, 138)], 50).save(wallpaper)
        stack.enter_context(self.running(["awww-daemon"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
        self.wait("wallpaper daemon", lambda: subprocess.run(["awww", "query"], capture_output=True).returncode == 0)
        self.wallpaper = lambda path=wallpaper: self.run("awww", "img", "--transition-type", "none", path)
        self.wallpaper()
        # The overview reads its backdrop from the wallpaper picker's cache.
        cache = Path(os.environ["XDG_CACHE_HOME"]) / "skwd-wall-v2"
        cache.mkdir(parents=True)
        (cache / "outputs.json").write_text(json.dumps({self.monitor: {"type": "static", "path": str(wallpaper)}}))
        self.bus = stack.enter_context(parity["private_bus"](self.runtime))
        self.art = parity["art"].sleeve()
        self.search = Search(self.runtime, {
            "Pictures/Harbour at dusk.png": landscape(
                (1600, 1000), [(44, 40, 96), (196, 96, 120), (255, 190, 130)], (255, 226, 170),
                [(92, 62, 110), (58, 46, 92), (30, 28, 62)]),
            "Pictures/Morning fog.png": landscape(
                (1600, 1000), [(150, 180, 200), (214, 222, 224), (244, 236, 224)], (255, 250, 236),
                [(150, 172, 180), (108, 136, 148), (66, 94, 108)]),
            "harbour/src/tides.rs": CODE,
            "Documents/Sailing checklist.md": "# Before casting off\n\n- [x] Check the tide table\n- [x] Fuel and water\n"
                                              "- [ ] Radio check on channel 9\n- [ ] Log the route\n"})
        (self.runtime / "tasks.md").write_text(
            "- [x] Check the tide table\n- [ ] Splice the spare line\n- [ ] Print the route\n")
        now = datetime.now().astimezone()
        (self.runtime / "agenda.toml").write_text("".join(
            f'[[events]]\ntitle = "{title}"\nstarts_at = "{(now + timedelta(hours=hours)).isoformat(timespec="seconds")}"\n'
            for title, hours in (("Sailing club", 1), ("Dinner with Ines", 3), ("Dry dock visit", 26))))
        self.binary = trust_fixture_origin(binary, self.runtime)
        os.environ["GINKGO_VOICE_SOCKET"] = str(self.runtime / "voice.sock")
        self.voice = socket.socket(socket.AF_UNIX)
        self.voice.bind(os.environ["GINKGO_VOICE_SOCKET"])
        self.voice.listen(4)
        self.configure(**config)

    def prepare_output(self):
        self.monitor = self.monitors()[0]["name"]
        self.hypr(f'hl.monitor({{output="{self.monitor}",mode="{SIZE[0]}x{SIZE[1]}@{FPS}",position="0x0",scale=1}})'
                  "hl.config({misc={disable_watchdog_warning=true,background_color=0xff1b2030},"
                  "debug={suppress_errors=true},general={gaps_in=8,gaps_out=48,border_size=0},"
                  "decoration={rounding=16}})")
        self.wait("recording mode", lambda: (self.monitors()[0]["width"], self.monitors()[0]["height"]) == SIZE)
        self.run("hyprctl", "dismissnotify", "-1")

    # -- control and observation
    def monitors(self):
        return json.loads(self.run("hyprctl", "-j", "monitors"))

    def hypr(self, lua):
        reply = self.run("hyprctl", "eval", lua).decode().strip()
        if reply != "ok":
            raise RuntimeError(f"hyprctl eval: {reply}")

    def dispatch(self, lua):
        self.run("hyprctl", "dispatch", lua)

    def wait(self, label, probe, seconds=10):
        return self._wait(label, probe, seconds, self.daemon)

    def configure(self, **tables):
        """Merge tables (a double underscore in a name is a dot) and reload a running shell."""
        for name, values in tables.items():
            self.config.setdefault(name.replace("__", "."), {}).update(values)
        (self.runtime / "shell.toml").write_text(toml(self.config))
        if self.daemon:
            self.cli("reload")

    def cli(self, *args):
        return self.run(self.binary, *args)

    def status(self):
        return json.loads(self.cli("status", "--json"))["data"]

    def workspace(self, number):
        self.wait(f"workspace {number}", lambda: self.monitors()[0]["activeWorkspace"]["id"] == number)

    def island(self, monitor=None):
        return self.status()["windows"].get(monitor or self.monitor, {})

    def view(self, name, monitor=None):
        self.wait(f"{name} view", lambda: self.island(monitor).get("view") == name)

    def layer(self, namespace, monitor=None):
        return dict(self.layers("mithshell-" + namespace)).get(monitor or self.monitor)

    @property
    def scale(self):
        return self.config["shell"]["scale"]

    def panel(self, x, y):
        """A point in the expanded island, from its top centre."""
        return SIZE[0] / 2 + x * self.scale, y * self.scale

    def inside(self, frame, x, y):
        return frame[0] + x * self.scale, frame[1] + y * self.scale

    def circle(self, module, mode):
        """Its x, y, width and height on the output, once it has stopped moving."""
        previous = None

        def slot():
            nonlocal previous
            last, previous = previous, None
            for entry in self.island().get("circles", {}).get("slots", []):
                if entry["module"] == module and entry["mode"] == mode and entry["present"]:
                    previous = tuple(entry["frame"][k] for k in ("x", "y", "width", "height"))
            return previous == last and last
        return self.wait(f"{mode} {module} circle", slot)

    def start(self, *flags):
        pam = self.runtime / "pam.d"
        pam.mkdir()
        checker = self.runtime / "check-password"
        checker.write_text('#!/usr/bin/bash\nIFS= read -r -d "" answer\nsleep 0.6\n[ "$answer" = harbour ]\n')
        checker.chmod(0o700)
        # pam_exec turns a rejection into "System error"; pam_deny gives the usual answer.
        (pam / "recording").write_text(f"auth [success=1 default=ignore] pam_exec.so expose_authtok quiet {checker}\n"
                                       "auth requisite pam_deny.so\nauth required pam_permit.so\n"
                                       "account required pam_permit.so\n")
        smoke_sandbox = runpy.run_path(str(HERE / "smoke-shell.py"))["daemon_sandbox"]
        command = [*smoke_sandbox(self.runtime, self.binary, private_tmp=True), *self.machine.sandbox(),
                   "--ro-bind", str(pam), "/etc/pam.d", "--dir", HOME, "--bind", str(self.runtime / "home"), HOME,
                   "--setenv", "PATH", "/fixture/test-audio/bin", "--setenv", "HOME", str(self.runtime),
                   "--chdir", "/fixture", "--", "/usr/bin/python3", "/fixture/desktop-widget-https.py",
                   "/mithshell", "daemon", "--config", "/fixture/shell.toml", *flags]
        log = self.stack.enter_context((self.work / f"{self.name}.log").open("w"))
        self.daemon = self.stack.enter_context(self.running(command, stdout=log, stderr=subprocess.STDOUT))
        self.wait("mapped island", lambda: self.layer("island"), 25)
        self.wait("weather, search and sensors", lambda: (s := self.status()) and s["weather"]
                  and s["tarragon"]["connected"] and s["system"]["hardware"]["cpu_percent"] is not None, 20)
        self.run("gdbus", "wait", "--session", "--timeout=8", "org.freedesktop.Notifications")
        self.report["backend"] = self.status().get("backend")

    # -- fixtures a scene opts into
    def play(self):
        cover = self.runtime / "cover.png"
        self.art.save(cover)
        self.player = self.stack.enter_context(self.running(
            [sys.executable, HERE / "native_parity/spotify.py", cover, str(self.bus)], stdout=subprocess.DEVNULL))
        self.run("gdbus", "wait", "--session", "--timeout=5", "org.mpris.MediaPlayer2.spotify")
        self.media("PlayPause")
        self.wait("playing track", lambda: (self.status()["media"] or {}).get("status") == "Playing")

    def media(self, method):
        self.run("gdbus", "call", "--session", "--dest", "org.mpris.MediaPlayer2.spotify", "--object-path",
                 "/org/mpris/MediaPlayer2", "--method", "org.mpris.MediaPlayer2.Player." + method)

    def icon(self, shape):
        return str(self.runtime / "icons" / f"{shape}.png")

    def tray(self):
        self.run("gdbus", "wait", "--session", "--timeout=8", "org.kde.StatusNotifierWatcher")
        check = {"toggle-type": "checkmark", "toggle-state": 1}
        radio = {"toggle-type": "radio"}
        return [TrayItem(self, "Cloud Sync", self.icon("cloud"), [
                    ("Up to date", {"enabled": False}, []),
                    ("Pause syncing", {}, [("For one hour", {}, []), ("Until tomorrow", {}, []),
                                           ("On metered networks", check, [])]),
                    ("Bandwidth", {}, [("Unlimited", radio | {"toggle-state": 1}, []), ("Limited", radio, [])]),
                    ("", {"type": "separator"}, []),
                    ("Start at login", check, []), ("Quit", {}, [])]),
                TrayItem(self, "Colour Picker", self.icon("ring")),
                TrayItem(self, "Reminders", self.icon("bell"))]

    def notify(self, summary, body="", *, app="Harbour", icon=None, actions=(), replace=0, timeout=0, **hints):
        from gi.repository import Gio, GLib
        if not hasattr(self, "notices"):
            self.notices = Gio.DBusConnection.new_for_address_sync(
                os.environ["DBUS_SESSION_BUS_ADDRESS"], Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
                | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION, None, None)
        kinds = {int: "y", bool: "b", str: "s"}
        hints = {k.replace("_", "-"): GLib.Variant(kinds[type(v)], v) for k, v in hints.items()}
        bus = "org.freedesktop.Notifications"
        return self.notices.call_sync(
            bus, "/org/freedesktop/Notifications", bus, "Notify",
            GLib.Variant("(susssasa{sv}i)", (app, replace, icon or "", summary, body, list(actions), hints, timeout)),
            None, Gio.DBusCallFlags.NONE, 3000, None).unpack()[0]

    def listener(self):
        """Wait for the shell's voice subscription and return a sender of Ginkgo voice events."""
        self.voice.settimeout(12)
        peer = self.stack.enter_context(self.voice.accept()[0])
        count = 0

        def send(kind="state", **fields):
            nonlocal count
            event = dict(type=kind, seq=count, epoch_id="recording", schema_version=1, observed_at="now", listening=False,
                         recording_note=False, active_note_session_id="", text="", final=False, stream_id="voice")
            count += 1
            peer.sendall(json.dumps(event | fields).encode() + b"\n")

        send()
        return send

    def second_output(self):
        self.run("hyprctl", "output", "create", "headless", SECOND)
        self.hypr(f'hl.monitor({{output="{SECOND}",mode="{SIZE[0]}x{SIZE[1]}@{FPS}",position="{SIZE[0]}x0",scale=1}})')
        self.wait("second output", lambda: any(m["name"] == SECOND and m["x"] == SIZE[0] for m in self.monitors()))
        self.wait("second island", lambda: self.layer("island", SECOND))
        self.wallpaper()
        self.pointer(2 * SIZE[0], SIZE[1])

    def client(self, kind, title, workspace=1):
        self.dispatch(f"hl.dsp.focus({{workspace={workspace}}})")
        process = self.stack.enter_context(self.running(
            [sys.executable, __file__, "--client", kind, title], stderr=subprocess.DEVNULL,
            env=dict(os.environ, GDK_BACKEND="wayland", GSK_RENDERER="cairo", GTK_A11Y="none", GTK_USE_PORTAL="0")))
        self.wait(f"{title} window", lambda: any(c["title"] == title and c["mapped"] for c in json.loads(
            self.run("hyprctl", "-j", "clients"))))
        return process

    # -- input
    def pointer(self, width, height):
        """An absolute pointer covering a layout of this size, parked in its bottom right corner."""
        self.screen = width, height
        self.device = self.stack.enter_context(self.running(
            [self.runtime / "pointer", *map(str, (width - 2, height - 2, width, height)), "stream"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True))

    def device_send(self, line):
        self.device.stdin.write(line + "\n")
        self.device.stdin.flush()
        if self.device.stdout.readline() != "ok\n":
            raise RuntimeError(f"pointer device failed: {line}")

    def move(self, x, y, ms=420):
        self.device_send(f"glide {x} {y} {ms}")

    def press(self, button="left", hold=.07):
        self.device_send("press " + button)
        time.sleep(hold)
        self.device_send("release " + button)

    def click(self, x, y, ms=420, button="left"):
        self.move(x, y, ms)
        time.sleep(.08)
        self.press(button)

    def drag(self, start, end, ms=700):
        self.move(*start)
        time.sleep(.08)
        self.device_send("press left")
        time.sleep(.06)
        self.move(*end, ms)
        self.device_send("release left")

    def wheel(self, steps, gap=.07):
        for _ in range(abs(steps)):
            self.device_send(f"wheel {1 if steps > 0 else -1}")
            time.sleep(gap)

    def park(self, ms=420):
        self.move(self.screen[0] - 2, self.screen[1] - 2, ms)

    def key(self, name, modifiers=0):
        self.keyboard.stdin.write(f"{KEYS[name]} {modifiers}\n")
        self.keyboard.stdin.flush()
        if self.keyboard.stdout.readline() != "ok\n":
            raise RuntimeError(f"keyboard device failed: {name}")

    def type(self, text):
        for letter in text:
            self.key(letter)
            time.sleep(.055)

    # -- recording
    @contextmanager
    def record(self, *outputs):
        """Record the outputs from here on. hold() then follows one timeline, so waiting for the
        shell comes out of the pauses and two binaries' recordings stay in step."""
        outputs = outputs or (self.monitor,)
        self.start_ns = time.monotonic_ns()
        recorders = []
        for index, output in enumerate(outputs):
            clip, stamps = self.work / f"{self.name}.{index}.mkv", self.runtime / f"stamps-{index}"
            size = next(f"{m['width']}x{m['height']}" for m in self.monitors() if m["name"] == output)
            capture = subprocess.Popen([os.environ["RECORD_FLOWS_TOOLS"] + "/capture", output, str(self.start_ns), str(FPS), stamps],
                                       stdin=subprocess.PIPE, stdout=subprocess.PIPE)
            encoder = subprocess.Popen(
                ["ffmpeg", "-v", "error", "-y", "-f", "rawvideo", "-pixel_format", "bgr0", "-video_size", size,
                 "-framerate", str(FPS), "-i", "-", "-vf", "scale=out_color_matrix=bt709:out_range=tv,format=yuv420p",
                 "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709", "-color_range", "tv",
                 "-c:v", "h264_nvenc", "-preset", "p2", "-rc", "constqp", "-qp", "12", clip], stdin=capture.stdout)
            capture.stdout.close()
            recorders.append((capture, encoder, clip, stamps))
        try:
            for capture, _, _, stamps in recorders:
                self._wait("first captured frame", lambda: stamps.exists() and stamps.stat().st_size, 5, capture)
            time.sleep(.4)  # starting the encoder can cost a frame; the edit drops this lead-in
            self.timeline = time.monotonic()
            self.report["lead"] = round(self.timeline - self.start_ns / 1e9, 3)
            yield
        finally:
            self.report["seconds"] = round((time.monotonic_ns() - self.start_ns) / 1e9, 2)
            for capture, _, _, _ in recorders:
                capture.stdin.close()
            codes = [(capture.wait(timeout=30), encoder.wait(timeout=60)) for capture, encoder, _, _ in recorders]
            self.report["outputs"] = [{"clip": clip.name, "pacing": pacing(stamps.read_text())}
                                      for _, _, clip, stamps in recorders]
        if any(map(any, codes)):
            raise RuntimeError(f"recording failed: capture and encoder exit codes {codes}")

    def caption(self, text):
        self.report["captions"].append((round((time.monotonic_ns() - self.start_ns) / 1e9, 3), text))

    def hold(self, seconds):
        self.timeline = max(self.timeline + seconds, time.monotonic())
        time.sleep(max(0, self.timeline - time.monotonic()))


def pacing(stamps):
    """Compare real presentation times with the refresh clock. A burst is motion without a pause of
    more than six refreshes; within one, a skipped refresh is a frame the viewer sees held too long."""
    import numpy as np
    stamps, _, stalled = stamps.partition("stalled ")
    rows = np.array([line.split() for line in stamps.splitlines()], dtype=np.int64).reshape(-1, 2)
    slots, times = np.diff(rows[:, 0]), np.diff(rows[:, 1]) / 1e6
    inside = slots <= 6
    steady = times[slots == 1]
    return {"stalled_ms": int(stalled or 0), "frames": len(rows),
            "in_motion": int(inside.sum()), "held": int((slots[inside] > 1).sum()),
            "missed": int((slots[inside] - 1).sum()), "longest_hold": int(slots[inside].max(initial=1)),
            "interval_ms": [round(float(v), 2) for v in np.percentile(steady, [1, 50, 99])] if steady.size else []}


# ------------------------------------------------------------------------------------- scenes
# Positions inside a panel are in its design units, measured from the shipped layout.
CLOSE_UP = {"scale": 4.0}  # the pill fills more of the frame, still rendered natively
PANEL = {"scale": 2.25}


@scene("Compact island", shell=CLOSE_UP, battery={"wave": False})
def compact(s):
    for workspace, (kind, title) in enumerate((("editor", "tides.rs"), ("chart", "Harbour Monitor"),
                                               ("photos", "Pictures")), 1):
        s.client(kind, title, workspace)
    s.dispatch("hl.dsp.focus({workspace=1})")
    s.view("compact")
    time.sleep(1.5)
    with s.record():
        s.caption("workspaces, clock and battery")
        s.hold(1)
        s.caption("switching workspaces")
        for workspace in (2, 3, 1):
            s.dispatch(f"hl.dsp.focus({{workspace={workspace}}})")
            s.hold(.9)
        s.caption("scrolling over the workspace dots")
        s.move(*s.panel(0, 28))
        s.hold(.7)
        s.move(*s.panel(22 - s.island()["width"] / s.scale / 2, 28))
        s.wheel(1)
        s.workspace(2)
        s.hold(1.8)


@scene("Battery and media", shell=CLOSE_UP)
def battery_media(s):
    percent = lambda: (s.status()["system"]["battery"] or {}).get("percent")
    s.machine.battery(63, "Discharging")
    s.wait("battery poll", lambda: percent() == 63, 14)
    time.sleep(7.8)  # the shell reads the battery every ten seconds; be recording for the next one
    with s.record():
        s.caption("the pill fills to the charge")
        s.hold(1)
        s.machine.battery(88, "Charging")
        s.wait("charging", lambda: percent() == 88, 14)
        s.caption("charging")
        s.hold(1.6)
        s.caption("a player starts: spectrum and title")
        s.play()
        s.hold(2.6)


@scene("Dashboard", shell=PANEL)
def dashboard(s):
    with s.record():
        s.caption("hover")
        s.move(*s.panel(0, 25))
        s.hold(1.1)
        s.caption("click to expand")
        s.press()
        s.view("dashboard")
        s.hold(1.1)
        s.caption("volume and brightness")
        s.drag(s.panel(-112, 315), s.panel(-95, 315))
        s.wait("dragged volume", lambda: 60 <= s.status()["system"]["audio"]["percent"] <= 80)
        s.hold(1.4)
        s.click(*s.panel(137, 315))
        s.hold(.7)
        s.press()
        s.wait("raised backlight", lambda: s.machine.brightness() == 720)
        s.hold(.7)
        s.park(250)
        s.caption("reversed mid-flight")
        for pause in (.17, .15, .2, .15, .22, 1):
            s.cli("toggle")
            s.hold(pause)


@scene("Weather", shell=PANEL)
def weather(s):
    with s.record():
        s.caption("seven-day forecast and calendar")
        s.cli("weather")
        s.view("weather")
        s.hold(1.6)
        s.click(*s.panel(127, 362))
        s.hold(.7)
        s.press()
        s.hold(.7)
        s.caption("back to the dashboard")
        s.click(*s.panel(57, 77))
        s.view("dashboard")
        s.hold(1.3)
        s.caption("closing")
        s.key("Escape")
        s.hold(1)


@scene("On-screen displays", shell=CLOSE_UP)
def osd(s):
    with s.record():
        s.caption("volume")
        for volume in (40, 45, 50, 55):
            s.machine.volume(volume)
            s.cli("osd", "volume")
            s.hold(.25)
        s.hold(.4)
        s.caption("muted")
        s.machine.mute()
        s.hold(.05)
        s.cli("osd", "volume")
        s.hold(1)
        s.caption("brightness")
        for level in (62, 67, 72, 77):
            s.cli("osd", "brightness", "--value", str(level))
            s.hold(.25)
        s.hold(.4)
        s.caption("workspace")
        s.cli("osd", "workspace")
        s.hold(2.3)


@scene("Fullscreen on-screen display", shell=CLOSE_UP, notifications={
    "fullscreen_strategy": "ignore", "overlay_over_fullscreen": "normal"})
def osd_fullscreen(s):
    s.client("chart", "Harbour Monitor")
    s.dispatch('hl.dsp.window.fullscreen({mode="fullscreen"})')
    s.wait("fullscreen window", lambda: any(c["fullscreen"] for c in json.loads(s.run("hyprctl", "-j", "clients"))))
    time.sleep(1)
    with s.record():
        s.caption("over a fullscreen window")
        s.hold(.5)
        for volume in (40, 45, 50):
            s.machine.volume(volume)
            s.cli("osd", "volume")
            s.hold(.25)
        s.hold(2.2)


@scene("Media circle", shell=PANEL, circles={"left": "media", "right": "notifications"})
def circle_media(s):
    s.play()
    with s.record():
        s.caption("hover to expand")
        s.move(*s.inside(s.circle("media", "compact"), 16, 16))
        player = s.circle("media", "hoverexpanded")
        s.hold(1.2)
        track = lambda: s.status()["media"]
        s.caption("pause and next track")
        s.click(*s.inside(player, 204, 76))
        s.wait("paused track", lambda: track()["status"] == "Paused")
        s.hold(.9)
        s.press()
        s.wait("resumed track", lambda: track()["status"] == "Playing")
        s.hold(.5)
        s.click(*s.inside(player, 236, 76))
        s.wait("next track", lambda: track()["title"] == "Glass Harbour")
        s.hold(1.2)
        s.caption("collapses when the pointer leaves")
        s.park()
        s.circle("media", "compact")
        s.hold(.7)


@scene("Notification history", shell=PANEL, circles={"left": "tray", "right": "notifications"})
def circle_history(s):
    s.cli("inhibit")
    for summary, body, shape in (("Buoy 7", "Wind 14 kn, gusting 19", "bars"), ("Backup finished", "2.4 GB in 41 seconds", "cloud"),
                                 ("Ines", "The boat is ready for Saturday!", "ring"),
                                 ("Tide Tables", "High water at 17:42", "drop")):
        s.notify(summary, body, app=summary, icon=s.icon(shape))
    with s.record():
        s.caption("do not disturb: straight to history")
        s.hold(.5)
        s.notify("Sailing club", "Race briefing moved to 18:30", app="Mail", icon=s.icon("page"))
        s.hold(.9)
        s.caption("hover previews the latest")
        s.move(*s.inside(s.circle("notifications", "compact"), 16, 16))
        preview = s.circle("notifications", "hoverexpanded")
        s.hold(1.3)
        s.caption("the full history")
        s.click(preview[0] + preview[2] - 46 * s.scale, preview[1] + 18 * s.scale)
        full = s.circle("notifications", "fullexpanded")
        s.hold(1)
        s.click(full[0] + full[2] - 17 * s.scale, full[1] + 56 * s.scale)
        s.wait("dismissed row", lambda: len(s.status()["notifications"]) == 4)
        s.hold(.8)
        s.caption("Escape collapses it")
        s.key("Escape")
        s.park()
        s.circle("notifications", "compact")
        s.hold(.7)


@scene("Tray circle", shell=CLOSE_UP, circles={"left": "tray", "right": "notifications"})
def circle_tray(s):
    s.tray()
    with s.record():
        s.caption("hover to expand")
        s.move(*s.inside(s.circle("tray", "compact"), 16, 16))
        icons = s.circle("tray", "hoverexpanded")
        s.hold(.9)
        s.caption("right-click for the menu")
        s.click(*s.inside(icons, 16, 17), button="right")
        s.wait("menu open", lambda: s.island().get("tray_menu_open"))
        s.hold(1.4)
        s.key("Escape")
        s.hold(.4)
        s.park()
        s.circle("tray", "compact")
        s.hold(.6)


@scene("Tray menus", shell=PANEL)
def tray_menu(s):
    s.tray()
    menu = lambda is_open: s.wait(f"menu {'open' if is_open else 'closed'}",
                                  lambda: bool(s.island().get("tray_menu_open")) == is_open)
    icon = s.panel(-159, 386)
    with s.record():
        s.caption("menu inside the dashboard")
        s.cli("open")
        s.view("dashboard")
        s.hold(.7)
        s.click(*icon, button="right")
        menu(True)
        s.hold(1)
        s.caption("nested submenu")
        s.click(icon[0] + 110, icon[1] + 128)
        s.hold(1.3)
        s.caption("Escape closes only the menu")
        s.key("Escape")
        menu(False)
        s.hold(1)
        s.click(*icon, button="right")
        menu(True)
        s.hold(.7)
        s.caption("so does a click outside; the next one closes the dashboard")
        s.click(420, 900)
        menu(False)
        s.hold(1)
        s.click(440, 880, 120)
        s.view("compact")
        s.hold(1)


@scene("Notifications", shell=PANEL)
def notifications(s):
    with s.record():
        s.caption("in the pill")
        s.notify("Tide Tables", "High water at 17:42", icon=s.icon("drop"), timeout=1500)
        s.hold(2.1)
        s.configure(notifications={"position": "top-right"})
        s.caption("stacked: image, progress, actions and critical")
        s.notify("Harbour at dusk.png", "Saved to Pictures", app="Camera",
                 image_path=str(s.runtime / "home/Pictures/Harbour at dusk.png"))
        s.hold(.7)
        progress = s.notify("Uploading chart", "20 %", app="Cloud Sync", icon=s.icon("cloud"))
        for percent in (45, 70, 100):
            s.hold(.35)
            s.notify("Uploading chart" if percent < 100 else "Chart uploaded", f"{percent} %", app="Cloud Sync",
                     icon=s.icon("cloud"), replace=progress)
        s.hold(.4)
        s.notify("Gale warning", "Force 8 expected after midnight", app="Coastguard", icon=s.icon("bell"), urgency=2,
                 actions=("map", "Open map", "later", "Remind me later"))
        s.hold(1.3)
        s.caption("invoking an action, dismissing")
        stack = s.layer("notifications")
        # Rune's surface has the output's height, and room for shadows around the toasts.
        room = 40 if stack["h"] > SIZE[1] / 2 else 0
        origin = stack["x"] + room, stack["y"] + room
        toasts = lambda count: s.wait(f"{count} toasts", lambda: s.island()["notification_toasts"] == count)
        s.click(*s.inside(origin, 60, 87))
        toasts(2)
        s.hold(.7)
        s.click(*s.inside(origin, 294, 21))
        toasts(1)
        s.hold(1.3)


@scene("Integrated launcher")
def launcher(s):
    with s.record():
        s.caption("opens from the island")
        s.cli("search")
        s.view("search")
        s.hold(.9)
        s.caption("results and previews")
        s.type("harbour")
        s.hold(1.6)
        for _ in range(3):
            s.key("Down")
            s.hold(.7)
        s.caption("closing")
        s.key("Escape")
        s.hold(1)


@scene("Independent launcher", launcher={"presentation": "independent"})
def launcher_independent(s):
    with s.record():
        s.caption("a layer of its own")
        s.cli("search")
        s.wait("search layer", lambda: s.layer("search"))
        s.hold(.9)
        s.caption("closing and reopening")
        s.key("Escape")
        s.wait("closed launcher", lambda: not s.layer("search"))
        s.hold(.7)
        s.cli("search")
        s.wait("search layer", lambda: s.layer("search"))
        s.hold(.6)
        s.type("tide")
        s.hold(1.4)
        s.caption("detached into an ordinary window")
        s.key("o", CTRL | SHIFT)
        s.wait("launcher window", lambda: b"Mithshell Launcher" in s.run("hyprctl", "-j", "clients"))
        s.hold(1.8)


@scene("Desktop widgets", shell={"scale": 2.0}, desktop_widgets={
    "clock": True, "weather": True, "tasks": True, "agenda": True, "system": True, "now_playing": True, "lyrics": True,
    "lyrics_remote": True, "github": True, "github_user": "alder-studio", "tasks_file": "tasks.md",
    "agenda_file": "agenda.toml"})
def desktop_widgets(s):
    s.play()
    time.sleep(2.5)
    with s.record():
        s.caption("weather, tasks, agenda, system, lyrics and GitHub")
        s.hold(2.4)
        s.caption("fading out")
        s.cli("toggle-widgets")
        s.hold(1.2)
        s.caption("and back in")
        s.cli("toggle-widgets")
        s.hold(1.4)


@scene("Workspace overview")
def overview(s):
    for workspace, kind, title in ((1, "editor", "tides.rs"), (1, "terminal", "~/harbour"), (2, "chart", "Harbour Monitor"),
                                   (3, "photos", "Pictures"), (3, "terminal", "~/logbook")):
        s.client(kind, title, workspace)
    s.dispatch("hl.dsp.focus({workspace=1})")
    s.play()
    time.sleep(1.5)
    with s.record():
        s.hold(.4)
        s.caption("live windows beside the widgets")
        s.stack.enter_context(s.running([s.binary, "overview"]))
        s.hold(2.4)
        s.caption("moving between workspaces")
        for workspace in (2, 3):
            s.key("Down")
            s.workspace(workspace)
            s.hold(1.2)
        s.caption("Enter goes there")
        s.key("Return")
        s.hold(1.2)


@scene("Overview of a scrolling workspace")
def overview_scrolling(s):
    s.hypr('hl.workspace_rule({workspace="2",layout="scrolling"}) hl.config({scrolling={column_width=0.95}})')
    for workspace, kind, title in ((1, "photos", "Pictures"), (2, "terminal", "~/harbour"), (2, "chart", "Harbour Monitor"),
                                   (2, "editor", "tides.rs"), (2, "photos", "Moorings"), (2, "terminal", "~/logbook")):
        s.client(kind, title, workspace)
    s.play()
    time.sleep(1.5)
    with s.record():
        s.hold(.6)
        s.caption("a workspace wider than the screen")
        s.stack.enter_context(s.running([s.binary, "overview"]))
        s.hold(2.6)
        s.caption("Left moves the focus")
        for pause in (.7, .7, 1.1):
            s.key("Left")
            s.hold(pause)
        # Hyprland must not scroll back to the focused window meanwhile.
        s.wait("window gliding into place", lambda: 0 <= next(c["at"][0] for c in json.loads(
            s.run("hyprctl", "-j", "clients")) if c["title"] == "Harbour Monitor") < 100)
        s.caption("Enter goes there")
        s.key("Return")
        s.wait("selected window", lambda: json.loads(s.run("hyprctl", "-j", "activewindow")).get("title") == "Harbour Monitor")
        s.hold(1.4)


@scene("Voice bubble", shell=PANEL, voice={"enabled": True})
def voice(s):
    send = s.listener()
    with s.record():
        send(capture_state="starting")
        s.caption("the microphone starts")
        s.hold(1)
        note = {"recording_note": True, "active_note_session_id": "note-1"}
        send(**note)
        s.caption("a note is dictated")
        text = ""
        for n, word in enumerate("Check the mooring lines before the wind turns".split(), 1):
            text = f"{text} {word}".strip()
            send("transcript", **note, text=text, utterance_id="u1", revision=n)
            for step in range(6):
                send("level", **note, level=.35 + .3 * math.sin(n * 2 + step))
                s.hold(.04)
        s.hold(.4)
        send()
        s.caption("processed and saved")
        s.hold(.7)
        send("note.saved", note_session_id="note-1", note_id="n1", text=text)
        s.hold(2.6)


@scene("Theme and palette", shell=PANEL)
def theme(s):
    s.play()
    s.cli("open")
    s.view("dashboard")
    time.sleep(1)
    with s.record():
        s.hold(.7)
        for color in ("#2f9e7a", "#e0a030"):
            s.caption(f"accent {color}")
            s.cli("theme", "set", "--color", color)
            s.hold(1.1)
        s.caption("from a wallpaper")
        picture = s.runtime / "home/Pictures/Harbour at dusk.png"
        s.wallpaper(picture)
        s.cli("theme", "set", "--image", picture)
        s.hold(1.4)
        s.caption("light mode")
        s.cli("theme", "mode", "light")
        s.hold(1.4)


@scene("Multiple outputs", shell=PANEL)
def outputs(s):
    s.second_output()
    time.sleep(2)  # the new output fades in
    with s.record(s.monitor, SECOND):
        s.caption("each output has its own island")
        s.hold(.5)
        s.cli("open", "--monitor", s.monitor)
        s.hold(1)
        s.cli("weather", "--monitor", SECOND)
        s.hold(1.4)
        s.cli("close", "--monitor", "all")
        s.hold(.7)
        s.caption("feedback on all of them")
        s.machine.volume(48)
        s.cli("osd", "volume", "--monitor", "all")
        s.hold(2)


@scene("Session lock", shell=PANEL)
def lock(s):
    s.client("editor", "tides.rs")
    time.sleep(2.5)  # the lock refuses to take its backdrop from the shell's first two seconds
    with s.record():
        s.hold(.4)
        s.caption("locked")
        s.cli("lock")
        s.hold(1.5)
        s.caption("wrong password")
        s.type("anchor")
        s.hold(.7)
        s.key("Return")
        s.hold(1.7)
        s.caption("unlocked with the right one")
        s.type("harbour")
        s.hold(.8)
        s.key("Return")
        s.wait("unlock", lambda: not s.status()["lock"])
        s.hold(1.3)
    # On a busy machine the shell gives up on its blurred backdrop without a word and locks over black.
    edge = subprocess.check_output(["ffmpeg", "-v", "error", "-ss", str(s.report["captions"][1][0]), "-i",
                                    s.work / "lock.0.mkv", "-frames:v", "1", "-vf", "crop=64:64:iw-64:ih/2,format=gray",
                                    "-f", "rawvideo", "-"])
    if sum(edge) / len(edge) < 8:
        raise RuntimeError("locked without the blurred backdrop")


# ------------------------------------------------------------------------- running and editing
def inside(name, binary, work):
    title, config, function = SCENES[name]
    tools = str(work.parent)
    sys.path.insert(0, str(HERE))
    from gi.repository import GLib
    threading.Thread(target=GLib.MainLoop().run, daemon=True).start()
    report, error = {"scene": name, "title": title, "captions": [], "outputs": []}, None
    with ExitStack() as stack:
        try:
            stage = Stage(binary, work, name, title, config, stack, tools)
            report = stage.report
            stage.start()
            function(stage)
        except Exception as failure:  # reported per scene; the video is made from the ones that worked
            import traceback
            traceback.print_exc()
            error = f"{type(failure).__name__}: {failure}"
    report["error"] = error
    (work / f"{name}.json").write_text(json.dumps(report, indent=2) + "\n")
    return int(error is not None)


def private(*command, timeout=120):
    env = dict(os.environ, MITHSHELL_TEST_CLIENT_TIMEOUT=str(timeout), PYTHONDONTWRITEBYTECODE="1",
               XCURSOR_THEME="Bibata-Modern-Classic" if Path("/usr/share/icons/Bibata-Modern-Classic").is_dir() else "Adwaita",
               XCURSOR_SIZE="32", XCURSOR_PATH="/usr/share/icons")
    return subprocess.run([sys.executable, HERE / "run-outside-dismiss-hyprland.py", "--private-client",
                           sys.executable, __file__, *map(str, command)], env=env).returncode


def build_tools(work):
    staging = Path("/usr/share/wayland-protocols/staging")
    capture = [staging / name / f"{name}-v1.xml" for name in (
        "ext-image-capture-source", "ext-image-copy-capture", "ext-foreign-toplevel-list")]
    for tool, source, protocols in (("capture", "record-flows.c", capture),
                                    ("keyboard", "test-virtual-keyboard.c", [HERE / "virtual-keyboard.xml"])):
        for xml in protocols:
            subprocess.run(["wayland-scanner", "client-header", xml, work / f"{xml.stem}.h"], check=True)
            subprocess.run(["wayland-scanner", "private-code", xml, work / f"{xml.stem}.c"], check=True)
        subprocess.run(["cc", "-O2", "-Wall", "-Werror", "-I", work, HERE / source, *(work / f"{x.stem}.c" for x in protocols),
                        "-lwayland-client", "-lpthread", "-lm", "-o", work / tool], check=True)


def text_filter(work, text, position, between=None):
    """drawtext reads the words from a file, so captions need no filter escaping."""
    path = work / f"text-{len(list(work.iterdir()))}"
    path.write_text(text)
    enable = f":enable='between(t,{between[0]:.3f},{between[1]:.3f})'" if between else ""
    return (f"drawtext=fontfile={FONT}:textfile={path}:expansion=none:{position}:fontsize=30:fontcolor=white@0.92:"
            f"box=1:boxcolor=0x10131c@0.6:boxborderw=16{enable}")


ENCODE = ["-pix_fmt", "yuv420p", "-c:v", "h264_nvenc", "-preset", "p6", "-tune", "hq", "-rc", "vbr", "-cq", "20", "-b:v", "0",
          "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709", "-color_range", "tv"]


def ffmpeg(*args):
    subprocess.run(["ffmpeg", "-v", "error", "-y", *map(str, args)], check=True)


def finish_clip(reports, folders, labels, clip, texts):
    """Put one scene's outputs in one frame, both binaries next to each other, and caption them."""
    seconds = max(report["seconds"] - report["lead"] for report in reports)
    inputs, graph, sides = [], [], []
    for side, (report, folder) in enumerate(zip(reports, folders)):
        tiles = []
        for output in report["outputs"]:
            index = len(inputs) // 2
            inputs += ["-i", folder / output["clip"]]
            fit = f",scale={SIZE[0] // 2}:-2:flags=lanczos" if len(report["outputs"]) > 1 else ""
            graph.append(f"[{index}:v]trim=start={report['lead']},setpts=PTS-STARTPTS,"
                         f"tpad=stop=-1:stop_mode=clone,trim=duration={seconds}{fit}[i{index}]")
            tiles.append(f"[i{index}]")
        joined = f"hstack=2,pad={SIZE[0]}:{SIZE[1]}:0:(oh-ih)/2:0x0c0e14" if len(tiles) > 1 else "null"
        if len(reports) > 1:  # NVENC's H.264 is at most 4096 pixels wide
            joined += (",scale=1920:1080:flags=lanczos,pad=iw:ih+88:0:0:0x0c0e14,"
                       + text_filter(texts, labels[side], ("x=40", "x=w-tw-40")[side] + ":y=h-th-30"))
        graph.append("".join(tiles) + joined + f"[s{side}]")
        sides.append(f"[s{side}]")
    # The captions follow the first recording; hold() keeps the second one in step with it.
    first = reports[0]
    steps = [(max(0, at - first["lead"]), text) for at, text in first["captions"]]
    if not steps or steps[0][0] > .1:
        steps.insert(0, (0, None))
    ends = [at for at, _ in steps[1:]] + [seconds + 1]
    captions = [text_filter(texts, f"{first['title']}  ·  {text}" if text else first["title"],
                            f"x=(w-tw)/2:y=h-th-{30 if len(reports) > 1 else 36}", (at, end - .001))
                for (at, text), end in zip(steps, ends)]
    graph.append("".join(sides) + (f"hstack={len(sides)}," if len(sides) > 1 else "") + ",".join(captions) + "[out]")
    ffmpeg(*inputs, "-filter_complex", ";".join(graph), "-map", "[out]", "-r", FPS, *ENCODE, clip)
    return seconds


def contact_sheet(clip, sheet, seconds):
    """Four frames a second, numbered in seconds, readable without playing the clip."""
    rows = math.ceil(seconds * 4 / 5)
    stamp = f"drawtext=fontfile={FONT}:text='%{{pts\\:hms}}':x=8:y=6:fontsize=20:fontcolor=white:box=1:boxcolor=black@0.6"
    ffmpeg("-i", clip, "-vf", f"fps=4:round=up,scale=768:-2:flags=area,{stamp},tile=5x{rows}:padding=6:color=0x202020",
           "-frames:v", 1, sheet)


def record(binary, names, folder):
    folder.mkdir()
    reports = {}
    for name in names:
        started = time.monotonic()
        private("--inside", name, binary, folder)
        path = folder / f"{name}.json"
        report = json.loads(path.read_text()) if path.is_file() else {
            "scene": name, "outputs": [], "error": "the private compositor failed or ran out of time"}
        reports[name] = report
        summary = " | ".join(
            "{frames} frames, {held} held of {in_motion} in motion, intervals {interval_ms} ms, "
            "encoder stalls {stalled_ms} ms".format(**o["pacing"])
            for o in report["outputs"])
        print(f"{'FAIL' if report['error'] else 'ok  '} {folder.name}/{name}: {report['error'] or summary} "
              f"({time.monotonic() - started:.0f}s)", flush=True)
    return reports


def check_pacing_inside(work):
    """Record a still desktop, which must stay still, and a client that shows its own frame count, whose every
    frame must reach the video once, for as long as the compositor's presentation times say it was shown."""
    import numpy as np
    stage = Stage.__new__(Stage)  # just the recorder: no shell and no fixtures
    stage.name, stage.work, stage.runtime, stage.daemon = "pacing", work, Path(os.environ["XDG_RUNTIME_DIR"]), None
    smoke = runpy.run_path(str(HERE / "smoke-shell.py"))
    smoke["private_environment"](stage.runtime)
    os.environ["RECORD_FLOWS_TOOLS"] = str(work)
    stage.run, stage._wait, stage.report = smoke["output"], smoke["wait"], {}
    stage.prepare_output()
    time.sleep(3)
    with stage.record():
        time.sleep(3)
    still = stage.report["outputs"][0]["pacing"]["frames"]
    client = subprocess.Popen([sys.executable, __file__, "--client", "counter", ""],
                              env=dict(os.environ, GDK_BACKEND="wayland", GSK_RENDERER="cairo", GTK_A11Y="none"))
    stage.wait("counter window", lambda: json.loads(stage.run("hyprctl", "-j", "clients")))
    time.sleep(1.5)
    with stage.record():
        time.sleep(8)
    client.kill()
    pace = stage.report["outputs"][0]["pacing"]
    raw = subprocess.check_output(["ffmpeg", "-v", "error", "-i", work / "pacing.0.mkv", "-vf", "scale=160:-2:flags=area",
                                   "-pix_fmt", "gray", "-f", "rawvideo", "-"])
    frames = np.frombuffer(raw, np.uint8).reshape(-1, SIZE[1] * 160 // SIZE[0], 160)[:, 40, 5::10] > 128
    steps = np.diff(frames @ (1 << np.arange(16)))[FPS // 2:]  # scenes start after record()'s settling pause
    lost, repeated = int(np.count_nonzero(steps > 1) + np.count_nonzero(steps < 0)), int(np.count_nonzero(steps == 0))
    passed = still <= 3 and not lost and repeated <= pace["missed"]
    print(f"still desktop: {still} new frame(s) in three seconds")
    print(f"moving client: {len(steps)} video frames, {lost} lost, {repeated} repeated; "
          f"the compositor itself missed {pace['missed']} refreshes")
    print(f"presentation intervals, 1st/50th/99th percentile: {pace['interval_ms']} ms\n{'PASS' if passed else 'FAIL'}")
    return int(not passed)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("binary", type=Path, nargs="?")
    parser.add_argument("--output", type=Path, help="the finished .mp4")
    parser.add_argument("--scene", action="append", choices=SCENES, metavar="NAME", help="only these scenes (repeatable)")
    parser.add_argument("--compare", type=Path, metavar="OTHER_BINARY", help="render a second binary's run alongside")
    parser.add_argument("--list", action="store_true", help="list the scenes")
    parser.add_argument("--check-pacing", action="store_true", help="check the recorder itself, without a shell")
    args = parser.parse_args()
    if args.list:
        for name, (title, _, _) in SCENES.items():
            print(f"{name:16} {title}")
        return 0
    with tempfile.TemporaryDirectory(prefix="record-flows-") as temporary:
        work = Path(temporary)
        build_tools(work)
        if args.check_pacing:
            return private("--inside-pacing", work)
        if not args.binary or not args.output:
            parser.error("BINARY and --output are required")
        binaries = [p.resolve(strict=True) for p in (args.binary, args.compare) if p]
        names = args.scene or list(SCENES)
        output = args.output.resolve()
        details = output.with_suffix("")
        details.mkdir(parents=True, exist_ok=True)
        folders = [work / f"run-{index}" for index in range(len(binaries))]
        runs = [record(binary, names, folder) for binary, folder in zip(binaries, folders)]
        texts = work / "texts"
        texts.mkdir()
        backends = [next((r["backend"] for r in run.values() if r.get("backend")), "") for run in runs]
        labels = [{"gpui": "GPUI", "rune": "Rune"}.get(b, b or "?") for b in backends]
        if len(set(labels)) < len(labels):
            labels = [f"{label} · {binary.name}" for label, binary in zip(labels, binaries)]
        clips = []
        for name in names:
            reports = [run[name] for run in runs]
            for folder, label in zip(folders, labels):
                for path in (folder / f"{name}.log", folder / f"{name}.json"):
                    if path.is_file():
                        prefix = f"{folder.name}-" if len(runs) > 1 else ""
                        shutil.copyfile(path, details / (prefix + path.name))
            clip = details / f"{name}.mp4"
            for stale in (clip, details / f"{name}.png"):
                stale.unlink(missing_ok=True)
            if not all(report["outputs"] for report in reports):
                continue
            contact_sheet(clip, details / f"{name}.png", finish_clip(reports, folders, labels, clip, texts))
            if not any(report["error"] for report in reports):
                clips.append(clip)
        if clips:
            (work / "clips").write_text("".join(f"file '{clip}'\n" for clip in clips))
            ffmpeg("-f", "concat", "-safe", 0, "-i", work / "clips", "-c", "copy", "-movflags", "+faststart", output)
            print(output)
        failures = sum(bool(report["error"]) for run in runs for report in run.values())
        if failures:
            print(f"{failures} scene(s) failed and are not in the video; see {details}", file=sys.stderr)
        return int(failures > 0)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--client"]:
        counter_client() if sys.argv[2] == "counter" else demo_client(*sys.argv[2:])
    elif sys.argv[1:2] == ["--inside"]:
        sys.exit(inside(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4])))
    elif sys.argv[1:2] == ["--inside-pacing"]:
        sys.exit(check_pacing_inside(Path(sys.argv[2])))
    else:
        sys.exit(main())

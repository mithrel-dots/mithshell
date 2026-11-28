#!/usr/bin/env python3
"""Exercise actual GPUI pixels and the theme.engine = "gtk" gtk.css palette in a disposable compositor.

    python3 scripts/test-gpui-theme.py /absolute/path/to/gpui/mithshell

Uses the existing private Weston -> Hyprland runner, grim, wtype, fc-match, fontTools and Pillow.
"""
import base64
import io
import json
import os
from pathlib import Path
import runpy
import socket
import subprocess
import sys
import threading
from contextlib import contextmanager

from PIL import Image, ImageChops


HERE = Path(__file__).resolve()


def icon_fixtures(runtime, gtk, output):
    """Provide precisely one OSD glyph and a solid image fallback for both icons."""
    from fontTools import subset
    from fontTools.ttLib import TTFont
    from xml.sax.saxutils import escape
    fonts = runtime / "fixture-fonts"
    fonts.mkdir()
    aliases = []
    for generic in ["sans-serif", "serif", "monospace"]:
        path, index, family = output("fc-match", "-f", "%{file}\n%{index}\n%{family[0]}", generic).decode().splitlines()
        with TTFont(path, fontNumber=int(index) & 0xffff) as font:
            ascii_only = subset.Subsetter()
            ascii_only.populate(unicodes=range(32, 127))
            ascii_only.subset(font)
            if generic == "monospace":
                for table in font["cmap"].tables:
                    if table.isUnicode() and table.format in (4, 12):
                        table.cmap[0xf027] = table.cmap[ord("M")]  # VolumeMedium; Brightness stays absent
            font.save(fonts / f"{generic}.ttf")
        aliases.append(f"<alias><family>{generic}</family><prefer><family>{escape(family)}</family></prefer></alias>")
    fc = runtime / "fonts.conf"
    fc.write_text(f"<fontconfig><dir>{escape(str(fonts))}</dir><cachedir>{escape(str(runtime))}/cache</cachedir>"
                  + "".join(aliases) + "</fontconfig>")
    os.environ["FONTCONFIG_FILE"] = str(fc)
    theme = Path(os.environ["XDG_DATA_HOME"]) / "icons" / "Fixture"
    (theme / "status").mkdir(parents=True)
    (theme / "index.theme").write_text("[Icon Theme]\nName=Fixture\nDirectories=status\n[status]\nSize=20\nType=Fixed\n")
    for name in ["audio-volume-medium-symbolic", "display-brightness-symbolic"]:
        Image.new("RGBA", (20, 20), "white").save(theme / "status" / f"{name}.png")
    Image.new("RGB", (24, 24), "#f17413").save(theme / "status/fixture-app.png")
    (gtk / "settings.ini").write_text("[Settings]\ngtk-icon-theme-name=Fixture\n")


@contextmanager
def theme_portal(*, enable_animations=None, connection=None, hold_read=None):
    """Only installed on the already-verified, activation-free private bus."""
    from gi.repository import Gio, GLib
    path = "/org/freedesktop/portal/desktop"
    name = "org.freedesktop.portal.Desktop"
    iface = "org.freedesktop.portal.Settings"
    desktop = "org.gnome.desktop.interface"
    appearance = "org.freedesktop.appearance"
    values = {desktop: {"gtk-theme": GLib.Variant("s", "FixtureDay")},
              appearance: {"color-scheme": GLib.Variant("u", 1)}}
    if enable_animations is not None:
        values[desktop]["enable-animations"] = GLib.Variant("b", enable_animations)
    info = Gio.DBusNodeInfo.new_for_xml(f"""<node><interface name="{iface}">
      <method name="ReadAll"><arg type="as" direction="in"/><arg type="a{{sa{{sv}}}}" direction="out"/></method>
      <method name="ReadOne"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="out"/></method>
      <method name="Read"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="out"/></method>
      <property name="version" type="u" access="read"/>
    </interface></node>""")

    def call(_bus, _sender, _path, _iface, method, args, invocation):
        if method == "ReadAll":
            reply = GLib.Variant("(a{sa{sv}})", (values,))
            if hold_read is None or not hold_read(args.unpack()[0], lambda: invocation.return_value(reply)):
                invocation.return_value(reply)
        else:
            ns, key = args.unpack()
            value = values.get(ns, {}).get(key)
            if value is None:
                invocation.return_dbus_error("org.freedesktop.portal.Error.NotFound", key)
            else:
                value = GLib.Variant("v", value) if method == "Read" else value
                invocation.return_value(GLib.Variant("(v)", (value,)))

    bus = connection if connection is not None else Gio.bus_get_sync(Gio.BusType.SESSION)
    registration = bus.register_object(path, info.interfaces[0], call,
                                       lambda *_: GLib.Variant("u", 2), None)
    loop = GLib.MainLoop.new(None, False)
    service = threading.Thread(target=loop.run)
    service.start()
    try:
        reply = bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
                              "RequestName", GLib.Variant("(su)", (name, 4)), None, 0, 1000)
        if reply.unpack() != (1,):
            raise RuntimeError("expected the fixture to own the private settings portal")

        def change(ns, key, value):
            value = GLib.Variant(values[ns][key].get_type_string(), value)
            values[ns][key] = value
            bus.emit_signal(None, path, iface, "SettingChanged", GLib.Variant("(ssv)", (ns, key, value)))
        yield change
    finally:
        bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
                      "ReleaseName", GLib.Variant("(s)", (name,)), None, 0, 1000)
        bus.unregister_object(registration)
        loop.quit()
        service.join(timeout=2)


def exercise(binary):
    captures = os.environ.get("MITHSHELL_THEME_CAPTURES")  # optional PNG evidence directory
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    bus = os.environ["DBUS_SESSION_BUS_ADDRESS"]
    if (not bus.startswith("unix:") or
            Path(f"/proc/{os.getppid()}/exe").resolve().name != "dbus-run-session"):
        raise RuntimeError("requires the private runner and activation-free D-Bus")
    smoke = runpy.run_path(str(HERE.with_name("smoke-gpui-shell.py")))
    smoke["private_environment"](runtime)  # checks SO_PEERCRED on both compositor sockets
    os.environ.update(DBUS_SESSION_BUS_ADDRESS=bus, GSETTINGS_BACKEND="keyfile",
                      GDK_BACKEND="wayland", GDK_DEBUG="portals", GTK_A11Y="none")
    output, wait = smoke["output"], smoke["wait"]
    if (runtime / "hyprland.lua").is_file():
        output("hyprctl", "eval", "hl.config({animations={enabled=false}})")
    else:
        output("hyprctl", "keyword", "animations:enabled", "0")
    connector, = [m["name"] for m in json.loads(output("hyprctl", "-j", "monitors"))]
    config = runtime / "shell.toml"
    user = config.with_name("colors.css")
    helpers = runtime / "helpers"
    helpers.mkdir()
    os.environ["PATH"] = str(helpers) + os.pathsep + os.environ["PATH"]
    gtk = Path(os.environ["XDG_CONFIG_HOME"]) / "gtk-4.0"
    gtk.mkdir()
    icon_fixtures(runtime, gtk, output)
    wallpaper = runtime / "wallpaper.png"
    Image.new("RGB", (8, 4), (16, 152, 68)).save(wallpaper)
    base = ('[shell]\nscale = 1.0\n[media]\nvisualizer = false\n[tray]\nenabled = false\n'
            '[voice]\nenabled = false\n[notifications]\nposition = "bottom-right"\n'
            '[launcher]\npresentation = "integrated"\n')
    config.write_text(base + f'[theme]\nmode = "dark"\n[theme.source]\nkind = "image"\npath = "{wallpaper}"\n')

    def custom(clock, family="MissingFixtureFont, monospace"):
        return ("/* palette and per-control overrides */ @define-color ms_surface #09579a;\n"
                f"@define-color marker {clock};\n"
                ".compact-pill .compact-clock { background-color: @marker; }\n"
                ".compact-pill .workspace-dot.active { background-color: #a5ca1f; }\n"
                ".osd-progress > trough > progress { background-color: #11beb9; }\n"
                "label.icon-glyph.osd-icon { color: #ee3273; font-size: 19px; }\n"
                "image.osd-icon { color: #04cfd7; -gtk-icon-size: 20px; }\n"
                ".search-result:selected { background-color: #8c354c; }\n"
                ".search-result-icon { -gtk-icon-size: 24px; color: #c04bd8; }\n"
                ".search-preview-icon { -gtk-icon-size: 4px; }\n"
                ".search-preview-title { background-color: #24a997; }\n"
                ".notification-toast.urgency-critical .notification-toast-summary { background-color: #9363ad; }\n"
                ".osd-content .osd-value { background-color: #e4bb07; color: black; "
                f"font-family: {family}; font-size: 17px; }}\n")

    command = [binary, "daemon", "--no-animations",
               "--config", config, "--test-battery", "51"]
    log = runtime / "theme.log"

    def layer(namespace="mithshell-island"):
        levels = json.loads(output("hyprctl", "-j", "layers")).get(connector, {}).get("levels", {})
        return next((layer for entries in levels.values() for layer in entries
                     if layer["namespace"] == namespace and layer["w"] and layer["h"]), None)

    def pixels(color, minimum, absent=None, namespace="mithshell-island"):
        rgb = bytes.fromhex(color)
        missing = bytes.fromhex(absent) if absent else None

        def painted():
            frame = layer(namespace)
            if frame is None:
                return False
            geo = "{x},{y} {w}x{h}".format(**frame)
            raw = output("grim", "-s", "1", "-g", geo, "-t", "ppm", "-")
            with Image.open(io.BytesIO(raw)) as capture:
                image = capture.convert("RGB")
            counts = {bytes(value): n for n, value in image.getcolors(image.width * image.height)}
            if counts.get(rgb, 0) >= minimum and (missing is None or counts.get(missing, 0) == 0):
                if captures:
                    image.save(Path(captures) / f"{len(list(Path(captures).iterdir())):02d}-{namespace}-{color}.png")
                return image
        return wait(f"{namespace} painted #{color} with previous color {absent} absent", painted, process=daemon)

    def osd_text(clock):
        output(binary, "osd", "volume", "--value", "43", "--timeout", "6000")
        pixels("11beb9", 10)
        previous = None

        def settled():
            nonlocal previous
            image = pixels("e4bb07", 25, clock)
            if previous == image:
                return image
            previous = image
        image = wait("two identical OSD frames after layer resize", settled, process=daemon)
        # Compare just the label; its position can move with the font's metrics.
        diff = ImageChops.difference(image, Image.new("RGB", image.size, "#e4bb07")).convert("L")
        marker = diff.point(lambda p: 255 if p == 0 else 0)
        text = image.crop(marker.getbbox())
        assert len(text.getcolors(text.width * text.height)) > 1, "missing OSD text"
        output(binary, "close")
        return text

    def palette(**wanted):
        def current():
            status = json.loads(output(binary, "status", "--json"))["data"]
            if status["theme"]["error"]:
                raise AssertionError(status["theme"]["error"])
            return (not status["theme"]["pending"] and
                    all(status["palette"].get(k) == v for k, v in wanted.items()))
        wait(f"palette {wanted}", current, process=daemon)

    def search_and_notice(server):
        with server.accept()[0] as peer, peer.makefile("rb") as incoming:
            peer.settimeout(6)

            def send(**fields):
                peer.sendall(json.dumps(fields).encode() + b"\n")

            assert json.loads(incoming.readline())["type"] == "status"
            send(type="status", plugins=[{"name": "fixture", "enabled": True, "connected": True}])
            wait("private launcher peer", lambda: json.loads(output(binary, "status", "--json"))
                 ["data"]["tarragon"]["connected"], process=daemon)
            output(binary, "search", "--monitor", connector)
            # The preview pane only exists for a result with something to preview,
            # so wait for the launcher view rather than for preview-title pixels.
            wait("launcher open", lambda: json.loads(output(binary, "status", "--json"))
                 ["data"]["windows"][connector]["view"] == "search", process=daemon)
            output("wtype", "--", "m")
            request = json.loads(incoming.readline())
            assert (request["type"], request["text"]) == ("query", "m"), request
            send(type="ack", query_id="m")
            item = {"id": "result", "plugin": "fixture", "label": "Styled result", "icon": "fixture-app"}
            payload = json.dumps({"query_id": "m", "input": "m", "list": [item]}).encode()
            send(type="update", query_id="m", payload=base64.b64encode(payload).decode())
            pixels("8c354c", 100)
            # The preview contributes at most 4x4. The row must paint the
            # requested 24px icon in full color, even in glyph mode.
            pixels("f17413", 510)
            output(binary, "close")
        service = "org.freedesktop.Notifications"
        output("gdbus", "wait", "--session", "--timeout=5", service)
        call = ["gdbus", "call", "--session", "--dest", service,
                "--object-path", "/org/freedesktop/Notifications", "--method"]
        result = output(*call, service + ".Notify", "fixture", "0", "", "Styled notice", "Body",
                        "[]", "{'urgency': <byte 2>}", "0").decode()
        pixels("9363ad", 30, namespace="mithshell-notifications")
        output(*call, service + ".CloseNotification", result.split("uint32 ")[1].split(",")[0])

    with socket.socket() as refused, socket.socket(socket.AF_UNIX) as server, log.open("w") as sink:
        server.bind(os.environ["TARRAGON_UI_SOCKET"])
        server.listen(1)
        server.settimeout(6)
        refused.bind(("127.0.0.1", 0))
        for key in ("http_proxy", "https_proxy", "all_proxy"):
            os.environ[key] = os.environ[key.upper()] = f"http://127.0.0.1:{refused.getsockname()[1]}"
        daemon = subprocess.Popen(command, stdout=sink, stderr=subprocess.STDOUT)
        try:
            wait("private GPUI island", layer, seconds=25, process=daemon)
            if "libgtk-4.so" in Path(f"/proc/{daemon.pid}/maps").read_text():
                raise AssertionError("GPUI daemon loaded GTK")
            palette(source="#109844", mode="dark")
            engine = json.loads(output(binary, "theme", "current", "--json"))["data"]
            pixels(engine["surface"][1:], 150)
            user.write_text(custom("#d80666"))
            output(binary, "reload")
            pixels("09579a", 150)
            pixels("d80666", 25)
            pixels("a5ca1f", 10)
            exported = Path(os.environ["XDG_STATE_HOME"]) / "mithshell" / "palette.json"
            assert json.loads(exported.read_text()) == engine
            search_and_notice(server)
            generic = osd_text("d80666")
            output(binary, "osd", "volume", "--value", "43", "--timeout", "6000")
            pixels("ee3273", 5, "04cfd7")
            output(binary, "osd", "brightness", "--value", "43", "--timeout", "6000")
            pixels("04cfd7", 350, "ee3273")  # missing glyph uses the 20px symbolic image
            output(binary, "close")
            with config.open("a") as f:
                f.write('\n[icons]\nstyle = "symbolic"\n')
            mono = output("fc-match", "-f", "%{family[0]}", "monospace").decode()
            serif = output("fc-match", "-f", "%{family[0]}", "serif").decode()
            user.write_text(custom("#3fec50", json.dumps(mono)))
            output(binary, "reload")
            pixels("3fec50", 25, "d80666")
            explicit = osd_text("3fec50")
            assert generic == explicit, (f"monospace did not resolve to {mono}", generic.size, explicit.size)
            output(binary, "osd", "volume", "--value", "43", "--timeout", "6000")
            pixels("04cfd7", 350, "ee3273")  # forced symbolic even though the glyph exists
            output(binary, "close")
            user.write_text(custom("#54d339", json.dumps(serif)))
            output(binary, "reload")
            pixels("54d339", 25, "3fec50")
            assert generic != osd_text("54d339"), f"switching {mono} to {serif} left identical glyphs"

            user.unlink()
            output(binary, "reload")
            pixels(engine["surface"][1:], 150, "54d339")
            # engine = "gtk" reads gtk.css: an unrelated-only file falls back to
            # material with one warning, then a matugen-style atomic replace is
            # followed live without a reload.
            (gtk / "gtk.css").write_text("@define-color unrelated #dd254d;\n")
            config.write_text(base + '[theme]\nengine = "gtk"\nmode = "dark"\n'
                              '[theme.source]\nkind = "color"\nvalue = "#109844"\n')
            output(binary, "reload")
            palette(source="#109844", mode="dark", surface=engine["surface"])
            assert log.read_text().count("no usable @define-color") == 1
            replacement = gtk / "new"
            replacement.write_text("/* generated */ @define-color base #ba3178;\n"
                                   "@define-color window_bg_color @base; @define-color accent_color #84bb35;")
            replacement.replace(gtk / "gtk.css")
            palette(source="gtk-theme", mode="dark", surface="#ba3178", primary="#84bb35")
            pixels("ba3178", 150, engine["surface"][1:])
            replacement.write_text("@define-color window_bg_color #bd637c;")
            replacement.replace(gtk / "gtk.css")
            palette(surface="#bd637c")
            pixels("bd637c", 150, "ba3178")
            print("PASS: Material wallpaper, user roles, launcher selection/preview/artwork and critical toast pixels, CSS reload/removal, "
                  "concrete/generic fonts, per-glyph and forced symbolic chrome, "
                  "gtk.css palette with material fallback and live atomic replacement.")
        except BaseException:
            print(log.read_text()[-3500:], file=sys.stderr)
            if daemon.poll() is None:
                print(output(binary, "theme", "current", "--json").decode(), file=sys.stderr)
            raise
        finally:
            daemon.terminate()
            try:
                daemon.wait(timeout=4)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()


if __name__ == "__main__":
    if sys.argv[1:2] == ["--inside"]:
        exercise(Path(sys.argv[2]))
    else:
        if len(sys.argv) != 2:
            sys.exit(__doc__)
        binary = Path(sys.argv[1]).resolve(strict=True)
        keep = ("PATH", "TMPDIR", "MITHSHELL_TEST_WESTON", "MITHSHELL_TEST_NESTED_COMPAT",
                "MITHSHELL_THEME_CAPTURES", "LD_LIBRARY_PATH", "VK_DRIVER_FILES", "VK_ICD_FILENAMES", "LIBGL_ALWAYS_SOFTWARE")
        env = {key: os.environ[key] for key in keep if key in os.environ}
        subprocess.run([sys.executable, HERE.with_name("run-outside-dismiss-hyprland.py"), "--private-client",
                        "dbus-run-session", f"--config-file={HERE.with_name('test-session-bus.conf')}", "--",
                        sys.executable, HERE, "--inside", binary], env=env, check=True)

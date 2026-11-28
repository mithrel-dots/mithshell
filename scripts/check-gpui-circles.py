#!/usr/bin/env python3
r"""Native left/right circle checks, with a private D-Bus, daemon and compositor:

    python3 scripts/run-outside-dismiss-hyprland.py --private-client \
        python3 scripts/check-gpui-circles.py /absolute/path/to/mithshell
"""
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

from gi.repository import Gio, GLib
from PIL import Image, ImageColor

from gpui_tray_fixture import MENU_COLOR, NORMAL, Peer, WATCHER


HERE = Path(__file__).resolve().parent
SMOKE = runpy.run_path(str(HERE / "smoke-gpui-shell.py"))
output, wait = SMOKE["output"], SMOKE["wait"]
BUS = "org.freedesktop.Notifications"
NOTE_A = (251, 90, 26)
NOTE_B = (72, 111, 248)
TRAY_BUTTON = (39, 161, 234)
HISTORY_BUTTON = (190, 64, 176)
HISTORY_SUMMARY = (58, 194, 146)


def configure(path, connector, swap=False):
    left, right = ("notifications", "tray") if swap else ("tray", "notifications")
    path.write_text(f"""
[shell]
monitors=[{json.dumps(connector)}]
scale={1.25 if swap else 1.0}
animation_ms={160 if swap else 0}
[circles]
left="{left}"
right="{right}"
[notifications]
position="top-right"
hover_preview_count={0 if swap else 1}
[tray]
compact_style="{'count' if swap else 'count-with-icons'}"
max_expanded_icons={3 if swap else 1}
max_compact_icons=2
""")


def exercise(binary, config, monitor, process):
    connector = monitor["name"]
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    screen = monitor["width"], monitor["height"]

    def status():
        return json.loads(output(binary, "status", "--json"))["data"]

    def slot(module, mode, target=connector):
        for entry in status()["windows"].get(target, {}).get("circles", {}).get("slots", []):
            if entry["module"] == module and entry["mode"] == mode:
                return entry["frame"] if entry["present"] else True
        return False

    def frame(module, mode):
        return wait(f"{module} {mode}", lambda: slot(module, mode), process=process)

    def pointer(x, y, action="move"):
        output(runtime/"pointer", *map(str, (int(x), int(y), *screen)), action)

    def center(f, action="move"):
        pointer(f["x"] + f["width"]/2, f["y"] + f["height"]/2, action)

    def capture(f):
        x, y, w, h = (int(f[k]) for k in ("x", "y", "width", "height"))
        raw = output("grim", "-s", "1", "-g", f"{x},{y} {w}x{h}", "-t", "ppm", "-")
        with Image.open(io.BytesIO(raw)) as image:
            return image.convert("RGB")

    def color_box(image, color):
        mask = Image.new("L", image.size, 255)
        for band, channel in zip(image.split(), color):
            mask = Image.composite(mask, Image.new("L", image.size), band.point(
                lambda value: 255 if abs(value-channel) <= 2 else 0))
        return mask.getbbox()

    def painted(f, color):
        return color_box(capture(f), color)

    def notify(icon, title, replace=0, hints="{}", body="A retained body"):
        result = output("gdbus", "call", "--session", "--dest", BUS, "--object-path",
                        "/org/freedesktop/Notifications", "--method", BUS+".Notify",
                        "circle-fixture", str(replace), str(icon), title, body,
                        '["default","Open","reply","Reply"]', hints, "1000").decode()
        return int(result.split("uint32 ")[1].split(",")[0])

    def layers_by_output():
        layers = json.loads(output("hyprctl", "-j", "layers"))
        return {name: [v for level in data["levels"].values() for v in level if v.get("mapped", True)]
                for name, data in layers.items()}

    def circle_layers():
        return {name: [v["namespace"] for v in surfaces if v["namespace"].startswith("mithshell-circle-")]
                for name, surfaces in layers_by_output().items()}

    def island():
        return next((v for v in layers_by_output().get(connector, []) if v["namespace"] == "mithshell-island"), None)

    def open_history(compact):
        center(compact)
        hover = frame("notifications", "hoverexpanded")
        pointer(hover["x"] + hover["width"] - 46, hover["y"] + 18, "left")
        return frame("notifications", "fullexpanded")

    def action_centers(f):
        # The real buttons have a raised background. Sample away from their labels.
        im = capture(f)
        color = ImageColor.getrgb(status()["palette"]["surface_container_high"])
        x = int(f["width"]/3)
        start = None
        result = []
        for y in range(32, im.height):
            if all(abs(a-b) < 3 for a,b in zip(im.getpixel((x,y)), color)):
                if start is None:
                    start = y
            elif start is not None:
                if y-start > 12:
                    result.append((f["x"]+x, f["y"]+(y+start)//2))
                start = None
        return result

    def clear_button(f):
        im = capture(f)
        # Clear all is the first painted button to the right of the title.
        for y in range(8, 16):
            run = 0
            for x in range(im.width):
                run = run + 1 if im.getpixel((x,y)) == HISTORY_BUTTON else 0
                if run >= 24:
                    return f["x"]+x-6, f["y"]+y+6

    if (runtime / "hyprland.lua").is_file():
        output("hyprctl", "eval", "hl.config({animations={enabled=false},misc={disable_watchdog_warning=true}})")
    else:
        output("hyprctl", "keyword", "animations:enabled", "0")
    output("hyprctl", "dismissnotify", "-1")
    pointer(screen[0]//2,screen[1]//2)
    wait("mapped island", island, 25, process)
    frame("tray", "absent")
    frame("notifications", "absent")
    assert not any(circle_layers().values()), "absent modules mapped a layer"
    output("gdbus", "wait", "--session", "--timeout=8", BUS)
    output("gdbus", "wait", "--session", "--timeout=8", WATCHER)
    output(binary, "inhibit")
    images = [runtime/f"notice-{i}.png" for i in range(2)]
    for path, color in zip(images, (NOTE_A, NOTE_B)):
        Image.new("RGB", (32, 32), color).save(path)
    old, newest = [notify(path, path.stem) for path in images]
    compact = frame("notifications", "compact")
    assert (compact["width"], compact["height"]) == (32, 32)
    assert [n["id"] for n in status()["notifications"]][:2] == [newest, old]
    assert not SMOKE["mapped"]("mithshell-notifications"), "DND leaked a toast"
    menu_icon = runtime/"tray-menu.png"
    Image.new("RGB", (32, 32), MENU_COLOR).save(menu_icon)
    loop = GLib.MainLoop()
    thread = threading.Thread(target=loop.run, daemon=True)
    thread.start()
    events = queue.Queue()
    peer = Peer(os.environ["DBUS_SESSION_BUS_ADDRESS"], menu_icon, events)
    signals = queue.Queue()
    subscription = peer.conn.signal_subscribe(
        BUS, BUS, None, "/org/freedesktop/Notifications", None, Gio.DBusSignalFlags.NONE,
        lambda _c, _sender, _path, _iface, signal, args: signals.put((signal, args.unpack())))
    try:
        def anchored():
            tray = frame("tray", "compact")
            compact = frame("notifications", "compact")
            pill = island()
            if not pill:
                return None
            view = status()["windows"][connector]
            width = view["width"]
            left = pill["x"] + (pill["w"] - width) / 2
            top = pill["y"] + view["y"]
            return (abs(tray["x"] + tray["width"] + 8 - left) <= 1 and
                    abs(compact["x"] - left - width - 8) <= 1 and
                    tray["y"] == top == compact["y"] and (tray,compact))
        try:
            tray,compact = wait("both circles flank the mapped pill", anchored)
        except RuntimeError as error:
            raise AssertionError((island(),status()["windows"],monitor)) from error
        wait("two painted radial SNI previews", lambda: painted(tray,NORMAL) and painted(tray,MENU_COLOR))
        # Reserve one pixel of the left compact footprint. The fixture's
        # actual window is thin; only its exclusive zone occupies this lane.
        panel = subprocess.Popen([sys.executable, "-c", """
import gi, sys
gi.require_version("Gtk4LayerShell","1.0")
gi.require_version("Gtk","4.0")
from gi.repository import Gtk4LayerShell as L, Gtk, GLib
Gtk.init()
w = Gtk.Window()
L.init_for_window(w)
L.set_namespace(w, "circle-test-reservation")
L.set_layer(w, L.Layer.OVERLAY)
for edge in (L.Edge.TOP,L.Edge.BOTTOM,L.Edge.LEFT):
    L.set_anchor(w,edge,True)
L.set_exclusive_zone(w,int(sys.argv[1]))
w.set_default_size(8,1)
w.present()
GLib.MainLoop().run()
""", str(int(tray["x"] + 1))], env=dict(os.environ, LD_PRELOAD="libgtk4-layer-shell.so.0",
                                          GDK_BACKEND="wayland", GTK_A11Y="none"))
        try:
            frame("tray","absent")
            assert "mithshell-circle-left" not in circle_layers()[connector]
            assert compact == frame("notifications","compact")
        finally:
            panel.terminate()
            panel.wait(timeout=3)
        tray, compact = wait("left circle restored after reservation", anchored)
        pointer(tray["x"]+tray["width"]+4,tray["y"]+16)
        assert slot("tray", "compact") and slot("notifications", "compact"), "gap held hover"
        pointer(tray["x"],tray["y"])
        assert slot("tray","compact"), "rounded transparent corner acquired hover"
        center(tray)
        row = frame("tray", "hoverexpanded")
        assert row["height"] == 36 and row["width"] == 36
        wait("styled tray button", lambda: painted(row, TRAY_BUTTON))
        # One cell fits, both icons are still reachable. An overflowing wheel
        # must scroll the viewport without dispatching Scroll on the target.
        visible = wait("first expanded SNI", lambda: next(
            ((c,b) for c in (NORMAL,MENU_COLOR) if (b:=painted(row,c))), None))
        second = MENU_COLOR if visible[0] == NORMAL else NORMAL
        center(row, "wheel-down")
        wait("last SNI reachable with the wheel", lambda: painted(row,second))
        assert events.empty(), "wheel on overflowing viewport went to the SNI"
        pointer(screen[0]//2,screen[1]//2)
        frame("tray","compact")

        center(compact)
        hover = frame("notifications", "hoverexpanded")
        wait("latest notification's supplied icon", lambda: painted(hover,NOTE_B))
        wait("styled notification preview summary", lambda: painted(hover, HISTORY_SUMMARY))
        assert not painted(hover,NOTE_A), "preview cap ignored"
        full = open_history(compact)
        wait("both unabridged history rows", lambda: painted(full,NOTE_A) and painted(full,NOTE_B))
        wait("styled full history summary", lambda: painted(full, HISTORY_SUMMARY))
        output("wtype","-k","Escape")
        frame("notifications","compact")
        pointer(screen[0]//2,screen[1]//2)
        wait("history keyboard role released", lambda: not SMOKE["mapped"]("mithshell-dismiss"))
        full = open_history(compact)
        center(tray)
        frame("tray","hoverexpanded")
        assert slot("notifications","fullexpanded"), "sibling hover dismissed full history"
        assert status()["notification_inhibition"]["active"]
        pointer(full["x"]+full["width"]-40,full["y"]+17,"left")
        wait("full-history DND toggle", lambda: not status()["notification_inhibition"]["active"])
        pointer(screen[0]//2,screen[1]//2)
        output(binary,"inhibit","4s")

        def countdown():
            im = capture(full)
            return im.crop((im.width-33, 5, im.width-10, 32)).tobytes()

        first = wait("active countdown label", lambda: (d:=status()["notification_inhibition"])["mode"]=="timed"
                     and 2400 < d["remaining_ms"] < 3000 and countdown())
        wait("timed label ticks in the open history", lambda: (d:=status()["notification_inhibition"])["mode"]=="timed"
             and d["remaining_ms"] < 1800 and countdown()!=first)
        wait("timed DND expires",lambda: not status()["notification_inhibition"]["active"])
        output(binary, "inhibit", "2m")
        assert status()["notification_inhibition"]["mode"] == "timed"
        # A resident replacement reuses the ID. Its named and default actions
        # are repeatable and must address the replacement actually painted.
        assert notify(images[0], "Replacement", newest, '{"resident": <true>}') == newest
        wait("replacement pixels",lambda: painted(full,NOTE_A) and not painted(full,NOTE_B))
        buttons = wait("two real actions per notification",lambda: (b:=action_centers(full)) and len(b)==4 and b)
        for pos, key in [(buttons[1],"reply"),(buttons[0],"default")]:
            pointer(*pos,"left")
            assert signals.get(timeout=5) == ("ActionInvoked",(newest,key))
        pointer(full["x"]+full["width"]-22, full["y"]+painted(full,NOTE_A)[1]+8,"left")
        assert signals.get(timeout=5) == ("NotificationClosed",(newest,2))
        newest = notify(images[1], "Reopened", body="\n".join(f"Line {i}" for i in range(32)))
        wait("long replacement body painted",lambda: painted(full,NOTE_B) and not painted(full,NOTE_A))
        for _ in range(48):
            center(full,"wheel-down")
            if painted(full,NOTE_A):
                break
        assert painted(full,NOTE_A), "the bottom history row was unreachable"
        pointer(screen[0]//2,screen[1]//2,"left")
        frame("notifications","compact")

        output(binary,"open","--monitor",connector)
        wait("circles follow expanded island", lambda: (
            (p:=island()) and (width:=status()["windows"][connector]["width"]) > 600
             and (f:=slot("notifications","compact")) and abs(f["x"]-p["x"]-(p["w"]+width)/2-8)<=1))
        output(binary,"close","--monitor",connector)
        configure(config,connector,True)
        output(binary,"reload")
        left = frame("notifications","compact")
        right = frame("tray","compact")
        assert left["x"] < right["x"] and right["width"] == left["width"] == 40
        assert not painted(right,NORMAL) and not painted(right,MENU_COLOR), "count-only drew icons"
        center(left)
        preview = wait("scaled animated preview", lambda: (f:=slot("notifications","hoverexpanded")) and
                       f["height"] == 312 and f)
        assert not painted(preview,NOTE_A) and not painted(preview,NOTE_B), "zero preview drew rows"
        pointer(preview["x"]+preview["width"]-45,preview["y"]+18,"left")
        wait("full history survives left-side motion",lambda: (f:=slot("notifications","fullexpanded"))
             and f["height"]==650 and painted(f,NOTE_B))
        output(binary,"inhibit")
        full = frame("notifications","fullexpanded")
        pointer(*wait("painted Clear all",lambda: clear_button(full)),"left")
        cleared = {signals.get(timeout=5),signals.get(timeout=5)}
        assert cleared == {("NotificationClosed",(newest,2)),("NotificationClosed",(old,2))}
        frame("notifications","absent")
        wait("history catcher and surface released",lambda: "mithshell-circle-left" not in circle_layers().get(connector,[]))
        center(right)
        row = wait("all tray icons fit at new scale",lambda: (f:=slot("tray","hoverexpanded")) and
                   painted(f,NORMAL) and painted(f,MENU_COLOR) and f)
        box = painted(row,NORMAL)
        target = row["x"]+(box[0]+box[2])/2,row["y"]+(box[1]+box[3])/2
        for gesture, method, args in [("left","Activate",(0,0)),("middle","SecondaryActivate",(0,0)),
                ("right","ContextMenu",(0,0)),("wheel-down","Scroll",(10,"vertical")),
                ("wheel-right","Scroll",(10,"horizontal"))]:
            pointer(*target,gesture)
            assert events.get(timeout=5) == ("/StatusNotifierItem",method,args)
        box = painted(row,MENU_COLOR)
        menu = row["x"]+(box[0]+box[2])/2,row["y"]+(box[1]+box[3])/2
        pointer(*menu,"right")
        assert events.get(timeout=5)[:2] == ("/Menu","AboutToShow")
        assert events.get(timeout=5)[:2] == ("/Menu","GetLayout")
        pointer(menu[0]+38,menu[1]+55)
        assert slot("tray","hoverexpanded"), "native menu lost its tray hover pin"
        output("wtype","-k","Escape")
        pointer(screen[0]//2,screen[1]//2)
        frame("tray","compact")
        fresh = "CIRCLE-TEST"
        configure(config,fresh,True)
        output(binary,"reload")
        wait("unconfigured output releases circles",lambda: not any(circle_layers().values()))
        output("hyprctl","output","create","wayland",fresh)
        wait("retained tray mapped only on named hotplug output", lambda:
             slot("tray","compact",fresh) and circle_layers().get(fresh)==["mithshell-circle-right"])
        output("hyprctl","output","remove",fresh)
        wait("unplug releases circles",lambda: not any(circle_layers().values()))
    finally:
        peer.conn.signal_unsubscribe(subscription)
        peer.close()
        loop.quit()
        thread.join(timeout=2)
    print("PASS: native circle anchors, preview pixels, tray overflow, retained DND history, "
          "outside dismiss, count-only, scale/motion, real SNI activation and hotplug.")


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    binary = Path(sys.argv[1])
    if not binary.is_absolute() or not binary.is_file() or not os.access(binary, os.X_OK):
        sys.exit("expected an absolute path to an executable GPUI binary")
    runtime = Path(os.environ.get("XDG_RUNTIME_DIR", ""))
    SMOKE["private_environment"](runtime)
    harness = runpy.run_path(str(HERE / "check-native-parity.py"))
    monitor, = wait("one private output", lambda: json.loads(output("hyprctl", "-j", "monitors")))
    config = runtime / "circles.toml"
    configure(config, monitor["name"])
    config.with_name("colors.css").write_text("""
        .circle-surface .tray-icon, .circle-surface .tray-icon:hover { background: #27a1ea; }
        .circle-surface .notification-row-summary { background: #3ac292; }
        .circle-surface .close-button { background: #be40b0; }
    """)
    command = [*SMOKE["daemon_sandbox"](runtime, binary, private_tmp=True), "--", "/mithshell",
               "daemon", "--config", str(config), "--test-battery", "51"]
    with harness["private_bus"](runtime), socket.socket() as refused:
        refused.bind(("127.0.0.1", 0))
        for key in ("http_proxy", "https_proxy", "all_proxy"):
            os.environ[key] = os.environ[key.upper()] = f"http://127.0.0.1:{refused.getsockname()[1]}"
        with (runtime / "circles.log").open("w+") as log, harness["running"](
                command, stdout=log, stderr=subprocess.STDOUT) as proc:
            try:
                exercise(binary, config, monitor, proc)
            except Exception:
                log.seek(0)
                print(log.read()[-3000:], file=sys.stderr)
                raise


if __name__ == "__main__":
    main()

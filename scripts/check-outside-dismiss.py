#!/usr/bin/env python3
"""Run with run-outside-dismiss-hyprland.py --private-client python3 <this file> BINARY."""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import queue
import runpy
import socket
import sys
import threading

from PIL import Image, ImageChops

from gpui_tray_fixture import Gio, GLib, MENU_COLOR, Peer

HERE = Path(__file__).resolve().parent
native = runpy.run_path(str(HERE / "check-native-parity.py"))
smoke = native["smoke"]
output, wait, mapped = (smoke[key] for key in ("output", "wait", "mapped_layers"))
SUCCESS = ("escape", "left", "right", "middle", "other-left", "other-right", "inside")


def monitors():
    return {m["name"]: m for m in json.loads(output("hyprctl", "-j", "monitors"))}


def exercise(binary, runtime, config, owner, process, stack, bus_pid):
    def command(name):
        output(binary, name, "--monitor", owner)

    def status():
        return json.loads(output(binary, "status", "--json"))["data"]

    def state():
        return status()["windows"][owner]

    def slot(module, mode):
        return next((s["frame"] for s in state()["circles"]["slots"]
                     if s["module"] == module and s["mode"] == mode and s["present"]), None)

    def point(pos, action):
        screens = tuple(monitors().values())
        assert all(m["scale"] == 1 for m in screens)
        x, y = min(m["x"] for m in screens), min(m["y"] for m in screens)
        w = max(m["x"] + m["width"] for m in screens) - x
        h = max(m["y"] + m["height"] for m in screens) - y
        output(runtime / "pointer", *map(str, (int(pos[0] - x), int(pos[1] - y), w, h)), action)

    def center(monitor):
        m = monitors()[monitor]
        return m["x"] + m["width"] // 2, m["y"] + m["height"] // 2

    def outside(mode):
        point(center({"other-left": "DISMISS-LEFT", "other-right": "DISMISS-RIGHT"}
                     .get(mode, owner)), mode if mode in ("left", "middle", "right") else "left")

    def catchers():
        return {name for name, _ in mapped("mithshell-dismiss")}

    def caught():
        return catchers() == set(monitors())

    def closed(label, opened):
        wait(label, lambda: not opened() and not catchers(), process=process)

    def matrix(label, open_surface, opened, inside):
        for action in SUCCESS:
            point(center(owner), "move")
            open_surface()
            wait(f"{label} open before {action}", opened, process=process)
            wait("catchers on all three outputs", caught, process=process)
            if action == "inside":
                point(inside(), "right")
                assert opened() and caught(), f"{label} dismissed by inside press"
                output("wtype", "-k", "Escape")
            elif action == "escape":
                output("wtype", "-k", "Escape")
            else:
                outside(action)
            closed(f"{label} closed after {action}", opened)
        print(f"PASS {label}: {', '.join(SUCCESS)}", flush=True)

    island = lambda: dict(mapped("mithshell-island")).get(owner)
    wait("owner island", island, process=process)
    # Open with one output, then attach both catchers through real hotplug.
    command("open")
    wait("initial catcher", caught, process=process)
    source = monitors()[owner]
    for name, x in (("DISMISS-LEFT", -1280), ("DISMISS-RIGHT", source["width"])):
        output("hyprctl", "eval",
               f'hl.monitor({{output="{name}",mode="1280x720@60",position="{x}x0",scale=1}})')
        output("hyprctl", "output", "create", "headless", name)
        wait(f"{name} catcher after hotplug", lambda: name in catchers(), process=process)
    assert set(monitors()) == {owner, "DISMISS-LEFT", "DISMISS-RIGHT"}
    outside("other-left")
    closed("close via hotplugged output", lambda: state()["view"] == "dashboard")
    print("PASS both hotplugged outputs caught presses while the dashboard was open", flush=True)

    def island_inside():
        layer = island()
        return layer["x"] + layer["w"] // 2, layer["y"] + state()["y"] + 20

    wait("private launcher connection", lambda: status()["tarragon"]["connected"])
    for name, view in (("open", "dashboard"), ("weather", "weather"), ("search", "search")):
        matrix(view, lambda: command(name), lambda: state()["view"] == view, island_inside)

    command("weather")
    wait("weather before calendar keyboard checks", lambda: state()["view"] == "weather" and caught())
    # Tab reaches the weather calendar; Right changes its selected day.
    for _ in range(40):
        output("wtype", "-k", "Tab", "-k", "Right")
        if state()["calendar_date"]:
            break
    else:
        raise AssertionError("calendar did not receive keyboard focus")
    output("wtype", "-k", "Escape")
    assert state()["view"] == "weather", "calendar Escape closed weather"
    output("wtype", "-k", "Escape")
    closed("second calendar Escape closes weather", lambda: state()["view"] == "weather")
    print("PASS calendar Escape precedence", flush=True)

    config.write_text(config.read_text().replace('presentation="integrated"', 'presentation="independent"'))
    output(binary, "reload")
    search = lambda: dict(mapped("mithshell-search")).get(owner)
    matrix("independent search", lambda: command("search"), search,
           lambda: (search()["x"] + search()["w"] // 2, search()["y"] + search()["h"] // 2))
    command("search")
    wait("launcher with its associated island", lambda: search() and caught())
    point(island_inside(), "right")
    assert search() and caught(), "press on the launcher's island dismissed it"
    outside("other-right")
    closed("close launcher after island control press", search)

    output("gdbus", "wait", "--session", "--timeout=5", "org.freedesktop.Notifications")
    output(binary, "inhibit")
    output("gdbus", "call", "--session", "--dest", "org.freedesktop.Notifications",
           "--object-path", "/org/freedesktop/Notifications", "--method",
           "org.freedesktop.Notifications.Notify", "fixture", "0", "", "Dismiss matrix", "", "[]", "{}", "0")

    def hover(module):
        f = wait(f"{module} compact", lambda: slot(module, "compact"))
        point((f["x"] + f["width"] / 2, f["y"] + f["height"] / 2), "move")
        return wait(f"{module} hover", lambda: slot(module, "hoverexpanded"))

    def history():
        return slot("notifications", "fullexpanded")

    def open_history():
        f = hover("notifications")
        point((f["x"] + f["width"] - 46, f["y"] + 18), "left")
        wait("expanded history", history, process=process)

    matrix("notification history", open_history, history,
           lambda: (history()["x"] + 18, history()["y"] + 18))

    for action in ("escape", "left"):
        point(center(owner), "move")
        open_history()
        command("search")
        wait("history and independent search", lambda: search() and history() and caught())
        if action == "escape":
            output("wtype", "-k", "Escape")
        else:
            outside("left")
        wait("history dismisses first", lambda: not history())
        assert search() and caught()
        output("wtype", "-k", "Escape")
        closed("remaining search closes on second Escape", search)
    print("PASS overlapping history and launcher dismiss one at a time", flush=True)

    # Log actual Wayland presses on a regular window behind the popup/catchers.
    witness = runtime / "presses"
    window = """
import sys
import gi
gi.require_version("Gtk", "4.0")
from gi.repository import GLib, Gtk
window = Gtk.Window(title="Dismiss press witness")
press = Gtk.GestureClick(button=0)
def record(gesture, *args):
    with open(sys.argv[1], "a") as log:
        print(gesture.get_current_button(), file=log)
press.connect("pressed", record)
window.add_controller(press)
if sys.argv[2] == "maximized":
    window.maximize()
window.present()
GLib.MainLoop().run()
"""

    def start_witness(mode, monitor=owner):
        point(center(monitor), "move")
        output("hyprctl", "dispatch", f'hl.dsp.focus({{monitor="{monitor}"}})')
        target = monitors()[monitor]["id"]
        proc = stack.enter_context(native["running"](
            [sys.executable, "-c", window, str(witness), mode],
            env=dict(os.environ, GDK_BACKEND="wayland", GTK_A11Y="none")))
        wait(f"{mode} desktop press witness", lambda: any(
            c["pid"] == proc.pid and c["mapped"] and c["monitor"] == target
            for c in clients()),
            process=proc)
        return proc

    def clients():
        return json.loads(output("hyprctl", "-j", "clients"))

    def fullscreen_client(proc):
        output("hyprctl", "dispatch", f'hl.dsp.window.fullscreen({{window="pid:{proc.pid}"}})')
        wait("witness entered exclusive fullscreen", lambda: any(
            c["pid"] == proc.pid and c["fullscreen"] & 2 for c in clients()), process=proc)

    def count():
        return len(witness.read_text().splitlines()) if witness.exists() else 0

    desktops = [start_witness("maximized", monitor) for monitor in monitors()]
    for action in ("left", "other-left", "other-right"):
        before = count()
        outside(action)
        wait(f"{action} desktop receives an uncaught press", lambda: count() == before + 1)
    command("open")
    wait("dashboard catchers", caught)
    before = count()
    outside("left")
    closed("dashboard outside press closes", lambda: state()["view"] == "dashboard")
    assert count() == before, "caught press reached the desktop"

    output("gdbus", "wait", "--session", "--timeout=5", "org.kde.StatusNotifierWatcher")
    icon = runtime / "menu.png"
    Image.new("RGB", (32, 32), MENU_COLOR).save(icon)
    loop = GLib.MainLoop()
    thread = threading.Thread(target=loop.run, daemon=True)
    thread.start()
    stack.callback(loop.quit)
    events = queue.Queue()
    peer = Peer(os.environ["DBUS_SESSION_BUS_ADDRESS"], icon, events, status="Active")
    stack.callback(peer.close)

    for action in (*SUCCESS, "nested-left", "nested-escape"):
        point(center(owner), "move")
        nested = action.startswith("nested-")
        if nested:
            open_history()
            wait("history catcher before opening its sibling tray menu", caught)
            action = action.removeprefix("nested-")
        row = hover("tray")
        image = native["frame"]([int(row[k]) for k in ("x", "y", "width", "height")])
        ys, xs = (image == MENU_COLOR).all(axis=2).nonzero()
        assert len(xs) > 10, "tray menu icon did not paint"
        pos = int(row["x"] + xs.mean()), int(row["y"] + ys.mean())
        region = f"{pos[0]+3},{pos[1]+42} 120x32"
        snapshot = lambda: smoke["capture"]("-g", region)
        base = snapshot()
        opened = lambda: ImageChops.difference(snapshot(), base).getbbox()
        point(pos, "right")
        for method in ("AboutToShow", "GetLayout"):
            assert events.get(timeout=5)[:2] == ("/Menu", method)
        wait("grabbed tray popup painted", lambda: state()["tray_menu_open"] and opened())
        before = count()
        if action == "inside":
            point((pos[0] + 40, pos[1] + 28), "left")  # Disabled first row.
            assert state()["tray_menu_open"] and opened(), "disabled inside row closed the popup"
            output("wtype", "-k", "Escape")
        elif action == "escape":
            output("wtype", "-k", "Escape")
        else:
            outside(action)
        wait(f"tray popup closes after {action}", lambda: not state()["tray_menu_open"])
        assert count() == before, "grabbed popup's outside press reached the desktop"
        if nested:
            assert history() and caught(), "one press also dismissed history behind the tray popup"
            outside("left")
            closed("remaining history closes on second press", history)
    print(f"PASS grabbed tray menu: {', '.join(SUCCESS)}; no press leaked to desktop", flush=True)
    print("PASS grabbed tray menu dismisses before notification history", flush=True)

    config.write_text(config.read_text().replace('right="notifications"', 'right="media"'))
    output(binary, "reload")
    stack.enter_context(native["running"](
        [sys.executable, HERE / "native_parity/player.py", "", str(bus_pid)]))
    for module in ("tray", "media"):
        point(center(owner), "move")
        hover(module)
        assert not catchers(), f"hover enrolled {module} in outside dismissal"
        output("wtype", "-k", "Escape")
        assert slot(module, "hoverexpanded"), f"Escape closed the {module} hover"
        point(center("DISMISS-LEFT"), "move")
        wait(f"{module} hover closes on leave", lambda: slot(module, "compact"))
    print("PASS tray and media hover close on leave without enrolling in dismissal", flush=True)

    for desktop in desktops:
        desktop.terminate()
        desktop.wait(timeout=5)

    def fullscreen_test(label):
        wait("dashboard above fullscreen", lambda: state()["view"] == "dashboard"
             and owner in dict(mapped("mithshell-island", ("3",))))
        before = count()
        point(island_inside(), "right")
        assert state()["view"] == "dashboard" and count() == before, "fullscreen bypassed the island"
        outside("left")
        wait("fullscreen press delivered", lambda: count() != before or state()["view"] != "dashboard")
        if count() != before:
            assert state()["view"] == "dashboard", "fullscreen press both leaked and dismissed"
            print(f"LIMITATION {label}: fullscreen client received BTN_LEFT; Overlay dashboard remained open",
                  flush=True)
            command("close")
        else:
            print(f"PASS {label}: fullscreen press dismissed dashboard and was consumed", flush=True)
        closed("dashboard closed after fullscreen case", lambda: state()["view"] == "dashboard")

    fullscreen = start_witness("normal")
    fullscreen_client(fullscreen)
    command("open")
    fullscreen_test("fullscreen before dashboard")
    fullscreen.terminate()
    fullscreen.wait(timeout=5)
    fullscreen = start_witness("normal")
    command("open")
    wait("dashboard catchers before fullscreen", caught)
    fullscreen_client(fullscreen)
    fullscreen_test("fullscreen after dashboard")
    output("hyprctl", "eval", "hl.config({layers={allow_new_top_layers_over_existing_fullscreen=false}})")
    command("open")
    fullscreen_test("fullscreen with new Top layers disabled above it")


def main():
    if not __debug__:
        sys.exit("dismissal matrix requires assertions enabled")
    binary = Path(sys.argv[1])
    assert binary.is_absolute() and os.access(binary, os.X_OK)
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    child = os.environ.get("MITHSHELL_NESTED_PID", "")
    if not child.isdecimal() or f"PPid:\t{os.getppid()}" not in Path(f"/proc/{child}/status").read_text().splitlines():
        sys.exit("requires a compositor child of run-outside-dismiss-hyprland.py")
    smoke["private_environment"](runtime)
    output("hyprctl", "eval", "hl.config({animations={enabled=false},misc={disable_watchdog_warning=true}})")
    output("hyprctl", "dismissnotify", "-1")
    owner, = monitors()
    config = runtime / "dismiss.toml"
    config.write_text(f'[shell]\nmonitors=["{owner}"]\nscale=1.0\n'
                      '[launcher]\npresentation="integrated"\n'
                      '[notifications]\nposition="top-right"\n'
                      '[circles]\nleft="tray"\nright="notifications"\n')
    with ExitStack() as stack:
        bus_pid = stack.enter_context(native["private_bus"](runtime))
        server = stack.enter_context(socket.socket(socket.AF_UNIX))
        server.bind(os.environ["TARRAGON_UI_SOCKET"])
        server.listen(1)
        server.settimeout(8)
        log = stack.enter_context((runtime / "daemon.log").open("w+"))
        proc = stack.enter_context(native["running"](
            [*smoke["daemon_sandbox"](runtime, binary, private_tmp=True), "--", "/mithshell",
             "daemon", "--config", str(config), "--no-animations", "--test-battery", "51"],
            stdout=log, stderr=log))
        try:
            peer = stack.enter_context(server.accept()[0])
            peer.sendall(b'{"type":"status"}\n')
            exercise(binary, runtime, config, owner, proc, stack, bus_pid)
        except Exception:
            log.seek(0)
            print(log.read()[-6000:], file=sys.stderr)
            raise


if __name__ == "__main__":
    main()

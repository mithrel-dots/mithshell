#!/usr/bin/env python3
r"""Native history and tray stacking (requires the integrated circles and tray fixture):

    python3 scripts/run-outside-dismiss-hyprland.py --private-client \
        python3 src/gpui_shell/layers/tests/popups.py /absolute/path/to/mithshell
"""
import io
import json
import os
import queue
import sys
import threading

from gi.repository import GLib
from PIL import Image

from native import BUS, OVERLAY, SCRIPTS, TOP, Shell, output, run

sys.path.insert(0, str(SCRIPTS))
from gpui_tray_fixture import MENU_COLOR, WATCHER, Peer


def configure(path, name):
    path.write_text(f"""[shell]
monitors = [{json.dumps(name)}]
scale = 1
[circles]
left = "tray"
right = "notifications"
[notifications]
position = "pill"
""")


def exercise(binary, config, monitor, _desktop, server, process):
    shell = Shell(binary, config, monitor, process)
    far = (30, shell.screen[1] - 20)
    shell.pointer(*far, move=True)
    shell.wait("initial island", shell.idle, 25)
    for bus in (BUS, WATCHER):
        output("gdbus", "wait", "--session", "--timeout=6", bus)
    shell.command("inhibit")
    shell.notify(1, 1000)  # Retained history, no toast covering the controls.

    def frame(module, mode):
        return next((s["frame"] for s in shell.island()["circles"]["slots"]
                     if (s["module"], s["mode"]) == (module, mode)), None)

    def menu_open():
        island = shell.island()
        return island.get("tray_menu_open", island.get("menu_open", False))

    def hover(module):
        shell.pointer(*far, move=True)
        compact = shell.wait("compact " + module, lambda: frame(module, "compact"))
        shell.pointer(compact["x"] + compact["width"] / 2, compact["y"] + compact["height"] / 2, move=True)
        return shell.wait("hovered " + module, lambda: frame(module, "hoverexpanded"))

    def history():
        row = hover("notifications")
        shell.pointer(row["x"] + row["width"] - 46, row["y"] + 18)
        return shell.wait("full history and raised island", lambda:
                          shell.layer("circle-right", OVERLAY) and shell.layer("island", OVERLAY)
                          and shell.layer("dismiss", TOP) and frame("notifications", "fullexpanded"))

    history()
    output("wtype", "-k", "Escape")
    shell.wait("Escape after opening history", shell.idle)
    full = history()
    shell.pointer(full["x"] + 50, full["y"] + 160)
    assert frame("notifications", "fullexpanded"), "ordinary history input closed it"
    shell.pointer(full["x"], full["y"])
    shell.wait("transparent history corner dismisses", shell.idle)

    with server.accept()[0] as session:
        session.sendall(b'{"type":"status"}\n')
        shell.wait("TarraGon", lambda: shell.status()["tarragon"]["connected"])
        history()
        shell.command("search", "--monitor", shell.name)
        shell.wait("independent search over history", lambda: shell.layer("search", OVERLAY))
        shell.pointer(*far)
        shell.wait("outside dismisses history before search", lambda:
                   frame("notifications", "compact") and shell.layer("search", OVERLAY) and shell.layer("dismiss", TOP))
        output("wtype", "-k", "Escape")
        shell.wait("remaining search receives Escape", shell.idle)

    icon = shell.runtime / "menu.png"
    Image.new("RGB", (32, 32), MENU_COLOR).save(icon)
    loop = GLib.MainLoop()
    thread = threading.Thread(target=loop.run, daemon=True)
    thread.start()
    calls = queue.Queue()
    try:
        tray = Peer(os.environ["DBUS_SESSION_BUS_ADDRESS"], icon, calls)
        try:
            def menu():
                row = hover("tray")
                x, y, w, h = (int(row[k]) for k in ("x", "y", "width", "height"))

                def menu_icon():
                    raw = output("grim", "-s", "1", "-g", f"{x},{y} {w}x{h}", "-t", "ppm", "-")
                    with Image.open(io.BytesIO(raw)) as image:
                        rgb = image.convert("RGB")
                        points = [(i, j) for j in range(h) for i in range(w) if rgb.getpixel((i, j)) == MENU_COLOR]
                    if points:
                        return (x + sum(i for i, _ in points) // len(points),
                                y + sum(j for _, j in points) // len(points))

                shell.pointer(*shell.wait("painted menu-only tray item", menu_icon))
                for method in ("AboutToShow", "GetLayout"):
                    assert calls.get(timeout=5)[:2] == ("/Menu", method)
                shell.wait("menu parent remains above catcher", lambda:
                           menu_open() and shell.layer("circle-left", OVERLAY) and shell.layer("island", OVERLAY)
                           and shell.layer("dismiss", TOP))

            menu()
            output("wtype", "-k", "Down", "-k", "Return")
            assert calls.get(timeout=5) == ("/Menu", "GetLayout", (9, 0, []))
            assert calls.get(timeout=5) == ("/Menu", "Event", (9, "clicked", "", 0))
            shell.wait("menu action releases catcher", shell.idle)
            menu()
            output("wtype", "-k", "Escape")
            shell.wait("Escape releases menu", shell.idle)
            history()
            menu()
            shell.pointer(*far)
            shell.wait("outside closes only grabbed menu", lambda:
                       not menu_open() and frame("tray", "compact")
                       and frame("notifications", "fullexpanded") and shell.layer("dismiss", TOP))
            shell.pointer(*far)
            shell.wait("next click closes history", shell.idle)

            shell.command("inhibit")  # Allow the next delivery to replace the island.
            menu()
            parent = shell.layer("circle-left", OVERLAY)["address"]
            notice = shell.notify(1, 0)
            shell.wait("notification pill replaces the island with a circle menu open",
                       lambda: shell.island()["view"] == "notification")
            assert menu_open() and shell.layer("circle-left", OVERLAY)["address"] == parent
            output("wtype", "-k", "Down", "-k", "Return")
            assert calls.get(timeout=5) == ("/Menu", "GetLayout", (9, 0, []))
            assert calls.get(timeout=5) == ("/Menu", "Event", (9, "clicked", "", 0))
            output("gdbus", "call", "--session", "--dest", BUS, "--object-path", "/org/freedesktop/Notifications",
                   "--method", BUS + ".CloseNotification", str(notice))
            shell.wait("circle activation releases grab and restores the island", shell.idle)
        finally:
            tray.close()
    finally:
        loop.quit()
        thread.join(timeout=3)
    print("PASS: history corner, Escape, shared catcher priority, tray row activation, and circle grab across island replacement.")


if __name__ == "__main__":
    run(configure, exercise)

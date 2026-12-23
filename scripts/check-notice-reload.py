#!/usr/bin/env python3
"""Check notification reload and the original retained dashboard action on a private seat.

    python3 -B scripts/check-notice-reload.py --gtk "$GTK_BIN" --rune "$RUNE_BIN"

Uses check-native-parity.py's private compositor, sandbox and activation-free bus.
Also requires dbus-python, PyGObject and tesseract (English). No captures are saved.
"""
from collections import Counter
from contextlib import closing
import csv
import importlib
import io
import json
import os
from pathlib import Path
import string
import subprocess
import sys

import dbus
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib
from PIL import Image, ImageOps

sys.dont_write_bytecode = True
native = importlib.import_module("check-native-parity")
HERE = Path(__file__).resolve()
SERVICE = "org.freedesktop.Notifications"
OBJECT = "/org/freedesktop/Notifications"
SURVIVOR = "Orchard"
TRANSIENT = "Lantern"


def configure(path, connector, scale, *, enabled=True, history=4, invalid=False):
    text = (f"[shell]\nmonitors=[{json.dumps(connector)}]\nscale={scale}\n"
            f'[notifications]\nposition="top-right"\nenabled={str(enabled).lower()}\n'
            f"max_history={history}\nmax_visible=4\nmargin=18\n"
            "[tray]\nenabled=false\n[voice]\nenabled=false\n[media]\nvisualizer=false\n")
    if invalid:
        text += '[circles]\nleft="media"\nright="media"\n'
    path.write_text(text)


def word_center(layer, word):
    """Find the actual title on the specified surface, at its current scroll position."""
    if not layer:
        return None
    x, y, w, h = (layer[k] for k in ("x", "y", "w", "h"))
    raw = native.output("grim", "-s", "1", "-g", f"{x},{y} {w}x{h}", "-t", "ppm", "-")
    with Image.open(io.BytesIO(raw)) as image:
        text = ImageOps.invert(image.convert("L")).resize((w * 2, h * 2), Image.Resampling.LANCZOS)
    buf = io.BytesIO()
    text.save(buf, "PPM")
    tsv = subprocess.run(["tesseract", "stdin", "stdout", "-l", "eng", "--psm", "11", "tsv"],
                         input=buf.getvalue(), capture_output=True, timeout=5, check=True).stdout
    hits = [r for r in csv.DictReader(io.StringIO(tsv.decode()), delimiter="\t")
            if r["text"].strip(string.punctuation).casefold() == word.casefold()]
    if len(hits) == 1:
        left, top, width, height = (int(hits[0][k]) for k in ("left", "top", "width", "height"))
        return x + (left + width // 2) // 2, y + (top + height // 2) // 2


def dashboard_word(ctx, word):
    layer = dict(native.mapped_layers(ctx.island)).get(ctx.monitor)
    if not layer:
        return None
    painted = layer
    if ctx.backend != "gtk":
        view = ctx.status()["windows"][ctx.monitor]
        painted = dict(layer, h=view["height"], y=layer["y"] + view["y"])
    if painted["h"] <= 150:
        return None
    if point := word_center(painted, word):
        return point
    x = painted["x"] + painted["w"] // 2
    y = painted["y"] + painted["h"] * 2 // 3
    native.output(ctx.pointer, *map(str, (x, y, *ctx.size)), "wheel-down")


def exercise(ctx, bus):
    native.output("gdbus", "wait", "--session", "--timeout=6", SERVICE)
    owner = str(bus.get_name_owner(SERVICE))
    pid = bus.call_blocking(dbus.BUS_DAEMON_NAME, dbus.BUS_DAEMON_PATH, dbus.BUS_DAEMON_IFACE,
                            "GetConnectionUnixProcessID", "s", (owner,), timeout=4)
    native.require(int(pid) == ctx.daemon_peer[0], "notification service is not the supplied shell")
    events = []
    owner_changes = []
    for member in ("NotificationClosed", "ActionInvoked"):
        bus.add_signal_receiver(lambda *args, member=member: events.append((member, *args)),
                                member, SERVICE, owner, OBJECT)
    bus.add_signal_receiver(lambda name, old, new: owner_changes.append((str(old), str(new))),
                            "NameOwnerChanged", dbus.BUS_DAEMON_IFACE, dbus.BUS_DAEMON_NAME,
                            dbus.BUS_DAEMON_PATH, arg0=SERVICE)

    def call(method, signature="", args=()):
        return bus.call_blocking(SERVICE, OBJECT, SERVICE, method, signature, args, timeout=4)

    def notify(summary, *, survivor=False, transient=False):
        actions = ["default", "Read original"] if survivor else []
        hints = {"resident": dbus.Boolean(not transient), "transient": dbus.Boolean(transient)}
        # Always a fresh identity (replaces_id=0), never a presentation timeout.
        return int(call("Notify", "susssasa{sv}i", ("Mail", 0, "", summary, "", actions, hints, 0)))

    def received():
        context = GLib.MainContext.default()
        while context.pending():
            context.iteration(False)
        native.require(not owner_changes, f"notification service ownership changed: {owner_changes}")
        return Counter(events)

    def expect_signals(expected):
        counts = Counter(expected)

        def exact():
            actual = received()
            native.require(not (actual - counts), f"unexpected signal: {list((actual - counts).elements())}")
            return actual == counts

        native.wait(f"signal counts {expected}", exact)

    def history():
        return ctx.status()["notifications"]

    def popups():
        return native.mapped_layers("mithshell-notifications") + native.mapped_layers("mithshell-notification-overlay")

    def live_corner():
        for name, layer in native.mapped_layers("mithshell-notifications"):
            layer = native.toast_area(layer, ctx.size[1])
            layer = dict(layer, h=min(layer["h"], 240))  # OCR fails with much desktop below the toasts.
            edge = ctx.size[0] - layer["x"] - layer["w"]
            if name == ctx.monitor and 0 <= edge < 64 and 0 <= layer["y"] < 128 and word_center(layer, TRANSIENT):
                return layer

    def island():
        return dict(native.mapped_layers(ctx.island)).get(ctx.monitor)

    def compact_with_survivor(original):
        data = ctx.status()
        window = data["windows"].get(ctx.monitor, {})
        return data["notifications"] == [original] and window.get("view") == "compact" and not popups() and island()

    # A round trip after installing the signal matches precedes the first Notify.
    call("GetServerInformation")
    old = notify("Meadow")
    keep = notify(SURVIVOR, survivor=True)
    transient = notify(TRANSIENT, transient=True)
    native.require(len({old, keep, transient}) == 3, "fixture did not receive three distinct identities")
    try:
        native.wait("two retained notices, newest first", lambda: [n["id"] for n in history()] == [keep, old])
        before = history()
        original = before[0]
        native.require(original["summary"] == SURVIVOR and original["resident"]
                       and original["actions"] == [{"key": "default", "label": "Read original"}],
                       "survivor did not retain the originally offered action")
        native.wait("painted transient in the top-right popup", live_corner)
        expect_signals([])

        configure(ctx.config, ctx.monitor, 1, enabled=False, history=1, invalid=True)
        reject = subprocess.run([ctx.binary, "reload"], capture_output=True, text=True, timeout=7)
        native.require(reject.returncode != 0 and "circles" in (reject.stderr + reject.stdout).lower(),
                       "invalid reload did not reject the duplicate circle assignment")
        native.require(history() == before and live_corner(), "invalid reload changed history or removed its live popup")
        call("GetServerInformation")  # Drain any worker signals from the rejection before the valid reload.
        expect_signals([])

        configure(ctx.config, ctx.monitor, 1, enabled=False, history=1)
        apply = subprocess.run([ctx.binary, "reload"], capture_output=True, text=True, timeout=7)
        native.require(apply.returncode == 0, f"valid reload rejected: {apply.stderr.strip()}")
        closed = [("NotificationClosed", old, 2), ("NotificationClosed", transient, 2)]
        native.wait("original survivor alone and no popup after valid reload",
                    lambda: compact_with_survivor(original))
        expect_signals(closed)  # Either order is valid.
        native.require(str(bus.get_name_owner(SERVICE)) == owner, "notification bus owner changed")

        # Late client closes for the retired IDs must not emit another close.
        for retired in (old, transient):
            call("CloseNotification", "u", (retired,))
        ctx.cli("open", "--monitor", ctx.monitor)
        native.wait("open dashboard", lambda: ctx.status()["windows"][ctx.monitor]["view"] == "dashboard")
        point = native.wait("visible original history row", lambda: dashboard_word(ctx, SURVIVOR))
        native.require(not popups() and history() == [original], "click target is no longer the original history row")
        expect_signals(closed)
        ctx.point(*point, click=True)
        acted = [*closed, ("ActionInvoked", keep, "default")]
        expect_signals(acted)
        native.require(history() == [original], "resident action removed or changed the survivor")

        # Only after the original action worked: independently prove enabled=false
        # on a new ID. This is not a replacement, and cannot repair the survivor.
        disabled = notify("Disabled probe")
        native.require(disabled not in {old, keep, transient}, "disabled probe reused a fixture identity")
        expected = [*acted, ("NotificationClosed", disabled, 1)]
        expect_signals(expected)
        call("GetServerInformation")
        native.require(history() == [original] and not popups() and str(bus.get_name_owner(SERVICE)) == owner,
                       "disabled delivery changed the survivor, popup or owner")
        expect_signals(expected)
        return {"owner": owner, "owner_changes": owner_changes, "invalid_reload": "rejected; history and popup intact",
                "enabled_after": False, "max_history_after": 1, "history_before": [keep, old],
                "history_after": [keep], "popup_after": False,
                "history_click_xy": point, "signals": events}
    except Exception as exc:
        received()
        raise RuntimeError(f"{exc}; ids(old,keep,transient)={(old, keep, transient)}, "
                           f"history={[n['id'] for n in history()]}, popups={len(popups())}, "
                           f"signals={json.dumps(events)}") from exc


def gate(ctx):
    with closing(dbus.bus.BusConnection(os.environ["DBUS_SESSION_BUS_ADDRESS"], mainloop=DBusGMainLoop())) as bus:
        return exercise(ctx, bus)


if __name__ == "__main__":
    # Register just this script's fixture with the existing private-client runner.
    native.HERE, native.__doc__ = HERE, __doc__
    native.configure, native.GATES = configure, {"notice-reload": gate}
    if sys.argv[1:2] == ["--inside"]:
        backend, binary, gate_name = sys.argv[2:]
        try:
            result = {"ok": True, "evidence": native.inside(backend, binary, gate_name)}
        except Exception as exc:
            result = {"ok": False, "error": str(exc)}
        print(json.dumps({"binary": binary, **result}))
        sys.exit(int(not result["ok"]))
    else:
        sys.exit(native.main())

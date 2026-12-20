#!/usr/bin/env python3
"""Physically click KDE Connect Ring in a private dashboard.

    python3 scripts/check-kdeconnect.py gtk /absolute/path/to/frozen-gtk
    python3 scripts/check-kdeconnect.py rune /absolute/path/to/candidate

Uses the native parity harness plus PyGObject and Tesseract (English).
Each invocation starts its own Weston, Hyprland and activation-free D-Bus.
The method log and the unavailable controls are reported separately; a
missing GTK control is a parity failure even when all Ring calls were correct.
"""
import argparse
import csv
import io
import json
import os
from pathlib import Path
import queue
import runpy
import subprocess
import sys
import threading

from gi.repository import Gio, GLib
from PIL import Image, ImageOps

HERE = Path(__file__).resolve()
suite = runpy.run_path(str(HERE.with_name("check-native-parity.py")))
wait, require = suite["wait"], suite["require"]
SERVICE = "org.kde.kdeconnect"
ROOT = "/modules/kdeconnect"
DEVICE = SERVICE + ".device"
RING = DEVICE + ".findmyphone"
BUS = "org.freedesktop.DBus"
V = GLib.Variant
# Use distinct whole-word labels that survive OCR in both dashboard fonts.
PHONES = {"a17": ("Pepper", 73), "b93": ("Rocket", 88)}

INTERFACES = Gio.DBusNodeInfo.new_for_xml(f"""<node>
  <interface name="{SERVICE}.daemon">
    <method name="devices"><arg type="b"/><arg type="b"/><arg type="as" direction="out"/></method>
    <signal name="deviceListChanged"/>
  </interface>
  <interface name="{DEVICE}">
    <property name="name" type="s" access="read"/><property name="type" type="s" access="read"/>
    <property name="isPaired" type="b" access="read"/><property name="isReachable" type="b" access="read"/>
    <method name="hasPlugin"><arg type="s"/><arg type="b" direction="out"/></method>
  </interface>
  <interface name="{DEVICE}.battery">
    <property name="charge" type="i" access="read"/><property name="isCharging" type="b" access="read"/>
  </interface>
  <interface name="{RING}"><method name="ring"/></interface>
</node>""")


class Phones:
    def __init__(self, ctx):
        self.offline = self.incapable = None
        self.rings = queue.Queue()
        self.log = []
        self.receipts = 0
        self.conn = Gio.DBusConnection.new_for_address_sync(
            os.environ["DBUS_SESSION_BUS_ADDRESS"], Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT |
            Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION, None, None)
        require(self.pid(BUS) == ctx.bus_pid, "unexpected session bus")
        self.conn.add_filter(self.record, None)
        self.loop = GLib.MainLoop()
        self.thread = threading.Thread(target=self.loop.run, daemon=True)
        self.thread.start()
        daemon, device, battery, find = INTERFACES.interfaces
        self.conn.register_object(ROOT, daemon, self.method, None, None)
        for id_ in PHONES:
            path = f"{ROOT}/devices/{id_}"
            self.conn.register_object(path, device, self.method, self.property, None)
            self.conn.register_object(path + "/battery", battery, None, self.property, None)
            # Keep the receiver even for ineligible phones so a wrong call cannot go undetected.
            self.conn.register_object(path + "/findmyphone", find, self.method, None, None)
        require(self.bus_call("RequestName", "(su)", (SERVICE, 4)) == (1,), "fixture did not acquire " + SERVICE)

    def bus_call(self, method, signature, args):
        return self.conn.call_sync(BUS, "/org/freedesktop/DBus", BUS, method, V(signature, args),
                                   None, Gio.DBusCallFlags.NO_AUTO_START, 2000, None).unpack()

    def pid(self, sender):
        return self.bus_call("GetConnectionUnixProcessID", "(s)", (sender,))[0]

    def record(self, _, message, incoming, _data):
        # Include attempts on unexported paths, which would never enter a method handler.
        if (incoming and message.get_message_type() == Gio.DBusMessageType.METHOD_CALL
                and message.get_member() == "ring"):
            self.log.append(message.get_path())
        return message

    def method(self, _, sender, path, interface, method, params, reply):
        if method == "devices" and params.unpack() == (False, True):
            reply.return_value(V("(as)", (list(reversed(PHONES)),)))
        elif method == "hasPlugin":
            capable = path.rsplit("/", 1)[1] != self.incapable
            reply.return_value(V("(b)", (capable and params.unpack() == ("kdeconnect_findmyphone",),)))
        elif (interface, method, params.unpack()) == (RING, "ring", ()):
            self.rings.put((sender, path))
            reply.return_value(None)
        else:
            reply.return_dbus_error("org.mithshell.Fixture.Unexpected", f"{interface}.{method}{params}")

    def property(self, _, _sender, path, _interface, name):
        id_ = path.removeprefix(ROOT + "/devices/").split("/")[0]
        label, percent = PHONES[id_]
        return {"name": V("s", label), "type": V("s", "phone"), "isPaired": V("b", True),
                "isReachable": V("b", id_ != self.offline), "charge": V("i", percent),
                "isCharging": V("b", False)}[name]

    def change(self, ctx, offline=None, incapable=None):
        self.offline, self.incapable = offline, incapable
        self.conn.emit_signal(None, ROOT, SERVICE + ".daemon", "deviceListChanged", None)
        expected = {id_: (name, id_ != offline, None if id_ == offline else percent,
                          id_ not in (offline, incapable)) for id_, (name, percent) in PHONES.items()}
        wait("published fixture devices and capabilities", lambda: expected == {
            p["id"]: (p["name"], p["reachable"], p["percent"], p["can_ring"]) for p in ctx.status()["phones"]})

    def receipt(self, id_, daemon_pid):
        try:
            sender, path = self.rings.get(timeout=4)
        except queue.Empty:
            raise AssertionError(f"physical Ring click never reached {id_}; fixture log: {self.log}") from None
        require(path == f"{ROOT}/devices/{id_}/findmyphone" and self.pid(sender) == daemon_pid,
                f"unexpected Ring receiver/sender for {id_}: {path}, {sender}; fixture log: {self.log}")
        self.receipts += 1

    def quiet(self):
        try:
            call = self.rings.get(timeout=.5)
        except queue.Empty:
            require(len(self.log) == self.receipts, f"unhandled Ring call; fixture log: {self.log}")
            return
        raise AssertionError(f"unexpected Ring call: {call}; fixture log: {self.log}")

    def close(self):
        self.conn.close_sync(None)
        self.loop.quit()
        self.thread.join(timeout=2)


def words(image, psm):
    # Work from painted labels, independent of either toolkit's layout or accessibility API.
    image = ImageOps.invert(image)
    image = ImageOps.autocontrast(image).resize((image.width * 3, image.height * 3), Image.Resampling.LANCZOS)
    buf = io.BytesIO()
    image.save(buf, format="PNG")
    tsv = subprocess.check_output(["tesseract", "stdin", "stdout", "-l", "eng", "--psm", str(psm), "tsv"],
                                  input=buf.getvalue(), stderr=subprocess.DEVNULL, timeout=5)
    return [(r["text"].strip(" |:;[]()").casefold(),
             (int(r["left"]) + int(r["width"]) // 2) // 3,
             (int(r["top"]) + int(r["height"]) // 2) // 3, int(r["width"]) // 3)
            for r in csv.DictReader(io.StringIO(tsv.decode()), delimiter="\t", quoting=csv.QUOTE_NONE)
            if r["text"].strip()]


def rows(ctx, *, offline=None, last_ring_x=None):
    last = []

    def read():
        layer = dict(suite["mapped_layers"](ctx.island)).get(ctx.monitor)
        if not layer:
            return
        x, y, w, h = (layer[k] for k in ("x", "y", "w", "h"))
        image = suite["smoke"]["capture"]("-g", f"{x},{y} {w}x{h}")
        page = words(image, 11)
        last[:] = [word for word, *_ in page]
        result = {}
        for id_, (name, percent) in PHONES.items():
            labels = [(nx, cy) for word, nx, cy, _ in page if word == name.casefold()]
            if len(labels) != 1:
                return
            name_x, cy = labels[0]
            top = max(0, cy - 13)
            line = words(image.crop((0, top, w, min(h, cy + 14))), 7)
            expected = "offline" if id_ == offline else f"{percent}%"
            last.append((name, [word for word, *_ in line]))
            status = next(((x + sx, width) for word, sx, _, width in line
                           if sx > name_x and expected == word.replace("0ffline", "offline")), None)
            if status is None:
                return
            ring = next(((x + rx, y + top + ry) for word, rx, ry, _ in line if word == "ring"), None)
            if ring is None:
                # An OCR miss alone isn't absence: require the status to occupy the previously clicked Ring slot.
                previous = (last_ring_x or {}).get(id_)
                if previous is None or abs(status[0] - previous) > status[1] / 2:
                    return
            elif ring[0] <= status[0]:
                return
            result[id_] = (y + cy, ring)
        return result

    try:
        return wait("painted dashboard phone names, statuses and Ring controls", read, seconds=8)
    except RuntimeError as exc:
        raise AssertionError(f"{exc}; last dashboard words: {last}") from exc


def exercise(ctx):
    phones = Phones(ctx)
    try:
        phones.change(ctx)
        ctx.cli("open", "--monitor", ctx.monitor)
        wait("dashboard view", lambda: ctx.status()["windows"][ctx.monitor]["view"] == "dashboard")
        enabled = rows(ctx)
        daemon_pid = ctx.daemon_peer[0]
        phones.quiet()
        for id_ in reversed(PHONES):
            ctx.point(*enabled[id_][1], click=True)
            phones.receipt(id_, daemon_pid)
        unavailable = {}
        for reason, target, other in (("offline", "a17", "b93"), ("incapable", "b93", "a17")):
            # Let GTK unmap the previous button's tooltip before reading the labels.
            ctx.point(ctx.size[0] // 2, 90)
            phones.change(ctx, **{reason: target})
            old_y, (old_x, old_ring_y) = enabled[target]
            current = rows(ctx, offline=phones.offline, last_ring_x={target: old_x})
            y, ring = current[target]
            # When the control is missing, still click its calibrated position in the current row.
            ctx.point(*(ring or (old_x, y + old_ring_y - old_y)), click=True)
            phones.quiet()
            ctx.point(*current[other][1], click=True)
            phones.receipt(other, daemon_pid)
            unavailable[reason] = "visible-disabled" if ring else "absent"
        phones.quiet()
        return {"ring_method": RING + ".ring", "receiver_log": phones.log,
                "ineligible_ring": unavailable}
    finally:
        phones.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", choices=["gtk", "gpui", "rune"])
    parser.add_argument("binary", type=Path)
    parser.add_argument("--inside", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    if args.inside:
        # Use the existing compositor, daemon peer, sandbox and private-bus checks unchanged.
        suite["GATES"]["kdeconnect"] = exercise
        print(json.dumps(suite["inside"](args.backend, binary, "kdeconnect")))
        sys.exit(0)

    keep = ("PATH", "TMPDIR", "MITHSHELL_TEST_WESTON", "MITHSHELL_TEST_NESTED_COMPAT",
            "LD_LIBRARY_PATH", "VK_DRIVER_FILES", "VK_ICD_FILENAMES", "LIBGL_ALWAYS_SOFTWARE")
    env = {key: os.environ[key] for key in keep if key in os.environ}
    env.update(LC_ALL="C.UTF-8", PYTHONDONTWRITEBYTECODE="1")
    result = subprocess.run([sys.executable, HERE.with_name("run-outside-dismiss-hyprland.py"),
                             "--private-client", sys.executable, HERE, "--inside", args.backend, binary],
                            env=env, stdout=subprocess.PIPE, text=True)
    if result.returncode:
        sys.exit(result.returncode)
    evidence = json.loads(result.stdout)
    matched = all(state == "visible-disabled" for state in evidence["ineligible_ring"].values())
    print(json.dumps({"backend": args.backend, "ok": matched, **evidence}), flush=True)
    if not matched:
        sys.exit("GTK parity mismatch: ineligible devices must retain a visible, insensitive Ring control")

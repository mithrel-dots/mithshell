#!/usr/bin/env python3
"""Check pill layer lifetime, native pointer delivery and the expired pill's history action.

    python3 -B scripts/check-notice-layers.py --gtk "$GTK_BIN" --rune "$RUNE_BIN"

Uses the private compositor and bus from check-native-parity.py. Requires wev and tesseract.
"""
from contextlib import closing
import importlib
import json
import os
from pathlib import Path
import re
import sys
import time

import dbus
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib
import numpy as np
from PIL import Image
from native_parity.art import bounds, near

sys.dont_write_bytecode = True
native = importlib.import_module("check-native-parity")
reload_check = importlib.import_module("check-notice-reload")
SERVICE, OBJECT = reload_check.SERVICE, reload_check.OBJECT
OVERLAY = "mithshell-notification-overlay"
TOAST = "mithshell-notifications"


def configure(path, connector, scale, position="pill"):
    path.write_text(f"[shell]\nmonitors=[{json.dumps(connector)}]\nscale={scale}\ntop_margin=11\n"
                    f'[notifications]\nposition="{position}"\noverlay_over_fullscreen="critical"\n'
                    'timeout_ms=30000\n[launcher]\npresentation="integrated"\n'
                    '[tray]\nenabled=false\n[voice]\nenabled=false\n[media]\nvisualizer=false\n')


def toast_titles(pixels, foreground):
    """Return each painted title's glyph mask and vertical center in row order."""
    width = pixels.shape[1]
    # Sample the summary column of these short, bodyless rows, away from both icons.
    ink = near(pixels[:, width // 6:3 * width // 4], foreground, 4)
    lines = np.flatnonzero(ink.any(axis=1))
    titles = []
    for band in np.split(lines, np.flatnonzero(np.diff(lines) > 1) + 1):
        if band.size < 10:
            continue  # The transparent inter-row gap can show the underlay.
        mask = ink[band]
        columns = np.flatnonzero(mask.any(axis=0))
        if columns.size >= 20:
            titles.append((mask[:, columns[0]:columns[-1] + 1], (int(band[0]) + int(band[-1])) // 2))
    return titles


def same_title(actual, expected):
    return actual.shape == expected.shape and np.count_nonzero(actual ^ expected) <= .05 * expected.sum()


def full_toast_icon(ink):
    """Find the full 32×32 source icon; a clipped patch or tinted recoloring cannot pass."""
    if box := bounds(ink):
        x, y, right, bottom = box
        if (right - x, bottom - y) == (32, 32) and ink[y:bottom, x:right].mean() >= .98:
            return box


def exercise(ctx, bus):
    native.output("gdbus", "wait", "--session", "--timeout=6", SERVICE)
    owner = bus.get_name_owner(SERVICE)
    service = dbus.Interface(bus.get_object(owner, OBJECT), SERVICE)
    events = []
    for member in ("NotificationClosed", "ActionInvoked"):
        bus.add_signal_receiver(lambda *args, member=member: events.append((member, *args)),
                                member, SERVICE, owner, OBJECT)
    service.GetServerInformation()

    def received(notice):
        loop = GLib.MainContext.default()
        while loop.pending():
            loop.iteration(False)
        return [(member, value) for member, ident, value in events if ident == notice]

    def notify(summary, *, replace=0, critical=True, transient=False, actions=(), timeout=0, icon=""):
        return int(service.Notify("Mail", replace, str(icon), summary, "", list(actions),
                                  {"urgency": dbus.Byte(2 if critical else 1), "transient": dbus.Boolean(transient)},
                                  timeout))

    def window():
        return ctx.status()["windows"][ctx.monitor]

    def layer(namespace, levels=("0", "1", "2", "3")):
        return dict(native.mapped_layers(namespace, levels)).get(ctx.monitor)

    def embedded():
        w = window()
        return w["view"] == "notification" and w["notification_visible"] and not layer(OVERLAY)

    def fullscreen(active):
        dispatch = (("hl.dsp.window.fullscreen({})",) if (ctx.runtime / "hyprland.lua").exists()
                    else ("fullscreen", "0"))
        native.require(native.output("hyprctl", "dispatch", *dispatch).strip() == b"ok", "fullscreen dispatch failed")
        native.wait(f"shell sees fullscreen={active}", lambda: any(
            m["name"] == ctx.monitor and m["fullscreen"] == active for m in ctx.status()["hyprland"]["monitors"]))

    log_path = ctx.runtime / "wev.log"

    def buttons():
        return re.findall(r"button: 272 .*?state: \d \((pressed|released)\)", log_path.read_text())

    ctx.point(60, 260)
    with log_path.open("w") as log, native.running(["stdbuf", "-oL", "wev", "-f", "wl_pointer:button"],
                                                  stdout=log) as client:
        def mapped_receiver():
            clients = json.loads(native.output("hyprctl", "-j", "clients"))
            return next((c for c in clients if c["mapped"] and c["pid"] == client.pid), None)

        receiver = native.wait("mapped private receiver", mapped_receiver, process=client)
        ctx.point(*(a + n // 2 for a, n in zip(receiver["at"], receiver["size"])))
        native.wait("focused private receiver", lambda: json.loads(native.output("hyprctl", "-j", "activewindow"))
                    .get("pid") == client.pid, process=client)
        current = notify("Already embedded")
        native.wait("first pill is embedded", embedded)
        queued = notify("Queued before fullscreen")
        native.wait("queued pill", lambda: window()["notification_queued"] == 1)
        fullscreen(True)
        # Force a presenter refresh after the shell has consumed the fullscreen change.
        tail = notify("Tail")
        native.wait("tail queued", lambda: window()["notification_queued"] == 2)
        native.require(embedded(), "fullscreen entry migrated the existing embedded pill")
        service.CloseNotification(current)
        overlay = native.wait("queued revision first shown in fullscreen", lambda: layer(OVERLAY, ("3",)))
        fullscreen(False)
        service.CloseNotification(tail)
        native.wait("tail removed", lambda: window()["notification_queued"] == 0)
        native.require((layer(OVERLAY, ("3",)) or {}).get("address") == overlay["address"],
                       "fullscreen exit migrated the existing overlay")
        native.require(notify("Replacement outside fullscreen", replace=queued) == queued, "replacement changed ID")
        native.wait("replacement reassesses and embeds", embedded)
        service.CloseNotification(queued)
        native.wait("empty pill queue", lambda: window()["view"] == "compact")

        fullscreen(True)
        # Prove the underlay can receive the injected press and release.
        click = ["pressed", "released"]
        ctx.point(60, 260, click=True)
        native.wait("underlying fullscreen client receives control click", lambda: buttons() == click)
        fresh = notify("Fresh fullscreen delivery")
        native.wait("fresh critical pill on Overlay", lambda: layer(OVERLAY, ("3",)))
        with ctx.server.accept()[0] as peer, peer.makefile("rb") as stream:
            peer.settimeout(6)
            native.require(json.loads(stream.readline())["type"] == "status", "missing TarraGon handshake")
            peer.sendall(b'{"type":"status"}\n')
            ctx.cli("search", "--monitor", ctx.monitor)
            native.wait("opening search embeds the current overlay", embedded)
            ctx.cli("close", "--monitor", ctx.monitor)
            tail = notify("Queued after search closes")
            native.wait("tail queued after search", lambda: window()["notification_queued"] == 1)
            native.require(embedded(), "closing search re-promoted the same revision")
            service.CloseNotification(tail)
            native.require(notify("Clickable replacement", replace=fresh, actions=["default", "Open"]) == fresh,
                           "replacement after search changed ID")
            rect = native.wait("replacement reassesses after search", lambda: layer(OVERLAY, ("3",)))

        x, y, w, h = (rect[k] for k in ("x", "y", "w", "h"))
        ctx.point(x + w - 2, y + 1, click=True)
        # GTK e816bbb swallows the corner. GPUI and Rune deliberately forward it to the client.
        native_region = ctx.status().get("backend") in ("gpui", "rune")
        if native_region:
            native.wait("transparent corner delivers press and release to underlay", lambda: buttons() == click * 2)
        corner_buttons = buttons()[len(click):]
        corner_signals = received(fresh)
        native.require(not corner_signals, f"transparent corner activated the pill: {corner_signals}")
        ctx.point(x + w // 2, y + h // 2, click=True)
        default_click = [("ActionInvoked", "default"), ("NotificationClosed", 2)]
        native.wait("center invokes and closes the same revision", lambda: received(fresh) == default_click)
        native.wait("overlay removed after activation", lambda: not layer(OVERLAY))
        native.require(buttons() == click + corner_buttons, "the center also delivered input to the underlay")
        if native_region:
            hovering = notify("Hold while hovered", transient=True, timeout=1500)
            native.wait("hoverable fullscreen pill", lambda: layer(OVERLAY, ("3",)))
            ctx.point(x + w // 2, y + h // 2)
            time.sleep(1.8)  # Hold past the whole timeout, then leave only the rounded input area.
            native.require(layer(OVERLAY) and not received(hovering), "hover did not pause the overlay")
            ctx.point(x + w - 2, y + 1)
            native.wait("corner releases hover and expires once", lambda: not layer(OVERLAY)
                        and received(hovering) == [("NotificationClosed", 1)])
        fullscreen(False)
        ctx.point(60, 260)

        # Toast stacks still filter live on fullscreen entry and restore the lower-urgency row on exit.
        colors = {"Urgent": (246, 30, 213), "Ordinary": (15, 246, 231)}
        paths = {title: ctx.runtime / f"{title}.png" for title in colors}
        for title, rgb in colors.items():
            Image.new("RGB", (32, 32), rgb).save(paths[title])
        toast_evidence = {}
        for position in ("below-pill", "top-right"):
            configure(ctx.config, ctx.monitor, 1, position)
            ctx.cli("reload")
            foreground = tuple(bytes.fromhex(ctx.status()["palette"]["on_surface"].lstrip("#")))

            def stack(level, expected):
                r = layer(TOAST, (level,))
                if not r or layer(TOAST, ("3" if level == "2" else "2",)):
                    return None
                pixels = native.frame(tuple(r[k] for k in ("x", "y", "w", "h")))
                titles = toast_titles(pixels, foreground)
                ink = {title: near(pixels, rgb, 4) for title, rgb in colors.items()}
                if len(titles) != len(expected) or {title for title, mask in ink.items() if mask.any()} != set(expected):
                    return None
                for (mask, center), (title, reference) in zip(titles, expected.items()):
                    icon = full_toast_icon(ink[title])
                    if not icon:
                        return None
                    _, top, right, bottom = icon
                    if not (right <= r["w"] // 6 and top <= center < bottom
                            and (reference is None or same_title(mask, reference))):
                        return None
                return r, titles

            # Capture each known delivery alone, so OCR and one correct row cannot vouch for its neighbor.
            sample = notify("Urgent", icon=paths["Urgent"])
            single, [(urgent, _)] = native.wait("painted Urgent reference", lambda: stack("2", {"Urgent": None}))
            service.CloseNotification(sample)
            native.wait("reference toast gone", lambda: not layer(TOAST))
            low = notify("Ordinary", critical=False, icon=paths["Ordinary"])
            _, [(ordinary, _)] = native.wait("painted Ordinary reference", lambda: stack("2", {"Ordinary": None}))
            native.require(not same_title(ordinary, urgent), "toast titles are indistinguishable")
            high = notify("Urgent", icon=paths["Urgent"])

            both = {"Urgent": urgent, "Ordinary": ordinary}
            top, _ = native.wait(f"two {position} rows on Top", lambda: stack("2", both))
            data = ctx.status()
            native.require(data["windows"][ctx.monitor]["notification_toasts"] == 2
                           and [(n["id"], n["summary"], n["urgency"]) for n in data["notifications"]]
                           == [(high, "Urgent", "critical"), (low, "Ordinary", "normal")],
                           "expected the two toast deliveries in newest-first order")

            fullscreen(True)
            overlay, _ = native.wait(f"only urgent {position} row on Overlay", lambda: stack("3", {"Urgent": urgent}))
            native.require(overlay["h"] == single["h"] < top["h"] and window()["notification_toasts"] == 2,
                           "fullscreen must hide the ordinary row while keeping both deliveries live")
            fullscreen(False)
            restored, [(_, y_high), (_, y_low)] = native.wait(
                f"both {position} rows restored on Top", lambda: stack("2", both))
            native.require(restored["h"] == top["h"], "restored stack changed height")
            dismissed = [("NotificationClosed", 2)]
            # At scale 1, the trailing 28px button sits 15px in from the edge.
            # Click the lower row first to exercise both rendered rows.
            for ident, y in ((low, y_low), (high, y_high)):
                ctx.point(restored["x"] + restored["w"] - 29, restored["y"] + y, click=True)
                native.wait(f"{position} row {ident} dismissed by its close button", lambda: received(ident) == dismissed)
            native.require(received(low) == received(high) == dismissed, "wrong toast close ordering or duplicates")
            native.wait("toast stack gone", lambda: not layer(TOAST))
            toast_evidence[position] = {"top": [top["w"], top["h"]], "overlay": [overlay["w"], overlay["h"]],
                                        "restored": list(both), "dismissed": ["Ordinary", "Urgent"]}

    configure(ctx.config, ctx.monitor, 1)
    ctx.cli("reload")
    reply = notify("Archive changed", actions=["reply", "Confirm"], timeout=900)
    native.wait("reply-only pill", embedded)
    native.wait("popup expired", lambda: window()["view"] == "compact")
    ctx.cli("reload")
    original, = ctx.status()["notifications"]
    native.require(original["id"] == reply and original["actions"] == [{"key": "reply", "label": "Confirm"}],
                   "expired pill did not retain its original reply action")
    ctx.cli("open", "--monitor", ctx.monitor)
    point = native.wait("visible history action", lambda: reload_check.dashboard_word(ctx, "Confirm"))
    native.require(not received(reply) and not layer(OVERLAY) and not layer(TOAST), "unexpected popup or signal")
    ctx.point(*point, click=True)
    history_click = [("ActionInvoked", "reply"), ("NotificationClosed", 2)]
    native.wait("reply click retires nonresident history", lambda: not ctx.status()["notifications"]
                and received(reply) == history_click)
    native.require(received(fresh) == default_click and received(reply) == history_click, "duplicate action or close")
    return {"fullscreen_entry": "stayed embedded", "fullscreen_exit": "stayed on Overlay",
            "queue_head": "Overlay", "search_open_close": "stayed embedded after demotion",
            "overlay_size": [w, h], "corner_underlay": corner_buttons, "corner_signals": corner_signals,
            "center_signals": received(fresh),
            "dynamic_toasts": toast_evidence, "history_signals": received(reply), "history_click_xy": point}


def gate(ctx):
    with closing(dbus.bus.BusConnection(os.environ["DBUS_SESSION_BUS_ADDRESS"], mainloop=DBusGMainLoop())) as bus:
        return exercise(ctx, bus)


if __name__ == "__main__":
    native.HERE, native.__doc__ = Path(__file__).resolve(), __doc__
    # The top-right corner of this smaller pill is inside a hardcoded 280x36 capsule.
    native.configure = lambda path, connector, _: configure(path, connector, 0.8)
    native.GATES = {"notice-layers": gate}
    if sys.argv[1:2] == ["--inside"]:
        try:
            print(json.dumps({"ok": True, "evidence": native.inside(*sys.argv[2:])}))
        except Exception as exc:
            print(json.dumps({"ok": False, "error": str(exc)}))
            sys.exit(1)
    else:
        sys.exit(native.main())

"""Private real-SNI fixture for scripts/smoke-shell.py --tray."""
from contextlib import closing
import io
import json
import os
import queue
import threading

from gi.repository import Gio, GLib
from PIL import Image, ImageChops

SNI = "org.kde.StatusNotifierItem"
WATCHER = "org.kde.StatusNotifierWatcher"
DBUS = "org.freedesktop.DBus"
BUS_PATH = "/org/freedesktop/DBus"
MENU = "com.canonical.dbusmenu"
ITEM = "/StatusNotifierItem"
SERVICE = "org.mithshell.TrayFixture"
V = GLib.Variant
NORMAL = (228, 21, 83)
MENU_COLOR = (31, 216, 142)
ATTENTION = (116, 56, 229)
UPDATED_MENU = (28, 131, 206)
UPDATED_ATTENTION = (215, 133, 28)

ITEM_XML = f"""<node><interface name="{SNI}">
<method name="Activate"><arg type="i"/><arg type="i"/></method>
<method name="SecondaryActivate"><arg type="i"/><arg type="i"/></method>
<method name="ContextMenu"><arg type="i"/><arg type="i"/></method>
<method name="Scroll"><arg type="i"/><arg type="s"/></method>
<property name="Id" type="s" access="read"/>
<property name="Title" type="s" access="read"/>
<property name="Status" type="s" access="read"/>
<property name="IconName" type="s" access="read"/>
<property name="IconThemePath" type="s" access="read"/>
<property name="AttentionIconName" type="s" access="read"/>
<property name="IconPixmap" type="a(iiay)" access="read"/>
<property name="ItemIsMenu" type="b" access="read"/>
<property name="Menu" type="o" access="read"/>
<signal name="NewIcon"/><signal name="NewAttentionIcon"/>
</interface></node>"""
MENU_XML = f"""<node><interface name="{MENU}">
<method name="AboutToShow"><arg type="i"/><arg type="b" direction="out"/></method>
<method name="GetLayout"><arg type="i"/><arg type="i"/><arg type="as"/>
<arg type="u" direction="out"/><arg type="(ia{{sv}}av)" direction="out"/></method>
<method name="Event"><arg type="i"/><arg type="s"/><arg type="v"/><arg type="u"/></method>
</interface></node>"""


class Peer:
    def __init__(self, address, icon_path, events, *, replace=False, status="Passive"):
        self.conn = Gio.DBusConnection.new_for_address_sync(
            address, Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT |
            Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION, None, None)
        self.events = events
        self.hold = False
        self.held = None
        self.checked_enabled = True
        self.status = status
        self.attention_name = "fixture-attention"

        def property_(_conn, _sender, path, _iface, name):
            menu = path == "/MenuItem"
            return {
                "Id": V("s", "Menu" if menu else "Normal"),
                "Title": V("s", "Menu" if menu else "Normal"),
                "Status": V("s", "Active" if menu else self.status),
                "IconName": V("s", str(icon_path) if menu else "nonexistent-fixture-icon"),
                "IconThemePath": V("s", str(icon_path.parent / "icons")),
                "AttentionIconName": V("s", self.attention_name),
                "IconPixmap": V("a(iiay)", [] if menu else [
                    (1, 1, bytes([255, 0, 0, 255])),
                    (32, 32, bytes([255, *NORMAL]) * 32 * 32),
                ]),
                "ItemIsMenu": V("b", menu),
                "Menu": V("o", "/Menu" if menu else "/"),
            }[name]

        item = Gio.DBusNodeInfo.new_for_xml(ITEM_XML).interfaces[0]
        for path in (ITEM, "/MenuItem"):
            self.conn.register_object(path, item, self.called, property_, None)
        menu = Gio.DBusNodeInfo.new_for_xml(MENU_XML).interfaces[0]
        self.conn.register_object("/Menu", menu, self.called, None, None)
        flags = Gio.BusNameOwnerFlags.ALLOW_REPLACEMENT | Gio.BusNameOwnerFlags.DO_NOT_QUEUE
        if replace:
            flags |= Gio.BusNameOwnerFlags.REPLACE
        assert self.call(DBUS, BUS_PATH, DBUS, "RequestName", "(su)", (SERVICE, flags)) == (1,)
        if not replace:
            for service in (SERVICE, SERVICE + "/MenuItem"):
                self.call(WATCHER, "/StatusNotifierWatcher", WATCHER, "RegisterStatusNotifierItem",
                          "(s)", (service,))

    def call(self, dest, path, iface, method, signature, args):
        return self.conn.call_sync(dest, path, iface, method, V(signature, args), None,
                                   Gio.DBusCallFlags.NO_AUTO_START, 2000, None).unpack()

    def called(self, _conn, _sender, path, _iface, method, params, reply):
        args = params.unpack()
        self.events.put((path, method, args))
        if method == "AboutToShow":
            reply.return_value(V("(b)", (True,)))
        elif method == "GetLayout":
            parent, depth, properties = args
            assert properties == []

            def answer(value):
                if self.hold:
                    self.held = reply, value
                else:
                    reply.return_value(value)

            def node(id_, label, **props):
                return V("(ia{sv}av)", (id_, {"label": V("s", label), **props}, []))

            checked = node(9, "Checked", enabled=V("b", self.checked_enabled),
                           **{"toggle-type": V("s", "checkmark"), "toggle-state": V("i", 1)})
            pick = node(42, "Pick", **{"toggle-type": V("s", "radio"), "toggle-state": V("i", 1)})
            if depth == 0:
                answer(V.new_tuple(V("u", 1), {9: checked, 42: pick}[parent]))
                return
            assert depth == -1
            if parent == 0:
                rows = [node(1, "Hidden", visible=V("b", False)),
                        node(2, "Disabled", enabled=V("b", False)),
                        node(7, "_More", **{"children-display": V("s", "submenu")}),
                        node(8, "", type=V("s", "separator")), checked]
            else:
                assert parent == 7
                rows = [pick]
            answer(V("(u(ia{sv}av))", (1, (parent, {}, rows))))
        else:
            reply.return_value(None)

    def close(self):
        self.conn.close_sync(None)

    def set_status(self, status):
        self.status = status
        self.conn.emit_signal(None, ITEM, SNI, "NewStatus", V("(s)", (status,)))


def queue_external_watcher(peer, services):
    # An independent watcher keeps these registrations without emitting another signal.
    xml = f"""<node><interface name="{WATCHER}">
    <method name="RegisterStatusNotifierHost"><arg type="s"/></method>
    <property name="RegisteredStatusNotifierItems" type="as" access="read"/>
    </interface></node>"""
    peer.conn.register_object("/StatusNotifierWatcher", Gio.DBusNodeInfo.new_for_xml(xml).interfaces[0],
                              lambda *args: args[-1].return_value(None), lambda *_: V("as", services), None)
    assert peer.call(DBUS, BUS_PATH, DBUS, "RequestName", "(su)", (WATCHER, 0)) == (2,)


def signals(peer, sender, path, interface, member, arg=None):
    received = queue.Queue()
    peer.conn.signal_subscribe(sender, interface, member, path, arg, Gio.DBusSignalFlags.NONE,
                               lambda _c, _s, _p, _i, _m, args: received.put(args.unpack()))
    return received


def exercise_tray(binary, monitor, runtime, output, mapped_layers, wait, reload_tray):
    output("gdbus", "wait", "--session", "--timeout=10", WATCHER)
    address = os.environ["DBUS_SESSION_BUS_ADDRESS"]
    assert address.startswith("unix:path=") and (runtime / "pointer").is_file()
    icon_path = runtime / "fixture-icon.png"
    Image.new("RGB", (16, 16), MENU_COLOR).save(icon_path)
    icons = runtime / "icons"
    apps = icons / "24x24" / "apps"
    apps.mkdir(parents=True)
    (icons / "index.theme").write_text(
        "[Icon Theme]\nDirectories=24x24/apps\n[24x24/apps]\nSize=24\n")

    def write_svg(path, rgb):
        color = "#%02x%02x%02x" % rgb
        path.write_text(
            f'<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20">'
            f'<rect width="20" height="20" fill="{color}"/></svg>')

    attention_svg = apps / "attention-art.svg"
    write_svg(attention_svg, ATTENTION)
    (apps / "fixture-attention.svg").symlink_to(attention_svg.name)
    write_svg(apps / "fixture-symbolic.svg", ATTENTION)
    write_svg(runtime / "outside-theme.svg", ATTENTION)
    (apps / "outside-theme.svg").symlink_to("../../../outside-theme.svg")
    expected_menu_color = MENU_COLOR
    loop = GLib.MainLoop()
    thread = threading.Thread(target=loop.run, daemon=True)
    thread.start()
    events = queue.Queue()
    peer = Peer(address, icon_path, events)
    try:
        connector = monitor["name"]
        wait("mapped tray host", lambda: connector in dict(mapped_layers("mithshell-island")), seconds=25)
        output(binary, "open", "--monitor", connector)
        box = wait("expanded island", lambda: next(
            (b for name, b in mapped_layers("mithshell-island") if name == connector and b["h"] > 100), None))
        x, y, w, h = (box[k] for k in ("x", "y", "w", "h"))

        def pointer(point, action):
            output(runtime / "pointer", *(str(i) for i in
                   (*point, monitor["width"], monitor["height"])), action)

        def window():
            return json.loads(output(binary, "status", "--json"))["data"]["windows"][connector]

        def capture(region=None):
            raw = output("grim", "-s", "1", "-g", region or f"{x},{y} {w}x{h}", "-t", "ppm", "-")
            return Image.open(io.BytesIO(raw)).convert("RGB")

        def centers(normal_color=NORMAL):
            channels = capture().split()
            points = []
            colors = (expected_menu_color,) if normal_color is None else (normal_color, expected_menu_color)
            for color in colors:
                # Find the two *rendered* icons rather than guessing their layout.
                mask = channels[0].point(lambda c: 255 if abs(c - color[0]) <= 1 else 0)
                for band, target in zip(channels[1:], color[1:]):
                    mask = Image.composite(mask, Image.new("L", mask.size), band.point(
                        lambda c: 255 if abs(c - target) <= 1 else 0))
                rect = mask.getbbox()
                if not rect or rect[3] - rect[1] < 14:
                    return None
                # Prefer the dashboard copy if the header also shows this icon.
                row = rect[3] - 2
                left, _, right, _ = mask.crop((0, row, w, row + 1)).getbbox()
                points.append((x + (left + right) // 2, y + max(rect[1], row - 6)))
            return points

        def expect(path, method, *args):
            try:
                actual = events.get(timeout=5)
            except queue.Empty:
                raise AssertionError(f"no {path} {method}{args} received") from None
            assert actual == (path, method, args), (actual, (path, method, args))

        def layout(id_):
            expect("/Menu", "AboutToShow", id_)
            expect("/Menu", "GetLayout", id_, -1, [])

        # During initial layer configuration the compositor may still hit-test
        # the old pill. Re-enter at a new point until the tray is actually painted.
        scroll_step = 0

        def reveal():
            nonlocal scroll_step
            points = centers()
            if not points:
                pointer((x + 3 * w // 4 + scroll_step % 2, y + h - 40), "wheel-down")
                scroll_step += 1
            return points

        normal, menu = wait("size-selected ARGB fallback and path PNG", reveal, seconds=15)
        for action, method, args in [
            ("left", "Activate", (0, 0)), ("middle", "SecondaryActivate", (0, 0)),
            ("right", "ContextMenu", (0, 0)), ("wheel-down", "Scroll", (10, "vertical")),
            ("wheel-right", "Scroll", (10, "horizontal")),
        ]:
            pointer(normal, action)
            expect(ITEM, method, *args)
        for keys, method, args in [
            (["-k", "Return"], "Activate", (0, 0)),
            (["-M", "shift", "-k", "Return"], "SecondaryActivate", (0, 0)),
            (["-M", "shift", "-k", "F10"], "ContextMenu", (0, 0)),
            (["-k", "Up"], "Scroll", (-10, "vertical")),
            (["-k", "Left"], "Scroll", (-10, "horizontal")),
        ]:
            output("wtype", *keys)
            expect(ITEM, method, *args)

        peer.set_status("NeedsAttention")
        wait("named attention SVG from the item's IconThemePath", lambda: centers(ATTENTION))
        Image.new("RGB", (16, 16), UPDATED_MENU).save(icon_path)
        write_svg(attention_svg, UPDATED_ATTENTION)
        peer.conn.emit_signal(None, ITEM, SNI, "NewAttentionIcon", None)
        wait("same-path attention SVG repainted, unsignaled PNG retained", lambda: centers(UPDATED_ATTENTION))
        expected_menu_color = UPDATED_MENU
        peer.conn.emit_signal(None, "/MenuItem", SNI, "NewIcon", None)
        attention, _ = wait("same-path normal PNG repainted", lambda: centers(UPDATED_ATTENTION))
        theme = json.loads(output(binary, "theme", "current", "--json"))["data"]
        symbolic_color = tuple(bytes.fromhex(theme["on_surface"].removeprefix("#")))

        def symbolic_painted():
            px, py = attention
            section = capture().crop((px-x-4, py-y-4, px-x+4, py-y+4))
            return sum(max(abs(c - t) for c, t in zip(pixel, symbolic_color)) <= 1
                       for pixel in section.getdata()) >= 32

        assert not symbolic_painted(), "existing untinted artwork must differ from the symbolic icon"
        peer.attention_name = "fixture-symbolic"
        peer.conn.emit_signal(None, ITEM, SNI, "NewAttentionIcon", None)
        wait("indexed symbolic icon painted in the shell tint", symbolic_painted)
        peer.attention_name = "outside-theme"
        peer.conn.emit_signal(None, ITEM, SNI, "NewAttentionIcon", None)
        wait("normal pixmap after rejecting an icon outside IconThemePath", centers)
        peer.set_status("Active")
        normal, menu = wait("normal icon restored", centers)

        # Disabled is the first visible row. Its click must neither dispatch nor
        # dismiss. More is the second visible row; its children are lazy.
        def open_menu(action):
            mx, my = menu
            region = f"{mx+3},{my+42} 120x32"
            wait("previous menu unmapped", lambda: not mapped_layers("mithshell-tray-menu"))
            before = capture(region)

            def difference():
                return ImageChops.difference(capture(region), before)

            pointer(menu, action)
            layout(0)
            wait("painted menu rows", lambda: sum(difference().convert("L").histogram()[15:]) > 50)
            return lambda: not difference().getbbox()

        def activate_checked():
            # Keyboard focus starts on More (hidden and disabled rows are skipped).
            output("wtype", "-k", "Down", "-k", "Return")
            expect("/Menu", "GetLayout", 9, 0, [])
            expect("/Menu", "Event", 9, "clicked", "", 0)

        mx, my = menu
        open_menu("left")
        pointer((mx + 40, my + 28), "left")
        pointer((mx + 40, my + 56), "left")
        layout(7)
        pointer((mx + 40, my + 56), "left")
        expect("/Menu", "GetLayout", 42, 0, [])
        expect("/Menu", "Event", 42, "clicked", "", 0)

        open_menu("right")
        activate_checked()

        closed = open_menu("right")
        peer.checked_enabled = False
        output("wtype", "-k", "Down", "-k", "Return")
        expect("/Menu", "GetLayout", 9, 0, [])
        wait("stale row activation dismissed", closed)

        closed = open_menu("right")
        pointer((x + w + 30, y + h + 30), "left")
        wait("outside press dismissed grabbed popup", closed)

        # Drop the owner while an old layout is in flight and immediately reuse
        # its well-known name. Only an explicit fresh click may reach the new peer.
        peer.hold = True
        pointer(menu, "right")
        layout(0)
        peer.close()
        wait("old icons removed", lambda: not centers())
        peer = Peer(address, icon_path, events)
        normal, menu = wait("replacement icons", reveal)
        pointer(normal, "left")
        expect(ITEM, "Activate", 0, 0)
        assert events.empty()

        # Keep A (including its DBusMenu object) connected. Its separate watcher
        # name stays put when B takes just the advertised well-known SNI name.
        advertised = [SERVICE, SERVICE + "/MenuItem"]
        queue_external_watcher(peer, advertised)
        reload_tray(False)
        wait("external watcher acquired", lambda: peer.call(
            DBUS, BUS_PATH, DBUS, "GetNameOwner", "(s)", (WATCHER,)) == (peer.conn.get_unique_name(),))
        reload_tray(True)
        output(binary, "open", "--monitor", connector)
        normal, menu = wait("external watcher's registered buttons", reveal)

        # Updating the dashboard's inhibition control must leave this menu anchored.
        open_menu("right")
        output(binary, "inhibit")
        activate_checked()
        output(binary, "inhibit")
        wait("dashboard menu closed after activation", lambda: not window()["tray_menu_open"])
        normal, menu = wait("dashboard buttons restored", reveal)

        open_menu("right")
        notices = "org.freedesktop.Notifications"
        path = "/org/freedesktop/Notifications"
        closes = signals(peer, notices, path, notices, "NotificationClosed")
        notice, = peer.call(notices, path, notices, "Notify", "(susssasa{sv}i)",
                            ("Tray fixture", 0, "", "Replaces dashboard", "", [], {"transient": V("b", True)}, 0))
        def notification_pill():
            state = window()
            if state["view"] == "notification" and (state["width"], state["height"]) == (280, 36):
                return next(((p["x"] + p["w"] // 2, p["y"] + state["y"] + state["height"] // 2)
                             for name, p in mapped_layers("mithshell-island") if name == connector
                             and (p["w"], p["h"]) == (state["surface_width"], state["surface_height"])), None)
        pill = wait("notification replaces dashboard on its layer", notification_pill)
        menu_survived = window()["tray_menu_open"]
        output("wtype", "-k", "Right")  # Would enter the retired menu's More submenu.
        pointer(pill, "left")
        assert events.empty(), f"retired DBusMenu received input over the pill: {events.get_nowait()}"
        assert not menu_survived and closes.get(timeout=3) == (notice, 2), "pill did not own the first click"
        wait("dashboard restored after pill click", lambda: window()["view"] == "dashboard")
        normal, menu = wait("restored dashboard buttons painted", reveal)
        open_menu("right")
        activate_checked()

        open_menu("right")
        peer.hold = True
        output("wtype", "-k", "Down", "-k", "Return")
        expect("/Menu", "GetLayout", 9, 0, [])
        reply, row = wait("A's pending row validation", lambda: peer.held)

        changes = signals(peer, DBUS, BUS_PATH, DBUS, "NameOwnerChanged", SERVICE)
        a = peer.conn.get_unique_name()
        assert peer.call(DBUS, BUS_PATH, DBUS, "GetNameOwner", "(s)", (SERVICE,)) == (a,)
        old_events = events
        events = queue.Queue()
        with closing(Peer(address, icon_path, events, replace=True, status="NeedsAttention")) as replacement:
            b = replacement.conn.get_unique_name()
            assert changes.get(timeout=3) == (SERVICE, a, b)

            wait("old owner's grabbed menu dismissed", lambda: not window()["tray_menu_open"])
            reply.return_value(row)  # A still answers that its old row is valid.
            normal, menu = wait("B buttons without re-registration", lambda: centers(UPDATED_ATTENTION))
            pointer(normal, "left")
            expect(ITEM, "Activate", 0, 0)
            open_menu("right")
            activate_checked()
            assert old_events.empty(), "late row validation activated A"

            # The return transfer keeps just the menu. Act on A to prove discovery
            # has finished before checking that the withdrawn button stays gone.
            advertised.remove(SERVICE)
            peer.hold = False
            assert peer.call(DBUS, BUS_PATH, DBUS, "RequestName", "(su)",
                             (SERVICE, Gio.BusNameOwnerFlags.REPLACE)) == (1,)
            assert changes.get(timeout=3) == (SERVICE, b, a)
            menu, = wait("one advertised button", lambda: window()["tray_item_count"] == 1 and centers(None))
            events = old_events
            open_menu("right")
            activate_checked()
            assert window()["tray_item_count"] == 1 and events.empty() and replacement.events.empty()
        print("PASS: path, pixmap, indexed named/symbolic icons, theme confinement, same-path updates, normal fallback, "
              "pointer and keyboard activation/context/scroll, native nested menus, disabled/hidden/stale rows, "
              "outside dismissal, dashboard-to-pill input, owner loss and direct external handoff.")
    finally:
        peer.close()
        loop.quit()
        thread.join(timeout=2)

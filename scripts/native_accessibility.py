"""Private client for check-native-accessibility.py. Never discover a desktop bus."""
from contextlib import contextmanager
from dataclasses import dataclass
import base64
import json
import os
from pathlib import Path
import re
import select
import socket
import struct
import subprocess
import time

from dbus import Boolean, DBusException, Double
from dbus.bus import BusConnection
import gi

gi.require_version("Atspi", "2.0")
from gi.repository.Atspi import CoordType, Role, StateType  # enums only; no desktop discovery
from fixtures.wayland_ime import InputMethod


ROOT = "/org/a11y/atspi/accessible/root"
SPI = "org.a11y.atspi."
REGISTRY = SPI + "Registry"
DBUS = "org.freedesktop.DBus"
PROPS = DBUS + ".Properties"
DETACH = "Open as regular window"


def guard(condition, message):
    if not condition:
        raise RuntimeError(message)


def wait(label, probe, timeout=5):
    limit = time.monotonic() + timeout
    while time.monotonic() < limit:
        if value := probe():
            return value
        time.sleep(.05)
    raise AssertionError("timed out: " + label)


@contextmanager
def running(*command, **options):
    with subprocess.Popen(command, **options) as proc:
        try:
            yield proc
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()


def credentials(sock):
    pid, uid, _ = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    guard(uid == os.geteuid(), "unexpected socket UID")
    return pid


def peer(path, runtime=Path("/fixture")):
    guard(path.resolve(strict=True).is_relative_to(runtime), "socket outside private runtime")
    with socket.socket(socket.AF_UNIX) as sock:
        sock.connect(str(path))
        return credentials(sock)


def call(bus, owner, path, interface, method, sig="", *args):
    return bus.call_blocking(owner, path, interface, method, sig, args, timeout=3)


def owned(bus, name, pid):
    owner = str(name if name.startswith(":") else bus.get_name_owner(name))
    actual = call(bus, DBUS, "/org/freedesktop/DBus", DBUS, "GetConnectionUnixProcessID", "s", owner)
    guard((actual, bus.get_unix_user(owner)) == (pid, os.geteuid()), f"unexpected owner of {name}")
    return owner


def connect_bus(address, pid):
    bus = BusConnection(address)
    with socket.fromfd(bus.get_unix_fd(), socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        guard(credentials(sock) == pid, "authenticated D-Bus connection changed peer")
    guard(set(bus.list_activatable_names()) <= {DBUS}, "private bus permits service activation")
    return bus


@contextmanager
def private_registry():
    path = Path("/fixture/session.sock")
    address = "unix:path=" + str(path)
    with running("dbus-daemon", "--nofork", "--config-file=/bus.conf", "--address=" + address) as sessiond:
        wait("session bus socket", path.is_socket)
        guard(peer(path) == sessiond.pid, "wrong session bus")
        os.environ["DBUS_SESSION_BUS_ADDRESS"] = address
        with registry_on_session(path.parent, address, sessiond.pid, os.environ) as registry:
            yield registry
    print("PASS private session bus, IsEnabled, AT-SPI child bus, registry embed/unembed and shutdown", flush=True)


@contextmanager
def registry_on_session(runtime, address, session_pid, env, sandbox=()):
    session = connect_bus(address, session_pid)
    try:
        with running(*sandbox, "/usr/lib/at-spi-bus-launcher", "--launch-immediately", env=env) as launcher:
            wait("org.a11y.Bus", lambda: session.name_has_owner("org.a11y.Bus"))
            service = str(session.get_name_owner("org.a11y.Bus"))
            launcher_pid = int(call(session, DBUS, "/org/freedesktop/DBus", DBUS,
                                    "GetConnectionUnixProcessID", "s", service))
            guard(launcher_pid == launcher.pid or (bool(sandbox) and
                  f"PPid:\t{launcher.pid}" in Path(f"/proc/{launcher_pid}/status").read_text().splitlines()),
                  "unexpected AT-SPI launcher")
            owned(session, service, launcher_pid)
            addr = str(call(session, service, "/org/a11y/bus", "org.a11y.Bus", "GetAddress"))
            match = re.fullmatch(rf"unix:path=({re.escape(str(runtime))}/at-spi/[\w.-]+)"
                                 r"(?:,guid=[0-9a-f]{32})?", addr)
            guard(match, f"refusing AT-SPI address {addr!r}")
            spi_path = Path(match[1])
            spi_pid = peer(spi_path, runtime)
            guard(Path(f"/proc/{spi_pid}/exe").resolve().name == "dbus-daemon" and re.search(
                rf"^PPid:\s+{launcher_pid}$", Path(f"/proc/{spi_pid}/status").read_text(), re.M),
                "AT-SPI bus is not the launcher's private child")
            bus = connect_bus(addr, spi_pid)
            guard(not bus.name_has_owner(REGISTRY), "registry already owned")
            with running("/usr/lib/at-spi2-registryd", env=dict(env, AT_SPI_BUS_ADDRESS=addr)) as registry:
                wait("registry ownership", lambda: bus.name_has_owner(REGISTRY))
                owner = owned(bus, REGISTRY, registry.pid)
                def children():
                    return call(bus, owner, ROOT, SPI + "Accessible", "GetChildren")

                guard(not children(), "foreign application in private registry")
                status = (session, service, "/org/a11y/bus", PROPS)
                call(*status, "Set", "ssv", "org.a11y.Status", "IsEnabled", Boolean(True))
                guard(call(*status, "Get", "ss", "org.a11y.Status", "IsEnabled"), "AT-SPI bridge disabled")
                try:
                    yield bus, children
                finally:
                    wait("application unembedded after exit", lambda: not children())
            wait("registry name released", lambda: not bus.name_has_owner(REGISTRY))
            bus.close()
        wait("AT-SPI dbus-daemon exited", lambda: not Path(f"/proc/{spi_pid}").exists())
        wait("AT-SPI launcher name released", lambda: not session.name_has_owner("org.a11y.Bus"))
    finally:
        session.close()


def output(*command):
    return subprocess.check_output(command, text=True, timeout=5)


def ipc(pid, command, monitor=None):
    fields = {"command": command}
    if monitor:
        fields["monitor"] = {"named": monitor}
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(3)
        sock.connect("/fixture/shell.sock")
        guard(credentials(sock) == pid, "wrong shell IPC peer")
        sock.sendall(json.dumps({"version": 1, "command": fields}).encode() + b"\n")
        with sock.makefile("rb") as stream:
            reply = json.loads(stream.readline(1024 * 1024))
    guard(reply["ok"], f"{command}: {reply['message']}")
    return reply.get("data")


@dataclass
class Node:
    path: str
    name: str
    role: int
    states: int
    children: list

    def walk(self):
        yield self
        for child in self.children:
            yield from child.walk()

    def has(self, state):
        return bool(self.states & (1 << state))


class Tree:
    def __init__(self, bus, owner):
        self.bus, self.owner = bus, owner

    def call(self, path, interface, method, sig="", *args):
        return call(self.bus, self.owner, path, SPI + interface, method, sig, *args)

    def read(self, path=ROOT):
        name = call(self.bus, self.owner, path, PROPS, "Get", "ss", SPI + "Accessible", "Name")
        role = self.call(path, "Accessible", "GetRole")
        words = self.call(path, "Accessible", "GetState")
        refs = self.call(path, "Accessible", "GetChildren")
        guard(all(owner == self.owner for owner, _ in refs), "foreign child in shell tree")
        return Node(path, name, role, sum(int(w) << (32 * i) for i, w in enumerate(words)),
                    [self.read(child) for _, child in refs])

    def find(self, label, predicate, root=ROOT):
        def probe():
            try:
                return next((n for n in self.read(root).walk() if predicate(n)), None)
            except DBusException as exc:
                # A result or old overlay may be removed mid-traversal.
                if exc.get_dbus_name() not in (DBUS + ".Error.UnknownObject", DBUS + ".Error.UnknownInterface"):
                    raise
        return wait(label, probe, timeout=2)

    def activation(self, node):
        actions = self.call(node.path, "Action", "GetActions")
        for index, (name, _, _) in enumerate(actions):
            if name.casefold() in ("click", "activate", "press"):
                return index
        raise AssertionError(f"no activation offered for {node.name!r}: {actions}")

    def activate(self, node):
        assert node.has(StateType.SHOWING) and node.has(StateType.SENSITIVE), f"inactive control: {node.name!r}"
        assert self.call(node.path, "Action", "DoAction", "i", self.activation(node)), f"{node.name!r} refused activation"


class Wire:
    """Acknowledge every query in order, including superseded keystrokes."""
    def __init__(self, sock):
        self.socket = sock
        self.buffer = b""
        self.queries = []

    def send(self, **message):
        self.socket.sendall(json.dumps(message).encode() + b"\n")

    def expect(self, kind, **fields):
        deadline = time.monotonic() + 3
        last = None
        while time.monotonic() < deadline:
            if b"\n" not in self.buffer:
                guard(len(self.buffer) <= 65536, "oversized TarraGon frame")
                if not select.select([self.socket], [], [], max(0, deadline - time.monotonic()))[0]:
                    break
                chunk = self.socket.recv(65536)
                guard(chunk, "TarraGon disconnected")
                self.buffer += chunk
                continue
            line, self.buffer = self.buffer.split(b"\n", 1)
            guard(len(line) <= 65536, "oversized TarraGon frame")
            message = json.loads(line)
            if message["type"] == "query":
                self.queries.append(message["text"])
                message["query_id"] = f"private-{len(self.queries)}"
                self.send(type="ack", query_id=message["query_id"])
            if message["type"] == kind:
                last = message
                if all(message.get(k) == v for k, v in fields.items()):
                    return message
                if kind == "select" or (kind == "query" and message["text"] == fields.get("text")):
                    raise AssertionError(f"wrong scoped {kind}: expected {fields}, got {message}")
            elif message["type"] not in ("end", "query"):
                raise AssertionError(f"unexpected request {message}")
        raise AssertionError(f"expected {kind} {fields}; last {kind}: {last}")

    def results(self, query, rows):
        payload = dict(query_id=query["query_id"], input=query["text"], list=rows)
        self.send(type="update", query_id=query["query_id"],
                  payload=base64.b64encode(json.dumps(payload).encode()).decode())

    def complete_selection(self, query, action, offer):
        selected = self.expect("select", query_id=query["query_id"], plugin="shelf", context="shelf:42",
                               result_id="item", action=action, offer_id=offer)
        self.send(type="ok", request_id=selected["request_id"], action_id=offer)
        self.send(type="select_response", action_id=offer, success=True, message="Done")


def check_audio(tree, daemon, monitor, layer, check):
    audio = Path("/fixture/test-audio")
    state, log = audio / "state", audio / "mutations"
    wait("synthetic sink listener", (audio / "subscribed").exists)
    guard(state.read_text() == "25 0\n" and not log.exists(), "wrong test sink")
    guard(not layer() and not json.loads(output("hyprctl", "-j", "clients")), "unexpected initial Wayland target")
    ipc(daemon.pid, "open", monitor["name"])

    def volume_slider():
        sliders = [n for n in tree.read().walk() if n.role == Role.SLIDER
                   and n.has(StateType.SENSITIVE) and n.has(StateType.SHOWING)]
        # This fixture has one sink and no backlight. GTK's scale is unnamed.
        guard(len(sliders) <= 1, "ambiguous dashboard slider; refusing input")
        return next(iter(sliders), None)

    with check("AT-SPI volume increment mutates only the synthetic sink"):
        slider = wait("live volume slider", volume_slider)
        args = (tree.bus, tree.owner, slider.path, PROPS)
        values = call(*args, "GetAll", "s", SPI + "Value")
        bounds = (values["MinimumValue"], values["CurrentValue"], values["MaximumValue"])
        assert bounds == (0, 25, 100), f"unexpected slider range/value: {bounds}"
        call(*args, "Set", "ssv", SPI + "Value", "CurrentValue", Double(26))
        wait("AT-SPI +1 reaches the sink", lambda: state.read_text() == "26 0\n", 2)
        assert log.read_text().splitlines() == ["set-mute 0", "set-volume 26%"]
        wait("AT-SPI slider reads back 26", lambda: call(*args, "Get", "ss", SPI + "Value", "CurrentValue") == 26)
    with check("Tab to the volume slider and increment by keyboard"):
        slider = wait("visible volume slider", volume_slider)
        guard(not layer() and not json.loads(output("hyprctl", "-j", "clients")), "unexpected dashboard input target")
        stops = sum(n.has(StateType.FOCUSABLE) for n in tree.read().walk())
        for _ in range(stops + 1):
            if tree.read(slider.path).has(StateType.FOCUSED):
                break
            output("wtype", "-k", "Tab")
        else:
            raise AssertionError("Tab did not reach the volume slider")
        before = int(state.read_text().split()[0])
        output("wtype", "-k", "Right")
        wait("focused Right increases synthetic volume", lambda: state.read_text() == f"{before + 1} 0\n", 2)
    with check("AT-SPI named mute activation reaches the synthetic sink"):
        control = tree.find("mute control", lambda n: n.role in (Role.BUTTON, Role.TOGGLE_BUTTON)
                            and n.has(StateType.SENSITIVE) and n.name.casefold() in ("mute", "mute audio", "volume high"))
        before = state.read_text().split()[0]
        previous = log.read_text().splitlines() if log.exists() else []
        tree.activate(control)
        wait("AT-SPI mute reaches the sink", lambda: state.read_text() == f"{before} 1\n")
        assert log.read_text().splitlines() == [*previous, "set-mute toggle"]
    ipc(daemon.pid, "close", monitor["name"])


def exercise(tree, wire, monitor, daemon, ime):
    failures = []
    detached = False
    host = ROOT

    @contextmanager
    def check(label):
        try:
            yield
        except (AssertionError, DBusException) as exc:
            if isinstance(exc, DBusException) and exc.get_dbus_name() not in (
                    DBUS + ".Error.NotSupported", DBUS + ".Error.UnknownMethod", DBUS + ".Error.PropertyReadOnly"):
                raise
            failures.append(label)
            print(f"FAIL {label}: {exc}", flush=True)
        else:
            print("PASS", label, flush=True)

    def layer():
        levels = json.loads(output("hyprctl", "-j", "layers"))[monitor["name"]]["levels"]
        all_layers = [item for level in levels.values() for item in level]
        guard(all(item["pid"] == daemon.pid for item in all_layers), "unexpected layer owner")
        return next((item for item in all_layers if item["namespace"] == "mithshell-search"
                     and item.get("mapped", True) and item.get("alpha", 1) > 0), None)

    def regular():
        client = json.loads(output("hyprctl", "-j", "activewindow"))
        return (not layer() and client.get("pid") == daemon.pid and client.get("mapped")
                and not client["xwayland"] and client.get("title") == "Mithshell Launcher")

    def launcher_host():
        windows = [w for w in tree.read().children if w.has(StateType.ACTIVE)
                   and any(n.has(StateType.EDITABLE) for n in w.walk())]
        if detached and len(windows) > 1:
            # A stale overlay must not satisfy a check on the focused toplevel.
            title = json.loads(output("hyprctl", "-j", "activewindow")).get("title")
            windows = [w for w in windows if w.name == title]
        if len(windows) == 1:
            return windows[0].path

    def keys(*args):
        clients = json.loads(output("hyprctl", "-j", "clients"))
        guard(daemon.poll() is None and all(c["pid"] == daemon.pid for c in clients)
              and (regular() if detached else layer() and not clients), "keyboard target is not the private launcher")
        output("wtype", *args)

    def focused_entry():
        return tree.find("focused editable query", lambda n: n.has(StateType.EDITABLE) and n.has(StateType.FOCUSED), host)

    def button():
        return tree.find("named detach control", lambda n: n.name == DETACH and n.has(StateType.SHOWING), host)

    def replace(text):
        focused_entry()
        keys("-M", "ctrl", "-k", "a", "-m", "ctrl", "--", text)
        return wire.expect("query", text=text, plugin=None, context=None)

    def select_row(label):
        # Both an option named directly and a list row with a readable child
        # identify a result. A separate preview label must not satisfy this.
        return tree.find(f"selected row {label!r}", lambda n: n.has(StateType.SELECTED)
                         and any(child.name == label for child in n.walk()), host)

    def hidden():
        root = tree.read()
        return root.children and not any((n.has(StateType.FOCUSED) or n.has(StateType.SHOWING))
                                         and (n.has(StateType.EDITABLE) or n.name in (DETACH, "Scoped item"))
                                         for n in root.walk())

    check_audio(tree, daemon, monitor, layer, check)

    with check("dashboard tabs are exposed only while visible"):
        def tabs():
            try:
                return {node.name for node in tree.read().walk()
                        if node.name in ("Dashboard", "Weather")
                        and (node.has(StateType.SHOWING) or node.has(StateType.FOCUSABLE))}
            except DBusException as exc:
                if exc.get_dbus_name() != DBUS + ".Error.UnknownObject":
                    raise
                # The registry can replace a child while a snapshot is in flight.
                return None

        ipc(daemon.pid, "open", monitor["name"])
        wait("visible dashboard tabs", lambda: tabs() == {"Dashboard", "Weather"})
        ipc(daemon.pid, "close", monitor["name"])
        w, h = monitor["width"], monitor["height"]
        output("/fixture/pointer", str(w // 2), "22", str(w), str(h), "move-only")
        def peek():
            window = ipc(daemon.pid, "status")["windows"][monitor["name"]]
            return window if window["view"] == "compact" and window["height"] > 100 else None
        wait("settled hardware peek", peek)
        snapshot, = wait("complete peek tree", lambda: (visible,) if (visible := tabs()) is not None else None)
        assert snapshot == set(), f"hidden dashboard tab snapshot: {snapshot}"
        output("/fixture/pointer", "10", str(h // 2), str(w), str(h), "move-only")

    def shown():
        nonlocal host
        assert hidden(), "closed search still exposes launcher controls"
        ipc(daemon.pid, "search", monitor["name"])
        wait("owned launcher layer", layer)
        host = wait("active accessible launcher", launcher_host)
        entry, control = focused_entry(), button()
        assert entry.role in (Role.ENTRY, Role.TEXT, Role.COMBO_BOX), "not an editable role"
        placeholder = tree.call(entry.path, "Accessible", "GetAttributes").get("placeholder-text", "")
        assert "search" in (entry.name + " " + placeholder).lower(), "no identifying search label or hint"
        assert control.role in (Role.BUTTON, Role.TOGGLE_BUTTON)
        tree.activation(control)

    shown()
    print("PASS hidden launcher → focused, identifiable search and named activation control", flush=True)

    with check("forward and reverse Tab traversal"):
        entry = focused_entry()
        keys("-k", "Tab")
        try:
            tree.find("Tab leaves entry for another control", lambda n: n.has(StateType.FOCUSED)
                      and n.path != entry.path and n.name, host)
        finally:
            keys("-M", "shift", "-k", "ISO_Left_Tab")
        focused_entry()

    with check("Wayland IME preedit and commit dispatch only committed text"):
        focused_entry()
        guard(layer() and not json.loads(output("hyprctl", "-j", "clients")), "unexpected IME target")
        start = len(wire.queries)
        ime.text("かん", preedit=True)
        time.sleep(.2)  # Hold preedit on the empty root beyond the search debounce.
        ime.text("漢")
        wire.expect("query", text="漢")
        assert wire.queries[start:] == ["漢"], f"preedit leaked into queries: {wire.queries[start:]}"

    sample = "A🙂e\u0301Z"

    def mark_grapheme():
        keys("-k", "End", "-k", "Left", "-M", "shift", "-k", "Left")

    with check("AT-SPI read/write text and selection across emoji and combining mark"):
        entry = focused_entry()
        interfaces = tree.call(entry.path, "Accessible", "GetInterfaces")
        assert SPI + "Text" in interfaces, "focused editor does not export AT-SPI Text"
        assert SPI + "EditableText" in interfaces, "focused editor does not export AT-SPI EditableText"
        assert tree.call(entry.path, "EditableText", "SetTextContents", "s", sample)
        wire.expect("query", text=sample)
        mark_grapheme()
        assert tree.call(entry.path, "Text", "GetText", "ii", 0, -1) == sample
        wait("keyboard selection published to AT-SPI", lambda: tree.call(entry.path, "Text", "GetNSelections") == 1)
        bounds = tuple(tree.call(entry.path, "Text", "GetSelection", "i", 0))
        assert bounds == (2, 4), f"expected code-point offsets (2, 4), got {bounds}"
        for start, end in [(1, 2), (2, 4)]:
            assert tree.call(entry.path, "Text", "SetSelection", "iii", 0, start, end)
            wait("AT-SPI selection change published",
                 lambda: tuple(tree.call(entry.path, "Text", "GetSelection", "i", 0)) == (start, end))

    with check("replace one whole grapheme with a UTF-8 key"):
        replace(sample)
        mark_grapheme()
        keys("--", "漢")
        wire.expect("query", text="A🙂漢Z")

    def open_shelf():
        root = replace("gate")
        branch = dict(name="Browse", type="open", destination=dict(plugin="shelf", context="shelf:42", text="child"))
        wire.results(root, [dict(id="other", plugin="shelf", label="Other shelf", actions=[]),
                            dict(id="branch", plugin="shelf", label="Open shelf", actions=[branch])])
        select_row("Other shelf")
        keys("-k", "Down")
        select_row("Open shelf")
        keys("-k", "Return")
        child = wire.expect("query", text="child", plugin="shelf", context="shelf:42")
        wire.results(child, [dict(id="item", plugin="shelf", label="Scoped item",
                                  actions=[dict(name="Choose", offer_id="offer:42", type="keep_open"),
                                           dict(name="Pin here", secondary=True, offer_id="pin:42")])])
        select_row("Scoped item")
        return root, child

    root, child = open_shelf()
    print("PASS Down/Enter select the named second result and open its exact scope", flush=True)

    control = button()
    x, y, w, h = tree.call(control.path, "Component", "GetExtents", "u", CoordType.WINDOW)
    overlay = layer()
    guard(0 <= x < x + w <= overlay["w"] and 0 <= y < y + h <= overlay["h"], "detach bounds outside private layer")
    point = (overlay["x"] + x + w // 2, overlay["y"] + y + h // 2)

    with check("AT-SPI activation of the named detach control"):
        tree.activate(control)
        wait("accessible activation detaches the native launcher", regular, timeout=2)
    if not regular():
        # Keep the failed AT-SPI check; test the independent shortcut as well.
        keys("-M", "ctrl", "-M", "shift", "-k", "o")
        wait("keyboard shortcut detaches launcher", regular)
    detached = True
    host = wait("accessible host of focused detached window", launcher_host)
    focused_entry()
    select_row("Scoped item")

    def only_regular_controls():
        nodes = list(tree.read().walk())
        return (not any(n.name == DETACH and n.has(StateType.SHOWING) for n in nodes)
                 and sum(n.has(StateType.EDITABLE) and n.has(StateType.FOCUSED) for n in nodes) == 1)

    with check("only the regular window exposes focused launcher controls"):
        wait("old detach button and duplicate editor focus disappear", only_regular_controls, 2)
    keys("-k", "Return")
    wire.complete_selection(child, "Choose", "offer:42")
    keys("-k", "Escape")
    select_row("Open shelf")
    focused_entry()
    wire.expect("end", query_id=child["query_id"])
    keys("-k", "Escape")
    wait("Escape closes detached root", lambda: not json.loads(output("hyprctl", "-j", "clients")))
    wire.expect("end", query_id=root["query_id"])
    with check("closed launcher drops its accessible controls"):
        wait("hidden fields removed", hidden, 2)
    print("PASS detached focus and exact scoped selection; Escape restores parent then closes root", flush=True)

    with Path("click.log").open("w") as log, running("stdbuf", "-oL", "wev", "-f", "wl_pointer:button",
                                                    stdout=log) as receiver:
        client = wait("underlying private pointer receiver", lambda: next((c for c in json.loads(
            output("hyprctl", "-j", "clients")) if c["pid"] == receiver.pid and c["mapped"]), None))
        active = json.loads(output("hyprctl", "-j", "activewindow"))
        guard(active.get("pid") == receiver.pid and not layer()
              and all(a <= p < a + s for a, p, s in zip(client["at"], point, client["size"])),
              "hidden detach point is not over the private receiver")
        output("/fixture/pointer", *(str(n) for n in (*point, monitor["width"], monitor["height"])))
        wait("click through old detach control", lambda: re.findall(
            r"button: 272 .*?state: \d \((pressed|released)\)", Path("click.log").read_text()) == ["pressed", "released"])
    print("PASS click at the former control delivered to underlying native client", flush=True)
    # Start with a fresh host; an alternatives popup has its own keyboard grab.
    detached = False
    shown()
    _, child = open_shelf()

    with check("Shift+Enter and AT activation target the secondary scoped offer"):
        keys("-M", "shift", "-k", "Return")
        offer = tree.find("named scoped secondary offer", lambda n: n.role in (Role.BUTTON, Role.MENU_ITEM)
                          and any(c.name == "Pin here" for c in n.walk()), host)
        tree.activate(offer)
        wire.complete_selection(child, "Pin here", "pin:42")
        wait("successful secondary action closes the overlay", lambda: not layer())
    return failures


def main(exercise_checks=exercise, presentation="independent"):
    guard(os.environ.get("XDG_RUNTIME_DIR") == os.environ.get("HOME") == "/fixture"
          and os.environ.get("DBUS_SESSION_BUS_ADDRESS") == os.environ.get("DBUS_SYSTEM_BUS_ADDRESS") == "disabled:"
          and not any(os.environ.get(k) for k in ("DISPLAY", "WAYLAND_SOCKET", "AT_SPI_BUS_ADDRESS")),
          "requires the sandbox in check-native-accessibility.py")
    compositor = int(os.environ["MITHSHELL_NESTED_PID"])
    control, = Path("/fixture/hypr").glob("*/.socket.sock")
    guard(peer(control) == peer(Path("/fixture") / os.environ["WAYLAND_DISPLAY"]) == compositor
          and control.parent.name == os.environ["HYPRLAND_INSTANCE_SIGNATURE"], "wrong private Wayland seat")
    monitor, = json.loads(output("hyprctl", "-j", "monitors"))
    guard((monitor["x"], monitor["y"], monitor["scale"], monitor["transform"]) == (0, 0, 1, 0),
          "unexpected private output coordinates")
    Path("config.toml").write_text(f'[shell]\nmonitors=[{json.dumps(monitor["name"])}]\nscale=1.0\n'
                                   f'[launcher]\npresentation="{presentation}"\n[tray]\nenabled=false\n'
                                   '[notifications]\nenabled=false\n[voice]\nenabled=false\n[media]\nvisualizer=false\n')
    with (private_registry() as (bus, children), socket.socket(socket.AF_UNIX) as server,
          socket.socket(socket.AF_UNIX) as ime_socket):
        ime_socket.settimeout(3)
        ime_socket.connect(str(Path("/fixture") / os.environ["WAYLAND_DISPLAY"]))
        guard(credentials(ime_socket) == compositor, "private IME peer mismatch")
        with ime_socket.makefile("rb") as stream:
            ime = InputMethod(ime_socket, stream)
            failures = run_shell(bus, children, server, monitor, ime, exercise_checks)
    if failures:
        raise SystemExit("Failed: " + "; ".join(failures))


def run_shell(bus, children, server, monitor, ime, exercise_checks):
    server.bind(os.environ["TARRAGON_UI_SOCKET"])
    server.listen(1)
    server.settimeout(12)
    with running("/mithshell", "daemon", "--config", "/fixture/config.toml", "--no-animations",
                 "--test-battery", "51", env=dict(os.environ, PATH="/fixture/test-audio/bin", RUST_LOG="error")) as daemon:
        with server.accept()[0] as conn:
            guard(credentials(conn) == daemon.pid, "wrong TarraGon client")
            wire = Wire(conn)
            wire.expect("status")
            wire.send(type="status")
            apps = wait("shell embedded in private registry", children)
            ((name, root),) = apps
            app = owned(bus, name, daemon.pid)
            guard(root == ROOT, "unexpected shell accessible root")
            wait("private shell output", lambda: monitor["name"] in ipc(daemon.pid, "status")["windows"])
            return exercise_checks(Tree(bus, app), wire, monitor, daemon, ime)


if __name__ == "__main__":
    main()

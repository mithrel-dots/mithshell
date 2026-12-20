#!/usr/bin/env python3
r"""Native GPUI smoke test. From the repository root, with an already-built port:

    python3 scripts/run-outside-dismiss-hyprland.py --private-client \
        python3 scripts/smoke-gpui-shell.py /absolute/path/to/mithshell

Pass --offline-commands before the binary to run the same isolation, reload and
theme transaction checks on either GTK or GPUI, with global services disabled.
Append --tray to exercise native StatusNotifier controls and DBusMenu with a
private fixture (also requires Python GObject introspection for Gio).

In addition to the harness: bubblewrap with user namespaces, grim, Pillow,
wtype, gdbus and a working Wayland Vulkan driver. All captures are in memory.
"""
from contextlib import suppress
import base64
import io
import json
import os
from pathlib import Path
import select
import shutil
import signal
import socket
import struct
import subprocess
import sys
import time

from PIL import Image, ImageChops


ISLAND = "mithshell-island"
SEARCH = "mithshell-search"
TOAST = "mithshell-notifications"
HOTPLUG = "SMOKE-2"


def wait(label, probe, seconds=8, process=None):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if process and process.poll() is not None:
            raise RuntimeError(f"daemon exited while waiting for {label} (exit {process.returncode})")
        if value := probe():
            return value
        time.sleep(.08)
    raise RuntimeError(f"timed out waiting for {label}")


def private_environment(runtime):
    pid = os.environ.get("MITHSHELL_NESTED_PID")
    if not pid or os.environ.get("HOME") != str(runtime) or not runtime.is_absolute():
        sys.exit("requires run-outside-dismiss-hyprland.py --private-client")
    display = (runtime / os.environ["WAYLAND_DISPLAY"]).resolve()
    if display.parent != runtime.resolve() or os.environ.get("WAYLAND_SOCKET"):
        sys.exit("expected a Wayland socket inside the harness runtime")
    control, = wait("private Hyprland control socket", lambda: list(runtime.glob("hypr/*/.socket.sock")))
    for path in (display, control):
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(3)
            sock.connect(str(path))
            peer = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            if peer[:2] != (int(pid), os.geteuid()):
                sys.exit("socket does not belong to the private Hyprland child")

    # Keep the harness's private XDG paths and driver selection; drop host
    # service addresses and proxy exemptions (both NO_PROXY and no_proxy).
    keep = ("PATH", "HOME", "TMPDIR", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_CONFIG_DIRS",
            "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "LD_LIBRARY_PATH",
            "VK_DRIVER_FILES", "VK_ICD_FILENAMES", "LIBGL_ALWAYS_SOFTWARE")
    env = {k: os.environ[k] for k in keep if k in os.environ}
    env.update(WAYLAND_DISPLAY=display.name, HYPRLAND_INSTANCE_SIGNATURE=control.parent.name,
               XDG_SESSION_TYPE="wayland", XDG_DATA_DIRS="/usr/local/share:/usr/share",
               LC_ALL="C.UTF-8", DBUS_SESSION_BUS_ADDRESS="disabled:", DBUS_SYSTEM_BUS_ADDRESS="disabled:",
               PULSE_SERVER=f"unix:{runtime}/no-pulse", PIPEWIRE_RUNTIME_DIR=str(runtime),
               PIPEWIRE_REMOTE=str(runtime / "no-pipewire"), MITHSHELL_SOCKET=str(runtime / "shell.sock"),
               MITHSHELL_TARRAGON_TRANSPORT="unix", TARRAGON_UI_SOCKET=str(runtime / "tarragon.sock"))
    os.environ.clear()
    os.environ.update(env)


def daemon_sandbox(runtime, binary, *, private_tmp=False):
    # Device pollers have no off switch. Hide sensor sysfs, device helpers
    # and external networking; only graphics nodes are needed for native rendering.
    sandbox = ["bwrap", "--die-with-parent", "--unshare-net", "--proc", "/proc", "--dev", "/dev",
               "--tmpfs", "/dev/shm", "--dev-bind-try", "/dev/dri", "/dev/dri"]
    for path in ("/usr", "/lib", "/lib64", "/etc", "/sys", "/run/udev", "/var/cache/fontconfig"):
        sandbox.extend(["--ro-bind-try", path, path])
    # dbus-run-session allocates the smoke bus in /tmp; the parity bus is inside runtime.
    sandbox.extend(["--tmpfs", "/tmp"] if private_tmp else ["--ro-bind", "/tmp", "/tmp"])
    # Rootless namespaces don't map host root's UID. Give the daemon a path
    # with trusted ancestors for its IPC directory; the CLI sees the same inode.
    socket_name = Path(os.environ["MITHSHELL_SOCKET"]).name
    sandbox.extend(["--bind", str(runtime), str(runtime), "--bind", str(runtime), "/fixture",
                    "--ro-bind", binary, "/mithshell", "--setenv", "MITHSHELL_SOCKET", f"/fixture/{socket_name}",
                    "--setenv", "PATH", "/no-helpers"])
    # The shell resolves CSS font families with these two.
    for tool in ("fc-list", "fc-match"):
        sandbox.extend(["--symlink", f"/usr/bin/{tool}", f"/no-helpers/{tool}"])
    for node in Path("/dev").glob("nvidia*"):
        sandbox.extend(["--dev-bind", str(node), str(node)])
    for name in ("backlight", "power_supply", "hwmon", "thermal", "net"):
        path = Path("/sys/class") / name
        if path.is_dir():
            sandbox.extend(["--tmpfs", str(path)])
    return sandbox


def output(*args):
    return subprocess.check_output(args, timeout=7)


def mapped_layers(namespace, levels=("0", "1", "2", "3")):
    return [(name, layer) for name, monitor in json.loads(output("hyprctl", "-j", "layers")).items()
            for level in levels for layer in monitor["levels"].get(level, [])
            if layer["namespace"] == namespace and layer.get("mapped", True)
            and layer.get("alpha", 1) > 0 and min(layer["w"], layer["h"]) > 0]


def mapped(namespace):
    return dict(mapped_layers(namespace, ("2",)))


def capture(*region):
    with Image.open(io.BytesIO(output("grim", "-s", "1", *region, "-t", "ppm", "-"))) as im:
        return im.convert("L")


def painted(monitor, desktop, compact):
    # The island layer is one fixed, mostly transparent surface (an input region bounds
    # what is hit), so its size says nothing about the view. Sample where each view paints:
    # the pill is a small box at the top centre, the dashboard fills the interior.
    layer = dict(mapped_layers(ISLAND, ("2", "3"))).get(monitor["name"])
    if not layer or layer["h"] <= 0:
        return False
    if compact:
        x, y, w, h = layer["x"] + layer["w"] // 4, layer["y"], layer["w"] // 2, min(layer["h"], 48)
    else:  # below any stale compact header
        x, y, w, h = layer["x"] + layer["w"] // 8, layer["y"] + layer["h"] // 3, 3 * layer["w"] // 4, layer["h"] // 3
    image = capture("-g", f"{x},{y} {w}x{h}")
    left, top = x - monitor["x"], y - monitor["y"]
    before = desktop.crop((left, top, left + w, top + h))
    # Require changed pixels AND contrast within the view.
    low, high = image.getextrema()
    return high - low >= 40 and sum(ImageChops.difference(image, before).histogram()[32:]) >= 20


def configure(path, connector, *, tray=False, notifications=True, position="top-right"):
    path.write_text(f'[shell]\nmonitors = [{json.dumps(connector)}]\nscale = 1.0\n'
                    '[launcher]\npresentation = "independent"\n'
                    f'[notifications]\nposition = {json.dumps(position)}\nenabled = {json.dumps(notifications)}\n'
                    f'[tray]\nenabled = {json.dumps(tray)}\n')


def offline_commands(binary, config, connector, server, process):
    def data():
        return json.loads(output(binary, "status", "--json"))["data"]

    def refused(*args):
        result = subprocess.run([binary, *args], timeout=7, capture_output=True)
        assert result.returncode and result.stderr, f"unexpected success: {args}"
        return result.stderr

    wait("private IPC socket", lambda: Path(os.environ["MITHSHELL_SOCKET"]).is_socket(),
         seconds=25, process=process)
    wait("configured island", lambda: connector in data()["windows"], process=process)
    check_audio(binary, connector, data)
    assert output(binary, "inhibit").strip() == b"notifications inhibited"
    assert data()["notification_inhibition"]["mode"] == "indefinite"
    assert output(binary, "inhibit", "1s").strip() == b"notifications inhibited for 1s"
    wait("inhibition expires without D-Bus", lambda: data()["notification_inhibition"]["mode"] == "off")
    assert b"not connected" in refused("search")
    assert b"lock" in refused("lock")

    configure(config, connector, tray=True)
    assert output(binary, "reload").strip() == b"configuration reloaded"
    for name in ("org.kde.StatusNotifierWatcher", "org.freedesktop.Notifications"):
        assert b"false" in output("gdbus", "call", "--session", "--dest", "org.freedesktop.DBus",
                                  "--object-path", "/org/freedesktop/DBus", "--method",
                                  "org.freedesktop.DBus.NameHasOwner", name)
    assert not select.select([server], [], [], 0)[0], "isolated shell opened a TarraGon connection"

    def palette():
        return json.loads(output(binary, "theme", "current", "--json"))["data"]

    assert output(binary, "theme", "set", "--color", "#125634", "--persist").strip() == b"theme override saved"
    original = palette()
    override = Path(os.environ["XDG_STATE_HOME"]) / "mithshell/theme.toml"
    saved = override.read_bytes()
    assert original["source"] == "#125634" and override.stat().st_mode & 0o777 == 0o600
    assert b"invalid source color" in refused("theme", "set", "--color", "not-a-color", "--persist")
    assert palette() == original and override.read_bytes() == saved
    # Transient changes acknowledge dispatch; a render/generation failure is reported via status.
    assert output(binary, "theme", "set", "--color", "not-a-color").strip() == b"theme generation started"
    wait("async theme failure", lambda: not (s := data()["theme"])["pending"] and s["error"])
    assert palette() == original and override.read_bytes() == saved
    assert output(binary, "theme", "reset").strip() == b"theme override reset"
    assert not override.exists() and palette() != original and data()["theme"]["error"] is None
    css = Path(os.environ["XDG_CONFIG_HOME"]) / "gtk-4.0/gtk.css"
    css.parent.mkdir(parents=True, exist_ok=True)
    css.write_text("@define-color accent_color #123456;\n")
    config.write_text(config.read_text() + '\n[theme]\nengine = "gtk"\n')
    output(binary, "reload")
    wait("named GTK accent", lambda: palette()["primary"] == "#123456")
    replacement = css.with_suffix(".new")
    replacement.write_text("@define-color accent_color #654321;\n")
    replacement.replace(css)
    wait("atomic GTK stylesheet replacement", lambda: palette()["primary"] == "#654321")
    output(binary, "open", "--monitor", connector)
    wait("open dashboard", lambda: data()["windows"][connector]["view"] == "dashboard")
    config.write_text("[shell\n")
    refused("reload")
    assert data()["windows"][connector]["view"] == "dashboard" and palette()["primary"] == "#654321"
    check_workspace_feedback(binary, config, connector, data)
    print("PASS: isolation across reload, inhibition, durable vs transient theme changes, "
          "atomic CSS replacement, rejection of invalid config, workspace routing, and isolated volume controls.")


def check_audio(binary, connector, status):
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    root = runtime / "test-audio"
    wait("private pactl subscription", lambda: (root / "subscribed").exists())
    output(binary, "open", "--monitor", connector)
    monitor, = json.loads(output("hyprctl", "-j", "monitors"))
    # The only changing input is the disposable sink. Locate the actual track from
    # the painted difference, rather than baking one frontend's widget coordinates into the test.
    width, height = monitor["width"], monitor["height"]
    left, top = width // 2 - 360, 0
    def dashboard(value):
        output(root / "bin/wpctl", "set-volume", "@DEFAULT_AUDIO_SINK@", f"{value}%")
        wait(f"external {value}% OSD", lambda: (s := status())["system"]["audio"]["percent"] == value
             and s["windows"][connector]["view"] == "osd")
        wait("dashboard restored", lambda: status()["windows"][connector]["view"] == "dashboard")
        time.sleep(.35)
        return capture("-g", f"{left + monitor['x']},{top + monitor['y']} 720x480")
    low, high, again = dashboard(20), dashboard(80), dashboard(20)
    first, last, y = volume_track(low, high, again)
    position = (left + (first + last) // 2, top + y)
    (root / "mutations").write_text("")
    output(runtime / "pointer", *map(str, (*position, width, height)))
    def clicked():
        s = status()
        assert s["windows"][connector]["view"] == "dashboard", "slider echo opened an OSD"
        value = s["system"]["audio"]["percent"]
        return value if 40 <= value <= 60 else None
    value = wait("volume click reaches synthetic sink", clicked)
    assert (root / "mutations").read_text().splitlines() == ["set-mute 0", f"set-volume {value}%"]
    output(binary, "close", "--monitor", connector)


def volume_track(low, high, again):
    """Longest horizontal run of pixels that reversibly follow the sink."""
    longest, track = 0, None
    a, b, c = low.tobytes(), high.tobytes(), again.tobytes()
    for y in range(low.height):
        length = 0
        for x in range(low.width):
            i = y * low.width + x
            length = length + 1 if abs(a[i] - b[i]) > 30 and abs(a[i] - c[i]) <= 4 else 0
            if length > longest:
                longest, track = length, (x - length + 1, x, y)
    assert longest >= 40, f"no visible reversible volume track ({longest}px)"
    return track


def check_workspace_feedback(binary, config, source, status):
    output("hyprctl", "output", "create", "headless", HOTPLUG)
    wait("second connector announced", lambda: any(m["name"] == HOTPLUG for m in status()["hyprland"]["monitors"]))
    configure(config, "*")
    output(binary, "reload")
    wait("second island", lambda: HOTPLUG in status()["windows"])
    # Give the source a visibly different value from the destination's active workspace.
    modern = tuple(map(int, json.loads(output("Hyprland", "--version-json"))["version"].split(".")[:2])) >= (0, 55)
    for kind, value in (("monitor", source), ("workspace", "82")):
        if modern:
            output("hyprctl", "dispatch", f"hl.dsp.focus({{ {kind} = {json.dumps(value)} }})")
        else:
            output("hyprctl", "dispatch", "focusmonitor" if kind == "monitor" else "workspace", value)
    wait("focused source workspace 82", lambda: any(m["name"] == source and m["focused"]
         and m["activeWorkspace"]["id"] == 82 for m in status()["hyprland"]["monitors"]))
    other = next(m["activeWorkspace"]["id"] for m in status()["hyprland"]["monitors"] if m["name"] == HOTPLUG)
    assert 0 < other < 40, f"unexpected fixture workspace {other}"

    def crop():
        image = capture("-o", HOTPLUG)
        mid = image.width // 2
        return image.crop((mid - 160, 0, mid + 160, 60))

    def show(target, value=None):
        args = () if value is None else ("--value", str(value))
        output(binary, "osd", "workspace", "--monitor", target, "--timeout", "7000", *args)

    def difference(a, b):
        return sum(ImageChops.difference(a, b).histogram()[12:])

    def changed(label, before):
        # The OSD swaps the whole pill (thousands of pixels); a clock tick changes ~100.
        return wait(label, lambda: image if difference(image := crop(), before) >= 1000 else None)

    idle = crop()
    show(HOTPLUG, other)
    prime = changed("prime OSD", idle)
    output(binary, "close", "--monitor", HOTPLUG)
    wait("collapsed destination", lambda: status()["windows"][HOTPLUG]["view"] == "compact")
    idle = changed("prime OSD removed", prime)
    show(HOTPLUG, other)
    changed("destination workspace painted", idle)
    # A first damaged buffer can be mid-compositor transition even with shell motion off.
    # Take both reference values twice; compare only pixels which track the value reversibly.
    def sample(target, value=None):
        show(target, value)
        time.sleep(.45)
        return crop().tobytes()

    low = sample(HOTPLUG, other)
    high = sample(HOTPLUG, 82)
    low_again = sample(HOTPLUG, other)
    high_again = sample(HOTPLUG, 82)
    reference = [i for i, (a, b, c, d) in enumerate(zip(low, high, low_again, high_again))
                 if abs(a - b) >= 20 and abs(a - c) <= 4 and abs(b - d) <= 4]
    assert len(reference) >= 24, f"no stable value-specific destination pixels ({len(reference)} found)"
    # Start from the wrong value so an acknowledged command with no repaint cannot pass.
    low_again = sample(HOTPLUG, other)
    painted = sample("all")
    matches = sum(abs(low_again[i] - low[i]) <= 4 and abs(painted[i] - high[i]) <= 4 for i in reference)
    assert matches >= .95 * len(reference), f"source workspace not painted ({matches}/{len(reference)} pixels)"
    output("hyprctl", "output", "remove", HOTPLUG)


def launcher(binary, connector, server):
    with server.accept()[0] as peer, peer.makefile("rb") as incoming:
        peer.settimeout(6)

        def receive():
            return json.loads(incoming.readline(65537))

        def send(**fields):
            peer.sendall(json.dumps(fields).encode() + b"\n")

        def search_layers():
            return dict(mapped_layers(SEARCH, ("2", "3")))

        def publish_results(query, count):
            rows = [{"plugin": "fixture", "id": f"row-{i}", "label": f"Smoke result {i}",
                     "actions": [{"name": "pick"}]} for i in range(count)]
            payload = json.dumps({"query_id": query, "input": query, "list": rows}).encode()
            send(type="update", query_id=query, payload=base64.b64encode(payload).decode())
            wait("published plugin and result counts",
                 lambda: json.loads(output(binary, "status", "--json"))["data"]["tarragon"] ==
                 {"connected": True, "plugins": 1, "results": count})

        if receive()["type"] != "status":
            raise AssertionError("missing TarraGon session handshake")
        plugin = {"name": "fixture", "enabled": True, "connected": True, "lifecycle": "ready"}
        send(type="status", plugins=[plugin])
        send(type="reload_response", success=True, message="Reloaded")
        if receive()["type"] != "status":
            raise AssertionError("a successful plugin reload must refresh status")
        send(type="status", plugins=[plugin])
        output(binary, "search", "--monitor", connector)
        wait("mapped launcher layer", lambda: connector in search_layers())
        output("wtype", "-d", "40", "--", "smoke")
        while True:
            request = receive()
            if request["type"] == "query":
                text = request["text"]
                send(type="ack", query_id=text)
                if text == "smoke":
                    break
        publish_results("smoke", 1)

        output("wtype", "-M", "ctrl", "-M", "shift", "-k", "o")

        def detached():
            return any(c["class"] == "mithshell-launcher" and c["mapped"] and not c["xwayland"]
                       for c in json.loads(output("hyprctl", "-j", "clients")))

        wait("detached Wayland toplevel", detached)
        wait("closed launcher layer", lambda: not search_layers())
        wait("keyboard focus on detached launcher",
             lambda: json.loads(output("hyprctl", "-j", "activewindow")).get("class") == "mithshell-launcher")
        output("wtype", "--", "x")
        while (request := receive())["type"] == "end":
            pass
        if (request["type"], request.get("text")) != ("query", "smokex"):
            raise AssertionError(f"detached launcher did not append typed text to its retained query: {request}")
        send(type="ack", query_id="smokex")
        # A different count proves this update arrived before sending Return.
        publish_results("smokex", 2)
        output("wtype", "-k", "Return")
        while (request := receive())["type"] == "end":
            pass
        if (request["type"], request.get("query_id"), request.get("result_id"), request.get("action")) != (
                "select", "smokex", "row-0", "pick"):
            raise AssertionError("detached launcher lost the query or result")
        # The physical pill and IPC toggle must both dismiss an open search,
        # even after it becomes a normal window.
        pill = mapped(ISLAND)[connector]  # fixed-size layer; the pill sits at its top centre
        monitor, = json.loads(output("hyprctl", "-j", "monitors"))
        click = [Path(os.environ["XDG_RUNTIME_DIR"]) / "pointer",
                 *map(str, (pill["x"] + pill["w"] // 2, pill["y"] + 32, monitor["width"], monitor["height"]))]
        output(*click)
        wait("pill click closes detached launcher and leaves dashboard closed", lambda: not detached()
             and json.loads(output(binary, "status", "--json"))["data"]["windows"][connector]["view"] == "compact")
        output(binary, "search", "--monitor", connector)
        wait("reopened launcher", lambda: connector in search_layers())
        output(binary, "toggle", "--monitor", connector)
        wait("toggle dismisses launcher without opening the dashboard", lambda:
             not search_layers() and json.loads(output(binary, "status", "--json"))["data"]
             ["windows"][connector]["view"] == "compact")


def exercise(binary, config, monitor, desktop, server, process):
    connector = monitor["name"]

    def status():
        return json.loads(output(binary, "status", "--json"))["data"]

    def view(name, target=connector):
        wait(f"{target} {name} view", lambda: status()["windows"].get(target, {}).get("view") == name)

    wait("mapped GPUI island", lambda: connector in mapped(ISLAND), seconds=25, process=process)
    data = status()
    # The secure private PAM/login1 runner owns all lock transactions.
    if data["backend"] != "gpui" or data["lock_supported"] is not True:
        raise AssertionError("expected native GPUI session-lock support")
    if data["lock"] is not None or data["lock_blocked"] is not False:
        raise AssertionError("expected an initially unheld session lock")
    view("compact")
    wait("painted compact pill", lambda: painted(monitor, desktop, True))
    output(binary, "open", "--monitor", connector)
    view("dashboard")
    wait("painted expanded dashboard", lambda: painted(monitor, desktop, False))
    output(binary, "close", "--monitor", connector)
    view("compact")
    started = time.monotonic()
    output(binary, "osd", "volume", "--value", "37", "--timeout", "1800", "--monitor", connector)
    view("osd")
    view("compact")  # No close command: the OSD timer must restore the pill.
    if time.monotonic() - started < 1.6:
        raise AssertionError("OSD disappeared before its requested timeout")

    wait("private TarraGon connection", lambda: status()["tarragon"]["connected"])
    launcher(binary, connector, server)

    bus = "org.freedesktop.Notifications"
    output("gdbus", "wait", "--session", "--timeout=5", bus)
    def owner(service):
        return output("gdbus", "call", "--session", "--dest", "org.freedesktop.DBus",
                      "--object-path", "/org/freedesktop/DBus", "--method",
                      "org.freedesktop.DBus.GetNameOwner", service)

    watcher = "org.kde.StatusNotifierWatcher"
    notice_owner = owner(bus)  # The bus must work even with notifications disabled at startup.
    with subprocess.Popen(["gdbus", "monitor", "--session", "--dest", bus],
                          stdout=subprocess.PIPE, text=True) as signals:
        try:
            while "is owned by" not in signals.stdout.readline():
                if signals.poll() is not None:
                    raise RuntimeError("private D-Bus monitor exited")
            call = ("gdbus", "call", "--session", "--dest", bus, "--object-path",
                    "/org/freedesktop/Notifications", "--method", bus + ".Notify", "fixture", "0", "")
            reply = output(*call, "Disabled", "", "[]", "{}", "0").decode()
            notice_id = int(reply.split("uint32 ")[1].split(",")[0])
            while f".NotificationClosed (uint32 {notice_id}, uint32 1)" not in signals.stdout.readline():
                if signals.poll() is not None:
                    raise RuntimeError("no expiry signal for the disabled notification")
        finally:
            signals.terminate()
    assert not status()["notifications"] and not mapped(TOAST), "disabled notification was presented"
    configure(config, connector, tray=True)
    output(binary, "reload")
    output("gdbus", "wait", "--session", "--timeout=5", watcher)
    assert owner(bus) == notice_owner, "reloading replaced the notification service"
    output(*call, "GPUI smoke", "Private fixture", "[]", "{}", "2500")
    wait("mapped notification", lambda: connector in mapped(TOAST))
    wait("notification popup expiry", lambda: not mapped(TOAST))
    if not any(n["summary"] == "GPUI smoke" for n in status()["notifications"]):
        raise AssertionError("expired popup missing from history")

    configure(config, HOTPLUG)
    output(binary, "reload")
    wait("disabled tray listener to release the watcher name", lambda: b"false" in output(
        "gdbus", "call", "--session", "--dest", "org.freedesktop.DBus", "--object-path",
        "/org/freedesktop/DBus", "--method", "org.freedesktop.DBus.NameHasOwner", watcher))

    def only(*names):
        return set(status()["windows"]) == set(names) == set(mapped(ISLAND))

    wait("no fallback for disconnected connector", only)
    output("hyprctl", "output", "create", "headless", HOTPLUG)
    wait("island only on explicitly configured hotplug connector", lambda: only(HOTPLUG))
    output(binary, "open", "--monitor", HOTPLUG)
    view("dashboard", HOTPLUG)
    output("hyprctl", "output", "remove", HOTPLUG)
    wait("removed output to release its island", only)
    print("PASS: painted pill/dashboard, OSD expiry, idle session-lock capability, detached launcher typing, "
          "notification expiry/history, service reload and hotplug.")


def main(*, animations=False):
    offline = sys.argv[1:2] == ["--offline-commands"]
    if offline:
        del sys.argv[1]
    tray = not offline and sys.argv[2:] == ["--tray"]
    if len(sys.argv) != 2 and not tray:
        sys.exit(__doc__)
    binary = Path(sys.argv[1])
    if not binary.is_absolute() or not binary.is_file() or not os.access(binary, os.X_OK):
        sys.exit("expected an absolute path to an executable mithshell binary")
    runtime = Path(os.environ.get("XDG_RUNTIME_DIR", ""))
    private_environment(runtime)
    if offline or tray:
        # Native pointer targets come from painted pixels. Hyprland can animate
        # layer resizes even when the shell's own motion is disabled.
        if (runtime / "hyprland.lua").is_file():
            output("hyprctl", "eval", "hl.config({animations={enabled=false}})")
        else:
            output("hyprctl", "keyword", "animations:enabled", "0")
    with socket.socket() as refused, socket.socket(socket.AF_UNIX) as server:
        refused.bind(("127.0.0.1", 0))  # Reserve, never listen; no other service can answer.
        for key in ("http_proxy", "https_proxy", "all_proxy"):
            os.environ[key] = os.environ[key.upper()] = f"http://127.0.0.1:{refused.getsockname()[1]}"
        server.bind(os.environ["TARRAGON_UI_SOCKET"])
        server.listen(1)
        server.settimeout(6)
        monitor, = wait("one active private output", lambda: json.loads(output("hyprctl", "-j", "monitors")))
        desktop = None if offline or tray else capture("-o", monitor["name"])
        config = runtime / "smoke.toml"
        configure(config, monitor["name"], tray=tray, notifications=False)

        sandbox = daemon_sandbox(runtime, binary)
        if offline:
            audio = runtime / "test-audio"
            (audio / "bin").mkdir(parents=True)
            helper = audio / "bin/wpctl"
            shutil.copyfile(Path(__file__).parent / "fixtures/audio-device.py", helper)
            helper.chmod(0o700)
            (helper.parent / "pactl").symlink_to("wpctl")
            (audio / "state").write_text("25 0\n")
            os.mkfifo(audio / "events", 0o600)
            sandbox.extend(["--setenv", "PATH", "/fixture/test-audio/bin"])
        bus_config = Path(__file__).with_name("test-session-bus.conf").resolve()
        # Export this bus's address to the notification client before exec; daemon
        # stdout joins stderr in the temporary log, never the address pipe.
        command = ["dbus-run-session", f"--config-file={bus_config}", "--", "sh", "-c",
                   'echo "$DBUS_SESSION_BUS_ADDRESS"; exec "$@" >&2', "smoke", *sandbox, "--",
                    "/mithshell", "daemon", "--config", str(config), "--test-battery", "51"]
        if not animations:
            command.append("--no-animations")
        if offline:
            command.append("--no-global-services")
        with (runtime / "smoke.log").open("w+") as log:
            proc = subprocess.Popen(command, cwd=runtime, start_new_session=True, stdout=subprocess.PIPE,
                                    stderr=log, text=True)
            try:
                address = proc.stdout.readline().strip()
                if not address.startswith("unix:path="):
                    raise RuntimeError("private D-Bus must export a filesystem socket across network namespaces")
                os.environ["DBUS_SESSION_BUS_ADDRESS"] = address
                if offline:
                    offline_commands(binary, config, monitor["name"], server, proc)
                elif tray:
                    from gpui_tray_fixture import exercise_tray
                    def reload_tray(enabled):
                        configure(config, monitor["name"], tray=enabled, position="pill")
                        output(binary, "reload")
                    exercise_tray(binary, monitor, runtime, output, mapped_layers, wait, reload_tray)
                else:
                    exercise(binary, config, monitor, desktop, server, proc)
            except Exception:
                log.seek(0)
                print(log.read()[-3000:], file=sys.stderr)
                raise
            finally:
                with suppress(ProcessLookupError):
                    os.killpg(proc.pid, signal.SIGTERM)
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    os.killpg(proc.pid, signal.SIGKILL)
                    proc.wait()
                proc.stdout.close()


if __name__ == "__main__":
    def timeout(_signal, _frame):
        raise TimeoutError("GPUI smoke exceeded the 75-second private-client budget")

    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(75)  # Unwind the fixture before the harness's hard 90-second kill.
    main()

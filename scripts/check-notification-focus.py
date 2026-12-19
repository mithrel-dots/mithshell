#!/usr/bin/env python3
r"""Test automatic notification privacy on two real outputs of a private compositor.

    python3 scripts/run-outside-dismiss-hyprland.py --private-client \
        python3 -B scripts/check-notification-focus.py startup /absolute/path/to/mithshell

Repeat with `disconnect` (clean event EOF), `refresh` (stalled/failed control
query) and `ambiguous` (two focus flags). Use `focused` to check known-focus
parity against frozen GTK, including fullscreen. Requires wlr-randr and wev
in addition to check-notice-reload.py's tools.
"""
from contextlib import ExitStack, closing
import importlib
import json
import os
from pathlib import Path
import socket
import subprocess
import sys

import dbus
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

notices = importlib.import_module("check-notice-reload")
native = notices.native
output, wait, require = native.output, native.wait, native.require


def run(case, binary):
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    native.smoke["private_environment"](runtime)  # Check private compositor credentials before hyprctl.
    real = runtime / "hypr" / os.environ["HYPRLAND_INSTANCE_SIGNATURE"]
    alias = real.parent / "focus-fixture"
    alias.mkdir(mode=0o700)
    control, events = alias / ".socket.sock", alias / ".socket2.sock"
    primary, = native.Fixture.monitors().values()
    first = primary["name"]
    second = "FOCUS-2"
    output("hyprctl", "output", "create", "headless", second)
    names = {first, second}
    wait("two private outputs", lambda: native.Fixture.monitors().keys() == names)
    # The harness assigns (0,0) to every output. Separate them for real
    # per-output input and for the history-row capture below.
    require((primary["x"], primary["y"], primary["scale"]) == (0, 0, 1), "unexpected primary geometry")
    output("wlr-randr", "--output", second, "--pos", f"{primary['width']},0")
    wait("non-overlapping private outputs", lambda: native.Fixture.monitors()[second]["x"] == primary["width"])
    geometry = native.Fixture.monitors()
    extent = (max(m["x"] + m["width"] for m in geometry.values()),
              max(m["y"] + m["height"] for m in geometry.values()))
    if (runtime / "hyprland.lua").is_file():
        output("hyprctl", "eval", "hl.config({misc={background_color=0xff303645,disable_watchdog_warning=true},"
               "debug={suppress_errors=true,vfr=false,damage_tracking=0},animations={enabled=false}})")
        output("hyprctl", "dismissnotify", "-1")
    config = runtime / "focus.toml"
    notices.configure(config, "*", 1, history=8)
    config.write_text(config.read_text().replace("[tray]", 'overlay_over_fullscreen="critical"\n[tray]'))
    sandbox = native.smoke["daemon_sandbox"](runtime, binary, private_tmp=True)
    cmd = [*sandbox, "--setenv", "HYPRLAND_INSTANCE_SIGNATURE", alias.name, "--", "/mithshell",
           "daemon", "--config", config, "--no-animations", "--test-battery", "51"]

    def focus(name):
        if (runtime / "hyprland.lua").is_file():
            output("hyprctl", "dispatch", f"hl.dsp.focus({{ monitor = {json.dumps(name)} }})")
        else:
            output("hyprctl", "dispatch", "focusmonitor", name)
        wait(f"actual compositor focus on {name}", lambda: native.Fixture.monitors()[name]["focused"])

    def status():
        return json.loads(output(binary, "status", "--json"))["data"]

    def pointer(x, y, *actions):
        output(runtime / "pointer", *map(str, (x, y, *extent)), *actions)

    def focused():
        return [m["name"] for m in status()["hyprland"]["monitors"] if m["focused"]]

    def showing(view):
        return {n for n, w in status()["windows"].items() if w["view"] == view}

    def mapped():
        return [name for ns in ("mithshell-notifications", "mithshell-notification-overlay")
                for name, _ in native.mapped_layers(ns)]

    def presentation(label, expected, *, title=None):
        data = status()
        windows = data["windows"]
        fullscreen = {m["name"] for m in data["hyprland"]["monitors"] if m["fullscreen"]}
        actual = {n: w["notification_toasts"] for n, w in windows.items() if w["notification_toasts"]}
        require(windows.keys() == names and names - fullscreen <= {n for n, _ in native.mapped_layers(island)},
                f"{label}: lost an island")
        require(not any(w["view"] == "notification" or w["notification_queued"] for w in windows.values()),
                f"{label}: unexpected pill or queued popup")
        require(actual == {n: 1 for n in expected},
                f"{label}: expected {expected}, got {actual}, compositor popups={mapped()}")
        wait(f"{label}: actual popup surfaces {expected}", lambda: sorted(mapped()) == sorted(expected))
        if title and expected:
            connector, = expected
            origin = native.Fixture.monitors()[connector]["x"]

            def painted():
                layer = dict(native.mapped_layers("mithshell-notifications")).get(connector)
                if layer:
                    # Hyprland versions differ on whether layers report local or global coordinates.
                    layer["x"] += origin if layer["x"] < origin else 0
                    return notices.word_center(layer, title)

            wait(f"{title} painted on {connector}", painted)
            require(mapped() == expected, f"{title}: duplicate popup")

    with ExitStack() as stack:
        def listen(path):
            s = stack.enter_context(socket.socket(socket.AF_UNIX))
            s.bind(str(path))
            s.listen(1)
            s.settimeout(8)
            return s

        focus(first)
        if case != "startup":
            control.symlink_to(real / control.name)
            event_server = listen(events)
        stack.enter_context(native.private_bus(runtime))
        bus = stack.enter_context(closing(dbus.bus.BusConnection(
            os.environ["DBUS_SESSION_BUS_ADDRESS"], mainloop=DBusGMainLoop())))
        log_path = runtime / "focus.log"
        log = stack.enter_context(log_path.open("w"))
        proc = stack.enter_context(native.running(cmd, stdout=log, stderr=subprocess.STDOUT))
        wait("daemon socket", lambda: Path(os.environ["MITHSHELL_SOCKET"]).is_socket(), process=proc)
        output("gdbus", "wait", "--session", "--timeout=8", notices.SERVICE)
        owner = bus.get_name_owner(notices.SERVICE)
        pid = int(bus.call_blocking(dbus.BUS_DAEMON_NAME, dbus.BUS_DAEMON_PATH, dbus.BUS_DAEMON_IFACE,
                                    "GetConnectionUnixProcessID", "s", (owner,), timeout=3))
        with socket.socket(socket.AF_UNIX) as ipc:
            ipc.connect(os.environ["MITHSHELL_SOCKET"])
            require(native.peer_credentials(ipc) == (pid, os.geteuid()), "notification owner is not the IPC peer")
            require(os.getpgid(pid) == os.getpgrp() and Path(f"/proc/{pid}/exe").samefile(binary),
                    "IPC peer is not the supplied private shell")
        island = "mithshell-island" if status().get("backend") in ("gpui", "rune") else "mithshell"
        wait("both islands mapped", lambda: {n for n, _ in native.mapped_layers(island)} == names
             and status()["windows"].keys() == names, process=proc)

        acted = []
        bus.add_signal_receiver(lambda i, key: acted.append((int(i), str(key))), "ActionInvoked",
                                notices.SERVICE, owner, notices.OBJECT)

        def call(method, signature, args):
            return bus.call_blocking(owner, notices.OBJECT, notices.SERVICE, method, signature, args, timeout=4)

        def deliver(title, targets, *, critical=False):
            identity = int(call("Notify", "susssasa{sv}i", ("Mail", 0, "", title, "private text",
                                ["default", "Read original"], {"resident": dbus.Boolean(True),
                                                              "urgency": dbus.Byte(2 if critical else 1)}, 0)))

            def retained():
                return next((n for n in status()["notifications"] if n["id"] == identity), None)

            notice = wait(f"retained {title}", retained)
            require(notice["summary"] == title and notice["body"] == "private text", "history lost the content")
            require(notice["actions"] == [{"key": "default", "label": "Read original"}], "history lost the action")
            presentation(title, targets, title=title)
            return identity

        def close(identity):
            call("CloseNotification", "u", (identity,))
            wait("closed delivery", lambda: all(n["id"] != identity for n in status()["notifications"]))

        require(not status()["notification_inhibition"]["active"], "fixture started inhibited")
        if case == "startup":
            require(not focused(), "focus already available at startup")
            deliver("Absent", [])
        else:
            event_peer = stack.enter_context(event_server.accept()[0])
            require(native.peer_credentials(event_peer)[0] == pid, "event socket peer is not the shell")
            wait("first complete focus snapshot", lambda: focused() == [first])
            close(deliver("Meadow", [first]))
            presentation("closed online delivery", [])
            if case == "focused":
                focus(second)
                event_peer.sendall(f"focusedmon>>{second},2\n".encode())
                wait("second connector is proven focused", lambda: focused() == [second])
                require(status()["hyprland"]["monitors"][0]["name"] == first,
                        "focused connector must differ from the first listed connector")
                close(deliver("Lantern", [second], critical=True))
                presentation("closed critical delivery", [])
                receiver = stack.enter_context(native.running(["wev"], stdout=subprocess.DEVNULL))
                client = wait("private client on the second output", lambda: next((
                    c for c in json.loads(output("hyprctl", "-j", "clients"))
                    if c["pid"] == receiver.pid and c["mapped"] and c["monitor"] == geometry[second]["id"]
                ), None), process=receiver)
                pointer(*(a + n // 2 for a, n in zip(client["at"], client["size"])), "left")
                wait("fullscreen candidate is active", lambda:
                     json.loads(output("hyprctl", "-j", "activewindow")).get("pid") == receiver.pid)
                dispatch = ("hl.dsp.window.fullscreen({})",) if (runtime / "hyprland.lua").is_file() else ("fullscreen", "0")
                require(output("hyprctl", "dispatch", *dispatch).strip() == b"ok", "fullscreen dispatch failed")
                event_peer.sendall(b"fullscreen>>1\n")
                wait("proven focus on the fullscreen second output", lambda: any(
                    m["name"] == second and m["focused"] and m["fullscreen"]
                    for m in status()["hyprland"]["monitors"]))
                close(deliver("Meadow", [first]))
                presentation("closed fullscreen fallback delivery", [])
                close(deliver("Lantern", [second], critical=True))
                presentation("closed fullscreen critical delivery", [])
                print(f"PASS: {case}, painted normal fallback on {first} and critical on {second}, no duplicates")
                return
            control.unlink()
            events.unlink()

        # Keep the compositor, its real outputs and the shell IPC alive. Hold
        # exactly one snapshot read; all other control replies come from Hyprland.
        delayed = listen(control)
        focus(second)
        if case == "disconnect":
            event_peer.close()
            wait("listener observed clean EOF", lambda: "Hyprland event socket disconnected" in log_path.read_text())
            deliver("Offline", [])
            require("Hyprland IPC: Hyprland event socket disconnected" in log_path.read_text(),
                    "UI did not receive IPC loss")
            output(binary, "open")
            wait("ordinary focused command keeps its previous target", lambda: showing("dashboard") == {first})
            output(binary, "close", "--monitor", "all")
            focus(second)
        if case in ("ambiguous", "refresh"):
            event_peer.sendall(f"focusedmon>>{second},2\n".encode())
        else:
            events.symlink_to(real / events.name)
        with delayed.accept()[0] as pending:
            pending.settimeout(4)
            require(native.peer_credentials(pending)[0] == pid, "control socket peer is not the shell")
            with pending.makefile("rb") as reader:
                require(reader.read() == b"j/monitors", "expected the start of a monitor snapshot")
            require(focused() == ([] if case == "startup" else [first]), "unexpected last snapshot")
            if case != "ambiguous":
                orchard = deliver("Orchard", [])
            output(binary, "osd", "volume", "--value", "64", "--monitor", second, "--timeout", "5000")
            wait("exact named OSD during outage", lambda: showing("osd") == {second})
            output(binary, "osd", "volume", "--value", "25", "--monitor", "all", "--timeout", "5000")
            wait("all-output OSD during outage", lambda: showing("osd") == names)
            output(binary, "close", "--monitor", "all")
            control.unlink()
            control.symlink_to(real / control.name)
            if case != "refresh":
                monitors = json.loads(output("hyprctl", "-j", "monitors"))
                if case == "ambiguous":
                    for monitor in monitors:
                        monitor["focused"] = True
                pending.sendall(json.dumps(monitors).encode())
            # In the refresh case EOF without JSON fails the read, forcing a reconnect.

        if case == "refresh":
            wait("failed control read reported", lambda: "Hyprland IPC: failed to refresh" in log_path.read_text())
            close(deliver("Failed", []))
            events.symlink_to(real / events.name)
        elif case == "ambiguous":
            wait("both focus flags reached the shell", lambda: set(focused()) == names)
            orchard = deliver("Orchard", [], critical=True)
            event_peer.sendall(f"focusedmon>>{second},2\n".encode())
        wait("restored real focus", lambda: focused() == [second], process=proc)
        presentation("old content not replayed on reconnect", [])
        output(binary, "inhibit")
        require(status()["notification_inhibition"]["active"], "inhibit did not take effect")
        deliver("Inhibited", [])
        output(binary, "inhibit")
        presentation("uninhibit does not replay", [])
        close(deliver("Lantern", [second], critical=True))
        presentation("fresh popup closed", [])

        # Exercise the *original* suppressed row, including the worker's D-Bus
        # action. Use the primary output at the layout origin for capture.
        output(binary, "open", "--monitor", first)
        def row():
            layer = dict(native.mapped_layers(island)).get(first)
            if layer and layer["h"] > 150:
                if point := notices.word_center(layer, "Orchard"):
                    return point
                pointer(layer["x"] + layer["w"] // 2, layer["y"] + layer["h"] * 2 // 3, "wheel-down")

        pointer(*wait("original Orchard history row", row, seconds=16), "left")

        def action():
            context = GLib.MainContext.default()
            while context.pending():
                context.iteration(False)
            return acted == [(orchard, "default")]

        wait("original history action", action)
        require(any(n["id"] == orchard for n in status()["notifications"]), "resident history row disappeared")
        print(f"PASS: {case}, two mapped outputs {sorted(names)}, restored {second}, original action {acted}")


if __name__ == "__main__":
    if len(sys.argv) != 3 or sys.argv[1] not in ("startup", "disconnect", "refresh", "ambiguous", "focused"):
        sys.exit(__doc__)
    run(sys.argv[1], Path(sys.argv[2]).resolve(strict=True))

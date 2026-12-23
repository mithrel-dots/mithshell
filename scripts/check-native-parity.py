#!/usr/bin/env python3
r"""Check native shell behavior, using a fresh private compositor per gate.

    python3 scripts/check-native-parity.py --gtk /absolute/path/to/mithshell
    python3 scripts/check-native-parity.py --rune /absolute/path/to/mithshell

--gtk, --gpui and --rune can be combined. Requires the private Weston/Hyprland harness,
bubblewrap, grim, wtype, gdbus and Python with Pillow, NumPy, dbus-python and PyGObject.
Use --gate anime --gate media for the two artwork contracts, or --gate outputs
for automatic named-output hotplug. By default all three run independently and
any failed gate exits nonzero. Captures stay in memory; results are JSON lines.
"""
import argparse
import base64
from contextlib import contextmanager, nullcontext
import io
import json
import os
from pathlib import Path
import runpy
import secrets
import shutil
import socket
import struct
import subprocess
import sys

import numpy as np
from PIL import Image

from native_parity import art

HERE = Path(__file__).resolve()
smoke = runpy.run_path(str(HERE.with_name("smoke-shell.py")))
output, wait, mapped_layers = smoke["output"], smoke["wait"], smoke["mapped_layers"]
QUERY = "@anime search Cowboy Bebop"
MPRIS_NAME = "org.mpris.MediaPlayer2.turntable"


def require(condition, message):
    if not condition:
        raise AssertionError(message)


@contextmanager
def running(command, **kwargs):
    # Stay in the harness's process group so its outer deadline also cleans up.
    with subprocess.Popen(command, **kwargs) as proc:
        try:
            yield proc
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()


def peer_credentials(sock):
    return struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))[:2]


@contextmanager
def private_bus(runtime):
    path = runtime / ("bus-" + secrets.token_hex(16))
    address = f"unix:path={path}"
    cmd = ["dbus-daemon", "--nofork", "--nosyslog", f"--address={address}",
           f"--config-file={HERE.with_name('test-session-bus.conf')}"]
    with running(cmd) as bus:
        wait("private D-Bus socket", path.is_socket, process=bus)
        with socket.socket(socket.AF_UNIX) as sock:
            sock.connect(str(path))
            require(peer_credentials(sock) == (bus.pid, os.geteuid()), "wrong session bus peer")
        os.environ["DBUS_SESSION_BUS_ADDRESS"] = address
        yield bus.pid


def frame(box):
    x, y, w, h = box
    raw = output("grim", "-s", "1", "-g", f"{x},{y} {w}x{h}", "-t", "ppm", "-")
    with Image.open(io.BytesIO(raw)) as image:
        return np.asarray(image.convert("RGB"), dtype=np.int16)


def toast_area(layer, height):
    """The part of a toast surface that shows toasts, on an output of this height."""
    if layer["h"] <= height / 2:
        return layer
    # Rune's surface has the output's height, and room for shadows around the toasts.
    y = layer["y"] + 40
    return layer | {"x": layer["x"] + 40, "y": y, "w": layer["w"] - 80, "h": min(layer["h"] - 80, height - y)}


def configure(path, connector, scale, side="right"):
    path.write_text(f'[shell]\nmonitors=[{json.dumps(connector)}]\nscale={scale}\n'
                    f'[circles]\n{side}="media"\n[launcher]\npresentation="independent"\n'
                    '[media]\nvisualizer=false\n[tray]\nenabled=false\n[voice]\nenabled=false\n'
                    '[icons]\nstyle="symbolic"\n')


def configure_from_file(path, source):
    path.write_bytes(source.read_bytes())
    gtk = Path(os.environ["XDG_CONFIG_HOME"]) / "gtk-4.0"
    gtk.mkdir(exist_ok=True)
    (gtk / "gtk.css").write_text("@define-color window_bg_color #19191e;\n"
                                "@define-color accent_color #a8c1ff;\n")


def anime_rows(runtime):
    # Mirrors anime_plugin's signed-out mediaActions and TarraGon's normalized
    # aggregate. No bundled poster, catalog request, resume, or real plugin action.
    rows, sources = [], []
    catalog = [(1, "Cowboy Bebop", "TV | 26 episodes"),
               (5, "Cowboy Bebop: The Movie", "MOVIE | 1 episodes"),
               (4037, "Cowboy Bebop: Session XX", "SPECIAL | 1 episodes")]
    for index, (media_id, title, description) in enumerate(catalog):
        path = runtime / f"{media_id}.jpg"
        if index < 2:
            source = art.poster(index == 1)
            source.save(path, format="PNG")  # The real plugin's .jpg cache can contain PNG.
            sources.append(source)
        rows.append({
            "id": f"media:{media_id}", "plugin": "anime", "category": "anime", "label": title,
            "description": description, "icon": "video-x-generic", "score": 1 - index * .01,
            "preview_path": str(path) if index < 2 else "",
            "actions": [{"name": "resume"}, {"name": "Episodes", "type": "open", "title": "Episodes",
                         "destination": {"plugin": "anime", "text": f"episodes {media_id}"}}, {"name": "open"}],
        })
    return rows, sources


def anime(ctx, artwork=None):
    rows, sources = anime_rows(ctx.runtime)
    with ctx.server.accept()[0] as sock, sock.makefile("rb") as stream:
        require(peer_credentials(sock) == ctx.daemon_peer, "TarraGon connection is not the shell daemon")
        sock.settimeout(6)

        def receive():
            line = stream.readline(65537)
            require(line.endswith(b"\n") and len(line) <= 65536, "incomplete TarraGon message")
            return json.loads(line)

        def send(**fields):
            sock.sendall(json.dumps(fields).encode() + b"\n")

        require(receive()["type"] == "status", "missing TarraGon session handshake")
        send(type="status", connected=["anime"], total=1)
        ctx.cli("search", "--monitor", ctx.monitor)
        layer = wait("mapped independent launcher", lambda: dict(mapped_layers("mithshell-search")).get(ctx.monitor))
        box = [layer[key] for key in ("x", "y", "w", "h")]
        output("wtype", "-d", "12", "--", QUERY)
        for n in range(100):
            request = receive()
            if request["type"] != "query":
                continue
            query_id = f"fixture-{n}"
            send(type="ack", query_id=query_id)
            if request["text"] == QUERY:
                break
        else:
            raise AssertionError("focused launcher did not submit the exact anime query")
        x, y, w, h = box
        list_region = (x, y + h // 4, w // 2, h // 2)
        before = frame(list_region)
        snapshot = {"query_id": query_id, "input": QUERY, "plugins": {"anime": {"state": "done", "count": len(rows)}},
                    "list": rows}
        send(type="update", query_id=query_id, payload=base64.b64encode(json.dumps(snapshot).encode()).decode())

        def preview(region, left=2):
            # Only photograph the detail pane; a result icon cannot satisfy the check.
            # `left` is the divisor for the pane's left edge: the detached window's
            # fitted poster is centred in a pane that starts left of the midpoint.
            x, y, w, h = region
            return frame((x + w // left, y, w - w // left, h))

        def poster_size(index, region, left=2):
            right = preview(region, left)
            rect = art.poster_box(right, sources[index])
            if rect and not art.near(right, sources[1 - index].getpixel((0, 0)), 10).any():
                x, y, r, b = rect
                return [r - x, b - y]

        def activate(expected_id):
            output("wtype", "-k", "Return")
            while (request := receive())["type"] == "end":
                pass
            actual = tuple(request.get(k) for k in ("type", "query_id", "plugin", "result_id", "action"))
            require(actual == ("select", query_id, "anime", expected_id, "resume"), f"wrong focused result: {actual}")
            # A negative fixture receipt leaves the query open, without executing anything.
            send(type="select_response", request_id=request["request_id"], success=False, message="Offline fixture")

        wait("painted anime result list", lambda: np.count_nonzero(~art.near(frame(list_region), before, 20)) >= 500)
        activate("media:1")
        series = wait("poster pixels for focused anime/media:1 in preview pane", lambda: poster_size(0, box))
        output("wtype", "-k", "Down")
        movie = wait("movie poster replaces series poster", lambda: poster_size(1, box))
        if artwork:
            return artwork(ctx, poster_size, box, activate)
        output("wtype", "-k", "Down")
        activate("media:4037")

        def cleared():
            image = preview(box)
            return not any(art.near(image, src.getpixel((0, 0)), 10).any() for src in sources)

        wait("row without artwork clears stale poster", cleared)
        output("wtype", "-k", "Up")
        wait("refocused movie restores its poster", lambda: poster_size(1, box))
        output("wtype", "-M", "ctrl", "-M", "shift", "-k", "o")

        def detached():
            client = json.loads(output("hyprctl", "-j", "activewindow"))
            if (client.get("mapped") and client.get("xwayland") is False and client.get("pid") == ctx.daemon_peer[0]
                    and client.get("title") == "Mithshell Launcher" and not mapped_layers("mithshell-search")):
                return [*client["at"], *client["size"]]

        regular = wait("focused native detached launcher", detached)
        detached_movie = wait("detached launcher retains selected movie poster", lambda: poster_size(1, regular, 4))
        activate("media:5")
        # Exercise the actual editable text as well as the retained backend query ID.
        output("wtype", "-k", "End", "x")
        while (request := receive())["type"] != "query":
            pass
        require(request["text"] == QUERY + "x", f"detached edit did not retain query: {request['text']!r}")
        edited_id = "fixture-detached-edit"
        send(type="ack", query_id=edited_id)
        output("wtype", "-k", "Escape")
        while (reply := receive()).get("query_id") != edited_id:
            require(reply["type"] == "end", "unexpected TarraGon traffic while closing the launcher")
        require(reply["type"] == "end", "launcher close did not end the detached query")
        wait("closed native launcher", lambda: not any(
            c["mapped"] and c["pid"] == ctx.daemon_peer[0] and c["title"] == "Mithshell Launcher"
            for c in json.loads(output("hyprctl", "-j", "clients"))))
    return {"poster_px": {"media:1": series, "media:5": movie, "media:4037": None},
            "detached_poster_px": detached_movie, "detached_selection": "anime/media:5",
            "retained_query": QUERY, "ended_on_close": edited_id}


def media(ctx, artwork=None):
    path = ctx.runtime / "night-transit.png"
    source = art.sleeve()
    source.save(path)
    events = ctx.runtime / "player-events"
    cmd = [sys.executable, HERE.parent / "native_parity/player.py", path, str(ctx.bus_pid)]
    with events.open("wb") as sink, running(cmd, stdout=sink) as player:
        output("gdbus", "wait", "--session", "--timeout=5", MPRIS_NAME)
        owner = output("gdbus", "call", "--session", "--dest", "org.freedesktop.DBus",
                       "--object-path", "/org/freedesktop/DBus", "--method",
                       "org.freedesktop.DBus.GetConnectionUnixProcessID", MPRIS_NAME)
        require(owner.decode().strip() == f"(uint32 {player.pid},)", "wrong MPRIS owner")

        def track(state):
            m = ctx.status().get("media") or {}
            return (m.get("status"), m.get("player"), m.get("title"), m.get("artist"),
                    m.get("album"), m.get("art_url")) == (
                state, "turntable", "Night Transit", "Luna Vale", "After Hours", path.as_uri())

        wait("private MPRIS track and art URL", lambda: track("Playing"))
        width, height = ctx.size
        center = width // 2
        origin = center - 850
        ctx.point(center, height // 2)

        def painted(expanded, side="right"):
            island = ctx.status()["windows"].get(ctx.monitor, {})
            slots = island.get("circles", {}).get("slots", [])
            index = 0 if side == "left" else 1
            if len(slots) != 2 or slots[1 - index]["module"] == "media":
                return None
            slot = slots[index]
            if slot["module"] != "media" or slot.get("mode") != ("hoverexpanded" if expanded else "compact"):
                return None
            rect = slot.get("frame")
            namespace = f"mithshell-circle-{side}" if ctx.backend != "gtk" else ctx.island
            layers = dict(mapped_layers(namespace))
            host = layers.get(ctx.monitor)
            if rect is None or host is None:
                return None
            if ctx.backend != "gtk" and side == "left" and mapped_layers("mithshell-circle-right"):
                return None
            x, y, w, h = (round(rect[key]) for key in ("x", "y", "width", "height"))
            # GTK slots are window-relative; native slots are output-relative.
            # Use the actual frame so adjoining shadows cannot merge the pill
            # and circle into one candidate. Geometry alone proves no paint.
            if ctx.backend == "gtk":
                x += host["x"]
                y += host["y"]
            if not (host["x"] <= x and x + w <= host["x"] + host["w"]
                    and host["y"] <= y and y + h <= host["y"] + host["h"]):
                return None
            gap = (x - center if side == "right" else center - (x + w)) - island["width"] / 2
            if not 0 < gap < 60 or (w > 170 and h > 90) != expanded:
                return None
            if not expanded and (abs(w - h) > 4 or h > 90):
                return None
            if match := art.circular_art(frame((x, y, w, h)), (0, 0, w, h), source):
                ax, ay, diameter = match
                return (x - origin, y, x + w - origin, y + h), (x + ax - origin, y + ay, diameter)

        def open_transport():
            (left, top, right, bottom), (_, _, small) = wait(
                "right-hand compact circle contains the clipped source sleeve", lambda: painted(False))
            ctx.point(origin + (left + right) // 2, (top + bottom) // 2)
            (left, top, right, bottom), (_, _, large) = wait(
                "hover-expanded card contains the same clipped sleeve", lambda: painted(True))
            require(large >= 2 * small, "expanded card did not enlarge the artwork")
            # The middle transport is centered in the column beside the sleeve.
            x = origin + (left + large + right) // 2
            y = top + round((bottom - top) * .56)
            return small, large, (x, y)

        if artwork:
            # Hooks start compact; only open on demand so motion probes can
            # arrange their CSS and observe the first hover themselves.
            return artwork(ctx, painted, track, events, open_transport)
        small, large, button = open_transport()
        ctx.config.write_text('[circles]\nleft="media"\nright="media"\n')
        rejected = subprocess.run([ctx.binary, "reload"], capture_output=True, text=True, timeout=7)
        require(rejected.returncode != 0 and "circles" in (rejected.stdout + rejected.stderr).lower(),
                f"duplicate circle assignment was not rejected: {rejected.stdout} {rejected.stderr}")
        wait("invalid reload leaves the expanded artwork and player in place", lambda: painted(True))
        for state, expected in (("Paused", ["Paused"]), ("Playing", ["Paused", "Playing"])):
            ctx.point(*button, click=True)
            wait(f"painted transport calls MPRIS and shell reports {state}",
                 lambda: events.read_text().splitlines() == expected and track(state))
            wait("artwork retained across playback change", lambda: painted(True))
        ctx.point(center, height // 2)
        wait("pointer leave restores compact artwork", lambda: painted(False))
        configure(ctx.config, ctx.monitor, 0, side="left")
        ctx.cli("reload")
        wait("live configuration moves the painted media circle to the left", lambda: painted(False, "left"))
        return {"circle_diameter_px": small, "hover_diameter_px": large, "track": "Night Transit",
                "playback": ["Playing", *events.read_text().splitlines()], "duplicate_assignment": "rejected",
                "side_after_reload": "left"}


def outputs(ctx):
    fresh = "PARITY-2"
    configure(ctx.config, fresh, 1)
    ctx.cli("reload")

    def only(*names):
        status = ctx.status()
        require((status["system"]["battery"] or {}).get("percent") == 51, "reload/hotplug lost --test-battery")
        return sorted(status["windows"]) == sorted(names) == sorted(name for name, _ in mapped_layers(ctx.island))

    wait("unknown configured connector has no fallback island", only)
    require(output("hyprctl", "output", "create", "headless", fresh).strip() == b"ok",
            "compositor refused private output creation")
    wait("compositor advertises the new connector", lambda: fresh in ctx.monitors())
    try:
        wait("only hotplugged named connector has an island", lambda: only(fresh))
    except RuntimeError as exc:
        islands = [name for name, _ in mapped_layers(ctx.island)]
        raise RuntimeError(f"{exc}; outputs={list(ctx.monitors())}, "
                           f"shell windows={list(ctx.status()['windows'])}, mapped islands={islands}") from exc
    ctx.cli("open", "--monitor", fresh)
    wait("dashboard targets the new connector", lambda: ctx.status()["windows"][fresh]["view"] == "dashboard")
    require(output("hyprctl", "output", "remove", fresh).strip() == b"ok", "compositor refused private unplug")
    wait("compositor removed the new connector", lambda: fresh not in ctx.monitors())
    wait("hot-unplug removes island", only)
    configure(ctx.config, ctx.monitor, 1)
    ctx.cli("reload")
    wait("restored connector has exactly one island", lambda: only(ctx.monitor))
    return {"hotplug": fresh, "targeted_view": "dashboard", "restored": ctx.monitor, "retained_battery": 51}


class Fixture:
    def __init__(self, runtime, binary, backend, bus_pid, pointer, server):
        self.runtime, self.binary, self.bus_pid = runtime, binary, bus_pid
        self.backend = backend
        self.pointer, self.server = pointer, server
        self.island = "mithshell" if backend == "gtk" else "mithshell-island"
        self.config = runtime / "gate.toml"
        monitors = wait("private output", self.monitors)
        monitor, = monitors.values()
        require((monitor["x"], monitor["y"], monitor["scale"], monitor["transform"]) == (0, 0, 1, 0),
                "expected single unrotated, scale-one private output")
        self.size = monitor["width"], monitor["height"]
        self.monitor = monitor["name"]

    @staticmethod
    def monitors():
        return {m["name"]: m for m in json.loads(output("hyprctl", "-j", "monitors"))}

    def point(self, x, y, click=False):
        output(self.pointer, *map(str, (x, y, *self.size)), *(() if click else ("move",)))

    def cli(self, *args):
        return output(self.binary, *args)

    def status(self):
        return json.loads(self.cli("status", "--json"))["data"]


GATES = {"anime": anime, "media": media, "outputs": outputs}


def inside(backend, binary, gate, *, artwork=None, animations=False, desktop=None, monitor=None):
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    nested_pid = os.environ.get("MITHSHELL_NESTED_PID", "")
    require(nested_pid.isdecimal() and runtime.is_absolute(), "private harness required")
    parent_line = f"PPid:\t{os.getppid()}"
    require(parent_line in Path(f"/proc/{nested_pid}/status").read_text().splitlines(),
            "expected a compositor launched by this private harness")
    pointer = Path(os.environ["MITHSHELL_PRIVATE_POINTER"]).resolve(strict=True)
    require(pointer == runtime / "pointer", "unexpected pointer helper")
    require(runtime.stat().st_uid == os.geteuid() and runtime.stat().st_mode & 0o077 == 0,
            "expected an owner-only harness runtime")
    smoke["private_environment"](runtime)  # Verifies Wayland and hyprctl peers before any input/capture.
    os.environ.update(GDK_BACKEND="wayland", GTK_A11Y="none", GSETTINGS_BACKEND="memory",
                      MITHSHELL_SOCKET=str(runtime / ("shell-" + secrets.token_hex(16))),
                      TARRAGON_UI_SOCKET=str(runtime / ("tg-" + secrets.token_hex(16))))
    with private_bus(runtime) as bus_pid, socket.socket() as dead, socket.socket(socket.AF_UNIX) as server:
        server.bind(os.environ["TARRAGON_UI_SOCKET"])
        server.listen(1)
        server.settimeout(8)
        dead.bind(("127.0.0.1", 0))
        for key in ("http_proxy", "https_proxy", "all_proxy"):
            os.environ[key] = os.environ[key.upper()] = f"http://127.0.0.1:{dead.getsockname()[1]}"
        ctx = Fixture(runtime, binary, backend, bus_pid, pointer, server)
        if monitor is not None:
            ctx.monitor = monitor
        if (runtime / "hyprland.lua").is_file():
            output("hyprctl", "eval", "hl.config({misc={background_color=0xff303645,disable_watchdog_warning=true},"
                   "debug={suppress_errors=true,vfr=false,damage_tracking=0},animations={enabled=false}})")
            output("hyprctl", "dismissnotify", "-1")
        configure(ctx.config, ctx.monitor, 0 if gate == "media" else 1)
        sandbox = smoke["daemon_sandbox"](runtime, binary, private_tmp=True)
        # GdkPixbuf/glycin launches a child sandbox to decode file previews.
        cmd = [*sandbox, "--ro-bind", shutil.which("bwrap"), "/helpers/bwrap", "--unshare-pid",
               "--unshare-uts", "--hostname", "studio", "--", "/mithshell", "daemon", "--config",
               ctx.config, "--test-battery", "51"]
        if not animations:
            cmd.append("--no-animations")
        with (desktop() if desktop else nullcontext()), (runtime / "shell.log").open("w") as log, \
                running(cmd, stdout=log, stderr=subprocess.STDOUT) as daemon:
            wait("mapped shell startup", lambda: dict(mapped_layers(ctx.island)).get(ctx.monitor), 25, daemon)
            with socket.socket(socket.AF_UNIX) as sock:
                sock.connect(os.environ["MITHSHELL_SOCKET"])
                ctx.daemon_peer = peer_credentials(sock)
                pid, uid = ctx.daemon_peer
                require(uid == os.geteuid() and os.getpgid(pid) == os.getpgrp() and Path(f"/proc/{pid}/exe").samefile(binary),
                        "shell IPC peer is not the supplied binary")
            if artwork:
                return GATES[gate](ctx, artwork=artwork)
            return GATES[gate](ctx)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for backend in ("gtk", "gpui", "rune"):
        parser.add_argument("--" + backend, type=Path, help="built binary to check")
    parser.add_argument("--gate", choices=GATES, action="append", help="run only these gates (repeatable)")
    args = parser.parse_args()
    binaries = {k: v.resolve() for k in ("gtk", "gpui", "rune") if (v := getattr(args, k))}
    if not binaries or not all(v.is_file() and os.access(v, os.X_OK) for v in binaries.values()):
        parser.error("supply --rune, --gpui or --gtk with executable paths")
    keep = ("PATH", "TMPDIR", "MITHSHELL_TEST_WESTON", "MITHSHELL_TEST_NESTED_COMPAT",
            "LD_LIBRARY_PATH", "VK_DRIVER_FILES", "VK_ICD_FILENAMES", "LIBGL_ALWAYS_SOFTWARE")
    env = {k: os.environ[k] for k in keep if k in os.environ}
    env.update(HOME=env.get("TMPDIR", "/tmp"), PYTHONDONTWRITEBYTECODE="1", LC_ALL="C.UTF-8")
    failed = False
    for backend, binary in binaries.items():
        for gate in args.gate or GATES:
            cmd = [sys.executable, HERE.with_name("run-outside-dismiss-hyprland.py"), "--private-client",
                   sys.executable, HERE, "--inside", backend, binary, gate]
            result = subprocess.run(cmd, env=env, capture_output=True, text=True)
            try:
                record = json.loads(result.stdout)
            except ValueError:
                record = None
            if record is None or (result.returncode and record["ok"]):
                record = {"ok": False, "error": "private harness failed"}
                print(result.stderr[-2400:], file=sys.stderr)
            print(json.dumps({"backend": backend, "gate": gate, **record}), flush=True)
            failed |= not record["ok"]
    return int(failed)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--inside"]:
        try:
            print(json.dumps({"ok": True, "evidence": inside(*sys.argv[2:])}))
        except Exception as exc:
            print(json.dumps({"ok": False, "error": str(exc)}))
            sys.exit(1)
    else:
        sys.exit(main())

#!/usr/bin/env python3
r"""From the repository root, with an integrated GPUI binary:

    python3 scripts/run-outside-dismiss-hyprland.py --private-client \
        python3 src/gpui_shell/layers/tests/native.py /absolute/path/to/mithshell

The smoke fixture verifies both compositor socket peers before starting the
sandbox, private D-Bus, or any pointer/keyboard client. Also requires wev.
"""
import importlib.util
import inspect
import json
import os
from pathlib import Path
import subprocess
import time


SCRIPTS = Path(__file__).resolve().parents[4] / "scripts"
spec = importlib.util.spec_from_file_location("smoke", SCRIPTS / "smoke-gpui-shell.py")
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)
output = smoke.output
TOP, OVERLAY = 2, 3
BUS = "org.freedesktop.Notifications"


def run(configure, exercise):
    def configure_shell(path, connector, **_):
        configure(path, connector)

    # The circles fixture exposes these two hooks as arguments; older smoke
    # fixtures resolve the same functions from the module at call time.
    if "configure_fixture" in inspect.signature(smoke.main).parameters:
        smoke.main(configure_shell, exercise)
    else:
        smoke.configure, smoke.exercise = configure_shell, exercise
        smoke.main()


def configure(path, connector):
    path.write_text(f"""[shell]
monitors = [{json.dumps(connector)}]
scale = 1
[shell.monitor_scales]
MS-SEARCH-2 = 1.25
[notifications]
position = "pill"
overlay_over_fullscreen = "normal"
fullscreen_strategy = "ignore"
[tray]
enabled = false
""")


class Shell:
    def __init__(self, binary, config, monitor, process):
        self.binary = binary
        self.config = config
        self.name = monitor["name"]
        assert (monitor["x"], monitor["y"], monitor["scale"]) == (0, 0, 1)
        self.screen = monitor["width"], monitor["height"]
        self.runtime = Path(os.environ["XDG_RUNTIME_DIR"])
        self.process = process

    def wait(self, label, probe, seconds=8):
        return smoke.wait(label, probe, seconds, self.process)

    def command(self, *args):
        return output(self.binary, *args)

    def status(self):
        return json.loads(self.command("status", "--json"))["data"]

    def island(self):
        return self.status()["windows"].get(self.name, {})

    def layer(self, name, level, connector=None):
        layers = json.loads(output("hyprctl", "-j", "layers")).get(connector or self.name, {})
        matches = [l for l in layers.get("levels", {}).get(str(level), [])
                   if l["namespace"] == "mithshell-" + name and l.get("mapped", True)]
        if name == "dismiss":
            assert len(matches) <= 1, "multiple mapped catchers on one output"
        return next(iter(matches), None)

    def pointer(self, x, y, move=False, screen=None):
        args = [self.runtime / "pointer", *map(str, (int(x), int(y), *(screen or self.screen)))]
        output(*args, *(["move"] if move else []))

    def idle(self):
        return (self.layer("island", TOP) and self.island().get("view") == "compact"
                and not self.layer("dismiss", TOP))

    def panel(self, view):
        island = self.layer("island", OVERLAY)
        catcher = self.layer("dismiss", TOP)
        if not (self.island().get("view") == view and island and catcher and island["h"] > 150):
            return None
        assert tuple(catcher[k] for k in ("x", "y", "w", "h")) == (0, 0, *self.screen)
        return island

    def notify(self, urgency, timeout):
        reply = output("gdbus", "call", "--session", "--dest", BUS,
                       "--object-path", "/org/freedesktop/Notifications", "--method", BUS + ".Notify",
                       "layers", "0", "", "Layer test", "", "[]",
                       f'{{"urgency": <byte {urgency}>}}', str(timeout))
        return int(reply.decode().split("uint32 ")[1].split(",")[0])


def pages(shell):
    width, height = shell.screen
    for view, command in [("dashboard", "open"), ("weather", "weather")]:
        for action in ["edge", "corner", "Escape"]:
            shell.command(command, "--monitor", shell.name)
            panel = shell.wait(view, lambda: shell.panel(view))
            if action == "edge":
                state = shell.island()
                shell.pointer(panel["x"] + panel["w"] // 2,
                              panel["y"] + state["y"] + state["height"] // 2)
                assert shell.panel(view), "inside click dismissed the page"
                shell.pointer(width - 3, height - 4)
            elif action == "corner":
                shell.pointer(panel["x"], panel["y"])
            else:
                output("wtype", "-k", "Escape")
            shell.wait(f"{view} dismissed by {action}", shell.idle)


def launchers(shell, server):
    width, height = shell.screen
    with server.accept()[0] as peer, peer.makefile("rb") as incoming:
        peer.settimeout(6)
        assert json.loads(incoming.readline())["type"] == "status"
        peer.sendall(b'{"type":"status"}\n')
        shell.wait("TarraGon", lambda: shell.status()["tarragon"]["connected"])

        def expect_query(expected):
            deadline = time.monotonic() + 6
            while time.monotonic() < deadline:
                request = json.loads(incoming.readline(65537))
                if request["type"] == "query":
                    text = request["text"]
                    peer.sendall((json.dumps({"type": "ack", "query_id": text}) + "\n").encode())
                    if text == expected:
                        return
            raise AssertionError(f"launcher did not send query {expected!r}")

        for integrated in (False, True):
            if integrated:
                shell.config.write_text(shell.config.read_text() + '\n[launcher]\npresentation="integrated"\n')
                shell.command("reload")
                shell.wait("reload", shell.idle)
            launcher_without_island(shell, expect_query)
            for action in ["edge", "Escape", "detach"]:
                if integrated and action != "detach":
                    shell.command("open" if action == "edge" else "weather", "--monitor", shell.name)
                shell.command("search", "--monitor", shell.name)
                if integrated:
                    launcher = shell.wait("embedded search", lambda: shell.panel("search"))
                    assert not shell.layer("search", OVERLAY)
                else:
                    launcher = shell.wait("search and raised island", lambda:
                                          shell.layer("island", OVERLAY) and shell.layer("dismiss", TOP)
                                          and shell.layer("search", OVERLAY))
                if integrated and action == "detach":
                    # This time search remounted a resting island; type before clicking it.
                    output("wtype", "-d", "30", "--", "embedded")
                    expect_query("embedded")
                if integrated and action == "Escape":
                    shell.wait("embedded frame settled", lambda: not shell.island()["transition_active"])
                # The integrated panel may reserve transparent space above its painted frame.
                y = shell.island().get("y", 0) if integrated else 0
                shell.pointer(launcher["x"] + launcher["w"] // 2, launcher["y"] + y + 86)
                island = shell.island()
                assert island["search_open"], (integrated, action, launcher, island)
                if action == "edge":
                    shell.pointer(9, height - 8)
                elif action == "Escape":
                    if integrated:
                        # The click above is outside the editor, but must not
                        # transfer focus to the island that hosts the launcher.
                        output("wtype", "-d", "30", "--", "escfocus")
                        expect_query("escfocus")
                    output("wtype", "-k", "Escape")
                else:
                    output("wtype", "-M", "ctrl", "-M", "shift", "-k", "o")
                    shell.wait(f"keyboard on {integrated=} detached toplevel", lambda:
                               (active := json.loads(output("hyprctl", "-j", "activewindow")))
                               and active["class"] == "mithshell-launcher" and active["mapped"]
                               and not active["xwayland"])
                shell.wait(f"release {integrated=} search and catcher after {action}",
                           lambda: shell.idle() and not shell.layer("search", OVERLAY)
                           and (action == "detach" or not shell.island()["search_open"]))
                if action == "detach":
                    # Check actual key delivery after the exclusive island was removed.
                    output("wtype", "-M", "ctrl", "-k", "a", "-m", "ctrl", "--", "detached")
                    expect_query("detached")
                    shell.pointer(width - 3, height - 4)
                    assert shell.island()["launcher_detached"]
                    shell.command("close", "--monitor", shell.name)
                    shell.wait("detached window closed", lambda: not shell.island()["search_open"])


def launcher_without_island(shell, expect_query):
    hot = "MS-SEARCH-2"
    output("hyprctl", "output", "create", "headless", hot)
    focus = (f'hl.dsp.focus({{monitor="{hot}"}})' if (shell.runtime / "hyprland.lua").exists()
             else f"focusmonitor {hot}")
    output("hyprctl", "dispatch", focus)
    shell.wait("focus on output without island", lambda: any(
        m["name"] == hot and m["focused"] for m in shell.status()["hyprland"]["monitors"]))
    shell.command("search", "--monitor", "focused")
    launcher = shell.wait("standalone launcher", lambda: shell.layer("search", OVERLAY, hot))
    # The standalone host is 620 logical pixels tall before the output override.
    assert launcher["h"] == 775, launcher
    assert shell.island()["scale"] == 1
    assert set(shell.status()["windows"]) == {shell.name}
    assert not shell.layer("island", TOP, hot) and not shell.layer("island", OVERLAY, hot)
    output("wtype", "-d", "30", "--", "standalone")
    expect_query("standalone")
    shell.command("close", "--monitor", hot)
    shell.wait("standalone launcher closed", lambda: not shell.layer("search", OVERLAY, hot))
    shell.command("search", "--monitor", "all")
    shell.wait("launchers on both outputs", lambda: shell.layer("search", OVERLAY, hot)
               and shell.island().get("search_open"))
    shell.command("close", "--monitor", "all")
    shell.wait("both launchers closed", lambda: shell.idle() and not shell.layer("search", OVERLAY, hot))
    shell.command("search", "--monitor", hot)
    shell.wait("standalone launcher reopened", lambda: shell.layer("search", OVERLAY, hot))
    output("hyprctl", "output", "remove", hot)
    shell.wait("unplug releases standalone launcher", shell.idle)


def fullscreen(shell):
    log = shell.runtime / "wev.log"
    with log.open("w") as events:
        client = subprocess.Popen(["stdbuf", "-oL", "wev"], stdout=events, stderr=events)
        try:
            shell.wait("private fullscreen witness", lambda:
                       json.loads(output("hyprctl", "-j", "activewindow")).get("pid") == client.pid)
            dispatch = "hl.dsp.window.fullscreen({})" if (shell.runtime / "hyprland.lua").exists() else "fullscreen"
            output("hyprctl", "dispatch", dispatch)
            shell.wait("fullscreen observed", lambda: shell.status()["hyprland"]["monitors"][0]["fullscreen"])
            output("gdbus", "wait", "--session", "--timeout=5", BUS)
            shell.pointer(30, shell.screen[1] - 20, move=True)
            for urgency in (0, 1):  # Low embeds; Normal gets its own fullscreen pill.
                for live in (True, False):
                    start = time.monotonic()
                    shell.command("osd", "volume", "--value", "42", "--timeout",
                                  "2200" if live else "700", "--monitor", shell.name)
                    osd = shell.wait("passive OSD", lambda: shell.layer("osd-overlay", OVERLAY))
                    assert shell.island()["osd_overlay_visible"]
                    assert shell.layer("island", TOP) and not shell.layer("dismiss", TOP)
                    if urgency == 0 and live:
                        x, y = osd["x"] + osd["w"] // 2, osd["y"] + osd["h"] // 2
                        shell.pointer(x, y)
                        output("wtype", "-k", "x")
                        shell.wait("pointer and keyboard pass through OSD",
                                   lambda: "button: 272" in log.read_text() and "sym: x " in log.read_text())
                        shell.pointer(30, shell.screen[1] - 20, move=True)
                    shell.notify(urgency, 1250)

                    def pill():
                        if urgency:
                            return shell.layer("notification-overlay", OVERLAY)
                        return shell.island()["view"] == "notification"

                    shell.wait("pill replaces OSD", lambda: pill() and not shell.layer("osd-overlay", OVERLAY))
                    assert not shell.island()["osd_overlay_visible"]
                    shell.wait("pill expires", lambda: not pill())
                    if live:
                        shell.wait("still-live OSD restored", lambda: shell.layer("osd-overlay", OVERLAY))
                        shell.wait("original OSD deadline", lambda: not shell.layer("osd-overlay", OVERLAY))
                        assert time.monotonic() - start < 3.1, "pill restarted the 2.2-second OSD timeout"
                    else:
                        assert not shell.layer("osd-overlay", OVERLAY), "expired OSD was restored"
            shell.command("open", "--monitor", shell.name)
            shell.wait("fullscreen dashboard", lambda: shell.panel("dashboard"))
            shell.pointer(30, shell.screen[1] - 20)
            shell.wait("dashboard releases exclusive keyboard", shell.idle)
            output("wtype", "-k", "q")
            shell.wait("client receives keys again", lambda: "sym: q " in log.read_text())
        finally:
            client.terminate()
            client.wait(timeout=3)


def hotplug(shell):
    hot = "MS-LAYER-2"
    width, height = shell.screen
    shell.config.write_text(shell.config.read_text().replace(json.dumps([shell.name]), json.dumps([shell.name, hot])))
    shell.command("reload")
    lua = shell.runtime / "hyprland.lua"
    config = lua if lua.is_file() else shell.runtime / "hyprland.conf"
    original = config.read_text()

    def mode(scale, transform, resolution="1280x960"):
        if config == lua:
            setting = (f'hl.monitor({{ output="{hot}", mode="{resolution}@60", position="{width}x0", '
                       f'scale={scale}, transform={transform} }})')
        else:
            setting = f"monitor = {hot},{resolution}@60,{width}x0,{scale},transform,{transform}"
        config.write_text(original + "\n" + setting + "\n")
        output("hyprctl", "reload")

    def fitted(expected):
        catcher = shell.layer("dismiss", TOP, hot)
        return catcher and tuple(catcher[k] for k in ("x", "y", "w", "h")) == expected

    mode(1, 0)
    output("hyprctl", "output", "create", "headless", hot)
    shell.wait("island on added output", lambda: shell.layer("island", TOP, hot))
    shell.command("open", "--monitor", hot)
    shell.wait("unscaled catcher", lambda: fitted((width, 0, 1280, 960)))
    assert shell.layer("dismiss", TOP), "the neighboring output also needs a catcher"
    mode(1.25, 1)
    shell.wait("live scaled and rotated catcher", lambda: fitted((width, 0, 768, 1024)))
    # Changing only the transform doesn't necessarily change wl_output.mode or scale.
    mode(1.25, 0)
    shell.wait("transform-only update", lambda: fitted((width, 0, 1024, 768)))
    mode(1.25, 0, "1000x750")
    shell.wait("mode-only update", lambda: fitted((width, 0, 800, 600)))
    screen = width + 800, max(height, 600)
    shell.pointer(80, 80, screen=screen)
    shell.wait("neighbor press dismisses dashboard", lambda: not shell.layer("dismiss", TOP, hot))
    shell.command("open", "--monitor", hot)
    shell.wait("catcher reopened", lambda: fitted((width, 0, 800, 600)))
    shell.pointer(width + 797, 597, screen=screen)
    shell.wait("far edge on the correct output dismisses", lambda: not shell.layer("dismiss", TOP, hot))
    shell.command("open", "--monitor", hot)
    shell.wait("catcher reopened", lambda: fitted((width, 0, 800, 600)))
    output("hyprctl", "output", "remove", hot)
    shell.wait("unplug releases owner", lambda: set(shell.status()["windows"]) == {shell.name} and shell.idle())


def exercise(binary, config, monitor, _desktop, server, process):
    shell = Shell(binary, config, monitor, process)
    shell.wait("initial island", shell.idle, 25)
    pages(shell)
    launchers(shell, server)
    fullscreen(shell)
    hotplug(shell)
    print("PASS: native page/search dismissal, detached focus, both pill placements and original OSD deadline, "
          "exact per-output bounds across mode, scale, rotation and unplug.")


if __name__ == "__main__":
    run(configure, exercise)

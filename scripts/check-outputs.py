#!/usr/bin/env python3
r"""Check native output discovery before Hyprland IPC is available.

    python3 scripts/run-outside-dismiss-hyprland.py --private-client \
        python3 scripts/check-outputs.py /absolute/path/to/mithshell
"""
import json
import os
import socket
from contextlib import contextmanager
from pathlib import Path
import runpy
import subprocess
import sys


def main(binary):
    pointer = os.environ["MITHSHELL_PRIVATE_POINTER"]
    smoke = runpy.run_path(str(Path(__file__).with_name("smoke-shell.py")))
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    # Checks SO_PEERCRED on the nested Wayland and Hyprland control sockets.
    smoke["private_environment"](runtime)
    output, wait = smoke["output"], smoke["wait"]
    primary, = wait("initial private output", lambda: json.loads(output("hyprctl", "-j", "monitors")))
    first, second, renamed = primary["name"], "OUTPUT-2", "OUTPUT-RENAMED"
    config = runtime / "outputs.toml"
    command = [*smoke["daemon_sandbox"](runtime, binary, private_tmp=True), "--chdir", "/fixture",
               "--", "/mithshell", "daemon", "--no-animations", "--config", config]

    def configure(name):
        config.write_text(f'[shell]\nmonitors = [{json.dumps(name)}]\nscale = 1\n')

    @contextmanager
    def daemon(signature, inherited=None, *, globals_enabled=False):
        env = dict(os.environ)
        pass_fds = ()
        if inherited:
            env["WAYLAND_SOCKET"] = str(inherited.fileno())
            pass_fds = (inherited.fileno(),)
        if signature is None:
            del env["HYPRLAND_INSTANCE_SIGNATURE"]
        else:
            env["HYPRLAND_INSTANCE_SIGNATURE"] = signature
        with (runtime / "outputs.log").open("w+") as log:
            flags = [] if globals_enabled else ["--no-global-services"]
            process = subprocess.Popen([*command, *flags], env=env, stdout=log, stderr=log, pass_fds=pass_fds)
            try:
                yield process
            except Exception:
                log.seek(0)
                print(log.read()[-5000:], file=sys.stderr)
                raise
            finally:
                process.terminate()
                process.wait(timeout=5)

    def status():
        return json.loads(output(binary, "status", "--json"))["data"]

    def only(process, *names):
        def ready():
            mapped = [name for name, _ in smoke["mapped_layers"]("mithshell-island", ("2", "3"))]
            return sorted(mapped) == sorted(names) and set(names) == set(status()["windows"])
        wait(f"exactly {names} in status and mapped layers", ready, seconds=20, process=process)

    def create(name):
        output("hyprctl", "output", "create", "headless", name)

    def remove(name):
        output("hyprctl", "output", "remove", name)

    create(second)
    configure(second)
    with daemon(None) as process:
        only(process, second)
        assert not status()["hyprland"]["monitors"]
        output(binary, "open", "--monitor", second)
        output("wlr-randr", "--output", second, "--scale", "2")
        wait("new output scale", lambda: any(m["name"] == second and m["scale"] == 2
             for m in json.loads(output("hyprctl", "-j", "monitors"))), process=process)
        only(process, second)
        assert status()["windows"][second]["view"] == "dashboard"
        remove(second)
        only(process)
        # A Wayland name is immutable for the life of a wl_output. A rename
        # replaces the global. Neither the first nor the renamed output matches.
        create(renamed)
        wait("renamed output", lambda: renamed in {m["name"] for m in
             json.loads(output("hyprctl", "-j", "monitors"))}, process=process)
        only(process)
        create(second)
        only(process, second)
        configure("*")
        output(binary, "reload")
        only(process, first, second, renamed)
    print("PASS: no signature; exact selection, scale, removal, rename, re-add, and wildcard.")

    wait("first daemon's surfaces to close", lambda: not smoke["mapped_layers"]("mithshell-island"))
    signature = "delayed-private-ipc"
    with socket.socket(socket.AF_UNIX) as inherited:
        inherited.connect(str(runtime / os.environ["WAYLAND_DISPLAY"]))
        with daemon(signature, inherited) as process:
            only(process, first, second, renamed)
            assert not status()["hyprland"]["monitors"]
            output(binary, "open", "--monitor", renamed)
            # Make the checked private sockets reachable only after mapping is proven.
            (runtime / "hypr" / signature).symlink_to(os.environ["HYPRLAND_INSTANCE_SIGNATURE"])
            wait("delayed private Hyprland snapshot", lambda: {m["name"] for m in
                 status()["hyprland"]["monitors"]} == {first, second, renamed}, process=process)
            only(process, first, second, renamed)
            assert status()["windows"][renamed]["view"] == "dashboard"
    print("PASS: invalid signature at startup; late IPC preserves mapped windows and open dashboard.")

    wait("second daemon's surfaces to close", lambda: not smoke["mapped_layers"]("mithshell-island"))
    remove(second)
    remove(renamed)
    check_auto_scale(runtime, binary, daemon, first, config, pointer, status, smoke)

    env = dict(os.environ, WAYLAND_DISPLAY="parent")  # Private Weston lacks layer-shell.
    isolated = [*command, "--no-global-services"]
    result = subprocess.run(isolated, env=env, timeout=10, capture_output=True, text=True)
    assert result.returncode == 1 and "zwlr_layer_shell_v1" in result.stderr, result.stderr
    print("PASS: compositor without layer-shell reports a startup error.")
    with socket.socket(socket.AF_UNIX) as inherited:
        inherited.connect(str(runtime / os.environ["WAYLAND_DISPLAY"]))
        result = subprocess.run(isolated, env=dict(env, WAYLAND_SOCKET=str(inherited.fileno())),
                                pass_fds=(inherited.fileno(),), timeout=10, capture_output=True, text=True)
        assert result.returncode == 1 and "different compositors" in result.stderr, result.stderr
    print("PASS: inherited Wayland socket cannot be paired with a different compositor's registry.")


def check_auto_scale(runtime, binary, daemon, source, config, pointer, status, smoke):
    # Use a private, activation-free bus for an actual below-pill delivery.
    private_bus = runpy.run_path(str(Path(__file__).with_name("check-native-parity.py")))["private_bus"]
    output, wait = smoke["output"], smoke["wait"]
    monitor = lambda: next(m for m in json.loads(output("hyprctl", "-j", "monitors"))
                           if m["name"] == source)
    assert monitor()["width"] == 3840 and monitor()["scale"] == 1
    config.write_text(f'[shell]\nmonitors = [{json.dumps(source)}]\nscale = 0\ntop_margin = 20\n'
                      '[notifications]\nposition = "below-pill"\ngap = 8\n'
                      '[tray]\nenabled = false\n[voice]\nenabled = false\n')
    bus = "org.freedesktop.Notifications"
    with private_bus(runtime), daemon(os.environ["HYPRLAND_INSTANCE_SIGNATURE"],
                                      globals_enabled=True) as process:
        def geometry(scale, pill_top, notice_top, view):
            layers = smoke["mapped_layers"]("mithshell-island")
            # The surface has 40 px room for shadows around the toasts.
            toast = {name: layer | {"y": layer["y"] + 40}
                     for name, layer in smoke["mapped"]("mithshell-notifications").items()}
            if len(layers) != 1 or layers[0][0] != source or set(toast) != {source}:
                return None
            window = status()["windows"].get(source, {})
            island = layers[0][1]
            if (window.get("view") == view and abs(window.get("scale", 0) - scale) < .001
                    and island["y"] == 0 and window.get("y") == pill_top
                    and toast[source]["y"] == notice_top
                    and island["w"] == window["surface_width"] and island["h"] == window["surface_height"]):
                return island, toast[source]

        wait("private source island", lambda: source in smoke["mapped"]("mithshell-island"), process=process)
        wait("private source routing", lambda: any(m["name"] == source and m["focused"]
             for m in status()["hyprland"]["monitors"]), process=process)
        output("gdbus", "wait", "--session", "--timeout=5", bus)
        output("gdbus", "call", "--session", "--dest", bus, "--object-path",
               "/org/freedesktop/Notifications", "--method", bus + ".Notify", "fixture", "0", "",
               "Retained geometry witness", "", "[]", '{"resident": <true>}', "0")
        output(binary, "open", "--monitor", source)
        before, before_toast = wait("scaled dashboard and below-pill", lambda: geometry(1.45, 50, 87, "dashboard"),
                                    process=process)
        history = status()["notifications"]
        assert len(history) == 1 and history[0]["summary"] == "Retained geometry witness"
        output("wlr-randr", "--output", source, "--scale", "1.25")
        after, after_toast = wait("same dashboard with rescaled live layers",
                                  lambda: geometry(1.2, 41, 72, "dashboard"), process=process)
        assert before["address"] == after["address"] and after["h"] < before["h"], (before, after)
        assert status()["notifications"] == history
        output("wlr-randr", "--output", source, "--transform", "90")
        rotated, rotated_toast = wait("transform-only logical width change",
                                      lambda: geometry(1, 34, 60, "dashboard"), process=process)
        assert before["address"] == rotated["address"]
        assert status()["notifications"] == history
        # Click the header's new center through the
        # compositor, which must use the recalculated input region.
        window = status()["windows"][source]
        output(pointer, *map(str, (rotated["x"] + rotated["w"] // 2,
                                  rotated["y"] + window["y"] + 16, 1728, 3072)))
        wait("rescaled header receives click", lambda: status()["windows"][source]["view"] == "compact",
             process=process)
        print("PASS: same dashboard surface "
              f"{before['w']}x{before['h']}+{before['y']} → {after['w']}x{after['h']}+{after['y']} "
              f"→ {rotated['w']}x{rotated['h']}+{rotated['y']}; below-pill y {before_toast['y']} "
              f"→ {after_toast['y']} → {rotated_toast['y']}; retained history, native input.")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not Path(sys.argv[1]).is_absolute():
        sys.exit(__doc__)
    main(sys.argv[1])

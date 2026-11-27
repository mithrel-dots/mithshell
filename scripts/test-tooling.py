#!/usr/bin/env python3
"""Safe tooling regressions: no real builds, UI clients, or services are run."""

import contextlib
import io
import itertools
import json
import os
from pathlib import Path
import runpy
import shutil
import signal
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
from xml.etree import ElementTree


ROOT = Path(__file__).resolve().parents[1]


class BoundaryReached(Exception):
    """Stop a runner before it executes any external command."""


class GtkIsolationTests(unittest.TestCase):
    def test_all_xdg_paths_are_private_and_state_sentinel_survives(self):
        for inherited_state in (False, True):
            with self.subTest(inherited_state=inherited_state), tempfile.TemporaryDirectory() as name:
                sandbox = Path(name)
                scripts = sandbox / "scripts"
                scripts.mkdir()
                runner = scripts / "run-ui-regressions-gtk.py"
                shutil.copy2(ROOT / "scripts" / runner.name, runner)
                home = sandbox / "home"
                gtk = home / ".config/gtk-4.0"
                gtk.mkdir(parents=True)
                (gtk / "gtk.css").write_text("host CSS should never be copied")
                real_state = home / ".local/state"
                real_state.mkdir(parents=True)
                sentinel = real_state / "sentinel"
                sentinel.write_text("untouched")
                keys = ("XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME",
                        "XDG_STATE_HOME", "XDG_RUNTIME_DIR")
                env = {"HOME": str(home)}
                env.update({key: str(real_state) for key in keys if key != "XDG_STATE_HOME"})
                if inherited_state:
                    env["XDG_STATE_HOME"] = str(real_state)

                def inspect_boundary(command, **kwargs):
                    self.assertEqual(command[0], "cargo")
                    isolated = kwargs["env"]
                    for key in (*keys, "TMPDIR"):
                        path = Path(isolated[key])
                        self.assertTrue(path.is_dir(), key)
                        self.assertTrue(path.is_relative_to(sandbox / "target"), key)
                        self.assertEqual(path.stat().st_mode & 0o777, 0o700)
                    # Model the state export performed by reload fixtures.
                    (Path(isolated["XDG_STATE_HOME"]) / "sentinel").write_text("export")
                    self.assertEqual(sentinel.read_text(), "untouched")
                    self.assertFalse((Path(isolated["XDG_CONFIG_HOME"]) / "gtk-4.0").exists())
                    raise BoundaryReached

                with mock.patch.dict(os.environ, env, clear=True), \
                        mock.patch("shutil.which", side_effect=lambda tool: tool), \
                        mock.patch("subprocess.run", side_effect=inspect_boundary) as run:
                    with self.assertRaises(BoundaryReached):
                        runpy.run_path(str(runner), run_name="__main__")
                    run.assert_called_once()
                self.assertEqual(sentinel.read_text(), "untouched")
                self.assertEqual(list((sandbox / "target").iterdir()),
                                 [sandbox / "target/ui-regressions-cargo"])

    def test_default_and_filtered_regressions_use_private_sessions_and_propagate_failure(self):
        future = "test::new_regression"
        native = "ui::island::tests::exclusive_outside_click_routes_through_native_input"
        pinned = "ui::island::tests::dashboard_and_weather_search_outside_dismiss_returns_to_idle"
        live_desktop = {"DISPLAY": ":99", "WAYLAND_DISPLAY": "live-wayland", "WAYLAND_SOCKET": "6",
                        "HYPRLAND_INSTANCE_SIGNATURE": "live-hyprland", "DBUS_STARTER_ADDRESS": "live",
                        "DBUS_STARTER_BUS_TYPE": "session"}
        live_bus = "unix:path=/run/user/1000/bus"
        for filters, expected, result, renderer_loss in (
            ([], [future, pinned], 17, "chromium"),
            ([future], [future], 124, "gtk4-broadwayd"),
            ([future], [], None, None),
            ([future], [future], 0, None),
            ([future], [future], 1, "chromium"),
            ([future], [future], 1, "gtk4-broadwayd"),
            ([future], [future], 1, "connection"),
            ([future], [future], 1, "proc-permission"),
        ):
            with self.subTest(result=result, renderer_loss=renderer_loss), tempfile.TemporaryDirectory() as name:
                sandbox = Path(name)
                (sandbox / "scripts").mkdir()
                runner = sandbox / "scripts/run-ui-regressions-gtk.py"
                shutil.copy2(ROOT / "scripts" / runner.name, runner)
                bus_config = sandbox / "scripts/test-session-bus.conf"
                shutil.copy2(ROOT / "scripts" / bus_config.name, bus_config)
                fixture = sandbox / "test-binary"
                fixture.touch()
                artifact = {"reason": "compiler-artifact", "executable": str(fixture),
                            "target": {"kind": ["lib"]}}
                responses = [subprocess.CompletedProcess([], 0, json.dumps(artifact)),
                             subprocess.CompletedProcess([], 0, f"{native}: test\n{future}: test\n{pinned}: test\n")]
                selected = []
                pids = []
                processes = {}
                port = None

                def start(command, **kwargs):
                    nonlocal port
                    self.assertTrue(kwargs["start_new_session"])
                    self.assertTrue(Path(kwargs["env"]["HOME"]).is_relative_to(sandbox / "target"))
                    process = mock.Mock(pid=1000 + len(pids))
                    pids.append(process.pid)
                    process.poll.return_value = None
                    processes[command[0]] = process
                    if command[0] == "gtk4-broadwayd":
                        port = int(command[command.index("-p") + 1])
                        kwargs["stderr"].write("server log\n")
                    if command[0] == "chromium":
                        kwargs["stderr"].write("browser log\n")
                        self.assertNotIn("--disable-crashpad-for-testing", command)
                        url = command[-1]
                        self.assertTrue(url.startswith("http://127.0.0.1:"))
                        net_log = next(arg.split("=", 1)[1] for arg in command
                                       if arg.startswith("--log-net-log="))
                        location = url.replace("http://", "ws://") if result is not None else "ws://127.0.0.1:0"
                        Path(net_log).write_text(json.dumps({"params": {"headers": [
                            "HTTP/1.1 101 Switching Protocols",
                            f"Sec-WebSocket-Location: {location}/socket",
                            "Sec-WebSocket-Protocol: broadway",
                        ]}}))
                    if command[0] == "dbus-run-session":
                        selected.append(command[4])
                        self.assertEqual(command[2], "--")
                        self.assertEqual(command[1], f"--config-file={bus_config}")
                        config = ElementTree.parse(bus_config).getroot()
                        self.assertEqual({node.tag for node in config}, {"auth", "type", "listen", "policy"})
                        self.assertEqual([node.text for node in config.findall("auth")], ["EXTERNAL"])
                        self.assertEqual(kwargs["env"]["MITHSHELL_PRIVATE_NOTIFICATION_BUS"], "1")
                        self.assertIsNot(kwargs["stdout"], subprocess.PIPE)
                        status = result if selected == expected and result != 1 else 0
                        if selected == expected and renderer_loss in processes:
                            processes[renderer_loss].poll.return_value = -signal.SIGKILL
                        kwargs["stdout"].write("test log\n")
                        if status == 124:
                            status = subprocess.TimeoutExpired(command, 120)
                        process.wait.side_effect = [status, 0]
                    return process

                real_open = open

                def open_sockets(path, *args, **kwargs):
                    if path != "/proc/net/tcp":
                        return real_open(path, *args, **kwargs)
                    if renderer_loss == "proc-permission":
                        raise PermissionError("permission denied")
                    loopback = int.from_bytes(b"\x7f\x00\x00\x01", sys.byteorder)
                    established_port = port ^ 1 if renderer_loss == "connection" else port
                    return io.StringIO(f"sl local_address rem_address st\n"
                                       f"0: {loopback:08X}:{port:04X} 00000000:0000 0A\n"
                                       f"1: {loopback:08X}:{established_port:04X} {loopback:08X}:E411 01\n")

                with mock.patch.dict(os.environ, {**live_desktop, "DBUS_SESSION_BUS_ADDRESS": live_bus,
                                                   "DBUS_SYSTEM_BUS_ADDRESS": live_bus,
                                                   "GTK_THEME": "human-theme"}), \
                        mock.patch("sys.argv", [str(runner), *filters]), \
                        mock.patch("shutil.which", side_effect=lambda tool: tool), \
                        mock.patch("subprocess.run", side_effect=responses) as run, \
                        mock.patch("subprocess.Popen", side_effect=start) as popen, \
                        mock.patch("socket.create_connection"), \
                        mock.patch("time.monotonic", side_effect=itertools.count()), \
                        mock.patch("time.sleep"), mock.patch("signal.signal"), \
                        mock.patch("builtins.open", side_effect=open_sockets), \
                        mock.patch("os.killpg") as kill_group, \
                        contextlib.redirect_stdout(io.StringIO()) as stdout, \
                        contextlib.redirect_stderr(io.StringIO()) as stderr:
                    if result is None:
                        with self.assertRaisesRegex(RuntimeError, "No Broadway WebSocket connection"):
                            runpy.run_path(str(runner), run_name="__main__")
                    else:
                        with self.assertRaises(SystemExit) as exit_info:
                            runpy.run_path(str(runner), run_name="__main__")
                        self.assertEqual(exit_info.exception.code, result)
                self.assertEqual(selected, expected)
                if result == 1:
                    diagnostic = {"chromium": "Chromium exited", "gtk4-broadwayd": "Broadway exited",
                                  "connection": "Broadway WebSocket disconnected",
                                  "proc-permission": "via /proc/net/tcp: permission denied"}[renderer_loss]
                    self.assertIn(diagnostic, stderr.getvalue())
                    self.assertIn("test log", stdout.getvalue())
                    self.assertIn("server log", stderr.getvalue())
                    self.assertIn("browser log", stderr.getvalue())
                self.assertCountEqual(kill_group.call_args_list,
                                      [mock.call(pid, signal.SIGKILL) for pid in pids])
                for call in run.call_args_list + popen.call_args_list:
                    env = call.kwargs["env"]
                    self.assertTrue(live_desktop.keys().isdisjoint(env))
                    self.assertEqual(env["DBUS_SESSION_BUS_ADDRESS"], "disabled:")
                    self.assertEqual(env["DBUS_SYSTEM_BUS_ADDRESS"], "disabled:")
                    self.assertEqual(env["GDK_BACKEND"], "broadway")
                    self.assertEqual(env["GIO_USE_VFS"], "local")
                    self.assertEqual(env["GTK_THEME"], "Adwaita")


class NativeTempTests(unittest.TestCase):
    def test_native_variants_use_private_bus_and_xdg_paths(self):
        for version in (None, "0.54.0", "0.57.2"):
            variant = version is not None
            with self.subTest(version=version), tempfile.TemporaryDirectory() as name:
                parent = Path(name) / "portable-tmp"
                parent.mkdir()
                runner = ROOT / "scripts/run-outside-dismiss-hyprland.py"
                argv = [str(runner), *(["--variant"] if variant else [])]
                host = {"DISPLAY": ":99", "WAYLAND_DISPLAY": "host", "WAYLAND_SOCKET": "6",
                        "HYPRLAND_INSTANCE_SIGNATURE": "host", "DBUS_STARTER_ADDRESS": "host",
                        "DBUS_STARTER_BUS_TYPE": "session", "GNOME_KEYRING_CONTROL": "host",
                        "GTK_MODULES": "host", "NOTIFY_SOCKET": "host"}
                xdg_paths = ("XDG_RUNTIME_DIR", "XDG_CACHE_HOME", "XDG_CONFIG_HOME",
                             "XDG_CONFIG_DIRS", "XDG_DATA_HOME", "XDG_DATA_DIRS", "XDG_STATE_HOME")
                env = {**host, "TMPDIR": str(parent), "HOME": str(parent),
                       "DBUS_SESSION_BUS_ADDRESS": "host", "DBUS_SYSTEM_BUS_ADDRESS": "host"}
                if variant:
                    env.update(dict.fromkeys(xdg_paths, str(parent)))
                    env["MITHSHELL_NATIVE_TEST_BINARY"] = "/fake/tests"

                def inspect_boundary(command, **kwargs):
                    isolated = kwargs["env"]
                    self.assertTrue((host.keys() - {"WAYLAND_DISPLAY"}).isdisjoint(isolated))
                    self.assertEqual(isolated["DBUS_SESSION_BUS_ADDRESS"], "disabled:")
                    self.assertEqual(isolated["DBUS_SYSTEM_BUS_ADDRESS"], "disabled:")
                    directories = list(parent.iterdir())
                    self.assertEqual(len(directories), 1)
                    runtime = directories[0]
                    self.assertTrue(runtime.name.startswith("od-"))
                    self.assertEqual(runtime.stat().st_mode & 0o777, 0o700)
                    if not variant:
                        self.assertEqual(command[0], "cargo")
                        self.assertNotIn("WAYLAND_DISPLAY", isolated)
                        raise BoundaryReached
                    if command[0] in ("wayland-scanner", "cc"):
                        self.assertNotIn("WAYLAND_DISPLAY", isolated)
                        return
                    self.assertEqual(command[:4], ["dbus-run-session",
                                                   f"--config-file={ROOT / 'scripts/test-session-bus.conf'}",
                                                   "--", "/fake/tests"])
                    self.assertEqual(isolated["WAYLAND_DISPLAY"], "wayland-1")
                    self.assertEqual(isolated["GIO_USE_VFS"], "local")
                    self.assertEqual(isolated["GSETTINGS_BACKEND"], "memory")
                    self.assertEqual(isolated["GTK_USE_PORTAL"], "0")
                    self.assertEqual(isolated["HOME"], str(runtime))
                    for key in ("TMPDIR", *xdg_paths):
                        path = Path(isolated[key])
                        self.assertTrue(path.is_relative_to(runtime), key)
                        self.assertEqual(path.stat().st_mode & 0o777, 0o700, key)

                def start(command, **kwargs):
                    isolated = kwargs["env"]
                    self.assertEqual(isolated["DBUS_SESSION_BUS_ADDRESS"], "disabled:")
                    self.assertEqual(isolated["DBUS_SYSTEM_BUS_ADDRESS"], "disabled:")
                    self.assertTrue(kwargs["start_new_session"])
                    if command[0] == "dbus-run-session":
                        inspect_boundary(command, **kwargs)
                        test = mock.MagicMock(pid=123)
                        test.__enter__.return_value = test
                        test.wait.side_effect = subprocess.TimeoutExpired(command, 90)
                        return test
                    if command[0] == "Hyprland":
                        self.assertEqual(isolated["WAYLAND_DISPLAY"], "parent")
                        config = Path(command[2])
                        self.assertEqual(config.suffix, ".lua" if version == "0.57.2" else ".conf")
                        self.assertIn("3840x2160@60", config.read_text())
                        (config.parent / "wayland-1").touch()
                    else:
                        self.assertNotIn("WAYLAND_DISPLAY", isolated)
                    return mock.Mock()

                with mock.patch.dict(os.environ, env, clear=True), \
                        mock.patch("tempfile.tempdir", None), \
                        mock.patch("sys.argv", argv), \
                        mock.patch("subprocess.check_output", return_value=json.dumps({"version": version})), \
                        mock.patch("subprocess.run", side_effect=inspect_boundary), \
                        mock.patch("subprocess.Popen", side_effect=start), \
                        mock.patch("pathlib.Path.is_socket", return_value=True), \
                        mock.patch("os.killpg") as kill_group:
                    with self.assertRaises(subprocess.TimeoutExpired if variant else BoundaryReached):
                        runpy.run_path(str(runner), run_name="__main__")
                    if variant:
                        kill_group.assert_called_once_with(123, signal.SIGKILL)
                self.assertEqual(list(parent.iterdir()), [])


@unittest.skipUnless(shutil.which("just") and shutil.which("cargo"), "requires just and cargo")
class JustTargetTests(unittest.TestCase):
    def test_custom_targets_in_dry_runs_and_safe_execution(self):
        real_cargo = shutil.which("cargo")
        python = shutil.which("python3")
        for mode in ("absolute-env", "relative-env", "config"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as name:
                sandbox = Path(name)
                project = sandbox / "project"
                project.mkdir()
                shutil.copy2(ROOT / "justfile", project / "justfile")
                (project / "src").mkdir()
                (project / "src/main.rs").write_text("fn main() {}\n")
                (project / "Cargo.toml").write_text(
                    '[package]\nname = "tooling-fixture"\nversion = "0.1.0"\nedition = "2024"\n')
                home = sandbox / "home with spaces"
                home.mkdir()
                target = (sandbox if mode == "absolute-env" else project) / "custom target"
                tools = sandbox / "tools"
                tools.mkdir()
                log = sandbox / "calls.jsonl"
                # Only metadata reaches real Cargo; builds and binaries are inert fixtures.
                cargo = tools / "cargo"
                cargo.write_text(f'#!{python}\nimport json, os, sys\n'
                                 'if sys.argv[1] == "metadata":\n'
                                 f'    os.execv({real_cargo!r}, [{real_cargo!r}, *sys.argv[1:]])\n'
                                 'assert sys.argv[1] == "build", sys.argv\n'
                                 'with open(os.environ["CALL_LOG"], "a") as log:\n'
                                 '    log.write(json.dumps(sys.argv[1:]) + "\\n")\n')
                cargo.chmod(0o700)
                for profile in ("release", "debug"):
                    binary = target / profile / "mithshell"
                    binary.parent.mkdir(parents=True)
                    binary.write_text(f'#!{python}\nimport json, os, sys\n'
                                      'with open(os.environ["CALL_LOG"], "a") as log:\n'
                                      '    log.write(json.dumps(sys.argv) + "\\n")\n'
                                      'print("fixture completions")\n')
                    binary.chmod(0o700)
                env = os.environ.copy()
                # Do not inherit external target or Cargo-home configuration.
                env.pop("CARGO_TARGET_DIR", None)
                env.update(HOME=str(home), CARGO_HOME=str(sandbox / "cargo-home"),
                           RUSTUP_HOME=os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup")),
                           PATH=str(tools) + os.pathsep + env["PATH"], CALL_LOG=str(log))
                if mode == "config":
                    (project / ".cargo").mkdir()
                    (project / ".cargo/config.toml").write_text('[build]\ntarget-dir = "custom target"\n')
                else:
                    env["CARGO_TARGET_DIR"] = str(target) if mode == "absolute-env" else "custom target"
                for recipe in ("install-binary", "install-debug-binary", "install-completions", "help"):
                    dry = subprocess.run(["just", "--dry-run", recipe], cwd=project, env=env,
                                         capture_output=True, text=True, check=True)
                    # Just deliberately leaves backticks unevaluated in dry runs.
                    self.assertIn("cargo metadata --format-version 1 --no-deps",
                                  dry.stdout + dry.stderr)
                    self.assertNotIn(str(project / "target"), dry.stdout + dry.stderr)
                    self.assertFalse(log.exists(), "dry-run executed a build or binary")
                for recipe in ("install-binary", "install-debug-binary", "install-completions", "help"):
                    completed = subprocess.run(["just", recipe], cwd=project, env=env,
                                               capture_output=True, text=True)
                    self.assertEqual(completed.returncode, 0, completed.stdout + completed.stderr)
                    if recipe.startswith("install-") and recipe != "install-completions":
                        profile = "debug" if recipe == "install-debug-binary" else "release"
                        self.assertEqual((home / ".local/bin/mithshell").readlink(),
                                         target / profile / "mithshell")
                self.assertEqual((home / ".zsh/completions/_mithshell").read_text(),
                                 "fixture completions\n")
                calls = [json.loads(line) for line in log.read_text().splitlines()]
                self.assertEqual(calls, [["build", "--release"], ["build"],
                                        ["build", "--release"],
                                        [str(target / "release/mithshell"), "completions", "zsh"],
                                        ["build"], [str(target / "debug/mithshell"), "--help"]])


if __name__ == "__main__":
    unittest.main()

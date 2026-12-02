#!/usr/bin/env python3
"""Safe tooling regressions: no real builds, UI clients, or services are run."""

import json
import os
from pathlib import Path
import runpy
import shutil
import signal
import subprocess
import tempfile
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[1]


class NativeTempTests(unittest.TestCase):
    def test_private_client_uses_private_bus_and_xdg_paths(self):
        for version in ("0.54.0", "0.57.2"):
            with self.subTest(version=version), tempfile.TemporaryDirectory() as name:
                parent = Path(name) / "portable-tmp"
                parent.mkdir()
                runner = ROOT / "scripts/run-outside-dismiss-hyprland.py"
                argv = [str(runner), "--private-client", "client"]
                host = {"DISPLAY": ":99", "WAYLAND_DISPLAY": "host", "WAYLAND_SOCKET": "6",
                        "HYPRLAND_INSTANCE_SIGNATURE": "host", "DBUS_STARTER_ADDRESS": "host",
                        "DBUS_STARTER_BUS_TYPE": "session", "GNOME_KEYRING_CONTROL": "host",
                        "GTK_MODULES": "host", "NOTIFY_SOCKET": "host"}
                xdg_paths = ("XDG_RUNTIME_DIR", "XDG_CACHE_HOME", "XDG_CONFIG_HOME",
                             "XDG_CONFIG_DIRS", "XDG_DATA_HOME", "XDG_DATA_DIRS", "XDG_STATE_HOME")
                env = {**host, "TMPDIR": str(parent), "HOME": str(parent),
                       "DBUS_SESSION_BUS_ADDRESS": "host", "DBUS_SYSTEM_BUS_ADDRESS": "host"}
                env.update(dict.fromkeys(xdg_paths, str(parent)))

                def inspect_client(**kwargs):
                    isolated = kwargs["env"]
                    self.assertTrue((host.keys() - {"WAYLAND_DISPLAY"}).isdisjoint(isolated))
                    self.assertEqual(isolated["DBUS_SESSION_BUS_ADDRESS"], "disabled:")
                    self.assertEqual(isolated["DBUS_SYSTEM_BUS_ADDRESS"], "disabled:")
                    directories = list(parent.iterdir())
                    self.assertEqual(len(directories), 1)
                    runtime = directories[0]
                    self.assertTrue(runtime.name.startswith("od-"))
                    self.assertEqual(runtime.stat().st_mode & 0o777, 0o700)
                    self.assertEqual(isolated["WAYLAND_DISPLAY"], "wayland-1")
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
                    if command == ["client"]:
                        inspect_client(**kwargs)
                        client = mock.MagicMock(pid=123)
                        client.__enter__.return_value = client
                        client.wait.return_value = 0
                        return client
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
                        mock.patch("subprocess.run"), \
                        mock.patch("subprocess.Popen", side_effect=start), \
                        mock.patch("pathlib.Path.is_socket", return_value=True), \
                        mock.patch("os.killpg") as kill_group:
                    with self.assertRaises(SystemExit) as exit_:
                        runpy.run_path(str(runner), run_name="__main__")
                    self.assertEqual(exit_.exception.code, 0)
                    kill_group.assert_any_call(123, signal.SIGKILL)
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

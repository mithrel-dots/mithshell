#!/usr/bin/env python3
"""Run ignored GTK UI regressions on private Broadway displays and session buses.

The runner deliberately builds into a project-local target directory and gives
GTK, Chromium, and Broadway a disposable runtime.  GtkWindow layer warnings
are expected from ``new_for_test``; fatal GTK criticals are not.
"""

from contextlib import suppress
import json
import os
import pathlib
import re
import signal
import socket
import shutil
import subprocess
import sys
import tempfile
import time


ROOT = pathlib.Path(__file__).resolve().parents[1]
TARGET = ROOT / "target" / "ui-regressions-cargo"
NATIVE_TEST = "ui::island::tests::exclusive_outside_click_routes_through_native_input"
TEST_TIMEOUT = 60
missing = [tool for tool in ("cargo", "gtk4-broadwayd", "chromium", "dbus-run-session", "dbus-daemon")
           if shutil.which(tool) is None]
if missing:
    raise SystemExit("GTK regression runner requires these missing tools on PATH: " + ", ".join(missing))
TARGET.mkdir(mode=0o700, parents=True, exist_ok=True)


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def stop(process):
    if process is None:
        return
    # Children can outlive the group leader, even after a successful test.
    with suppress(ProcessLookupError):
        os.killpg(process.pid, signal.SIGKILL)
    process.wait()


def terminate(signum, _frame):
    raise SystemExit(128 + signum)


with tempfile.TemporaryDirectory(prefix="ui-", dir=ROOT / "target") as name:
    runtime = pathlib.Path(name)
    for directory in ("tmp", "cache", "config", "data", "state"):
        (runtime / directory).mkdir(mode=0o700)
    bus_config = runtime / "session.conf"
    # With no includes or service directories only clients can register services.
    bus_config.write_text("""<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
    <allow own="*"/>
  </policy>
</busconfig>
""")
    env = os.environ.copy()
    env.update(
        CARGO_TARGET_DIR=str(TARGET),
        TMPDIR=str(runtime / "tmp"),
        XDG_CACHE_HOME=str(runtime / "cache"),
        XDG_CONFIG_HOME=str(runtime / "config"),
        XDG_CONFIG_DIRS=str(runtime / "config"),
        XDG_DATA_HOME=str(runtime / "data"),
        XDG_STATE_HOME=str(runtime / "state"),
        XDG_RUNTIME_DIR=str(runtime),
        # Nonempty, unusable addresses prevent fallback to either host bus.
        DBUS_SESSION_BUS_ADDRESS="disabled:",
        DBUS_SYSTEM_BUS_ADDRESS="disabled:",
        GDK_BACKEND="broadway",
        BROADWAY_DISPLAY=f":{os.getpid()}",
        GIO_USE_VFS="local",
        GTK_A11Y="none",
        GSETTINGS_BACKEND="memory",
        GTK_THEME="Adwaita",
        GTK_USE_PORTAL="0",
        G_DEBUG="fatal-criticals",
    )
    for key in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "HYPRLAND_INSTANCE_SIGNATURE",
                "DBUS_STARTER_ADDRESS", "DBUS_STARTER_BUS_TYPE",
                "MITHSHELL_PRIVATE_NOTIFICATION_BUS", "GSK_RENDERER",
                "GTK_PATH", "GTK_DATA_PREFIX", "GTK_EXE_PREFIX", "GTK_MODULES",
                "XDG_DATA_DIRS"):
        env.pop(key, None)
    build = subprocess.run(
        ["cargo", "test", "--offline", "--no-run", "--message-format=json"],
        cwd=ROOT,
        env=env,
        stdout=subprocess.PIPE,
        text=True,
        check=True,
    )
    binary = next(
        item["executable"]
        for line in build.stdout.splitlines()
        if (item := json.loads(line)).get("reason") == "compiler-artifact"
        and item.get("executable")
        and "lib" in item["target"]["kind"]
    )
    frozen_binary = runtime / "gtk-tests"
    shutil.copy2(binary, frozen_binary)
    binary = str(frozen_binary)
    # Cargo needs the caller's home for Rustup and the offline dependency cache.
    env["HOME"] = str(runtime)
    listed = subprocess.run(
        [binary, "--list", "--ignored"],
        cwd=ROOT,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    available = {}
    for line in listed.stdout.splitlines():
        match = re.fullmatch(r"(.+): test", line)
        if match:
            available[match.group(1)] = available.get(match.group(1), 0) + 1
    tests = sys.argv[1:] or sorted(test for test in available if test != NATIVE_TEST)
    if NATIVE_TEST in tests:
        raise SystemExit(f"{NATIVE_TEST} requires scripts/run-outside-dismiss-hyprland.py")
    if available.get(NATIVE_TEST, 0) != 1:
        raise RuntimeError("stale shared-cache build: expected new outside-dismiss native regression")
    if available.get("ui::island::tests::dashboard_and_weather_search_outside_dismiss_returns_to_idle", 0) != 1:
        raise RuntimeError("stale shared-cache build: expected pinned-search outside-dismiss regression")
    if not tests:
        raise RuntimeError("no ignored GTK regressions were discovered")
    invalid = [test for test in tests if available.get(test, 0) != 1]
    if invalid:
        details = ", ".join(
            f"{test} (listed {available.get(test, 0)} times)" for test in invalid
        )
        raise RuntimeError(
            "expected GTK regression test filter did not match exactly one listed test: "
            + details
        )

    # Each Rust test is a new GTK client. Reusing the Broadway/WebGL session
    # across their disconnects can leave later clients waiting indefinitely
    # for frame acknowledgements, with every widget stuck at an old allocation.
    signal.signal(signal.SIGTERM, terminate)
    for index, test in enumerate(tests):
        deadline = time.monotonic() + TEST_TIMEOUT
        server = None
        browser = None
        runner = None
        # Chromium's Unix sockets need short paths in deeply nested worktrees.
        with tempfile.TemporaryDirectory(prefix="ms-gtk-", ignore_cleanup_errors=True) as chrome_dir:
            try:
                port = free_port()
                env["BROADWAY_DISPLAY"] = f":{os.getpid() * 100 + index}"
                server_log = runtime / f"broadway-{index}.log"
                browser_log = runtime / f"chromium-{index}.log"
                with server_log.open("w") as log:
                    server = subprocess.Popen(
                        ["gtk4-broadwayd", "-a", "127.0.0.1", "-p", str(port), env["BROADWAY_DISPLAY"]],
                        cwd=ROOT, env=env, stdout=log, stderr=log,
                        start_new_session=True,
                    )
                time.sleep(0.3)
                if server.poll() is not None:
                    raise RuntimeError(server_log.read_text())
                # Rendering is required for real frame-clock allocation.
                chrome_env = env.copy()
                chrome_env["TMPDIR"] = chrome_dir
                with browser_log.open("w") as log:
                    browser = subprocess.Popen(
                        ["chromium", "--headless", "--no-sandbox", "--enable-webgl",
                         "--disable-crashpad-for-testing",
                         "--use-gl=angle", "--use-angle=swiftshader", "--disable-dev-shm-usage",
                         "--disable-background-timer-throttling", "--disable-renderer-backgrounding",
                         "--disable-backgrounding-occluded-windows",
                         "--remote-debugging-port=0", "--window-size=3840,2160",
                         "--user-data-dir=" + chrome_dir + "/profile",
                         "http://127.0.0.1:" + str(port)],
                        env=chrome_env, stdout=subprocess.DEVNULL, stderr=log,
                        start_new_session=True,
                    )
                time.sleep(0.5)
                if browser.poll() is not None:
                    raise RuntimeError("Broadway rendering client exited: " + browser_log.read_text())
                test_env = env.copy()
                test_env["MITHSHELL_PRIVATE_NOTIFICATION_BUS"] = "1"
                print(f"\n== {test} ==", flush=True)
                test_log = runtime / f"test-{index}.log"
                # A descendant holding a file open cannot block wait() on EOF.
                with test_log.open("w") as log:
                    runner = subprocess.Popen(
                        ["dbus-run-session", f"--config-file={bus_config}", "--", binary, test,
                         "--ignored", "--exact", "--test-threads=1", "--nocapture"],
                        cwd=ROOT, env=test_env, stdout=log, stderr=subprocess.STDOUT,
                        start_new_session=True, umask=0o022,
                    )
                try:
                    status = runner.wait(timeout=max(0, deadline - time.monotonic()))
                except subprocess.TimeoutExpired:
                    print(f"{test} exceeded its {TEST_TIMEOUT}s deadline", file=sys.stderr)
                    status = 124
            finally:
                stop(runner)
                stop(browser)
                stop(server)
            print(test_log.read_text(), end="")
            if status:
                print(server_log.read_text(), file=sys.stderr)
                print(browser_log.read_text(), file=sys.stderr)
                raise SystemExit(status if status > 0 else 128 - status)

raise SystemExit(0)

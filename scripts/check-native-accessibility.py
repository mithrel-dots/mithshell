#!/usr/bin/env python3
"""Run the keyboard/AT-SPI gate against one built mithshell (any frontend).

    python3 scripts/check-native-accessibility.py /absolute/path/to/mithshell

Requires the private Weston → Hyprland harness, bwrap, at-spi2-core with its
GI bindings, dbus-python, wtype and wev. MITHSHELL_TEST_WESTON and
MITHSHELL_TEST_NESTED_COMPAT select the same private parent as the smoke test.
"""
import os
from pathlib import Path
import re
import shutil
import socket
import stat
import struct
import subprocess
import sys
import time


HERE = Path(__file__).resolve()


def nested(binary, extra_gate=None, gate_args=()):
    if not os.environ.get("MITHSHELL_NESTED_PID"):
        sys.exit("requires a private compositor from the harness")
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    display = os.environ["WAYLAND_DISPLAY"]
    pid = int(os.environ["MITHSHELL_NESTED_PID"])
    if not (runtime == runtime.resolve(strict=True) == Path(os.environ["HOME"])
            and runtime.stat().st_uid == os.geteuid()
            and stat.S_IMODE(runtime.stat().st_mode) == 0o700 and re.fullmatch(r"wayland-\d+", display)
            and os.environ["DBUS_SESSION_BUS_ADDRESS"] == os.environ["DBUS_SYSTEM_BUS_ADDRESS"] == "disabled:"
            and not any(os.environ.get(k) for k in ("DISPLAY", "WAYLAND_SOCKET", "AT_SPI_BUS_ADDRESS"))
            and re.search(rf"^PPid:\s+{os.getppid()}$", Path(f"/proc/{pid}/status").read_text(), re.M)
            and Path(f"/proc/{pid}/exe").resolve().name == "Hyprland"):
        sys.exit("refusing input outside the private harness")
    scope = set(Path(f"/proc/{pid}/environ").read_bytes().split(b"\0"))
    if not {b"WAYLAND_DISPLAY=parent", os.fsencode(f"HOME={runtime}"), os.fsencode(f"XDG_RUNTIME_DIR={runtime}"),
            b"DBUS_SESSION_BUS_ADDRESS=disabled:", b"DBUS_SYSTEM_BUS_ADDRESS=disabled:"} <= scope:
        sys.exit("compositor is not a child of the private Weston display")
    deadline = time.monotonic() + 8
    while not (paths := list(runtime.glob("hypr/*/.socket.sock"))) and time.monotonic() < deadline:
        time.sleep(.05)
    control, = paths
    for path in (control, runtime / display):
        if not path.resolve(strict=True).is_relative_to(runtime):
            sys.exit("socket outside the private runtime")
        with socket.socket(socket.AF_UNIX) as sock:
            sock.connect(str(path))
            if struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))[:2] != (
                    pid, os.geteuid()):
                sys.exit("wrong private compositor peer")

    # Only this runtime (including its Wayland seat) is visible. The private
    # registry is started explicitly; neither D-Bus can activate other services.
    bus_config = HERE.with_name("test-session-bus.conf")
    command = ["bwrap", "--die-with-parent", "--unshare-net", "--proc", "/proc", "--dev", "/dev",
               "--tmpfs", "/dev/shm", "--dev-bind-try", "/dev/dri", "/dev/dri"]
    for path in ("/usr", "/lib", "/lib64", "/etc", "/sys", "/run/udev", "/var/cache/fontconfig"):
        command.extend(["--ro-bind-try", path, path])
    for node in Path("/dev").glob("nvidia*"):
        command.extend(["--dev-bind", str(node), str(node)])
    for name in ("backlight", "power_supply", "hwmon", "thermal", "net"):
        path = Path("/sys/class") / name
        if path.is_dir():
            command.extend(["--tmpfs", str(path)])
    for conf in ("/etc/at-spi2/accessibility.conf", "/usr/share/defaults/at-spi2/accessibility.conf"):
        if Path(conf).exists():
            command.extend(["--ro-bind", str(bus_config), conf])
    audio = runtime / "test-audio"
    (audio / "bin").mkdir(parents=True)
    helper = audio / "bin/wpctl"
    shutil.copyfile(HERE.parent / "fixtures/audio-device.py", helper)
    helper.chmod(0o700)
    (helper.parent / "pactl").symlink_to("wpctl")
    (audio / "state").write_text("25 0\n")
    os.mkfifo(audio / "events", 0o600)
    # The recovery marker verifies the kernel-reported listener pathname.
    command.extend(["--tmpfs", "/tmp", "--bind", str(runtime), str(runtime),
                    "--bind", str(runtime), "/fixture", "--chdir", "/fixture",
                    "--ro-bind", binary, "/mithshell", "--ro-bind", str(bus_config), "/bus.conf",
                    "--ro-bind", str(HERE.parent / "fixtures/wayland_ime.py"), "/fixtures/wayland_ime.py",
                    "--ro-bind", str(HERE.with_name("native_accessibility.py")), "/gate.py"])
    script = "/gate.py"
    if extra_gate is not None:
        script = "/editable-gate.py"
        command.extend(["--ro-bind", str(extra_gate), script])
    command.extend(["--", sys.executable, "-Es", script, *gate_args])
    env = dict(PATH="/usr/bin", HOME="/fixture", TMPDIR="/fixture/tmp", XDG_RUNTIME_DIR="/fixture",
               XDG_CONFIG_HOME="/fixture/config", XDG_CONFIG_DIRS="/fixture/config",
               XDG_CACHE_HOME="/fixture/cache", XDG_STATE_HOME="/fixture/state", XDG_DATA_HOME="/fixture/data",
               XDG_DATA_DIRS="/usr/share", WAYLAND_DISPLAY=display, XDG_SESSION_TYPE="wayland",
               HYPRLAND_INSTANCE_SIGNATURE=control.parent.name, MITHSHELL_NESTED_PID=str(pid),
               DBUS_SESSION_BUS_ADDRESS="disabled:", DBUS_SYSTEM_BUS_ADDRESS="disabled:",
               GSETTINGS_BACKEND="memory", GIO_USE_VFS="local", GTK_USE_PORTAL="0", GDK_BACKEND="wayland",
               PULSE_SERVER="unix:/fixture/no-pulse", PIPEWIRE_REMOTE="/fixture/no-pipewire",
               LC_ALL="C.UTF-8", GTK_A11Y="atspi", ATSPI_DBUS_IMPLEMENTATION="dbus-daemon",
               MITHSHELL_SOCKET="/fixture/shell.sock", MITHSHELL_TARRAGON_TRANSPORT="unix",
               TARRAGON_UI_SOCKET="/fixture/tarragon.sock")
    os.execvpe(command[0], command, env)


def run_private(script, binary, *gate_args):
    if not Path(binary).is_file() or not os.access(binary, os.X_OK):
        sys.exit(__doc__)
    # Do not hand a host AT-SPI, input method, clipboard, display, DBus or seat
    # address to either compositor, even before the sandbox exists.
    env = {k: os.environ[k] for k in ("MITHSHELL_TEST_WESTON", "MITHSHELL_TEST_NESTED_COMPAT", "TMPDIR")
           if k in os.environ}
    env.update(PATH="/usr/bin", HOME="/nonexistent", LC_ALL="C.UTF-8")
    return subprocess.call([sys.executable, str(HERE.with_name("run-outside-dismiss-hyprland.py")),
                            "--private-client", sys.executable, str(script), "--nested",
                            str(Path(binary).resolve()), *gate_args], env=env)


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--nested":
        nested(sys.argv[2])
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    sys.exit(run_private(HERE, sys.argv[1]))

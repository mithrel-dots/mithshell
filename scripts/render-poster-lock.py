#!/usr/bin/env python3
"""Private client: lock the GPUI daemon in nested Hyprland and save the lock screen as a poster tile.

Run by render-poster.py through run-outside-dismiss-hyprland.py --private-client; it reuses the
private lock fixture named by MITHSHELL_LOCK_FIXTURE (kept outside the repository: fake login1,
synthetic PAM stack, fake passwd user "Test user", fake systemctl) so the card can only show
fixture data.
    MITHSHELL_LOCK_FIXTURE=DIR render-poster-lock.py BINARY TILE.png
"""
from contextlib import ExitStack
import io
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import time

from PIL import Image

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
if not os.environ.get("MITHSHELL_LOCK_FIXTURE"):
    sys.exit("set MITHSHELL_LOCK_FIXTURE to the private lock fixture directory")
SECURE = Path(os.environ["MITHSHELL_LOCK_FIXTURE"])
sys.path.insert(0, str(SECURE))
from login1 import Login1, SESSION  # noqa: E402
from daemon import NormalDaemon, visible_text  # noqa: E402

harness = runpy.run_path(str(ROOT / "scripts/benchmark-frontends.py"))
peer_socket = harness["peer_socket"]


def wait(what, check, timeout=15):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if result := check():
            return result
        time.sleep(.1)
    raise RuntimeError(f"timed out waiting for {what}")


def stop(p):
    if p.poll() is None:
        p.kill()
    p.wait(timeout=5)


def main(binary, tile):
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    ctl, pid, first = harness["private_compositor"](runtime)
    (runtime / "private-lock-verified").symlink_to(runtime / os.environ["WAYLAND_DISPLAY"])
    allow = {"PATH", "HOME", "TMPDIR", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_CONFIG_DIRS", "XDG_CACHE_HOME",
             "XDG_DATA_HOME", "XDG_STATE_HOME", "MITHSHELL_NESTED_PID", "VK_DRIVER_FILES", "VK_ICD_FILENAMES",
             "LIBGL_ALWAYS_SOFTWARE"}
    env = {k: v for k, v in os.environ.items() if k in allow}
    env.update(WAYLAND_DISPLAY="private-lock-verified", XDG_DATA_DIRS="/usr/share",
               PRIVATE_PARENT_MOUNT_NS=os.readlink("/proc/self/ns/mnt"), GDK_BACKEND="wayland", GTK_A11Y="none",
               GSETTINGS_BACKEND="memory", LC_ALL="C.UTF-8", GIO_USE_VFS="local", XDG_SESSION_TYPE="wayland",
               HYPRLAND_INSTANCE_SIGNATURE=ctl.parent.name, PULSE_SERVER=f"unix:{runtime}/no-pulse",
               PIPEWIRE_RUNTIME_DIR=str(runtime), PIPEWIRE_REMOTE=str(runtime / "no-pipewire"),
               MITHSHELL_TARRAGON_TRANSPORT="unix", TARRAGON_UI_SOCKET=str(runtime / "tarragon.sock"))
    with ExitStack() as stack:
        for kind in ("system", "session"):
            path = runtime / f"{kind}-bus"
            bus = subprocess.Popen(["dbus-daemon", "--nofork", "--config-file", ROOT / "scripts/test-session-bus.conf",
                                    f"--address=unix:path={path}"], env=env)
            stack.callback(stop, bus)
            wait(f"private {kind} bus", path.is_socket)
            with peer_socket(path, bus.pid):
                pass
            env[f"DBUS_{kind.upper()}_BUS_ADDRESS"] = f"unix:path={path}"
            env[f"PRIVATE_{kind.upper()}_BUS_PID"] = str(bus.pid)
        login = Login1(env["DBUS_SYSTEM_BUS_ADDRESS"])
        login.sessions[pid] = SESSION
        stack.callback(login.close)
        pam = runtime / "pam.d"
        pam.mkdir(mode=0o700)
        module = runtime / "fixture.so"
        (runtime / "account-allowed").write_text("1")
        subprocess.run(["cc", "-shared", "-fPIC", "-Wall", "-Werror", SECURE / "fixture.c", "-lpam", "-o", module],
                       env=env, check=True)
        (pam / "mithshell-private-fixture").write_text(
            f"auth required {module} fixture-password fixture-otp\naccount required {module} {runtime / 'account-allowed'}\n")
        css = runtime / "config/gtk-4.0/gtk.css"
        css.parent.mkdir(parents=True)
        css.write_text("@define-color headerbar_bg_color #211f26;\n")
        (runtime / "lock.toml").write_text(
            '[lock]\npam_service="mithshell-private-fixture"\nblur_radius=2\nblur_downscale=6\ndim=0.2\n'
            f'[shell]\nmonitors={json.dumps([first["name"]])}\nscale=1.9\n'
            '[launcher]\npresentation="integrated"\n[tray]\nenabled=false\n[theme]\nengine="gtk"\n')
        fake_uptime = runtime / "uptime"  # the host's real uptime must not reach the tile
        fake_uptime.write_text("7384.12 100000.00\n")
        # Same hermetic sandbox as the lock verifier, plus a fixed hostname.
        sandbox = ["/usr/bin/bwrap", "--die-with-parent", "--unshare-user", "--unshare-net", "--unshare-uts",
                   "--hostname", "studio", "--proc", "/proc",
                   "--ro-bind", str(fake_uptime), "/proc/uptime", "--dev", "/dev", "--tmpfs", "/dev/shm",
                   "--dev-bind-try", "/dev/dri", "/dev/dri"]
        for p in ("/usr", "/lib", "/lib64", "/etc", "/sys", "/var/cache/fontconfig"):
            sandbox += ["--ro-bind-try", p, p]
        sandbox += ["--tmpfs", "/run", "--bind", runtime, runtime, "--ro-bind", pam, "/etc/pam.d",
                    "--ro-bind", "/usr/bin/false", "/usr/bin/systemctl"]
        for name, text in [("passwd", f"fixture:x:{os.getuid()}:{os.getgid()}:Test user:{runtime}:/bin/false\n"),
                           ("group", f"fixture:x:{os.getgid()}:\n"),
                           ("nsswitch.conf", "passwd: files\ngroup: files\nhosts: files\n")]:
            (runtime / name).write_text(text)
            sandbox += ["--ro-bind", runtime / name, f"/etc/{name}"]
        for vendor in ("/usr/lib/pam.d", "/usr/share/pam/pam.d"):
            if Path(vendor).is_dir():
                sandbox += ["--ro-bind", pam, vendor]
        tools = runtime / "bin"
        tools.mkdir()
        (tools / "systemctl").write_text("#!/usr/bin/sh\nexit 1\n")
        (tools / "systemctl").chmod(0o700)
        sandbox += ["--bind", runtime, "/run/fixture", "--ro-bind", binary, "/run/mithshell", "--ro-bind", ROOT, ROOT]
        for node in Path("/dev").glob("nvidia*"):
            sandbox += ["--dev-bind", node, node]
        for sensor in ("backlight", "power_supply", "hwmon", "thermal", "net"):
            if (Path("/sys/class") / sensor).is_dir():
                sandbox += ["--tmpfs", Path("/sys/class") / sensor]
        server = stack.enter_context(__import__("socket").socket(__import__("socket").AF_UNIX))
        server.bind(env["TARRAGON_UI_SOCKET"])
        server.listen(3)
        app = NormalDaemon("owner", binary, runtime, sandbox, dict(env, PATH=str(tools)), stack, stop, wait,
                           harness["ipc"])
        wait("verified daemon session", lambda: app.state()["logind"]["session"] == SESSION
             and app.state()["logind"]["authority_error"] is None)
        app.request_lock()
        wait("locked", lambda: (app.state()["lock"] or {}).get("compositor_locked"))
        time.sleep(2)

        def shot():
            raw = subprocess.check_output(["grim", "-o", first["name"], "-t", "ppm", "-"], env=env, timeout=10)
            return Image.open(io.BytesIO(raw)).convert("RGB")
        a = shot()
        time.sleep(.5)
        image = shot()
        w, h = image.size
        card = image.crop((w // 2 - 450, h // 2 - 420, w // 2 + 450, h // 2 + 420))
        text = visible_text(image)
        print("lock card OCR:", " | ".join(text.split()), flush=True)
        card.save(tile)


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(), Path(sys.argv[2]))

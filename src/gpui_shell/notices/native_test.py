r"""Exercise notification input, pixels and D-Bus signals on a private compositor.

From the repository root, with an integrated GPUI binary:
    python3 scripts/run-outside-dismiss-hyprland.py --private-client \
        python3 src/gpui_shell/notices/native_test.py /absolute/path/to/mithshell
"""
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import time

from PIL import Image

ROOT = Path(__file__).resolve().parents[3]
BUS = "org.freedesktop.Notifications"
OBJECT = "/org/freedesktop/Notifications"


def exercise(binary, config, monitor, _desktop, _server, process):
    connector = monitor["name"]
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    signals = runtime / "notification-signals"
    color = (246, 30, 213)

    def wait(label, probe):
        return smoke.wait(label, probe, seconds=12, process=process)

    def status():
        return json.loads(smoke.output(binary, "status", "--json"))["data"]

    def configure(position):
        config.write_text(
            f'[shell]\nmonitors=[{json.dumps(connector)}]\nscale=1.0\ntop_margin=11\nexclusive_zone=83\n'
            f'[notifications]\nposition="{position}"\ngap=9\ntimeout_ms=15000\n[tray]\nenabled=false\n'
        )
        smoke.output(binary, "reload")

    def notify(summary, *, replace=0, icon="", actions=(), hints="{}", timeout=0):
        reply = smoke.output(
            "gdbus", "call", "--session", "--dest", BUS, "--object-path", OBJECT,
            "--method", BUS + ".Notify", "--", "Fixture", str(replace), str(icon),
            summary, "Body", json.dumps(actions), hints, str(timeout),
        )
        return int(reply.split()[1].rstrip(b",)"))

    def pointer(x, y, *, click=False):
        args = [] if click else ["move"]
        smoke.output(runtime / "pointer", str(x), str(y),
                     str(monitor["width"]), str(monitor["height"]), *args)

    def layer(namespace):
        return smoke.mapped(namespace).get(connector, {})

    def signal(name):
        wait(name, lambda: name in signals.read_text())
        assert signals.read_text().count(name) == 1, signals.read_text()

    def visible_icon(rect):
        region = f'{rect["x"]},{rect["y"]} {rect["w"]}x{rect["h"]}'
        frame = smoke.output("grim", "-s", "1", "-g", region, "-t", "ppm", "-")
        with Image.open(io.BytesIO(frame)) as image:
            return sum(count for count, rgb in image.convert("RGB").getcolors(image.width * image.height)
                       if all(abs(a - b) < 25 for a, b in zip(rgb, color))) > 100

    wait("initial island", lambda: layer(smoke.ISLAND))
    configure("pill")
    island = wait("configured island", lambda: (rect := layer(smoke.ISLAND)) and rect["y"] == 11 and rect)
    smoke.output("gdbus", "wait", "--session", "--timeout=8", BUS)
    pointer(50, 260)
    icon = runtime / "notification.png"
    Image.new("RGB", (32, 32), color).save(icon)
    with signals.open("w") as log, subprocess.Popen(
        ["stdbuf", "-oL", "gdbus", "monitor", "--session", "--dest", BUS, "--object-path", OBJECT],
        stdout=log,
    ) as watcher:
        try:
            wait("private signal subscription", lambda: "is owned by" in signals.read_text())
            notice = notify("Open me", icon=icon, actions=["default", "Open"], hints="{'resident': <true>}")

            def embedded():
                rect = layer(smoke.ISLAND)
                return rect if (rect.get("w"), rect.get("h")) == (280, 36) else None

            pill = wait("embedded notification", embedded)
            assert pill["address"] == island["address"]
            mapped = json.loads(smoke.output("hyprctl", "-j", "layers"))[connector]["levels"]
            assert not any(surface["namespace"] in (smoke.TOAST, "mithshell-notification-overlay")
                           for group in mapped.values() for surface in group if surface.get("mapped", True))
            wait("file icon painted on the island", lambda: visible_icon(pill))
            pointer(pill["x"] + 110, pill["y"] + 18, click=True)
            signal(f"ActionInvoked (uint32 {notice}, 'default')")
            assert [n["id"] for n in status()["notifications"]] == [notice]

            assert notify("Hold me", replace=notice, hints="{'transient': <true>}", timeout=1500) == notice
            wait("transient replacement", lambda: not status()["notifications"])
            pointer(pill["x"] + 130, pill["y"] + 18)
            time.sleep(1.8)  # The pointer stays still past this revision's full timeout.
            assert embedded() and f"NotificationClosed (uint32 {notice}," not in signals.read_text()
            pointer(50, 260)
            signal(f"NotificationClosed (uint32 {notice}, uint32 1)")

            transient = notify("Clear on reload", hints="{'transient': <true>}")
            saved = notify("Retain me")
            wait("both deliveries processed", lambda: [n["id"] for n in status()["notifications"]] == [saved])
            configure("below-pill")
            signal(f"NotificationClosed (uint32 {transient}, uint32 2)")
            assert [n["id"] for n in status()["notifications"]] == [saved] and not layer(smoke.TOAST)
            assert notify("Choose an action", replace=saved, icon=icon,
                          actions=["default", "Open", "reply", "Reply"]) == saved
            toast = wait("measured below-pill row", lambda: (r := layer(smoke.TOAST)) and r["h"] > 100 and r)
            assert (toast["x"], toast["y"], toast["w"]) == ((monitor["width"] - 320) // 2, 52, 320)
            wait("painted below-pill row", lambda: visible_icon(toast))
            pointer(toast["x"] + 76, toast["y"] + toast["h"] - 24, click=True)
            action = f"ActionInvoked (uint32 {saved}, 'reply')"
            close = f"NotificationClosed (uint32 {saved}, uint32 2)"
            signal(action)
            signal(close)
            assert signals.read_text().index(action) < signals.read_text().index(close)
            wait("worker removed nonresident history", lambda: not status()["notifications"])
        finally:
            watcher.terminate()
    print("PASS: embedded pixels, hover/replacement, reload, below-pill action and close ordering")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    # Reuse the smoke runner's socket ownership checks, sandbox and activation-free bus.
    sys.dont_write_bytecode = True
    spec = importlib.util.spec_from_file_location("smoke", ROOT / "scripts/smoke-gpui-shell.py")
    smoke = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(smoke)
    smoke.exercise = exercise
    smoke.main()

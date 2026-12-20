#!/usr/bin/env python3
"""Check the frozen GTK e816bbb status contract on a private Weston → Hyprland seat.

    python3 -B scripts/check-native-status.py --gtk "$GTK_BIN" --rune "$RUNE_BIN"
    python3 -B scripts/check-native-status.py --rune "$RUNE_BIN" --strict

Diagnostic mode reports known gaps of the native shells as OPEN. --strict requires every field
and the dedicated fullscreen OSD mapping. Both modes fail on wrong types or
incorrect reported state. Uses the native parity sandbox, grim, wtype and wev.
"""
from contextlib import closing
import importlib
import json
import os
from pathlib import Path
import subprocess
import sys
import time

import dbus
from PIL import Image, ImageChops

sys.dont_write_bytecode = True
native = importlib.import_module("check-native-parity")
wait, require, output = native.wait, native.require, native.output
SERVICE = "org.freedesktop.Notifications"
SEARCH = "mithshell-search"
TOAST = "mithshell-notifications"
OVERLAY = "mithshell-osd-overlay"

# e816bbb: Controller::handle_command(Status) and IslandWindow::debug_state.
DATA = {
    "string": "config",
    "object": "windows hyprland system notification_inhibition tarragon palette theme logind",
    "object|null": "media weather lock",
    "array": "phones notifications",
}
WINDOW = {
    "string": "view media_title",
    "string|null": "renderer",
    "number": "scale width height y surface_width surface_height compact_opacity media_opacity "
              "dashboard_opacity osd_opacity notification_queued notification_toasts tray_item_count",
    "boolean": "compact_visible media_visible media_playing dashboard_visible search_visible search_connected "
               "weather_visible osd_visible osd_overlay_visible notification_visible tray_hovered "
               "pointer_in_hover_region tray_menu_open tray_visible tray_visible_media notification_history_visible",
    "object": "circles",
}
KINDS = {str: "string", int: "number", float: "number", bool: "boolean", type(None): "null",
         list: "array", dict: "object"}
OPEN_FIELDS = {"lock", "logind", "windows.*.osd_overlay_visible", "windows.*.circles"}


def shape(values, schema, prefix, missing, wrong_types):
    for kinds, fields in schema.items():
        for field in fields.split():
            path = prefix + field
            if field not in values:
                missing.add(path)
            elif (actual := KINDS[type(values[field])]) not in kinds.split("|"):
                wrong_types[path] = f"expected {kinds}, got {actual}"


def layer(ctx, namespace, levels=("0", "1", "2", "3")):
    return dict(native.mapped_layers(namespace, levels)).get(ctx.monitor)


def configure(path, connector, scale, *, launcher="independent", position="pill"):
    path.write_text(f'[shell]\nmonitors=[{json.dumps(connector)}]\nscale={scale}\n'
                    f'[launcher]\npresentation="{launcher}"\n[notifications]\nposition="{position}"\n'
                    'overlay_over_fullscreen="normal"\n[circles]\nright="media"\n'
                    '[tray]\nenabled=false\n[voice]\nenabled=false\n[media]\nvisualizer=false\n')


def views(ctx, sample):
    # GTK's transparent canvas stays mapped at one size. Watch actual body
    # pixels below the header so a change to the view string alone cannot pass.
    def body():
        return native.smoke["capture"]("-g", f"{ctx.size[0] // 2 - 128},96 256x240")

    def pill_width():
        strip = native.frame((ctx.size[0] // 2 - 512, 0, 1024, 80))
        return next((r - x for x, _, r, _ in native.art.painted_boxes(strip) if x < 512 < r), 0)

    def changed(label, reference, different):
        def probe():
            image = body()
            count = sum(ImageChops.difference(image, reference).histogram()[16:])
            return image if (count >= 64) == different else None
        return wait(label, probe)

    compact = wait("painted compact pill", pill_width)
    idle = body()
    sample("idle", "compact")
    ctx.cli("open", "--monitor", ctx.monitor)
    dashboard = changed("painted dashboard body", idle, True)
    sample("open", "dashboard")
    ctx.cli("weather", "--monitor", ctx.monitor)
    changed("weather replaces the dashboard body", dashboard, True)
    changed("weather body is expanded", idle, True)
    sample("weather", "weather")
    weather = body()
    ctx.cli("osd", "volume", "--monitor", ctx.monitor, "--value", "37", "--timeout", "2500")
    changed("OSD hides the expanded body", idle, False)
    wait("painted OSD wider than idle", lambda: pill_width() > compact)
    sample("osd", "osd")
    changed("expiry restores the weather body without a command", weather, False)
    sample("expired", "weather")
    ctx.cli("close", "--monitor", ctx.monitor)
    changed("close clears the expanded body", idle, False)
    sample("closed", "compact")


def launchers(ctx, sample, peer, stream, mode):
    def detached():
        return any(c["mapped"] and not c["xwayland"] and c["pid"] == ctx.daemon_peer[0]
                   and c["title"] == "Mithshell Launcher" for c in json.loads(output("hyprctl", "-j", "clients")))

    independent = mode == "independent"
    ctx.cli("search", "--monitor", ctx.monitor)
    wait(mode + " search host", lambda: bool(layer(ctx, SEARCH)) == independent and not detached()
         and layer(ctx, ctx.island))
    sample(mode, "compact" if independent else "search", search_layer=independent)
    if not independent:
        # The absence of another layer alone cannot prove an editor is embedded.
        output("wtype", "--", "s")
        request = json.loads(stream.readline(65537))
        require((request.get("type"), request.get("text")) == ("query", "s"), f"{mode}: {request}")
        peer.sendall(b'{"type":"ack","query_id":"status-gate"}\n')
    if independent:
        output("wtype", "-M", "ctrl", "-M", "shift", "-k", "o")
        wait("mapped native detached launcher and no search layer", lambda: detached() and not layer(ctx, SEARCH))
        sample("detached", "compact")
    ctx.cli("close", "--monitor", ctx.monitor)
    wait("closed launcher", lambda: not detached() and not layer(ctx, SEARCH))
    sample(mode + "-closed", "compact")


def deliveries(ctx, service, sample, *, corner):
    colors = [(245, 30, 213), (35, 233, 82)]
    mode = "corner" if corner else "pill"

    def notify(i):
        icon = ctx.runtime / f"notice-{i}.png"
        Image.new("RGB", (32, 32), colors[i]).save(icon)
        return int(service.Notify("Status gate", 0, "", f"Notice {i}", "", [],
                                  {"image-path": str(icon)}, 60000, timeout=4))

    def observe(label, live):
        visible = set(live if corner else live[:1])

        def painted():
            toasts = [s for name, s in native.mapped_layers(TOAST) if name == ctx.monitor]
            if bool(toasts) != (corner and bool(visible)) or layer(ctx, "mithshell-notification-overlay"):
                return False
            if any(s["x"] < ctx.size[0] // 2 or s["y"] > ctx.size[1] // 2 for s in toasts):
                return False
            seen = set()
            for surface in toasts or [layer(ctx, ctx.island)]:
                if not surface:
                    return False
                image = native.frame(tuple(surface[k] for k in ("x", "y", "w", "h")))
                seen.update(i for i, color in enumerate(colors) if native.art.near(image, color, 20).sum() >= 12)
            return seen == visible
        wait(f"{mode} {label}: painted icons {visible}", painted)
        sample(f"{mode}-{label}", "notification" if live and not corner else "compact",
               queued=len(live) - len(visible), toasts=len(visible) if corner else 0)

    first = notify(0)
    observe("first", [0])
    second = notify(1)
    require(first > 0 and second > 0 and first != second, "Notify did not return distinct live IDs")
    observe("both", [0, 1])
    service.CloseNotification(first, timeout=4)
    observe("second", [1])
    service.CloseNotification(second, timeout=4)
    observe("cleared", [])


def fullscreen_osd(ctx, sample):
    with native.running(["wev"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as client:
        def mapped_client():
            return next((c for c in json.loads(output("hyprctl", "-j", "clients"))
                         if c["pid"] == client.pid and c["mapped"]), {})
        wait("private fullscreen fixture maps", mapped_client, process=client)
        target = f"pid:{client.pid}"
        if (ctx.runtime / "hyprland.lua").is_file():
            output("hyprctl", "dispatch", f"hl.dsp.window.fullscreen({{window='{target}'}})")
        else:
            output("hyprctl", "dispatch", "focuswindow", target)
            output("hyprctl", "dispatch", "fullscreen", "0")
        wait("fixture fullscreen on the routed monitor", lambda: mapped_client().get("fullscreen", 0) & 2
             and any(m["name"] == ctx.monitor and m["fullscreen"] for m in ctx.status()["hyprland"]["monitors"]))
        ctx.cli("osd", "volume", "--monitor", ctx.monitor, "--value", "37", "--timeout", "3000")

        def presented():
            if layer(ctx, OVERLAY, ("3",)):
                return "overlay"
            if ctx.status()["windows"][ctx.monitor].get("view") == "osd":
                return "island"
        host = wait("fullscreen OSD presentation", presented)
        sample("fullscreen", "compact" if host == "overlay" else "osd", fullscreen_host=host)
        return host == "overlay"


def probe(ctx, sample):
    ctx.point(ctx.size[0] // 2, ctx.size[1] // 2)
    with ctx.server.accept()[0] as peer, peer.makefile("rb") as stream, closing(
        dbus.bus.BusConnection(os.environ["DBUS_SESSION_BUS_ADDRESS"])
    ) as bus:
        require(native.peer_credentials(peer) == ctx.daemon_peer, "wrong private TarraGon peer")
        peer.settimeout(5)
        require(json.loads(stream.readline(65537))["type"] == "status", "missing TarraGon handshake")
        peer.sendall(b'{"type":"status","connected":[],"total":0}\n')
        wait("private notification owner", lambda: bus.name_has_owner(SERVICE))
        owner = bus.get_name_owner(SERVICE)
        pid = bus.call_blocking(dbus.BUS_DAEMON_NAME, dbus.BUS_DAEMON_PATH, dbus.BUS_DAEMON_IFACE,
                                "GetConnectionUnixProcessID", "s", (owner,), timeout=4)
        require(int(pid) == ctx.daemon_peer[0], "notification service is not the supplied binary")
        service = dbus.Interface(bus.get_object(owner, "/org/freedesktop/Notifications"), SERVICE)
        views(ctx, sample)
        launchers(ctx, sample, peer, stream, "independent")
        deliveries(ctx, service, sample, corner=False)
        configure(ctx.config, ctx.monitor, 1, launcher="integrated", position="top-right")
        ctx.cli("reload")
        launchers(ctx, sample, peer, stream, "integrated")
        deliveries(ctx, service, sample, corner=True)
        return fullscreen_osd(ctx, sample)


def exercise(ctx):
    missing, wrong_types, wrong_values, states = set(), {}, {}, {}

    def sample(label, view, queued=0, toasts=0, *, search_layer=False, fullscreen_host=None):
        # Status and the compositor configure are independent round trips.
        deadline = time.monotonic() + 1.5
        while True:
            data = ctx.status()
            if not isinstance(data, dict):
                wrong_types["data"] = f"expected object, got {KINDS[type(data)]}"
                return
            shape(data, DATA, "", missing, wrong_types)
            if isinstance(data.get("logind"), dict):
                shape(data["logind"], {"string|null": "session error"}, "logind.", missing, wrong_types)
            windows = data.get("windows")
            if not isinstance(windows, dict):
                return
            if ctx.monitor not in windows:
                missing.add(f"windows.{ctx.monitor}")
                return
            w = windows[ctx.monitor]
            if not isinstance(w, dict):
                wrong_types["windows.*"] = f"expected object, got {KINDS[type(w)]}"
                return
            shape(w, WINDOW, "windows.*.", missing, wrong_types)
            mapped = layer(ctx, ctx.island)
            if not mapped and not fullscreen_host:
                mapped = wait("mapped island for " + label, lambda: layer(ctx, ctx.island))
            expected = dict(view=view, compact_visible=view in ("compact", "dashboard", "weather"),
                            dashboard_visible=view in ("dashboard", "weather"), weather_visible=view == "weather",
                            osd_visible=view == "osd", osd_overlay_visible=bool(layer(ctx, OVERLAY)),
                            search_visible=bool(layer(ctx, SEARCH)), search_connected=True, media_visible=False,
                            tray_visible=False, tray_visible_media=False, notification_history_visible=view == "dashboard",
                            notification_visible=view == "notification", notification_queued=queued,
                            notification_toasts=toasts)
            if mapped:
                expected.update(surface_width=mapped["w"], surface_height=mapped["h"])
            bad = {k: {"expected": v, "actual": w[k]} for k, v in expected.items()
                   if k in w and "windows.*." + k not in wrong_types and w[k] != v}
            for ns, actual, wanted in ((SEARCH, expected["search_visible"], search_layer),
                                       (OVERLAY, expected["osd_overlay_visible"], fullscreen_host == "overlay")):
                if actual != wanted:
                    bad[f"mapped.{ns}"] = {"expected": wanted, "actual": actual}
            if set(windows) != {ctx.monitor}:
                bad["windows"] = {"expected": [ctx.monitor], "actual": list(windows)}
            for k in ("scale", "width", "height", "surface_width", "surface_height"):
                if type(w.get(k)) in (int, float) and w[k] <= 0:
                    bad[k] = {"expected": "> 0", "actual": w[k]}
            compact = states.get("idle", {}).get("height")
            if (view in ("dashboard", "weather", "search") and type(compact) in (int, float)
                    and type(w.get("height")) in (int, float) and w["height"] <= compact):
                bad["height"] = {"expected": f"> compact height {compact}", "actual": w["height"]}
            if isinstance(w.get("circles"), dict):
                shape(w["circles"], {"array": "slots"}, "windows.*.circles.", missing, wrong_types)
                slots = w["circles"].get("slots")
                if isinstance(slots, list) and (len(slots) != 2 or not all(
                    isinstance(s, dict) and s.get("module") == mod and s.get("present") is False
                    for s, mod in zip(slots, ("none", "media"))
                )):
                    bad["circles.slots"] = {"expected": "absent left/none and right/media", "actual": slots}
            if data.get("lock") is not None and "lock" not in wrong_types:
                bad["lock"] = {"expected": None, "actual": data["lock"]}
            if not bad or time.monotonic() >= deadline:
                break
            time.sleep(.08)
        if bad:
            wrong_values[label] = bad
        states[label] = {k: w[k] for k in ("view", "width", "height", "search_visible",
                                           "notification_queued", "notification_toasts") if k in w}
        states[label]["visible"] = [k for k in expected if k.endswith("_visible") and w.get(k) is True]
        states[label]["mapped_surface"] = [mapped["w"], mapped["h"]] if mapped else None

    result = {"wrong_types": wrong_types, "wrong_values": wrong_values, "states": states}
    try:
        result["fullscreen_overlay_mapped"] = probe(ctx, sample)
    except Exception as exc:
        result["error"] = str(exc)
    return {**result, "missing": sorted(missing)}


def verdict(backend, result):
    missing = set(result["missing"])
    if "error" in result or result["wrong_types"] or result["wrong_values"] or missing - OPEN_FIELDS:
        return "FAIL"
    if missing or not result["fullscreen_overlay_mapped"]:
        return "OPEN" if backend != "gtk" else "FAIL"
    return "PASS"


if __name__ == "__main__":
    native.HERE, native.__doc__, native.configure = Path(__file__).resolve(), __doc__, configure
    if sys.argv[1:2] == ["--inside"]:
        backend, binary, gate = sys.argv[2:]
        native.GATES = {gate: exercise}
        try:
            result = native.inside(backend, binary, gate)
            parity = verdict(backend, result)
            ok = parity == "PASS" or (gate == "status" and parity == "OPEN")
            record = {"ok": ok, "parity": parity, **result}
        except Exception as exc:
            record = {"ok": False, "error": str(exc)}
        print(json.dumps({"binary": binary, **record}))
        sys.exit(int(not record["ok"]))
    strict = "--strict" in sys.argv
    if strict:
        sys.argv.remove("--strict")
    native.GATES = {"status-strict" if strict else "status": exercise}
    sys.exit(native.main())

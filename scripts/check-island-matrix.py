#!/usr/bin/env python3
"""Capture reachable island transitions on private, offset DP-1."""
import argparse
from contextlib import ExitStack, contextmanager
import io
import json
import os
import re
from pathlib import Path
import runpy
import subprocess
import sys
import time
import tomllib
import numpy as np
from PIL import Image

HERE = Path(__file__).resolve().parent
hover = runpy.run_path(str(HERE / "check-hover-rollout.py"))
native = hover["native"]
workspace = runpy.run_path(str(HERE / "test-workspace-input.py"))
output, wait, require = (native[key] for key in ("output", "wait", "require"))
# Only add (backend, case): reason entries after ruling out user input routes.
UNREACHABLE = {}
MEDIA_TITLE = "Why I'm no longer using Docker (on this development machine)"


def measure(image, dashboard_rows=False, scale=1):
    red, green, blue = image.astype(np.int16).transpose(2, 0, 1)

    def box(mask):
        rows = np.flatnonzero(mask.any(axis=1))
        if not rows.size:
            return None
        cols = np.flatnonzero(mask.any(axis=0))
        return [int(cols[0]), int(rows[0]), int(cols[-1] + 1), int(rows[-1] + 1)]

    # The private wallpaper is uniform. The workspace witness is a checkerboard.
    witness = (red == green) & (green == blue) & ((red == 102) | (red == 238))
    corners = image[np.ix_([0, image.shape[0] - 1], [0, image.shape[1] - 1])]
    bg = np.median(corners, axis=(0, 1))
    pixels = ((abs(red - bg[0]) > 8) | (abs(green - bg[1]) > 8)
              | (abs(blue - bg[2]) > 8)) & ~witness
    # Ignore the pointer and the desktop decoration away from the centerline.
    center = image.shape[1] // 2
    island_rows = pixels[:, center - 24:center + 24].sum(axis=1) >= 44
    pixels &= island_rows[:, None]
    hardware = (green - red > 23) & (green - blue > 23)
    osd = (red - green > 24) & (blue - green > 23)
    net = (red - green > 24) & (green - blue > 30)
    # A narrow battery wave or clock glyph can share the NET marker hue.
    net &= (net.sum(axis=1) > 80)[:, None]
    cards = [box(hardware[:, :center]), box(hardware[:, center:]), box(net)]
    if cards[1]:
        cards[1][0] += center
        cards[1][2] += center
    widths = np.convolve(pixels[:165].sum(axis=1), [1, 1, 1], mode="valid") // 3
    second_header = any(widths[y] >= 100 and max(widths[3:y - 12]) >= 100
                        and widths[y] - min(widths[y - 13:y - 6]) >= 24
                        for y in range(44, 145))
    solid = (red < 65) & (green < 65) & (blue < 65)
    rows = np.flatnonzero(solid[:, center - 24:center + 24].sum(axis=1) >= 44)
    solid_rows = solid[:, center - 24:center + 24].sum(axis=1) >= 44
    solid_shape = box(solid & solid_rows[:, None])
    oval = False
    if rows.size and rows[-1] - rows[0] > 110:
        # Leave room for the header/shoulder and the 30 px panel corners.
        body = solid[rows[0] + 45:rows[-1] - 30]
        edges = (body.argmax(axis=1), body[:, ::-1].argmax(axis=1))
        # A rounded rectangle has a straight side in its middle, even when
        # low-opacity paint makes the top or bottom of the silhouette ambiguous.
        oval = all(np.count_nonzero(np.abs(edge - np.median(edge)) <= 5) < len(body) * .45
                   for edge in edges)
    measured_rows = []
    if dashboard_rows:
        # The test style gives each dashboard-only row the same blue surface.
        # Separate vertical bands and sample fill away from labels and controls.
        marker = (blue - red > 28) & (blue - green > 22) & (red < 65)
        bands = np.flatnonzero(marker.sum(axis=1) > 80)
        for band in np.split(bands, np.where(np.diff(bands) > 1)[0] + 1):
            # A row clipped to its corner pixels hasn't exposed its full width.
            if band.size < round(8 * scale):
                continue
            bounds = box(marker[band])
            left, right = bounds[0], bounds[2]
            fill = blue[band, left + 9:right - 9]
            mask = marker[band, left + 9:right - 9]
            measured_rows.append([left, right, int(np.median(fill[mask]))])
    return {"shape": box(pixels), "solid_shape": solid_shape, "hardware": box(hardware), "cards": cards, "dashboard_rows": measured_rows, "osd": box(osd), "oval": oval,
            "second_header": bool(second_header),
            "slab": bool(hover["pixels"]["stretched_slab"](image, pixels))}


def width(box):
    return box[2] - box[0] if box else 0


def height(box):
    return box[3] - box[1] if box else 0


def input_region_commits(wire, surfaces):
    pending = {}
    paired = unpaired = 0
    for surface, request in re.findall(
            rb'-> wl_surface#(\d+)\.(set_input_region|attach(?=\(wl_buffer#)|commit)\(', wire):
        if surface not in surfaces:
            continue
        region, attached = pending.get(surface, (False, False))
        if request == b"commit":
            paired += int(region and attached)
            unpaired += int(region and not attached)
            pending.pop(surface, None)
        else:
            pending[surface] = (region or request == b"set_input_region", attached or request == b"attach")
    return paired, unpaired


def card_jumps(frames):
    panel_width = np.array([width(frame["solid_shape"]) for frame in frames])
    narrow, wide = panel_width.argmin(), panel_width.argmax()
    span = panel_width[wide] - panel_width[narrow]
    for index, name in enumerate(("CPU", "RAM", "NET")):
        boxes = [frame["cards"][index] for frame in frames]
        if not all(boxes):
            yield f"{name} disappeared during the shared transition"
            continue
        bounds = np.array([(x, y, r - x, b - y) for x, y, r, b in boxes])
        if np.ptp(bounds[:, 3]) > 2:
            yield f"{name} changed height or reflowed"
        # The shape and tabs use the same easing. Compare movement to the
        # painted panel so a dropped capture does not look like a row handoff.
        expected = (panel_width - panel_width[narrow])[:, None] * (bounds[wide] - bounds[narrow]) / max(span, 1)
        jumps = np.flatnonzero((np.abs(np.diff(bounds - expected, axis=0)) > 6).any(axis=1))
        if jumps.size:
            yield f"{name} bounds jumped relative to the panel at frame {jumps[0] + 1}"


def dashboard_row_errors(frames, opening, require_motion=True):
    previous = None
    initial_alpha = None
    first_motion = first_fade = None
    initial_width = width(next((f["cards"][2] for f in frames if f["cards"][2]), None))
    for index, frame in enumerate(frames):
        net = frame["cards"][2]
        if not net:
            continue
        if abs(width(net) - initial_width) > 2 and first_motion is None:
            first_motion = index
        if frame["dashboard_rows"]:
            alpha = frame["dashboard_rows"][0][2]
            if initial_alpha is None:
                initial_alpha = alpha
            if first_fade is None and (alpha > 45 if opening else alpha <= initial_alpha - 2):
                first_fade = index
            if previous is not None and (alpha - previous) * (1 if opening else -1) < -3:
                yield f"dashboard row opacity reversed at frame {index}"
            previous = alpha
    if require_motion and (first_motion is None or first_fade is None
                           or (not opening and first_fade > first_motion + 2)):
        yield "dashboard rows did not begin fading with the panel"


def dashboard_row_width_errors(frames):
    for index, frame in enumerate(frames):
        net = frame["cards"][2]
        if net and any(abs(left - net[0]) > 1 or abs(right - net[2]) > 1
                       for left, right, _ in frame["dashboard_rows"]):
            yield f"dashboard row width differs from content at frame {index}"


def probe(ctx, args):
    os.environ.pop("WAYLAND_DEBUG", None)
    capture = hover["pixels"]["build_capture"](ctx.runtime, args.protocol)
    destination = args.destination
    # The configured launcher fills the output vertically at scale 1.9.
    clip = ("90", "0", "1740", "1080") if args.config else ("460", "0", "1000", "920")
    log = ctx.runtime / "shell.log"
    click = "tap" if args.backend == "gpui" else "left"
    config = tomllib.loads(ctx.config.read_text())["shell"]
    scale = config["scale"]
    top_margin = round(config.get("top_margin", 6) * scale)
    island_surfaces = re.compile(
        rb'get_layer_surface\(new id zwlr_layer_surface_v1#(\d+), wl_surface#(\d+), wl_output#(\d+),[^\n]*"'
        + re.escape(ctx.island.encode()) + rb'"')

    def point(x, y, mode="move"):
        output(ctx.pointer, str(3840 + x), str(300 + y), "5760", "2160", mode)

    def command(*args):
        ctx.cli(*args, "--monitor", "DP-1")

    def state():
        return ctx.status()["windows"]["DP-1"]

    def layer():
        layers = json.loads(output("hyprctl", "-j", "layers"))
        return next((entry for level in layers["DP-1"]["levels"].values() for entry in level
                     if entry["namespace"] == ctx.island), {})

    def focus(kind, name):
        output("hyprctl", "dispatch", f"hl.dsp.focus({{{kind}={json.dumps(str(name))}}})")

    def screenshot():
        return Image.open(io.BytesIO(output("grim", "-g", "4300,300 1000x920", "-t", "ppm", "-"))).convert("L")

    def capture_step(label, action, reverse=None, samples=57):
        raw = ctx.runtime / "dashboard-morph.raw"
        before = layer()
        offset = log.stat().st_size
        with raw.open("wb") as sink, subprocess.Popen(
                [capture, str(samples), *clip, "DP-1"], stdout=sink) as proc:
            wait("first dashboard morph sample", lambda: raw.stat().st_size > 0, 5, proc)
            start = time.monotonic_ns()
            waypoint = action()
            intermediate = None
            reversed_at = None
            if reverse:
                time.sleep(max(0, .22 - (time.monotonic_ns() - start) / 1e9))
                intermediate = state()["view"]
                reversed_at = (time.monotonic_ns() - start) / 1e6
                reverse()
            require(proc.wait(timeout=10) == 0, "screencopy failed")
        # Large captures can take seconds to classify; sample the destination
        # while its feedback timeout still corresponds to the recorded frames.
        after_state = state()
        after = layer()
        frames = []
        if args.filmstrip:
            # Keep the original pixel scale so the card labels can be read.
            strip = Image.new("RGB", (740 * 4, 660 * ((samples + 3) // 4)))
        with raw.open("rb") as stream:
            while line := stream.readline():
                w, h, _, arrival = map(int, line.split())
                data = stream.read(w * h * 4)
                require(len(data) == w * h * 4, "truncated screencopy")
                image = np.frombuffer(data, dtype=np.uint8).reshape(h, w, 4)[:, :, 2::-1]
                rows = args.backend == "gpui" and label in (
                    "hover-dashboard", "dashboard-hover", "hover-dashboard-reversed", "dashboard-hover-reversed",
                    "hover-media-compact-dashboard", "dashboard-media-compact-hover",
                    "dashboard-media-compact-hover-reversed")
                info = measure(image, rows, scale)
                frames.append({"ms": round((arrival-start)/1e6, 3), **info})
                if args.filmstrip:
                    index = len(frames) - 1
                    tile = (Image.fromarray(image).resize((740, 660), Image.Resampling.LANCZOS)
                            if args.config else Image.fromarray(image[:660, 130:870]))
                    strip.paste(tile, (740 * (index % 4), 660 * (index // 4)))
                if args.save_frames:
                    Image.fromarray(image).save(destination / f"{label}-{len(frames) - 1:02}.png")
        raw.unlink()
        if args.filmstrip:
            strip.save(destination / f"{label}-filmstrip.png")
        if args.backend == "gtk" and args.media and label in ("media-compact-hover", "hover-media-compact",
                                    "dashboard-media-compact-hover", "hover-media-compact-reversed"):
            # Read the actual tooltip rather than accepting any expanded pill.
            tooltip = Image.fromarray(image[38:117, :]).resize((2000, 158))
            tooltip_path = destination / f"{label}-tooltip.png"
            tooltip.save(tooltip_path)
            tooltip_text = output("tesseract", tooltip_path, "stdout", "--psm", "6").decode().strip()
            tooltip_fill = np.flatnonzero((image[60] < 65).all(axis=1))
            tooltip_bounds = [int(tooltip_fill[0]), int(tooltip_fill[-1] + 1)] if tooltip_fill.size else None
        else:
            tooltip_text = None
            tooltip_bounds = None
        require(len(frames) == samples, "incomplete morph capture")
        with log.open("rb") as stream:
            prefix = stream.read(offset)
            wire = stream.read()
        outputs = set(re.findall(rb'wl_output#(\d+)\.name\("DP-1"\)', prefix))
        islands = {(island, surface) for island, surface, output in island_surfaces.findall(prefix)
                   if output in outputs}
        resizes = {tuple(map(int, dimensions)) for island, _ in islands
                   for dimensions in re.findall(rb'zwlr_layer_surface_v1#' + island
                                                + rb'\.set_size\((\d+), (\d+)\)', wire)}
        new_islands = [(island, surface) for island, surface, output in island_surfaces.findall(wire)
                       if output in outputs]
        paired, unpaired = input_region_commits(wire, {surface for _, surface in islands.union(new_islands)})
        if args.save_frames or unpaired:
            (destination / f"{label}.wire").write_bytes(wire)
        geometry = ["address", "x", "y", "w", "h"]
        return {"frames": frames, "after": after_state, "intermediate": intermediate, "reverse_ms": reversed_at,
                 "tooltip_text": tooltip_text, "tooltip_bounds": tooltip_bounds,
                "waypoint_ms": (waypoint - start) / 1e6 if waypoint else None, "remounts": len(new_islands),
                "region_commits_with_attach": paired, "region_commits_without_attach": unpaired,
                "geometry_changes": sorted(resizes - {(before.get("w"), before.get("h"))}),
                "layer_changed": any(before.get(key) != after.get(key) for key in geometry)}

    # Real workspace chips: use reversible active tint to locate the exact chip.
    report = {}
    with ExitStack() as apps:
        witnesses = apps.enter_context(ExitStack())
        if args.media:
            title = MEDIA_TITLE
            artwork = ""
            if args.media == "artwork":
                artwork = ctx.runtime / "media-sleeve.png"
                native["art"].sleeve().save(artwork)
            player = apps.enter_context(native["running"](
                [sys.executable, Path(__file__).with_name("native_parity") / "player.py",
                 str(artwork), str(ctx.bus_pid)], stdout=subprocess.DEVNULL,
                env=dict(os.environ, MITHSHELL_TEST_TRACK_TITLE=title)))
            wait("private playing MPRIS track", lambda: (ctx.status().get("media") or {}).get("title") == title
                 and ctx.status()["media"]["status"] == "Playing", process=player)
        focus("monitor", "DP-1")
        for desk in (2, 11):
            focus("workspace", desk)
            client = witnesses.enter_context(native["running"](["wev"], stdout=subprocess.DEVNULL,
                                                           stderr=subprocess.DEVNULL))
            wait(f"workspace {desk} witness", lambda: any(c["pid"] == client.pid
                 and c["workspace"]["id"] == desk for c in json.loads(output("hyprctl", "-j", "clients"))),
                 process=client)
        point(960, 700)
        command("open")
        def dashboard(desk):
            focus("workspace", desk)
            wait(f"workspace {desk}", lambda: any(m["name"] == "DP-1" and m["activeWorkspace"]["id"] == desk
                                                  for m in hover["monitors"]()))
            wait(f"shell sees workspace {desk}", lambda: any(
                m["name"] == "DP-1" and m["activeWorkspace"]["id"] == desk
                for m in ctx.status()["hyprland"]["monitors"]))
            time.sleep(.55)
            return screenshot()
        if not args.media and (not args.case or re.search(args.case, "dashboard-workspace-click")):
            chip_area = (620, 200, 920, 610) if args.config else (620, 200, 850, 380)
            x, y = workspace["button_position"](*(dashboard(desk).crop(chip_area) for desk in (2, 11, 2)))
            x += chip_area[0]
            y += chip_area[1]

        def workspace_id():
            return next(m["activeWorkspace"]["id"] for m in hover["monitors"]() if m["name"] == "DP-1")

        # The compositor does not run global bindings from wtype's virtual keyboard.
        # Use the same IPC commands the bindings invoke for weather, search and OSD.
        def osd(kind, timeout=5000):
            command("osd", kind, "--value", "11" if kind == "workspace" else "50", "--timeout", str(timeout))

        def notify(timeout=5000):
            return output("notify-send", "-p", "-t", str(timeout), "Island matrix", "Transition witness").strip()

        def dismiss_notice():
            output("gdbus", "call", "--session", "--dest", "org.freedesktop.Notifications",
                   "--object-path", "/org/freedesktop/Notifications", "--method",
                   "org.freedesktop.Notifications.CloseNotification", str(int(notice)))

        def center():
            return top_margin + round((24 if args.backend == "gpui" else 16) * scale)

        def header_click():
            current = state()
            top = current["y"] + (top_margin if args.backend == "gtk" else 0)
            point(960, top + round(16 * scale), click)

        def tab_click(label, default_x):
            if not args.config:
                return point(default_x, 85, click)
            if args.backend == "gtk":
                image = io.BytesIO()
                screenshot().crop((500, 55, 1000, 215)).save(image, format="PNG")
                rows = subprocess.check_output(["tesseract", "stdin", "stdout", "--psm", "11", "tsv"],
                                               input=image.getvalue(), stderr=subprocess.DEVNULL).decode()
                for line in rows.splitlines()[1:]:
                    fields = line.split("\t")
                    if fields[-1].casefold() == label.casefold():
                        x, y, w, h = map(int, fields[6:10])
                        return point(960 + x + w // 2, 55 + y + h // 2, click)
                raise AssertionError(f"no painted {label} tab")
            current = state()
            top = current["y"] + (top_margin if args.backend == "gtk" else 0)
            point(960 + current["width"] // 2 - round((1312 - default_x) * scale),
                  top + round(65 * scale), click)

        notice = None
        states = {
            "compact": lambda: point(960, 700),
            "hover": lambda: point(960, center()),
            "dashboard": header_click,
            "weather": lambda: command("weather"),
            "search": lambda: command("search"),
            "notification": notify,
            **{kind: (lambda kind=kind: osd(kind)) for kind in ("workspace", "volume", "brightness")},
        }
        feedback = {"workspace", "volume", "brightness", "workspace-click", "workspace-scroll"}

        def view(name, current=None):
            current = state() if current is None else current
            if args.media and name == "compact" and args.backend == "gpui":
                return current["view"] == "media" and not current["pointer_in_hover_region"]
            if args.media and args.backend == "gtk" and name in ("hover", "compact"):
                expected = (411, 36) if name == "hover" else (403, 32)
                return (current["view"] == "media" and (current["width"], current["height"]) == expected
                        and bool(current.get("pointer_in_hover_region")) == (name == "hover"))
            if name == "hover":
                return (current["view"] == "compact" and current.get("pointer_in_hover_region")
                        and current["height"] > 100 * scale
                        and (not args.media or current["media_playing"] and current["media_visible"]
                             and current["hardware_visible"]))
            return (current["view"] == ("osd" if name in feedback else name)
                    and (name != "compact" or current["height"] <= 40 * scale))

        def prepare(name, expiry):
            nonlocal notice
            if notice:
                dismiss_notice()
                notice = None
            point(410, 700)
            command("close")
            try:
                wait("compact source reset", lambda: view("compact"), seconds=1)
            except RuntimeError:
                # Frozen GTK can retain the hover expansion when closing search.
                # Closing a dashboard with the pointer outside resets that latch.
                command("open")
                if state()["view"] != "dashboard":
                    return False
                command("close")
                try:
                    wait("compact source after dashboard reset", lambda: view("compact"), seconds=2)
                except RuntimeError:
                    return False
            if name == "dashboard":
                command("open")
            elif expiry:
                if name == "notification":
                    notice = notify(1500)
                else:
                    osd(name, 1500)
            elif name != "compact":
                notice = states[name]()
            time.sleep(.62)
            if name == "hover" and not view(name):
                point(960, 700)
                point(960, center())
                time.sleep(.62)
            return view(name)

        def check(label, start, end, action, reverse=None, *, route, expiry=False, longer=False,
                  via=None, linger=False):
            if args.media and "media-compact" not in label:
                return
            if args.case and not re.search(args.case, label):
                return
            if reason := UNREACHABLE.get((args.backend, label)):
                report[label] = {"result": "unreachable", "reason": reason}
                return
            if not prepare(start, expiry):
                report[label] = {"result": "fail", "reason": "source view " + state()["view"], "route": route}
                return
            if end == "workspace-click":
                focus("workspace", 2)
                wait("workspace 2 before click", lambda: workspace_id() == 2)
                time.sleep(.35)
            workspace_before = workspace_id() if end in {"workspace-click", "workspace-scroll"} else None
            samples = 145 if expiry and longer else 110 if expiry or longer or linger else 57
            result = capture_step(label, action, reverse, samples=samples)
            result["route"] = route
            frames = result["frames"]
            flags = []
            if longer and result["waypoint_ms"] is None:
                flags.append("source did not reach compact before the next action")
            if via is not None and result["intermediate"] != via:
                flags.append(f"first action did not reach {via}")
            if result["tooltip_text"] is not None:
                tooltip = result["tooltip_text"].lower()
                words = ("docker", "development machine", "turntable")
                if end == "hover" and not all(word in " ".join(tooltip.split()) for word in words):
                    flags.append("full media title and player were not painted in the hover tooltip")
                if end == "hover":
                    left, right = result["tooltip_bounds"] or (0, 0)
                    if abs((left + right) / 2 - 500) > 16 or not 400 <= right - left <= 500:
                        flags.append("media tooltip placement differs from frozen GTK")
                if end == "compact" and "turntable" in tooltip:
                    flags.append("media title tooltip remained after pointer leave")
            if args.media and args.backend == "gpui" and end == "hover" and not all(frames[-1]["cards"]):
                flags.append("playing-media peek did not paint CPU, RAM and NET")
            if end in feedback:
                painted = [f for f in frames[3:] if width(f["osd"]) >= 90]
                if not painted or (end in states and not view(end, result["after"])):
                    result.update(result="fail", reason="no destination OSD paint detected")
                width_limit = 296 if args.backend == "gpui" else 342
                if any(height(f["osd"]) > 38 * scale or width(f["osd"]) > width_limit * scale for f in painted):
                    flags.append("oversized feedback")
                # The workspace action also animates the compositor's desktop.
                # Measure the painted island fill, not the changing client backdrop.
                if any(height(f["solid_shape"] if end == "workspace-click" else f["shape"]) > 95 * scale
                       for f in painted):
                    flags.append("paint below the feedback pill")
            if workspace_before is not None:
                workspace_after = workspace_id()
                result["active_workspaces"] = [workspace_before, workspace_after]
                if end == "workspace-click":
                    result["click_output_xy"] = [460 + x, y]
                    result["workspace_owners"] = {
                        row["id"]: row["monitor"] for row in json.loads(output("hyprctl", "-j", "workspaces"))
                        if row["id"] in (2, 11)
                    }
                    result["monitor_workspaces"] = workspace["workspaces"](hover["monitors"]())
                    if (workspace_before, workspace_after) != (2, 11):
                        flags.append("workspace button did not switch DP-1 from 2 to 11")
                elif workspace_after == workspace_before:
                    flags.append("workspace wheel did not switch DP-1")
            if label == "dashboard-external-workspace":
                if workspace_id() != 11:
                    result.update(result="fail", reason="external workspace switch did not reach DP-1")
                if any(width(f["osd"]) >= 90 for f in frames):
                    flags.append("compositor-only workspace switch displayed feedback")
            if end not in feedback and not view(end, result["after"]):
                result.update(result="fail", reason="destination view " + result["after"]["view"])
            if result["remounts"] or result["layer_changed"] or result["geometry_changes"]:
                flags.append("island layer geometry changed")
            if args.backend == "gpui" and result["region_commits_without_attach"]:
                flags.append("input region committed without a buffer attach")
            if args.backend == "gpui" and label == "hover-dashboard" and not result["region_commits_with_attach"]:
                flags.append("wire capture missed animated input commits")
            if any(f["slab"] for f in frames):
                flags.append("stretched slab")
            if any(f["oval"] for f in frames):
                flags.append("tall silhouette lacks straight sides")
            shared_cards = not (args.media and args.backend == "gtk") and (
                {start, end} == {"hover", "dashboard"} or reverse and label in {
                    "hover-dashboard-reversed", "dashboard-hover-reversed", "dashboard-media-compact-hover-reversed"})
            rollout = start in {"compact", "hover", "dashboard", "weather"} and end in {
                "compact", "hover", "dashboard", "weather"} and (start != end or reverse)
            if shared_cards and any(f["second_header"] for f in frames):
                flags.append("second header")
            if not reverse and "result" not in result and label != "dashboard-external-workspace":
                shape_key = "solid_shape" if end == "workspace-click" else "shape"
                shape_endpoints = [frames[0][shape_key], frames[-1][shape_key]]
                if result["waypoint_ms"] is not None:
                    waypoint = min(frames, key=lambda frame: abs(frame["ms"] - result["waypoint_ms"]))
                    shape_endpoints.append(waypoint[shape_key])
                if all(shape_endpoints):
                    left, top = (min(axis) - 12 for axis in zip(*(box[:2] for box in shape_endpoints)))
                    right, bottom = (max(axis) + 12 for axis in zip(*(box[2:] for box in shape_endpoints)))
                    if any(x < left or y < top or r > right or b > bottom
                           for x, y, r, b in (f[shape_key] for f in frames if f[shape_key])):
                        flags.append("paint outside endpoint envelope")
                if rollout and not longer:
                    # A tooltip may overlap the bottom of the media header. Compare
                    # panel-sized silhouettes here; the compact geometry is checked
                    # separately against GTK at the endpoints.
                    solid = [f["solid_shape"] for f in frames if f["solid_shape"]]
                    if args.backend == "gtk" and args.media and "hover" in (start, end):
                        solid = [bounds for bounds in solid if height(bounds) > 100]
                    sizes = [[metric(bounds) for bounds in solid]
                             for metric in (width, height)]
                    for samples in filter(None, sizes):
                        direction = 1 if samples[-1] >= samples[0] else -1
                        if any(direction * (b - a) < -8 for a, b in zip(samples, samples[1:])):
                            flags.append("non-monotonic rollout size")
                            break
            if shared_cards:
                if args.backend == "gpui":
                    flags.extend(card_jumps(frames))
                    flags.extend(dashboard_row_width_errors(frames))
                    if reverse:
                        split = next(i for i, f in enumerate(frames) if f["ms"] >= result["reverse_ms"])
                        flags.extend(dashboard_row_errors(frames[:split], start == "hover", require_motion=False))
                        # Pointer delivery can take one compositor frame.
                        flags.extend(dashboard_row_errors(frames[split + 2:], start == "dashboard",
                                                          require_motion=False))
                    else:
                        flags.extend(dict.fromkeys(dashboard_row_errors(frames, end == "dashboard")))
                        settled = frames[-1 if end == "dashboard" else 0]["dashboard_rows"]
                        if len(settled) < 3:
                            flags.append("missing settled workspace, audio, or notification row")
                visible = [(width(f["shape"]), width(f["hardware"])) for f in frames if f["hardware"]]
                for (panel, cards), (next_panel, next_cards) in zip(visible, visible[1:]):
                    if abs(next_panel - panel) > 2 and (next_panel - panel) * (next_cards - cards) < -8:
                        flags.append("hardware width reversed relative to the panel")
                        break
                    if abs(next_cards - cards) > abs(next_panel - panel) + 10:
                        flags.append("hardware snapped")
                        break
            if flags or "result" not in result:
                result["result"] = "fail" if flags else "pass"
            result["flags"] = flags
            report[label] = result
            (destination / "report.json").write_text(json.dumps(report, indent=2) + "\n")

        def enter(name, start):
            nonlocal notice
            if name == "compact":
                if start in ("dashboard", "weather", "search"):
                    point(40, 1000, click)
                elif start in feedback or start == "notification":
                    header_click()
                    point(410, 700)
                else:
                    states[name]()
            elif name == "hover" and start == "dashboard":
                header_click()
            elif (start, name) == ("dashboard", "weather"):
                tab_click("Weather", 1242)
            elif (start, name) == ("weather", "dashboard"):
                tab_click("Dashboard", 1166)
            elif name == "notification":
                notice = notify()
            else:
                states[name]()

        def sequence(start, end, expire_first):
            try:
                if not expire_first:
                    enter("compact", start)
                wait("dismissal before next action", lambda: view("compact"), seconds=1.7)
            except RuntimeError:
                return None
            waypoint = time.monotonic_ns()
            enter(end, "compact")
            return waypoint

        def input_for(start, end):
            if end == "notification":
                return "D-Bus notification delivery"
            if (start, end) in {("dashboard", "weather"), ("weather", "dashboard")}:
                return "pointer tab click"
            if end in feedback or end in ("search", "weather"):
                return f"{end} shortcut via IPC"
            return "pointer"

        if args.media:
            witnesses.close()
            for end in ("hover", "dashboard", "weather", "workspace", "volume", "brightness", "notification"):
                check(f"media-compact-{end}", "compact", end, lambda: enter(end, "compact"),
                      route=input_for("compact", end))
                if end in feedback and args.backend == "gtk":
                    check(f"{end}-media-compact", end, "compact", lambda: None,
                          route="natural timeout", expiry=True)
                else:
                    check(f"{end}-media-compact", end, "compact", lambda: enter("compact", end),
                          route="pointer dismissal or leave")
            check("dashboard-media-compact-reversed", "dashboard", "dashboard",
                  lambda: enter("compact", "dashboard"), lambda: command("open"),
                  route="outside click; reverse via dashboard IPC", via="media")
            check("hover-media-compact-dashboard", "hover", "dashboard",
                  states["dashboard"], route="click hovered media pill")
            def close_to_media_hover():
                if args.backend == "gpui":
                    return header_click()
                header_click()
                wait("media header below the pointer", lambda: view("hover"))
                point(1120, center())
                waypoint = time.monotonic_ns()
                states["hover"]()
                return waypoint
            check("dashboard-media-compact-hover", "dashboard", "hover", close_to_media_hover,
                  route="click dashboard header", longer=args.backend == "gtk")
            check("dashboard-media-compact-hover-reversed", "dashboard", "dashboard",
                  header_click, states["dashboard"], route="click dashboard header twice",
                  via="media" if args.backend == "gtk" else "compact")
            check("hover-media-compact-reversed", "hover", "hover",
                  states["compact"], states["hover"], route="leave and reenter the hovered pill",
                  via="media", linger=True)
        else:
            check("dashboard-workspace-click", "dashboard", "workspace-click",
                  # Match the native press/release cadence of the dedicated workspace probe.
                  lambda: point(460 + x, y, "left"), route="pointer workspace click")
            check("dashboard-external-workspace", "dashboard", "dashboard", lambda: focus("workspace", 11),
                  route="compositor workspace IPC")
            focus("workspace", 2)
            check("hover-workspace-scroll", "hover", "workspace-scroll",
                  lambda: point(960 - state()["width"] // 2 + round(24 * scale),
                                state()["y"] + round(16 * scale), "wheel-down"), route="pointer wheel")
            witnesses.close()
        for start in states:
            for end in states:
                if start != end:
                    dismiss_first = (
                        start == "notification" and end != "compact"
                        or start in feedback and end in ("hover", "dashboard")
                        or start in ("weather", "search") and end == "hover"
                        or start == "search" and end == "dashboard"
                    )
                    expire_first = args.backend == "gtk" and start in feedback and dismiss_first
                    close_shortcut = args.backend == "gtk" and start in feedback and end == "compact"
                    route = input_for(start, end)
                    if expire_first:
                        route = "natural timeout, then " + route
                    elif dismiss_first:
                        route = "pointer dismissal, then " + route
                    elif close_shortcut:
                        route = "close shortcut via IPC (GTK feedback has no click-to-dismiss)"
                    check(f"{start}-{end}", start, end,
                          lambda: (sequence(start, end, expire_first) if dismiss_first else
                                   command("close") if close_shortcut else enter(end, start)),
                          route=route, longer=dismiss_first, expiry=expire_first)
        for start in ("workspace", "volume", "brightness", "notification"):
            check(f"{start}-timeout", start, "compact", lambda: None,
                  route="natural timeout, pointer outside island", expiry=True)
        for start, end in (("hover", "dashboard"), ("dashboard", "hover"), ("compact", "hover"),
                           ("dashboard", "weather"), ("dashboard", "volume")):
            shortcut = end in ("weather", "volume")
            check(f"{start}-{end}-reversed", start, start, lambda: enter(end, start),
                  lambda: command("open") if shortcut else enter(start, end),
                  route=input_for(start, end) + ("; reverse via dashboard IPC" if shortcut else "; reverse via pointer"),
                  via={"volume": "osd"}.get(end, end) if shortcut else None)
    counts = {result: sum(entry["result"] == result for entry in report.values())
              for result in ("pass", "fail", "unreachable")}
    (destination / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    require(report, f"no matrix cases matched {args.case!r}")
    if not args.case:
        require(len(report) == (19 if args.media else 84), "matrix case count changed")
    require(sum(counts.values()) == len(report), "matrix contains an unclassified case")
    print(args.backend, counts, flush=True)
    if not args.observe_only:
        require(not counts["fail"], f"transition failures: {[key for key, v in report.items() if v['result'] == 'fail']}")
        required = {"dashboard-workspace-click", "hover-workspace-scroll", "dashboard-volume",
                    "hover-dashboard", "dashboard-hover"}
        missing = sorted(key for key in required & report.keys() if report[key]["result"] != "pass")
        require(not missing, f"required transitions did not run: {missing}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", choices=("gtk", "gpui"))
    parser.add_argument("binary", type=Path)
    parser.add_argument("protocol", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--observe-only", action="store_true", help="report failures without exiting nonzero")
    parser.add_argument("--save-frames", action="store_true")
    parser.add_argument("--filmstrip", action="store_true", help="save every captured frame in a contact sheet")
    parser.add_argument("--media", choices=("artwork", "no-artwork"), help="exercise the inline playing pill")
    parser.add_argument("--config", type=Path, help="copy a shell config into the private fixture")
    parser.add_argument("--case", help="only run matching case names")
    args = parser.parse_args()
    if args.config and args.media:
        parser.error("--media tests the inline pill; use the circle gate for a circle-owned player")
    args.destination.mkdir(parents=True, exist_ok=True)

    @contextmanager
    def setup():
        with hover["second_output"](True, True, True, False, False):
            runtime = Path(os.environ["XDG_RUNTIME_DIR"])
            config = runtime / "gate.toml"
            settings = config.read_text().replace('presentation="independent"', 'presentation="integrated"')
            if args.media:
                settings = settings.replace('right="media"', 'right="none"')
            if args.config:
                native["configure_from_file"](config, args.config)
            else:
                config.write_text(settings + '\n[notifications]\nposition="pill"\n')
            path = runtime / "colors.css"
            path.write_text(".hardware-stat { background-color: #107a20; }\n"
                            ".hardware-network { background-color: #965f19; }\n"
                            ".dashboard-only-row { background-color: #152be1; }\n"
                            ".osd-content { background-color: #a020a0; }\n")
            yield
    native["GATES"]["dashboard-morph"] = lambda ctx: probe(ctx, args)
    native["inside"](args.backend, args.binary.resolve(strict=True), "dashboard-morph",
                     animations=True, desktop=setup, monitor="DP-1")

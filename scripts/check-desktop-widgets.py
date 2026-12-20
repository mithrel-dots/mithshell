#!/usr/bin/env python3
"""Check desktop widget layer roles, input, and reload on private Hyprland."""
import argparse
from contextlib import ExitStack
from datetime import datetime, timedelta
import io
import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import sys

from PIL import Image, ImageChops, ImageColor, ImageStat


NAMESPACE = "mithshell-desktop-widgets"
TRACE_NEW = re.compile(r'create_surface\(new id wl_surface[#@](\d+)\)')
TRACE_SURFACE = re.compile(r'get_layer_surface\([^,]+, wl_surface[#@](\d+), [^,]+, 1, "' + NAMESPACE + r'"\)')
TRACE_REGION = re.compile(r'create_region\(new id wl_region[#@](\d+)\)')
TRACE_ADD = re.compile(r'wl_region[#@](\d+)\.add\((-?\d+), (-?\d+), (\d+), (\d+)\)')
TRACE_SET = re.compile(r'wl_surface[#@](\d+)\.set_input_region\(wl_region[#@](\d+)\)')
TRACE_COMMIT = re.compile(r'wl_surface[#@](\d+)\.commit\(\)')


def widget_input(trace):
    surface = committed = None
    regions = {}
    # A client may set the region before the surface gets its layer role.
    pending = {}
    for line in trace.splitlines():
        if match := TRACE_NEW.search(line):
            pending.pop(match[1], None)
        elif match := TRACE_SURFACE.search(line):
            surface, committed = match[1], None
        elif match := TRACE_REGION.search(line):
            regions[match[1]] = []
        elif match := TRACE_ADD.search(line):
            regions.setdefault(match[1], []).append(tuple(map(int, match.groups()[1:])))
        elif match := TRACE_SET.search(line):
            pending[match[1]] = tuple(regions[match[2]])
        elif (match := TRACE_COMMIT.search(line)) and match[1] == surface:
            committed = pending.pop(surface, committed)
    return committed


def matching_pixels(image, expected):
    delta = ImageChops.difference(image, expected)
    red, green, blue = delta.split()
    return ImageChops.lighter(ImageChops.lighter(red, green), blue).point(
        lambda channel: 255 if channel <= 2 else 0)


def color_mask(image, color):
    return matching_pixels(image, Image.new("RGB", image.size, color))


def clock_ink(clock, wallpaper, primary):
    expected = Image.blend(wallpaper, Image.new("RGB", clock.size, primary), 0.88)
    change = ImageChops.difference(clock, wallpaper)
    red, green, blue = change.split()
    changed = ImageChops.lighter(ImageChops.lighter(red, green), blue).point(
        lambda channel: 255 if channel > 2 else 0)
    return ImageChops.multiply(matching_pixels(clock, expected), changed)


def check_clock(frame, baseline, bounds, primary):
    clock = frame.crop(bounds)
    wallpaper = baseline.crop(bounds)
    ink = clock_ink(clock, wallpaper, primary)
    change = ImageChops.difference(clock, wallpaper)
    if not ink.getbbox() or ink.histogram()[255] < 200:
        return False
    left, top, right, bottom = ink.getbbox()
    # Find wallpaper through a gap among the glyphs in the middle of the
    # clock's painted extent. A fill behind the clock would tint this too.
    for y in range(top + (bottom - top) // 3, bottom - (bottom - top) // 3, 8):
        x = (left + right) // 2
        if not change.crop((x - 4, y, x + 4, y + 8)).getbbox():
            return True
    return False


def check_tasks(frame, baseline, rect, primary):
    x, y, width, height = rect
    # Space after the short task title is inside the visible task row.
    blank = (x + width * 3 // 4, y + height // 4, x + width * 7 // 8, y + height * 3 // 4)
    if ImageChops.difference(frame.crop(blank), baseline.crop(blank)).getbbox():
        return False

    header = (x + 8, y - 2 * height, x + width - 8, y)
    title = frame.crop(header)
    if color_mask(title, primary).histogram()[255] < 12:
        return False
    # The right half of the heading has no text. Detect the accent rule
    # across that area, with untouched wallpaper directly above and below.
    title = title.crop((title.width // 2, 0, title.width, title.height))
    wallpaper = baseline.crop((header[2] - title.width, header[1], header[2], header[3]))
    change = ImageChops.difference(title, wallpaper)
    expected = Image.blend(wallpaper, Image.new("RGB", title.size, primary), 0.35)
    for row in range(1, title.height - 1):
        line = (0, row, title.width, row + 1)
        if (not change.crop((0, row - 1, title.width, row)).getbbox()
                and not change.crop((0, row + 1, title.width, row + 2)).getbbox()
                and change.crop(line).convert("L").getextrema()[0] > 0
                and max(high for _, high in ImageChops.difference(
                    title.crop(line), expected.crop(line)).getextrema()) <= 4):
            return True
    return False


def main(args):
    smoke = runpy.run_path(str(Path(__file__).with_name("smoke-gpui-shell.py")))
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    smoke["private_environment"](runtime)
    output, wait = smoke["output"], smoke["wait"]
    primary, = wait("initial private output", lambda: json.loads(output("hyprctl", "-j", "monitors")))
    first, second = primary["name"], "DESKTOP-WIDGETS-2"
    config = runtime / "desktop.toml"
    first_source, next_source = "#109844", "#b4315d"
    green_image, red_image = runtime / "green.png", runtime / "red.png"
    Image.new("RGB", (8, 4), first_source).save(green_image)
    Image.new("RGB", (8, 4), next_source).save(red_image)
    wallpaper = args.wallpaper
    if wallpaper is None:
        wallpaper = runtime / "wallpaper.png"
        Image.new("RGB", (8, 4), "#28314c").save(wallpaper)
    checklist = runtime / "tasks.md"
    checklist.write_text("# Fixture\n- [ ] Verify desktop input\n")
    tomorrow = (datetime.now().astimezone() + timedelta(days=1)).replace(microsecond=0)
    (runtime / "agenda.toml").write_text(
        f'[[events]]\nstarts_at = "{tomorrow.isoformat()}"\ntitle = "Project review"\n'
    )

    def configure(connector, **widgets):
        flags = "".join(f"{key} = {json.dumps(value)}\n" for key, value in widgets.items())
        config.write_text(
            f'[shell]\nmonitors = [{json.dumps(connector)}]\nscale = 1\n'
            '[shell.motion.content_out]\nduration_ms = 1800\n'
            '[shell.motion.content_in]\nduration_ms = 1800\n'
            f'[media]\nvisualizer = false\n'
            f'[theme.source]\nkind = "image"\npath = {json.dumps(str(green_image))}\n'
            f'[desktop_widgets]\ntasks_file = "tasks.md"\nagenda_file = "agenda.toml"\ndisk_path = "."\n{flags}'
        )

    def layers(levels=("0", "1", "2", "3")):
        return smoke["mapped_layers"](NAMESPACE, levels)

    def only(process, *names):
        def probe():
            mapped = layers()
            return (sorted(name for name, _ in mapped) == sorted(names)
                    and sorted(name for name, _ in layers(("1",))) == sorted(names))

        wait(f"desktop Bottom layers on {names}", probe, seconds=15, process=process)

    def stop(process):
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=5)

    def frame():
        with Image.open(io.BytesIO(output("grim", "-o", first, "-t", "ppm", "-"))) as image:
            return image.copy()

    def loaded_palette(source):
        data = json.loads(output(args.binary, "status", "--json"))["data"]
        assert not data["theme"]["error"], data["theme"]["error"]
        if not data["theme"]["pending"] and data["palette"]["source"] == source:
            return data["palette"]

    configure(first)
    sandbox = smoke["daemon_sandbox"](runtime, args.binary, private_tmp=True)
    pointer = args.pointer
    log = runtime / "desktop.log"
    with ExitStack() as cleanup:
        wallpaper_daemon = subprocess.Popen(["awww-daemon"])
        cleanup.callback(stop, wallpaper_daemon)

        def wallpaper_ready():
            return subprocess.run(["awww", "query"], capture_output=True, timeout=3).returncode == 0

        wait("private wallpaper daemon", wallpaper_ready)
        backdrop_bounds = (0, primary["height"] // 2, primary["width"], primary["height"])
        bare = frame().crop(backdrop_bounds)
        output("awww", "img", "--transition-type", "none", str(wallpaper))
        wait("composited wallpaper", lambda: ImageChops.difference(
            frame().crop(backdrop_bounds), bare).getbbox())
        if args.wallpaper is None:
            wait("fixture wallpaper pixels", lambda: frame().getpixel((0, 0)) == (40, 49, 76))

        stream = cleanup.enter_context(log.open("w"))
        process = subprocess.Popen(
            [*sandbox, "--chdir", "/fixture", "--", "/mithshell", "daemon",
             "--config", config, "--no-global-services"],
            env=dict(os.environ, WAYLAND_DEBUG="client"), stdout=stream, stderr=stream,
        )
        cleanup.callback(stop, process)
        try:
            wait("private island", lambda: first in smoke["mapped"]("mithshell-island"), process=process)
            only(process)
            baseline = frame()

            configure(first, clock=True)
            output(args.binary, "reload")
            only(process, first)
            wait("explicit empty clock input region", lambda: widget_input(log.read_text()) == (),
                 process=process)
            first_geometry = dict(layers())[first]
            assert (first_geometry["w"], first_geometry["h"]) == (primary["width"], primary["height"])
            clock_bounds = (baseline.width // 4, 100, baseline.width * 3 // 4, baseline.height // 3)
            green = wait("green wallpaper source", lambda: loaded_palette(first_source), process=process)
            wait("accent clock glyphs with wallpaper between them", lambda: check_clock(
                frame(), baseline, clock_bounds, green["primary"]), process=process)
            transparent = (0, baseline.height // 2, baseline.width, baseline.height)
            clock_frame = frame()
            assert not ImageChops.difference(
                clock_frame.crop(transparent), baseline.crop(transparent)
            ).getbbox(), "clock layer changed pixels outside widget content"

            configure(first, clock=True, tasks=True)
            output(args.binary, "reload")
            only(process, first)
            (x, y, width, height), = wait("a single native task hit region",
                lambda: widget_input(log.read_text()), process=process)
            assert 0 < width < baseline.width / 2 and 0 < height < baseline.height / 4
            rect = x, y, width, height
            wait("accent Tasks heading and separator over untouched wallpaper", lambda: check_tasks(
                frame(), baseline, rect, green["primary"]), process=process)

            wallpaper_clock = baseline.crop(clock_bounds)
            glyphs = clock_ink(frame().crop(clock_bounds), wallpaper_clock, green["primary"])
            assert glyphs.getbbox()

            def clock_strength():
                delta = ImageChops.difference(frame().crop(clock_bounds), wallpaper_clock)
                return ImageStat.Stat(delta.convert("L"), glyphs).mean[0]

            full = clock_strength()
            output(args.binary, "toggle-widgets")
            wait("clock fading out", lambda: 0.05 * full < clock_strength() < 0.95 * full,
                 process=process)
            wait("hidden clock and click-through tasks", lambda: clock_strength() <= 2
                 and widget_input(log.read_text()) == (), process=process)
            configure(first, clock=True, tasks=True, agenda=True)
            output(args.binary, "reload")
            only(process, first)
            assert clock_strength() <= 2 and widget_input(log.read_text()) == ()
            output(args.binary, "toggle-widgets")
            wait("clock fading in", lambda: 0.05 * full < clock_strength() < 0.95 * full,
                 process=process)
            wait("widgets fully restored with task input", lambda: check_clock(
                frame(), baseline, clock_bounds, green["primary"])
                and widget_input(log.read_text()) == (rect,), process=process)

            print("PASS: widgets fade out, remain click-through across reload, and fade back in.")
            output(args.binary, "theme", "set", "--image", red_image)
            red = wait("red wallpaper source", lambda: loaded_palette(next_source), process=process)
            assert red["primary"] != green["primary"]

            def recolored_widgets():
                image = frame()
                return (check_clock(image, baseline, clock_bounds, red["primary"])
                        and check_tasks(image, baseline, rect, red["primary"]))

            wait("clock and Tasks repainted from the new image source", recolored_widgets, process=process)
            print("PASS: native clock glyphs, Tasks heading and accent divider follow the image palette. "
                  "Wallpaper pixels remain inside both widgets.")
            output(pointer, str(x + width // 2), str(y + height // 2),
                   str(baseline.width), str(baseline.height), "left")
            wait("task click updates checklist on disk", lambda: "- [x]" in checklist.read_text(),
                 process=process)

            if args.screenshot:
                configure(first, **dict.fromkeys(
                    ("clock", "weather", "tasks", "agenda", "system", "now_playing", "github"), True
                ))
                output(args.binary, "reload")
                wait("capture layout and checklist ready", lambda: widget_input(log.read_text()),
                     process=process)
                only(process, first)
                output("grim", "-o", first, "-t", "png", args.screenshot)
                print(f"Screenshot saved to {args.screenshot}")

            output("hyprctl", "output", "create", "headless", second)
            only(process, first)
            configure("*", clock=True)
            output(args.binary, "reload")
            only(process, first, second)
            output("wlr-randr", "--output", first, "--scale", "2")
            wait("widget resizes with logical output", lambda: any(
                name == first and layer["w"] == first_geometry["w"] // 2
                and layer["h"] == first_geometry["h"] // 2 for name, layer in layers(("1",))
            ), process=process)
            output("hyprctl", "output", "remove", second)
            only(process, first)

            configure(first)
            output(args.binary, "reload")
            only(process)
        except Exception:
            print(log.read_text()[-9000:], file=sys.stderr)
            raise
    print("PASS: independent widget selection, Bottom layer, native input, reload, output scale and hotplug.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=lambda path: Path(path).resolve())
    parser.add_argument("--screenshot", type=lambda path: Path(path).resolve())
    parser.add_argument("--wallpaper", type=lambda path: Path(path).resolve())
    opts = parser.parse_args()
    opts.pointer = os.environ.get("MITHSHELL_PRIVATE_POINTER")
    if not opts.pointer:
        parser.error("run through scripts/run-outside-dismiss-hyprland.py --private-client")
    main(opts)

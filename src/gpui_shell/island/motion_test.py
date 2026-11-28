"""Private native motion gate (requires wev and Tesseract). Run in each mode:

python3 scripts/run-outside-dismiss-hyprland.py --private-client \
    python3 src/gpui_shell/island/motion_test.py /absolute/path/to/mithshell gpui on

Use `gtk on` and `gtk off` for the frozen GTK control.
"""
from datetime import date, timedelta
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys

from PIL import Image


ROOT = Path(__file__).resolve().parents[3]
spec = importlib.util.spec_from_file_location("smoke", ROOT / "scripts/smoke-gpui-shell.py")
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)
output = smoke.output


def configure(path, connector, **kwargs):
    configure_shell(path, connector, **kwargs)
    with path.open("a") as config:
        config.write("""
[battery]
wave = true
tint = false
orientation = "horizontal"
[shell.motion.peek_enter]
duration_ms = 1500
[shell.motion.peek_exit]
duration_ms = 500
[shell.motion.island_open]
duration_ms = 950
[shell.motion.island_close]
duration_ms = 950
""")


def exercise(binary, config, monitor, _desktop, _server, daemon):
    name = monitor["name"]
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    pointer = runtime / "pointer"
    namespace = smoke.ISLAND if backend == "gpui" else "mithshell"

    def wait(label, probe):
        return smoke.wait(label, probe, process=daemon)

    def state():
        return json.loads(output(binary, "status", "--json"))["data"]["windows"].get(name, {})

    def layer():
        return dict(smoke.mapped_layers(namespace)).get(name)

    def catcher():
        return dict(smoke.mapped_layers("mithshell-dismiss")).get(name)

    def point(x, y, click=False):
        output(pointer, *map(str, (x, y, monitor["width"], monitor["height"])),
               "left" if click else "move-only")

    def command(action):
        output(binary, action, "--monitor", name)

    def resting():
        sample, mapped = state(), layer()
        return (sample if mapped and sample.get("view") == "compact" and sample["height"] <= 52
                and not sample.get("pointer_in_hover_region") and not sample.get("transition_active")
                else None)

    def pixels(x, y, width, height):
        return Image.open(io.BytesIO(output("grim", "-s", "1", "-g",
            f"{x},{y} {width}x{height}", "-t", "ppm", "-"))).convert("RGB")

    def battery_paint(orientation):
        sample = resting()
        if not sample:
            return None
        mapped = layer()
        width, height = sample["width"], sample["height"]
        x = mapped["x"] + (mapped["w"] - width) // 2
        im = pixels(x, mapped["y"] + sample["y"], width, height)
        # Raw synthetic 51% hue in four interior patches; foreground glyphs
        # occupy only a minority of any patch.
        def coverage(cx, cy):
            rgb = im.load()
            return sum(r > 235 and 155 < g < 205 and b < 35
                       for y in range(cy - 2, cy + 2) for x in range(cx - 6, cx + 6)
                       for r, g, b in (rgb[x, y],))

        tl, tr, bl, br = (coverage(x, y) for y in (height // 4, height * 3 // 4)
                          for x in (width // 4, width * 3 // 4))
        filled, empty = ((bl + br, tl + tr) if orientation == "horizontal"
                         else (tl + bl, tr + br))
        return (filled, empty) if filled > 45 and empty < 8 else None

    def calendar_paint():
        mapped, sample = layer(), state()
        center = mapped["x"] + mapped["w"] // 2
        top = mapped["y"] + sample["y"]
        x, y = center - 310, top + 160
        image = pixels(x, y, 620, sample["height"] - 173)
        with io.BytesIO() as png:
            image.resize((image.width * 3, image.height * 3)).save(png, "PNG")
            tsv = subprocess.check_output(["tesseract", "stdin", "stdout", "--psm", "6", "tsv"],
                                          input=png.getvalue(), stderr=subprocess.DEVNULL, timeout=3)
        words = {}
        for row in tsv.decode().splitlines()[1:]:
            fields = row.split("\t")
            if len(fields) == 12 and fields[11]:
                left, above, width, height = map(int, fields[6:10])
                words[fields[11].casefold()] = (x + (2 * left + width) // 6, y + (2 * above + height) // 6)
        return center, words

    def check_calendar():
        today = date.today()
        month = today.strftime("%B")
        next_start = (today.replace(day=1) + timedelta(days=32)).replace(day=1)
        next_month = next_start.strftime("%B")
        day = 12 if today.day == 15 else 15
        center, words = wait("painted current month", lambda:
                             frame if month.casefold() in (frame := calendar_paint())[1] else None)
        # The GPUI header puts month/year controls on the edges; GTK groups
        # its month arrows around the left-aligned month label.
        point(center + (266 if backend == "gpui" else -172), words[month.casefold()][1], click=True)
        _, words = wait("painted next month", lambda:
                        frame if next_month.casefold() in (frame := calendar_paint())[1] else None)
        heading = words[next_month.casefold()][1]
        # The private harness sets LC_TIME through LC_ALL. Both backends use it.
        first, origin, labels = output("locale", "first_weekday", "week-1stday", "abday").decode().splitlines()
        first = (int(first) - 1 + {"19971130": 0, "19971201": 1}[origin]) % 7
        sunday_based = (next_start.weekday() + day) % 7
        label = labels.split(";")[sunday_based]
        offset = (next_start.weekday() + 1 - first) % 7 or 7
        week, weekday = divmod(offset + day - 1, 7)
        cell_width, first_row, row_height = (88, 54, 27) if backend == "gpui" else (89, 62, 30)
        x = center + (weekday - 3) * cell_width
        y = heading + first_row + week * row_height

        def read_line(image, *options):
            with io.BytesIO() as png:
                image.resize((image.width * 6, image.height * 6)).save(png, "PNG")
                return subprocess.check_output(
                    ["tesseract", "stdin", "stdout", "--psm", "7", *options],
                    input=png.getvalue(), stderr=subprocess.DEVNULL, timeout=3).decode().strip()

        # Isolate the expected column so the checkerboard underlay and other
        # weekday labels cannot confuse OCR on the selected heading.
        label_image = pixels(x - 30, heading + 19, 60, 25).convert("L")
        painted_label = read_line(label_image.point(lambda p: 0 if p > 145 else 255))
        assert painted_label.casefold() == label.casefold(), (painted_label, label, weekday)

        def selected_ink():
            rgb = pixels(x - 16, y - 7, 32, 14).load()
            return sum(b >= 180 and b - r >= 35 for iy in range(14) for ix in range(32)
                       for r, _, b in (rgb[ix, iy],))

        assert selected_ink() < 30, "target day was already highlighted"
        point(x, y, click=True)
        point(center, heading)
        wait("painted selection on clicked day", lambda: selected_ink() > 150)
        digit = pixels(x - 12, y - 8, 24, 16).convert("L").point(lambda p: 0 if p < 110 else 255)
        number = read_line(digit, "-c", "tessedit_char_whitelist=0123456789")
        assert number == str(day), (number, day)
        print(f"{backend}: calendar painted {month} → {next_month}, selected {day} under {label} (column {weekday + 1})")
        # Both calendars show six weeks; the last cell always belongs to the following month.
        last = next_start + timedelta(days=41 - offset)
        point(center + 3 * cell_width, heading + first_row + 5 * row_height, click=True)
        wait("last cell in week six opens its month", lambda: last.strftime("%B").casefold() in calendar_paint()[1])

    log_path = runtime / "island-wev.log"
    with log_path.open("w") as log, subprocess.Popen(
        ["stdbuf", "-oL", "wev", "-f", "wl_pointer:button"], stdout=log
    ) as client:
        try:
            witness = wait("mapped private input witness", lambda: next(
                (c for c in json.loads(output("hyprctl", "-j", "clients"))
                 if c["pid"] == client.pid and c["mapped"]), None))
            outside = tuple(x + extent // 2 for x, extent in zip(witness["at"], witness["size"]))
            point(*outside)
            idle = wait("resting geometry", resting)
            if not animated:
                horizontal = wait("painted upward battery fill", lambda: battery_paint("horizontal"))
                config.write_text(config.read_text().replace(
                    'orientation = "horizontal"', 'orientation = "vertical"'))
                output(binary, "reload")
                vertical = wait("painted rightward battery fill", lambda: battery_paint("vertical"))
                print(f"{backend}: 51% battery painted bottom then left (filled/unfilled samples: "
                      f"{horizontal} → {vertical})")
                idle = wait("resting geometry after battery reload", resting)
            rest = layer()
            header = rest["x"] + rest["w"] // 2, rest["y"] + 16
            point(*header)
            if animated:
                peak = wait("intermediate Peek geometry", lambda:
                            (s if idle["width"] + 48 < (s := state())["width"] < 470 else None))
                point(*outside)
                reverse = wait("sampled width during hover reversal", lambda:
                               (s if idle["width"] < (s := state())["width"] < peak["width"] else None))
            else:
                wait("Peek rolls out without animation", lambda: state()["height"] > idle["height"] + 30)
                point(*outside)
            wait("reversal settles at rest", resting)
            if animated:
                print(f"{backend}: Peek {idle['width']} → {peak['width']} → {reverse['width']}")
                if backend == "gtk":
                    print("GTK BASELINE UNSUPPORTED: transition_active status for tab switches")

            for page, change in (("dashboard", "open"), ("weather", "weather"), ("dashboard", "open")):
                command(change)

                def with_header():
                    sample = state()
                    assert sample["compact_visible"] and sample["compact_opacity"] >= .99, sample
                    return sample

                if animated and backend == "gpui":
                    wait(f"{page} switching with retained header", lambda: with_header()["transition_active"])
                visible = "weather_visible" if page == "weather" else "dashboard_visible"
                wait(f"{page} with retained header", lambda: (s := with_header())["view"] == page
                     and s[visible] and s["height"] > 180 and not s.get("transition_active"))

            command("weather")
            wait("Weather before outside click", lambda: state()["view"] == "weather"
                 and not state().get("transition_active") and catcher())
            if not animated:
                check_calendar()
            point(60, outside[1], click=True)
            wait("outside click dismisses Weather", resting)
            command("open")
            wait("dashboard before Escape", lambda: state()["view"] == "dashboard" and catcher())
            output("wtype", "-k", "Escape")
            wait("Escape restores compact geometry", lambda: resting() and not catcher())
            before = log_path.read_text().count("button: 272")
            point(outside[0], witness["at"][1] + 125, click=True)
            wait("click passes through former dashboard footprint after collapse",
                 lambda: log_path.read_text().count("button: 272") >= before + 2)
        except Exception:
            print("island:", state(), "layer:", layer(), "catcher:", catcher(), file=sys.stderr)
            raise
        finally:
            client.terminate()
    print(f"PASS: {backend} motion {'on' if animated else 'off'}, retained header and post-collapse input")


if __name__ == "__main__":
    if len(sys.argv) != 4 or sys.argv[2] not in ("gtk", "gpui") or sys.argv[3] not in ("on", "off"):
        sys.exit(__doc__)
    backend, animated = sys.argv[2], sys.argv[3] == "on"
    del sys.argv[2:]
    configure_shell = smoke.configure
    smoke.configure, smoke.exercise = configure, exercise
    smoke.main(animations=animated)

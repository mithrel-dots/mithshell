#!/usr/bin/env python3
"""Build a test-only daemon and capture populated widgets in private Hyprland."""
import argparse
from contextlib import ExitStack
from datetime import datetime, timedelta
import errno
import hashlib
import io
import json
import os
from pathlib import Path
import runpy
import shutil
import statistics
import subprocess
import sys
import time
import tomllib

from PIL import Image, ImageChops


HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
STAGE = ROOT / "target/desktop-widget-fixture"
HTTP_FIXTURE = HERE / "fixtures/desktop-widget-https.py"
MODES = {
    "wide": (3840, 2160),
    "desktop": (1920, 1080),
    "laptop": (1280, 720),
    "tablet": (960, 900),
    "portrait": (700, 950),
}
MPRIS_PATH = "/org/mpris/MediaPlayer2"
SPOTIFY = "org.mpris.MediaPlayer2.spotify"
PLAYER = "org.mpris.MediaPlayer2.Player"
SYNCED = "200\tNight Transit\tLuna Vale\t222"
FIRST_LYRICS = ("Rain taps on the window", "All the streets turn silver", "Copper birds are waking",
                "Morning folds the shadows", "Lanterns mark the crossing", "Signals cross the river",
                "Paper boats drift slowly", "Evening fills the valley", "Until the road turns blue")


def write_changed(path, content):
    if not path.is_file() or path.read_text() != content:
        path.write_text(content)


def fixture_certificates(stage, roots):
    server = stage / "server.pem"
    if (roots / "ca.der").is_file() and (stage / "server.key").is_file() and server.is_file():
        names = subprocess.check_output(["openssl", "x509", "-in", server,
                                         "-noout", "-ext", "subjectAltName"])
        if b"DNS:lrclib.net" in names:
            return

    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=stage, check=True, stdout=subprocess.DEVNULL)

    openssl("req", "-x509", "-nodes", "-newkey", "ec",
            "-pkeyopt", "ec_paramgen_curve:prime256v1", "-days", "3650",
            "-subj", "/CN=Mithshell desktop screenshot fixture CA",
            "-addext", "basicConstraints=critical,CA:TRUE", "-out", "ca.pem", "-keyout", "ca.key")
    openssl("req", "-new", "-nodes", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1",
            "-subj", "/CN=Desktop screenshot API fixture", "-out", "server.csr", "-keyout", "server.key")
    extensions = stage / "server.ext"
    extensions.write_text("basicConstraints=critical,CA:FALSE\nextendedKeyUsage=serverAuth\n"
                          "subjectAltName=DNS:api.github.com,DNS:api.open-meteo.com,"
                          "DNS:geocoding-api.open-meteo.com,DNS:lrclib.net\n")
    openssl("x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-CAcreateserial", "-out", "server.pem", "-days", "3650", "-extfile", extensions.name)
    openssl("x509", "-in", "ca.pem", "-outform", "DER", "-out", str(roots / "ca.der"))
    for name in ("ca.key", "ca.pem", "ca.srl", "server.csr", "server.ext"):
        (stage / name).unlink()


def build(stage):
    # A separate Cargo workspace keeps Cargo.lock, the app's public trust store
    # and the ordinary mithshell binary independent of the fixture.
    roots = stage / "fixture-roots"
    roots.mkdir(parents=True, exist_ok=True)
    fixture_certificates(stage, roots)
    certificate = roots / "ca.der"
    fingerprint = hashlib.sha256(certificate.read_bytes()).hexdigest()[:16]
    # Cargo shares artifacts for local packages with the same relative path.
    # Key the CA package and binary by certificate when sharing a target dir.
    roots = stage / f"fixture-roots-{fingerprint}"
    roots.mkdir(exist_ok=True)
    if not (roots / "ca.der").is_file():
        shutil.copyfile(certificate, roots / "ca.der")
    for name in ("src", "vendor", "config", "protocols"):
        link = stage / name
        if not link.is_symlink():
            link.symlink_to(ROOT / name, target_is_directory=True)
    shutil.copyfile(ROOT / "Cargo.lock", stage / "Cargo.lock")
    locked = {package["name"]: package["version"]
              for package in tomllib.loads((ROOT / "Cargo.lock").read_text())["package"]}
    write_changed(roots / "Cargo.toml", f"""
[package]
name = "webpki-roots"
version = "{locked["webpki-roots"]}"
edition = "2024"
[dependencies]
rustls-pki-types = "={locked["rustls-pki-types"]}"
rustls-webpki = {{ version = "={locked["rustls-webpki"]}", default-features = false }}
[lib]
path = "roots.rs"
""")
    write_changed(roots / "roots.rs", """
use rustls_pki_types::{CertificateDer, TrustAnchor};
use std::sync::LazyLock;

pub static TLS_SERVER_ROOTS: LazyLock<[TrustAnchor<'static>; 1]> = LazyLock::new(|| {
    let certificate = &CertificateDer::from_slice(include_bytes!("ca.der"));
    [webpki::anchor_from_trusted_cert(certificate).expect("fixture CA DER").to_owned()]
});
""")
    manifest = (ROOT / "Cargo.toml").read_text()
    manifest = manifest.replace('[package]\n', '[package]\nautobins = false\n', 1)
    patches = "[patch.crates-io]\n"
    if patches not in manifest:
        manifest += f"\n{patches}"
    manifest = manifest.replace(patches, f'{patches}webpki-roots = {{ path = "{roots.name}" }}\n', 1)
    name = f"mithshell-widget-fixture-{fingerprint}"
    write_changed(stage / "Cargo.toml", manifest + f"""
[[bin]]
name = "{name}"
path = "src/main.rs"
""")
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve()
    subprocess.run(["cargo", "build", "--offline", "--manifest-path", stage / "Cargo.toml",
                    "--target-dir", target, "--bin", name], check=True)
    binary = stage / "mithshell-widget-fixture"
    binary.unlink(missing_ok=True)
    built = target / "debug" / name
    try:
        binary.hardlink_to(built)
    except OSError as error:
        if error.errno != errno.EXDEV:
            raise
        shutil.copy2(built, binary)
    print(f"Fixture daemon: {binary}")


def configure(runtime, connector, now, login, city, verify_lyrics, wallpaper):
    (runtime / "tasks.md").write_text(
        "- [x] Review the type scale\n- [ ] Photograph the trail\n- [ ] Finish the field notes\n")
    events = [
        ("Studio meeting", timedelta(minutes=30)),
        ("Evening walk", timedelta(hours=2)),
        ("Project review", timedelta(days=1)),
    ]
    (runtime / "agenda.toml").write_text("".join(
        f'[[events]]\ntitle = {json.dumps(title)}\n'
        f'starts_at = "{(now + delay).isoformat(timespec="seconds")}"\n'
        for title, delay in events))
    config = runtime / "gallery.toml"
    theme = f"""
[theme.source]
kind = "image"
path = {json.dumps(str(wallpaper), ensure_ascii=False)}
""" if wallpaper else ""
    config.write_text(f"""
[shell]
monitors = [{json.dumps(connector)}]
[media]
visualizer = false
[weather]
city = {json.dumps(city)}
provider = "open-meteo"
[desktop_widgets]
clock = true
weather = true
tasks = true
agenda = true
system = true
now_playing = {str(not verify_lyrics).lower()}
lyrics = true
lyrics_remote = {str(not verify_lyrics).lower()}
github = true
github_user = {json.dumps(login)}
tasks_file = "tasks.md"
agenda_file = "agenda.toml"
{theme}
""")
    return config


class LyricFrames:
    def __init__(self, path, connector, process, wait, output, baseline):
        self.path = path
        self.sample = path / "probe.ppm"
        self.crop = path / "ocr.png"
        self.connector = connector
        self.process, self.wait, self.output = process, wait, output
        self.baseline = baseline
        path.mkdir(exist_ok=True)

    def read_lines(self):
        self.output("grim", "-o", self.connector, "-t", "ppm", self.sample)
        with Image.open(self.sample) as image:
            # At both verification sizes the player is in the left column.
            left, top = 0, image.height // 2
            bounds = (left, top, image.width // 4 + image.width // 32, image.height)
            difference = ImageChops.difference(image.crop(bounds), self.baseline.crop(bounds))
            red, green, blue = difference.split()
            contrast = ImageChops.lighter(ImageChops.lighter(red, green), blue)
            contrast.point(lambda delta: 0 if delta > 32 else 255, "1").save(self.crop)
        words = {}
        tsv = self.output("env", "OMP_THREAD_LIMIT=1", "tesseract", self.crop,
                          "stdout", "--psm", "11", "tsv").decode()
        for line in tsv.splitlines()[1:]:
            row = line.split("\t", 11)
            if len(row) == 12 and row[0] == "5" and row[11].strip():
                words.setdefault(tuple(row[1:5]), []).append((row[11].strip(), *map(int, row[6:10])))
        lines = {}
        for line in words.values():
            text = " ".join(word for word, *_ in line).casefold()
            height = statistics.median(h for _, _, _, _, h in line)
            bounds = (left + min(x for _, x, _, _, _ in line), top + min(y for _, _, y, _, _ in line),
                      left + max(x + w for _, x, _, w, _ in line), top + max(y + h for _, _, y, _, h in line))
            lines[text] = height, bounds
        return lines

    def expect(self, name, line, choices):
        def find_line():
            lyrics = {text: info for text, info in self.read_lines().items() if text in choices}
            if lyrics and max(lyrics, key=lambda text: lyrics[text][0]) == line.casefold():
                return {text: bounds for text, (_, bounds) in lyrics.items()}

        bounds = self.wait(f"native active lyric {line!r}", find_line, seconds=10, process=self.process)
        with Image.open(self.sample) as image:
            image.save(self.path / f"{name}.png", compress_level=1)
        print(f"PASS {self.path.name}/{name}: {line}", flush=True)
        return bounds

    def clean(self):
        self.sample.unlink()
        self.crop.unlink()


def spotify_call(output, method, *args):
    return output("gdbus", "call", "--session", "--dest", SPOTIFY, "--object-path",
                  MPRIS_PATH, "--method", method, *args).decode().strip()


def check_solo_lyrics(binary, config, receipts, connector, screenshots, process, wait, output, baseline):
    """Verify independent lyrics, seeks, track changes and receipt caching."""
    second = ("Steam above the water", "The harbor wakes in amber", "A bell rings in the fog")
    delayed = "Blue lights fade in sunlight"
    frames = LyricFrames(screenshots / "lyrics", connector, process, wait, output, baseline)

    def call(method, *args):
        spotify_call(output, f"{PLAYER}.{method}", *args)

    def update(key, old, new):
        config.write_text(config.read_text().replace(f"{key} = {old}\n", f"{key} = {new}\n"))
        output(binary, "reload")

    # The paused private player is visible while remote lookup is disabled.
    time.sleep(0.7)
    assert not receipts.exists(), "a disabled lyrics source contacted LRCLIB"
    update("lyrics_remote", "false", "true")
    choices = {line.casefold() for line in (*FIRST_LYRICS, *second, delayed)}
    frames.expect("01-initial", "Signals cross the river", choices)
    call("PlayPause")
    frames.expect("02-advanced", "Paper boats drift slowly", choices)
    call("PlayPause")
    # More than the distance to the next cue. A moving playback clock would
    # highlight "Evening fills the valley" by the time we inspect the frame.
    time.sleep(7.5)
    frames.expect("03-paused", "Paper boats drift slowly", choices)
    call("SetPosition", "/com/spotify/track/MithshellFixture000000", "18500000")
    frames.expect("04-seek-back", "Copper birds are waking", choices)
    call("Next")
    frames.expect("05-track-switch", "Steam above the water", choices)
    call("Next")
    frames.expect("06-missing", "No matching lyrics", {"no matching lyrics"})
    call("Next")
    delayed_receipt = "200\tDelayed Signal\tLuna Vale\t177"
    wait("in-flight request for delayed Spotify track", lambda: delayed_receipt in receipts.read_text(),
         process=process)
    call("Next")
    call("SetPosition", "/com/spotify/track/MithshellFixture000000", "84000000")
    time.sleep(1.7)
    frames.expect("07-stale-response", "Signals cross the river", choices)
    assert receipts.read_text().splitlines() == [
        "404\tNight Transit\tLuna Vale, Juno Arc\t222",
        SYNCED,
        "404\tGlass Harbour\tLuna Vale\t189",
        "200\tGlass Harbour\tLuna Vale\t189",
        "404\tUncharted Signal\tLuna Vale\t115",  # With album.
        "404\tUncharted Signal\tLuna Vale\t115",  # Without album.
        delayed_receipt,
    ], "unexpected LRCLIB requests during playback, seeks, or cached track return"
    shutil.copyfile(receipts, frames.path / "https-receipts.txt")
    frames.clean()

    update("now_playing", "false", "true")


def check_combined_lyrics(pointer, connector, screenshots, process, wait, output, log, baseline):
    """Drive the combined widget through the same buttons a user sees."""
    widget_input = runpy.run_path(str(HERE / "check-desktop-widgets.py"))["widget_input"]
    frames = LyricFrames(screenshots / "combined-lyrics", connector, process, wait, output, baseline)
    size = baseline.size
    choices = {line.casefold() for line in FIRST_LYRICS}

    def regions():
        return widget_input(log.read_text())

    def play_button():
        rows = {}
        for rect in regions() or ():
            x, y, width, height = rect
            rows.setdefault((y, width, height), []).append(rect)
        controls = [sorted(row) for row in rows.values() if len(row) == 3]
        if len(controls) == 1:
            # The middle of Previous, Play/Pause, Next.
            return controls[0][1]

    def click(x, y):
        output(pointer, *map(str, (x, y, *size)), "left")
        output(pointer, *map(str, (size[0] - 1, size[1] - 1, *size)), "move-only")

    def click_play_pause():
        x, y, width, height = wait("three native playback buttons", play_button, process=process)
        click(x + width // 2, y + height // 2)

    def property_value(name):
        return spotify_call(output, "org.freedesktop.DBus.Properties.Get", PLAYER, name)

    def expect_status(status):
        wait(f"private Spotify is {status}", lambda: property_value("PlaybackStatus") == f"(<'{status}'>,)",
             process=process)
        print(f"PASS combined-lyrics/MPRIS: {status}", flush=True)

    expect_status("Paused")
    initial = "Signals cross the river"
    lyrics = frames.expect("01-ready", initial, choices)
    assert len(lyrics) > 1, "the player did not paint any neighboring lyrics"
    hit_rects = wait("native widget input region", regions, process=process)
    for text, (left, top, right, bottom) in lyrics.items():
        assert not any(left < x + w and right > x and top < y + h and bottom > y
                       for x, y, w, h in hit_rects), f"native input region covers lyric {text!r}"
    left, top, right, bottom = lyrics[initial.casefold()]
    position = property_value("Position")
    click((left + right) // 2, (top + bottom) // 2)
    assert property_value("PlaybackStatus") == "(<'Paused'>,)" and property_value("Position") == position, (
        "clicking the lyric changed Spotify playback")
    print("PASS combined-lyrics: visible lyric text is outside the native input region", flush=True)

    click_play_pause()
    expect_status("Playing")
    frames.expect("02-playing", "Paper boats drift slowly", choices)
    click_play_pause()
    expect_status("Paused")
    paused_position = property_value("Position")
    # The next cue is seven seconds after the active line's start.
    time.sleep(7.5)
    assert property_value("PlaybackStatus") == "(<'Paused'>,)" and property_value("Position") == paused_position, (
        "the private player advanced while paused")
    frames.expect("03-paused", "Paper boats drift slowly", choices)
    click_play_pause()
    expect_status("Playing")
    frames.expect("04-resumed", "Evening fills the valley", choices)
    frames.clean()

    # Return the private fixture to the same populated cue for all gallery sizes.
    click_play_pause()
    expect_status("Paused")
    spotify_call(output, f"{PLAYER}.SetPosition", "/com/spotify/track/MithshellFixture000000", "84000000")


def capture(stage, screenshots, wallpaper, verify_lyrics):
    parity = runpy.run_path(str(HERE / "check-native-parity.py"))
    smoke = parity["smoke"]
    pointer = os.environ.get("MITHSHELL_PRIVATE_POINTER")
    runtime = Path(os.environ.get("XDG_RUNTIME_DIR", ""))
    smoke["private_environment"](runtime)
    if verify_lyrics:
        assert pointer and Path(pointer).resolve(strict=True) == runtime / "pointer", "unexpected pointer helper"
    output, wait = smoke["output"], smoke["wait"]
    lua_config = (runtime / "hyprland.lua").is_file()
    if lua_config:
        output("hyprctl", "eval", "hl.config({animations={enabled=false}})")
    else:
        output("hyprctl", "keyword", "animations:enabled", "0")
    primary, = wait("private virtual monitor", lambda: json.loads(output("hyprctl", "-j", "monitors")))
    connector = primary["name"]
    output("hyprctl", "dismissnotify")
    binary = (stage / "mithshell-widget-fixture").resolve(strict=True)
    # Copy only the proxy and its leaf credentials into the disposable runtime.
    for source in (HTTP_FIXTURE, stage / "server.pem", stage / "server.key"):
        shutil.copyfile(source, runtime / source.name)

    fixture = runpy.run_path(str(HTTP_FIXTURE))
    now = datetime.now().astimezone()
    private_wallpaper = None
    if wallpaper:
        private_wallpaper = runtime / f"wallpaper{wallpaper.suffix}"
        shutil.copyfile(wallpaper, private_wallpaper)
    config = configure(runtime, connector, now, fixture["LOGIN"], fixture["CITY"],
                       verify_lyrics, private_wallpaper)
    expected = {f"{host} {path}" for _, host, path in fixture["responses"](now)}
    receipts = runtime / "https-receipts"
    screenshots.mkdir(parents=True, exist_ok=True)
    with ExitStack() as stack:
        bus = stack.enter_context(parity["private_bus"](runtime))
        art = runtime / "album.png"
        parity["art"].sleeve().save(art)
        player = stack.enter_context(parity["running"](
            [sys.executable, HERE / "native_parity/spotify.py", art, str(bus)]))
        output("gdbus", "wait", "--session", "--timeout=5", SPOTIFY)
        owner = output("gdbus", "call", "--session", "--dest", "org.freedesktop.DBus",
                       "--object-path", "/org/freedesktop/DBus", "--method",
                       "org.freedesktop.DBus.GetConnectionUnixProcessID", SPOTIFY)
        assert owner.decode().strip() == f"(uint32 {player.pid},)", "wrong private Spotify owner"
        if private_wallpaper:
            stack.enter_context(parity["running"](
                ["awww-daemon"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
            wait("private wallpaper daemon", lambda: subprocess.run(
                ["awww", "query"], capture_output=True, timeout=3).returncode == 0)

        def resize_output(width, height):
            mode = f"{width}x{height}@60"
            if lua_config:
                output("hyprctl", "eval", f'hl.monitor({{ output = {json.dumps(connector)}, '
                       f'mode = "{mode}", position = "0x0", scale = 1 }})')
            else:
                output("hyprctl", "keyword", "monitor", f"{connector},{mode},0x0,1")

            def at_size(displays):
                return any(display["name"] == connector
                           and (display["width"], display["height"]) == (width, height)
                           for display in displays)

            wait(f"{width}x{height} monitor",
                 lambda: at_size(json.loads(output("hyprctl", "-j", "monitors"))))
            if private_wallpaper:
                # Reapply after awww knows the new size so the crop matches
                # at a given mode, regardless of earlier mode changes.
                wait(f"{width}x{height} wallpaper output",
                     lambda: at_size(json.loads(output("awww", "query", "--json"))[""]))
                output("awww", "img", "--transition-type", "none", private_wallpaper)

        def baseline(size):
            resize_output(*size)
            # Capture the composited wallpaper crop at the same mode as the lyrics.
            time.sleep(0.5)
            with Image.open(io.BytesIO(output("grim", "-o", connector, "-t", "ppm", "-"))) as image:
                assert image.size == size
                return image.copy()

        if verify_lyrics:
            combined_baseline = baseline(MODES["desktop"])
            solo_baseline = baseline(MODES["wide"])
        elif private_wallpaper:
            output("awww", "img", "--transition-type", "none", private_wallpaper)

        log_path = screenshots / "daemon.log"
        with log_path.open("w") as log:
            sandbox = smoke["daemon_sandbox"](runtime, binary, private_tmp=True)
            if verify_lyrics:
                sandbox.extend(["--setenv", "WAYLAND_DEBUG", "client"])
            process = stack.enter_context(parity["running"](
                [*sandbox, "--chdir", "/fixture", "--", "/usr/bin/python3",
                 f"/fixture/{HTTP_FIXTURE.name}", "/mithshell", "daemon", "--config", config,
                 "--no-global-services", "--no-animations"], stdout=log, stderr=log))

            def status():
                return json.loads(output(binary, "status", "--json"))["data"]

            def populated():
                data = status()
                media = data.get("media") or {}
                return (media.get("player") == "spotify" and media.get("title") == "Night Transit"
                        and (data.get("weather") or {}).get("current_c") == 14)

            def resize(width, height):
                resize_output(width, height)
                wait(f"{width}x{height} widget layer", lambda: any(
                    output_name == connector and (layer["w"], layer["h"]) == (width, height)
                    for output_name, layer in smoke["mapped_layers"]("mithshell-desktop-widgets", ("1",))
                ), process=process)

            wait("native Bottom widget layer", lambda: smoke["mapped_layers"](
                "mithshell-desktop-widgets", ("1",)), process=process)
            wait("mock HTTPS and private MPRIS data in the daemon", populated, process=process)
            wait("successful Open-Meteo and GitHub requests", lambda: receipts.is_file()
                 and expected <= set(receipts.read_text().splitlines()), process=process)
            shutil.copyfile(receipts, screenshots / "https-receipts.txt")

            exported = Path(os.environ["XDG_STATE_HOME"]) / "mithshell" / "palette.json"

            def loaded_palette():
                data = status()
                assert not data["theme"]["error"], data["theme"]["error"]
                if (not data["theme"]["pending"] and exported.is_file()
                        and json.loads(exported.read_text()) == data["palette"]):
                    return data["palette"]

            # A debug build needs several seconds for the wallpaper's colours, more on a busy machine.
            palette = wait("configured palette applied and exported", loaded_palette, seconds=30,
                           process=process)
            (screenshots / "palette.json").write_text(json.dumps(palette, indent=2) + "\n")
            lyric_receipts = runtime / "lyrics-receipts"
            if verify_lyrics:
                check_solo_lyrics(binary, config, lyric_receipts, connector, screenshots,
                                  process, wait, output, solo_baseline)
                assert wait("palette after lyric config reload", loaded_palette, seconds=30,
                            process=process) == palette
            wait("synced Spotify lyrics matched by primary artist",
                 lambda: lyric_receipts.is_file() and lyric_receipts.read_text().splitlines().count(
                     SYNCED) >= (2 if verify_lyrics else 1), process=process)
            shutil.copyfile(lyric_receipts, screenshots / "lyrics-receipts.txt")
            if verify_lyrics:
                resize(*combined_baseline.size)
                check_combined_lyrics(pointer, connector, screenshots, process,
                                      wait, output, log_path, combined_baseline)
            for name, (width, height) in MODES.items():
                resize(width, height)
                if pointer:
                    output(pointer, str(width - 1), str(height - 1),
                           str(width), str(height), "move-only")
                # Allow wallpaper and widget buffers to settle after a mode change.
                time.sleep(0.5)
                output("hyprctl", "dismissnotify")
                path = screenshots / f"{name}.png"
                output("grim", "-o", connector, "-t", "png", path)
                with Image.open(path) as frame:
                    assert frame.size == (width, height), f"{path}: unexpected {frame.size}"
                print(path)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("build")
    gallery = commands.add_parser("capture")
    gallery.add_argument("screenshots", type=Path)
    gallery.add_argument("--wallpaper", type=Path)
    gallery.add_argument("--verify-lyrics", action="store_true",
                         help="check standalone lyrics and the combined player's native controls")
    args = parser.parse_args()
    if args.command == "build":
        build(STAGE)
    else:
        capture(STAGE, args.screenshots.resolve(),
                args.wallpaper.resolve(strict=True) if args.wallpaper else None, args.verify_lyrics)

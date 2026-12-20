"""Passive Ginkgo bubble on the private Weston/Hyprland fixture:

    python3 scripts/run-outside-dismiss-hyprland.py --private-client \
        python3 scripts/check-voice.py /absolute/path/to/mithshell

Uses the Rune binary, or a GPUI or GTK one for reference, with bubblewrap, wev,
wtype, grim, Pillow and Tesseract (eng).
Append --border-transition for the shipped rim check with and without shell motion.
"""
import contextlib
from difflib import SequenceMatcher
import io
import json
import math
import os
from pathlib import Path
import re
import runpy
import signal
import socket
import subprocess as sp
import sys
import time

from PIL import Image, ImageChops, ImageDraw, ImageOps

if (len(sys.argv) not in (2, 3) or sys.argv[2:] not in ([], ["--border-transition"])
        or not os.environ.get("MITHSHELL_NESTED_PID")):
    sys.exit(__doc__)
smoke = runpy.run_path("scripts/smoke-shell.py")
runtime = Path(os.environ["XDG_RUNTIME_DIR"])
pointer = Path(os.environ["MITHSHELL_PRIVATE_POINTER"]).resolve()
if pointer != runtime.resolve() / "pointer":
    sys.exit("expected the private compositor's pointer helper")
smoke["private_environment"](runtime)  # verifies compositor PID/uid on both sockets
binary = Path(sys.argv[1]).resolve(strict=True)
output, wait, mapped = (smoke[name] for name in ("output", "wait", "mapped"))
monitor, = json.loads(output("hyprctl", "-j", "monitors"))
if (runtime / "hyprland.lua").is_file():
    output("hyprctl", "eval", "hl.config({misc={disable_watchdog_warning=true},animations={enabled=false}})")
    output("hyprctl", "dismissnotify", "-1")
name = monitor["name"]
ginkgo = runtime / "synthetic-voice.sock"
os.environ.update(GINKGO_VOICE_SOCKET=str(ginkgo), OMP_THREAD_LIMIT="1", RUST_LOG="warn,mithshell::voice=trace",
                  GDK_BACKEND="wayland", GTK_A11Y="none", GTK_USE_PORTAL="0",
                  GIO_USE_VFS="local", GSETTINGS_BACKEND="memory")
namespace = "mithshell-voice"
margin = 60


def configure(config, enabled, animation, position):
    config.write_text(
        f'[shell]\nmonitors=["{name}"]\nscale=1.0\n'
        '[notifications]\nenabled=false\n[tray]\nenabled=false\n[media]\nvisualizer=false\n'
        f'[voice]\nenabled={str(enabled).lower()}\nanimation="{animation}"\nposition="{position}"\nmargin={margin}\n'
    )


@contextlib.contextmanager
def daemon(config, label, *flags):
    def island():
        return name in mapped("mithshell-island") or name in mapped("mithshell")

    local = runtime / f"{label}.sock"
    os.environ["MITHSHELL_SOCKET"] = str(local)
    args = [*smoke["daemon_sandbox"](runtime, binary, private_tmp=True), "--chdir", "/fixture",
            "--", "/mithshell", "daemon", "--config", str(config), "--test-battery", "51", *flags]
    log = runtime / f"{label}.log"
    with log.open("wb") as sink:
        p = sp.Popen(args, cwd=runtime, stdout=sink, stderr=sp.STDOUT, start_new_session=True)
        try:
            wait("private island", lambda: local.is_socket() and island(), 20, p)
            yield
        finally:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(p.pid, signal.SIGTERM)
            try:
                p.wait(3)
            except sp.TimeoutExpired:
                os.killpg(p.pid, signal.SIGKILL)
                p.wait()
    wait("private daemon unmapped", lambda: not island())
    logs = log.read_text(errors="replace")
    for private in ("GINKGO_TEST_BODY", "private-stream", "private-session", "private-note"):
        assert private not in logs, "voice event content appeared in the daemon log"


def layer():
    layers = json.loads(output("hyprctl", "-j", "layers"))
    visible = [entry for monitor in layers.values() for entry in monitor["levels"].get("2", [])
               if entry["namespace"] == namespace and entry.get("mapped", True)
               and entry.get("alpha", 1) > 0 and entry["w"] > 0 and entry["h"] > 0]
    assert len(visible) <= 1
    return visible[0] if visible else None


def caption(position, *words):
    def recognized(tokens, phrase):
        # Monocraft's pixelated capital R is frequently OCR'd as "Fi".
        expected = phrase.split()
        return any(all(actual == want or (len(want) >= 5 and SequenceMatcher(None, actual, want).ratio() >= .78)
                       for actual, want in zip(tokens[start:], expected))
                   for start in range(len(tokens) - len(expected) + 1))

    def painted():
        surface = layer()
        if not surface:
            return False
        x, y, w, h = (surface[k] for k in ("x", "y", "w", "h"))
        # A sliding window can include the gap between the bubble and the
        # screen edge. Compare the painted pill at its configured position.
        right = x + w
        inset = margin - 24  # GTK's space for the surface shadow
        if position.endswith("left"):
            x = max(x, monitor["x"] + inset)
        else:
            right = min(right, monitor["x"] + monitor["width"] - inset)
        w = right - x
        if w <= 179:
            return False
        # Only read the synthetic bubble. Its text and orb occupy opposite ends.
        left = x + 27 + (124 if position.endswith("left") else 0)
        region = f"{left},{y + 34} {w-124-54}x{h-68}"
        image = smoke["capture"]("-g", region)
        # The surface is wider than the pill. Blank the client that shows beside it.
        beside = image.point(lambda v: 255 * (v > 45))
        ImageDraw.floodfill(beside, (image.width - 1 if position.endswith("left") else 0, image.height // 2), 128)
        image.paste(0, mask=beside.point(lambda v: 255 * (v == 128)))
        raw = io.BytesIO()
        ImageOps.invert(image).save(raw, "PPM")
        text = sp.run(["tesseract", "stdin", "stdout", "--psm", "6"], input=raw.getvalue(),
                      stdout=sp.PIPE, stderr=sp.DEVNULL, timeout=4, check=True).stdout.decode().lower()
        tokens = re.findall(r"[a-z0-9]+", text)
        return dict(surface, x=x, w=w) if all(recognized(tokens, phrase) for phrase in words) else False
    return wait("painted synthetic caption " + "/".join(words), painted, 6)


def orb(surface, position):
    x = surface["x"] + (31 if position.endswith("left") else surface["w"] - 31 - 124)
    return smoke["capture"]("-g", f'{x},{surface["y"] + 27} 124x124')


def lit_arc(surface, position):
    image = orb(surface, position)
    angles = (i * math.tau / 24 for i in range(24))
    return tuple(image.getpixel((round(62 + 36 * math.cos(a)), round(62 + 36 * math.sin(a)))) > 130
                 for a in angles)


def sender(peer):
    seq = 0

    def send(kind="state", **fields):
        nonlocal seq
        item = dict(type=kind, seq=seq, epoch_id="fixture", schema_version=1, observed_at="test",
                    listening=False, recording_note=False, active_note_session_id="",
                    text="", final=False, stream_id="private-stream")
        seq += 1
        item.update(fields)
        peer.sendall(json.dumps(item).encode() + b"\n")

    return send


def check_receive_only(peer):
    peer.setblocking(False)
    try:
        peer.recv(1)
    except BlockingIOError:
        pass
    else:
        raise AssertionError("subscriber wrote to or half-closed the stream")


def check_passthrough(surface):
    start = (runtime / "wev.log").stat().st_size
    output(str(pointer), str(surface["x"] + surface["w"] // 2), str(surface["y"] + surface["h"] // 2),
           str(monitor["width"]), str(monitor["height"]))
    output("wtype", "-k", "q")

    def received():
        data = (runtime / "wev.log").read_bytes()[start:]
        return b"wl_pointer" in data and b"button: 272" in data and b"sym: q" in data

    wait("click and key delivered beneath voice", received)


def border_transition(peer):
    send = sender(peer)
    palette = json.loads(output(binary, "theme", "current", "--json"))["data"]
    rgb = lambda role: list(bytes.fromhex(palette[role][1:]))
    # The CSS rim is 55% role color over the dark surface in all three phases.
    endpoints = [tuple(round(.55 * a + .45 * b) for a, b in zip(rgb(role), rgb("surface")))
                 for role in ("error", "primary", "tertiary")]
    body = "GINKGO_TEST_BODY border fixture"
    region = None

    def colors():
        raw = output("grim", "-s", "1", "-g", region, "-t", "ppm", "-")
        with Image.open(io.BytesIO(raw)) as im:
            image = im.convert("RGB")
        return [color for y in range(image.height)
                for count, color in image.crop((0, y, image.width, y + 1)).getcolors()
                if count >= 40]

    def distance(a, b):
        return max(abs(x - y) for x, y in zip(a, b))

    def sample(start, stop, event):
        delta = tuple(b - a for a, b in zip(start, stop))
        denominator = sum(x*x for x in delta)
        event()
        middle = None
        deadline = time.monotonic() + 1.2
        while time.monotonic() < deadline:
            pixels = colors()
            for pixel in pixels:
                fraction = sum((p - a) * d for p, a, d in zip(pixel, start, delta)) / denominator
                if (.2 < fraction < .8 and min(distance(pixel, start), distance(pixel, stop)) > 5
                        and distance(pixel, [a + fraction*d for a, d in zip(start, delta)]) <= 4):
                    middle = pixel
            end = next((p for p in pixels if distance(p, stop) <= 5), None)
            if end:
                return middle, end
        raise AssertionError(f"missing border endpoint {stop}; last strip {pixels}")

    # A resize can hide short-lived intermediate frames from screencopy.
    # Retry the actual state sequence; each phase pair still needs a sample.
    processing_middle = saved_middle = None
    for attempt in range(3):
        session = f"private-session-{attempt}"
        recording = dict(recording_note=True, active_note_session_id=session)
        send(**recording)
        send("transcript", **recording, text=body, utterance_id=session, revision=1)
        surface = wait("voice visible without prior input", layer)
        # Straight top rim, away from the orb and changing label widths.
        region = f'{surface["x"] + 125},{surface["y"] + 20} 95x31'
        start = wait("recording rim", lambda: next(
            (p for p in colors() if distance(p, endpoints[0]) <= 5), None))
        middle, processing = sample(start, endpoints[1], send)
        processing_middle = processing_middle or middle
        middle, saved = sample(processing, endpoints[2], lambda: send(
            "note.saved", note_session_id=session, note_id="private-note", text=body))
        saved_middle = saved_middle or middle
        if processing_middle and saved_middle:
            break
    assert processing_middle and saved_middle, "missing intermediate processing or saved rim paint"
    check_passthrough(wait("saved voice surface", layer))
    check_receive_only(peer)
    status = output(binary, "status", "--json")
    assert all(value not in status for value in
               (body.encode(), b"private-stream", b"private-session", b"private-note")), "private voice data in status"
    return [start, processing_middle, processing, saved_middle, saved]


def exercise(peer, position, config):
    send = sender(peer)
    recording = dict(recording_note=True, active_note_session_id="private-session")
    send()
    send("transcript", utterance_id="ambient", revision=1, text="unselected")
    time.sleep(.18)
    assert not layer()
    send(capture_state="starting")
    initial = caption(position, "initializing microphone")
    assert (initial["x"] < monitor["width"] / 2) == position.endswith("left")
    assert (initial["y"] < monitor["height"] / 2) == position.startswith("top")
    send(capture_state="renewing")
    caption(position, "renewing microphone")
    send(capture_state="stopping")
    caption(position, "stopping microphone")
    send(**recording)
    send("transcript", **recording, text="Fixture\ncaption", utterance_id="u", revision=1)
    painted = caption(position, "listening", "fixture caption")
    assert painted["h"] == initial["h"]
    quiet = orb(painted, position)
    for _ in range(8):
        send("level", **recording, level=1.)
        time.sleep(.025)
    assert sum(ImageChops.difference(quiet, orb(painted, position)).histogram()[8:]) > 50
    send("transcript", **recording, text="GINKGO_TEST_BODY " * 100 + "FINAL TAIL",
         utterance_id="u", revision=2)
    assert caption(position, "listening", "final tail")["h"] == initial["h"]
    # Reload changes the config file but must not reconfigure or replace this subscription.
    configure(config, False, "fade", "top-right")
    output(str(binary), "reload")
    send()
    processing = caption(position, "processing")
    ring = lit_arc(processing, position)
    wait("rotating pending ring without new events", lambda: lit_arc(processing, position) != ring)
    send("conversation.response", action="clarify", note_session_id="private-session",
         text="Which note?")
    caption(position, "clarification needed", "which note")
    output("hyprctl", "output", "create", "headless", "VOICE-2")
    try:
        wait("second private output", lambda: len(json.loads(output("hyprctl", "-j", "monitors"))) == 2)
        time.sleep(1.6)
        assert layer(), "one clarification must remain visible across outputs beyond the outcome linger"
    finally:
        output("hyprctl", "output", "remove", "VOICE-2")
    surface = caption(position, "clarification needed", "which note")
    assert (surface["x"] < monitor["width"] / 2) == position.endswith("left")
    check_passthrough(surface)
    output(str(pointer), str(monitor["width"] // 2), str(monitor["height"] // 2),
           str(monitor["width"]), str(monitor["height"]), "move")
    send("note.saved", note_session_id="private-session", note_id="private-note", action="append", text="Fixture saved")
    caption(position, "appended to note", "fixture saved")
    wait("outcome expired", lambda: not layer(), 4)
    send(capture_state="error", capture_error="Synthetic failure")
    caption(position, "capture failed", "synthetic failure")
    wait("failure expired", lambda: not layer(), 4)
    send(**recording)
    caption(position, "listening")
    send(capture_state="canceled")
    wait("capture canceled", lambda: not layer(), 1.4)
    check_receive_only(peer)


with (runtime / "wev.log").open("wb") as sink, socket.socket(socket.AF_UNIX) as server:
    server.bind(str(ginkgo))
    server.listen()
    config = runtime / "fixture.toml"
    wev = sp.Popen(["stdbuf", "-oL", "wev"], stdout=sink, stderr=sp.STDOUT)
    try:
        wait("private underlying client", lambda: any(c["pid"] == wev.pid and c["mapped"]
             for c in json.loads(output("hyprctl", "-j", "clients"))))
        if sys.argv[2:]:
            configure(config, True, "fade", "bottom-left")
            for flags in ([], ["--no-animations"]):
                with daemon(config, "border" if not flags else "border-no-shell-motion", *flags):
                    server.settimeout(6)
                    with server.accept()[0] as peer:
                        print(f"PASS: shipped voice border {flags}: {border_transition(peer)}", flush=True)
            sys.exit(0)
        for enabled, flags, label in [(False, [], "disabled"), (True, ["--no-global-services"], "isolated")]:
            configure(config, enabled, "fade", "top-left")
            with daemon(config, label, *flags):
                server.settimeout(.35)
                try:
                    server.accept()
                except TimeoutError:
                    pass
                else:
                    raise AssertionError("disabled voice connected to the private socket")
                assert not layer()
        for animation, current_position in [("fade", "top-left"), ("slide", "bottom-right")]:
            configure(config, True, animation, current_position)
            with daemon(config, animation):
                server.settimeout(6)
                peer, _ = server.accept()
                with peer:
                    exercise(peer, current_position, config)
            print(f"PASS: {animation} {current_position}; captions, meter, spinner, outcomes, "
                  "expiry, cancel, one bubble across two outputs, startup-only settings and pointer/key passthrough.",
                  flush=True)
    finally:
        wev.terminate()
        wev.wait(timeout=3)

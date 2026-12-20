"""Run with scripts/run-outside-dismiss-hyprland.py --private-client python3 <this file>
FROZEN_BINARY CAPTURE_DIR [--integrated] [--ime [scripts/fixtures/wayland_ime.py]]
[--anime DAEMON PLUGIN_DIR COVER_DIR]. Requires Pillow, NumPy, tesseract, ffmpeg,
ffprobe, ffmpegthumbnailer, wl-copy, and the dependencies of smoke-gpui-shell.py.
For --right-click use the private pointer helper from the native tray gate.
The default exercises deterministic local-file fixtures. The optional anime run uses
a fresh, signed-out TarraGon + plugin, prewarmed public covers, and live catalog search.
"""
import argparse
import base64
import contextlib
import io
import json
import os
from pathlib import Path
import runpy
import shutil
import signal
import socket
import subprocess
import sys

from PIL import Image
import numpy as np

ROOT = Path(__file__).resolve().parents[3]
smoke = runpy.run_path(str(ROOT / "scripts/smoke-gpui-shell.py"))
wait, output, mapped = (smoke[k] for k in ("wait", "output", "mapped"))
bench = runpy.run_path(str(ROOT / "scripts/benchmark-frontends.py"))
SECOND_OUTPUT = "LAUNCHER-2"


@contextlib.contextmanager
def process(args, log, **kwargs):
    with log.open("w+") as file:
        child = subprocess.Popen(args, stdout=file, stderr=file, start_new_session=True, **kwargs)
        try:
            yield child
        except BaseException:
            file.seek(0)
            print(file.read()[-4000:], file=sys.stderr)
            raise
        finally:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(child.pid, signal.SIGTERM)
            with contextlib.suppress(subprocess.TimeoutExpired):
                child.wait(timeout=2)
            with contextlib.suppress(ProcessLookupError):
                os.killpg(child.pid, signal.SIGKILL)
            child.wait(timeout=2)


def daemon(binary, runtime, connector, integrated):
    config = runtime / "launcher.toml"
    mode = "integrated" if integrated else "independent"
    config.write_text(f'[shell]\nmonitors = {json.dumps([connector, SECOND_OUTPUT])}\nscale = 1.0\n'
                      f'[tray]\nenabled = false\n[launcher]\npresentation = "{mode}"\n')
    helpers = runtime / "helpers"
    helpers.mkdir()
    for name in ("bwrap", "ffprobe", "ffmpegthumbnailer"):
        (helpers / name).symlink_to(shutil.which(name))
    args = ["bwrap", "--die-with-parent", "--unshare-net", "--proc", "/proc", "--dev", "/dev",
            "--tmpfs", "/dev/shm", "--dev-bind-try", "/dev/dri", "/dev/dri"]
    for node in Path("/dev").glob("nvidia*"):
        args.extend(["--dev-bind", node, node])
    for path in ("/usr", "/lib", "/lib64", "/etc", "/sys", "/run/udev", "/var/cache/fontconfig"):
        args.extend(["--ro-bind-try", path, path])
    for name in ("backlight", "power_supply", "hwmon", "thermal", "net"):
        path = Path("/sys/class") / name
        if path.is_dir():
            args.extend(["--tmpfs", path])
    args.extend(["--bind", runtime, runtime, "--bind", runtime, "/fixture", "--ro-bind", binary,
                 "/mithshell", "--setenv", "MITHSHELL_SOCKET", "/fixture/shell.sock",
                 "--setenv", "PATH", helpers, "--", "/mithshell", "daemon", "--config", config,
                 "--no-animations", "--test-battery", "51"])
    return process(args, runtime / "daemon.log", cwd=runtime)


def frame(layer, dest=None):
    x, y, w, h = (layer[k] for k in ("x", "y", "w", "h"))
    data = output("grim", "-s", "1", "-g", f"{x},{y} {w}x{h}", "-t", "ppm", "-")
    image = Image.open(io.BytesIO(data)).convert("RGB")
    if dest:
        image.save(dest)
    return image


def picture(layer, source):
    image = frame(layer)
    pixels = np.asarray(image, dtype=np.int16)
    # Locate saturated art in the preview's content well (title and file metadata are above).
    colored = pixels.max(2) - pixels.min(2) > 64
    colored[:, :image.width // 2] = False
    colored[:image.height // 3] = False
    ys, xs = np.where(colored)
    if len(ys) < 3000:
        return None
    # Colored glyphs may sit above the picture. Find its bottom, then match
    # the cover aspect ratio and central pixel colors instead of accepting any artwork.
    columns = np.flatnonzero(colored[image.height * 3 // 5:].sum(0) > 10)
    if not len(columns):
        return None
    left, right = int(columns.min()), int(columns.max()) + 1
    width = right - left
    height = round(width * source.height / source.width)
    bottom = int(ys.max()) + 1
    if height < 80 or height > bottom:
        return None
    box = (left, bottom - height, right, bottom)
    ref = np.asarray(source.resize((width, height), Image.Resampling.BILINEAR)).ravel()
    score = np.corrcoef(np.asarray(image.crop(box)).ravel(), ref)[0, 1]
    return (image, box, score) if score > .94 else None


def paste(text):
    subprocess.run(["wl-copy", "--paste-once", "--", text], check=True, stdout=subprocess.DEVNULL,
                   stderr=subprocess.DEVNULL, timeout=3)
    output("wtype", "-M", "ctrl", "-k", "v", "-m", "ctrl")


def key(name, *modifiers):
    args = [arg for mod in modifiers for arg in ("-M", mod)]
    args += ["-k", name]
    args += [arg for mod in reversed(modifiers) for arg in ("-m", mod)]
    output("wtype", *args)


def read_text(crop):
    png = io.BytesIO()
    crop.resize((crop.width * 2, crop.height * 2)).save(png, "PNG")
    text = subprocess.check_output(["tesseract", "stdin", "stdout", "--psm", "6"],
                                   input=png.getvalue(), stderr=subprocess.DEVNULL, timeout=4)
    return text.decode().lower()


def contains_text(layer, words, *, panel=False):
    image = frame(layer)
    crop = image.crop((image.width // 2, 90, image.width, image.height)) if panel else image
    return image if words.lower() in read_text(crop) else None


def search_surface(connector, integrated):
    namespace = "mithshell-island" if integrated else "mithshell-search"
    levels = json.loads(output("hyprctl", "-j", "layers")).get(connector, {}).get("levels", {})
    return next((layer for layer in levels.get("3", [])
                 if layer["namespace"] == namespace and layer.get("mapped", True)
                 and layer.get("alpha", 1) > 0 and layer["h"] > 200), None)


def open_launcher(binary, connector, integrated):
    output(binary, "search", "--monitor", connector)
    layer = wait("native search surface", lambda: search_surface(connector, integrated))
    if integrated:
        assert not search_surface(connector, False), "integrated mode opened an independent layer"
        # The integrated island's transparent top margin is part of its surface.
        h = min(620, layer["h"])
        layer = dict(layer, y=layer["y"] + layer["h"] - h, h=h)
    return layer


def detached_window():
    win = json.loads(output("hyprctl", "-j", "activewindow"))
    if win.get("class") == "mithshell-launcher" and win.get("mapped") and not win["xwayland"]:
        x, y = win["at"]
        w, h = win["size"]
        return dict(x=x, y=y, w=w, h=h)


def live_anime(args, runtime, connector, stack):
    tar, plugin, covers = args.anime
    plugin_dir = runtime / ".local/lib/tarragon/plugins/anime"
    plugin_dir.mkdir(parents=True)
    for name in ("plugin.toml", "tarragon-anime"):
        shutil.copy2(plugin / name, plugin_dir / name)
    cache = Path(os.environ["XDG_CACHE_HOME"]) / "tarragon/anime/covers"
    cache.mkdir(parents=True)
    for cover in covers.glob("*.jpg"):
        shutil.copy2(cover, cache)
    cfg = Path(os.environ["XDG_CONFIG_HOME"]) / "tarragon"
    cfg.mkdir(parents=True)
    (cfg / "anime.toml").write_text("[browser]\nenabled=false\n[sync]\nenabled=false\n")
    os.environ["TARRAGON_UI_SOCKET"] = str(runtime / "tarragon/ui.sock")
    plugin_env = dict(os.environ, PATH="/no-player-or-browser")
    for name in ("WAYLAND_DISPLAY", "HYPRLAND_INSTANCE_SIGNATURE"):
        plugin_env.pop(name, None)
    host = stack.enter_context(process([tar, "daemon"], runtime / "tarragon.log", env=plugin_env, cwd=runtime))
    path = Path(os.environ["TARRAGON_UI_SOCKET"])
    wait("private TarraGon socket", path.is_socket, process=host)
    with bench["peer_socket"](path, host.pid):
        pass
    stack.enter_context(daemon(args.binary, runtime, connector, args.integrated))
    ready(args.binary, connector)
    layer = open_launcher(args.binary, connector, args.integrated)
    paste("@anime search Cowboy Bebop")
    cover = Image.open(cache / "1.jpg").convert("RGB")
    image, box, score = wait("live focused Cowboy Bebop poster", lambda: picture(layer, cover), seconds=20)
    image.save(args.captures / "cowboy-bebop.png")
    row = read_text(image.crop((20, 108, image.width // 2, 163)))
    preview = read_text(image.crop((image.width // 2, 108, image.width, 195)))
    assert all("cowboy bebop" in s and "26 episodes" in s for s in (row, preview)), (row, preview)
    assert image.getpixel((26, 135)) != image.getpixel((26, 190)), "the first row was not highlighted"
    print(f"PASS focused first Cowboy Bebop TV result, 26 episodes, poster box={box}, source correlation={score:.4f}")
    key("o", "ctrl", "shift")
    regular = wait("focused Wayland toplevel", detached_window)
    image, box, score = wait("same poster after detach", lambda: picture(regular, cover))
    image.save(args.captures / "cowboy-bebop-detached.png")
    print(f"PASS detached Cowboy Bebop poster box={box}, source correlation={score:.4f}")


def ready(binary, connector):
    wait("native island", lambda: connector in mapped(smoke["ISLAND"]), seconds=18)
    wait("TarraGon connected", lambda: json.loads(output(binary, "status", "--json"))["data"]["tarragon"]["connected"])


def fixture(args, runtime, connector, stack, compositor_pid):
    server = stack.enter_context(socket.socket(socket.AF_UNIX))
    server.bind(os.environ["TARRAGON_UI_SOCKET"])
    server.listen(1)
    server.settimeout(15)
    stack.enter_context(daemon(args.binary, runtime, connector, args.integrated))
    peer = stack.enter_context(server.accept()[0])
    peer.settimeout(6)
    incoming = stack.enter_context(peer.makefile("rb"))
    def receive():
        message = json.loads(incoming.readline(65537))
        while message["type"] == "end":
            message = json.loads(incoming.readline(65537))
        return message
    def send(**fields):
        peer.sendall(json.dumps(fields).encode() + b"\n")
    def query(text, query_id):
        request = receive()
        assert (request["type"], request["text"]) == ("query", text), request
        send(type="ack", query_id=query_id)
        return request
    def results(text, query_id, rows):
        payload = json.dumps({"query_id": query_id, "input": text, "list": rows}).encode()
        send(type="update", query_id=query_id, payload=base64.b64encode(payload).decode())
    assert receive()["type"] == "status"
    send(type="status")
    ready(args.binary, connector)
    if args.ime:
        ime_socket = stack.enter_context(bench["peer_socket"](runtime / os.environ["WAYLAND_DISPLAY"],
                                                              compositor_pid, timeout=4))
        ime = runpy.run_path(str(args.ime))["InputMethod"](ime_socket, stack.enter_context(ime_socket.makefile("rb")))
    layer = open_launcher(args.binary, connector, args.integrated)
    monitor, = json.loads(output("hyprctl", "-j", "monitors"))
    assert (monitor["x"], monitor["y"], monitor["scale"]) == (0, 0, 1)
    output(runtime / "pointer", "40", str(monitor["height"] - 40),
           str(monitor["width"]), str(monitor["height"]))
    wait("outside click closes the launcher", lambda: not search_surface(connector, args.integrated))
    wait("launcher catcher's native surface retires", lambda: not any(
        item["namespace"] == "mithshell-dismiss"
        for level in json.loads(output("hyprctl", "-j", "layers"))[connector]["levels"].values()
        for item in level))
    layer = open_launcher(args.binary, connector, args.integrated)
    if args.ime:
        # The compact island can receive an earlier input-method activation.
        key("x")
        query("x", "ime-focus")
        key("BackSpace")
        ime.text("preedit", preedit=True)
        wait("native Wayland IME preedit", lambda: contains_text(layer, "Composing")).save(args.captures / "ime.png")
        key("Escape")
        wait("Escape clears preedit without closing the launcher",
             lambda: search_surface(connector, args.integrated) and not contains_text(layer, "Composing"))
        ime.text("preedit", preedit=True)
        ime.text("東京")
        query("東京", "ime-commit")
        key("a", "ctrl")
        key("BackSpace")
        print("PASS Wayland input-method-v2 preedit, Escape precedence, and committed Unicode query")
    paste("👩🏽‍💻 café_one")
    query("👩🏽‍💻 café_one", "editing")
    key("Left", "ctrl", "shift")
    key("BackSpace")
    query("👩🏽‍💻 café_", "word-deleted")
    key("Home")
    key("Delete")
    query(" café_", "cluster-deleted")
    key("a", "ctrl")
    key("BackSpace")
    source = Image.new("RGB", (83, 109), "#f08010")
    source.paste("#10a0c0", (12, 24, 60, 60))
    source.save(runtime / "color.png")
    alpha = source.convert("RGBA")
    alpha.paste((240, 12, 24, 0), (25, 25, 45, 45))
    alpha.paste((175, 20, 65, 128), (25, 65, 55, 95))
    alpha.save(runtime / "alpha.png")
    (runtime / "example.rs").write_text('pub fn main() {\n    let message = "Private fixture";\n    println!("{message}");\n}\n')
    (runtime / "unknown.bin").write_bytes(b"\0binary")
    output("ffmpeg", "-hide_banner", "-loglevel", "error", "-loop", "1", "-i", str(runtime / "color.png"),
           "-t", "1", "-vf", "pad=84:110", "-pix_fmt", "yuv420p", str(runtime / "clip.mp4"))
    paste("fixture")
    query("fixture", "files")
    rows = [{"id": name, "label": name, "plugin": "local", "preview_path": str(runtime / name),
             "actions": [{"name": "pick"}]}
            for name in ("color.png", "example.rs", "clip.mp4", "unknown.bin", "vanished")]
    video_actions = rows[2]["actions"]
    video_actions[0]["type"] = "keep_open"
    video_actions.extend([{"name": "browse", "type": "open", "description": "Episodes",
                           "destination": {"plugin": "local", "context": "episode:1"},
                           "title": "Episodes", "placeholder": "Filter episodes"},
                          {"name": "bookmark", "type": "keep_open", "description": "Bookmark",
                           "offer_id": "offered", "no_frecency": True}])
    results("fixture", "files", rows)
    image, box, _ = wait("fixture RGB", lambda: picture(layer, source))
    image.save(args.captures / "picture.png")
    background = image.getpixel((box[0] - 2, (box[1] + box[3]) // 2))
    composite = Image.new("RGB", alpha.size, background)
    composite.paste(alpha, mask=alpha.getchannel("A"))
    results("fixture", "files", [dict(rows[0], preview_path=str(runtime / "alpha.png")), *rows[1:]])
    def alpha_picture():
        match = picture(layer, composite)
        if match:
            painted, (x, y, end_x, end_y), _ = match
            for u, v in ((35, 35), (40, 80)):
                pixel = painted.getpixel((x + u * (end_x - x) // alpha.width, y + v * (end_y - y) // alpha.height))
                if max(abs(a - b) for a, b in zip(pixel, composite.getpixel((u, v)))) > 5:
                    return None
            return painted
    wait("transparent and translucent pixels in RGBA preview", alpha_picture).save(args.captures / "alpha.png")
    results("fixture", "files", rows)
    output("wtype", "-k", "Down")
    def highlighted():
        image = frame(layer)
        # The code well: right of the result list, below the preview title.
        rgb = np.asarray(image, dtype=int)[image.height * 29 // 100:, image.width * 45 // 100:]
        has_color = lambda color: (np.abs(rgb - color).max(2) < 16).sum() >= 2
        return image if has_color((203, 166, 247)) and has_color((166, 227, 161)) else None
    wait("Rust keyword and string highlight pixels", highlighted).save(args.captures / "text.png")
    output("wtype", "-k", "Down")
    image, _, _ = wait("ffmpeg video thumbnail", lambda: picture(layer, source))
    image.save(args.captures / "video.png")
    key("Return", "shift")
    wait("action menu before Escape", lambda: contains_text(layer, "Bookmark"))
    key("Escape")
    wait("Escape closes only the action menu", lambda: search_surface(connector, args.integrated)
         and not contains_text(layer, "Bookmark"))
    print("PASS action menu takes precedence over launcher dismissal", flush=True)
    if args.dismissal_only:
        key("Escape")
        wait("second Escape closes launcher", lambda: not search_surface(connector, args.integrated))
        return
    key("Down")
    wait("generic binary metadata", lambda: contains_text(layer, "binary", panel=True)).save(args.captures / "generic.png")
    key("Down")
    wait("missing file error", lambda: contains_text(layer, "cannot resolve", panel=True)).save(args.captures / "error.png")
    # Fast selection changes must not leave the old thumbnail on the final row.
    output("wtype", "-k", "Up", "-k", "Up", "-k", "Up", "-k", "Down")
    wait("final selection after rapid navigation", lambda: picture(layer, source))
    def click(x, y, *, right=False):
        monitor, = json.loads(output("hyprctl", "-j", "monitors"))
        assert monitor["x"] == monitor["y"] == 0 and monitor["scale"] == 1
        output(runtime / "pointer", str(layer["x"] + x), str(layer["y"] + y),
               str(monitor["width"]), str(monitor["height"]), *(["right"] if right else []))
    key("Return", "shift")
    wait("old offer visible", lambda: contains_text(layer, "Bookmark"))
    results("fixture", "files", [*rows[:2], rows[3], rows[2], rows[4]])
    wait("refresh keeps index and removes the old menu", lambda: contains_text(layer, "binary", panel=True))
    results("fixture", "files", rows[:2])
    wait("refresh clamps the index to the last remaining row", highlighted)
    results("fixture", "files", rows)
    if args.right_click:
        click(60, 245, right=True)
    else:
        key("Down")
        key("Return", "shift")
    wait("menu belongs to the video row", lambda: contains_text(layer, "Bookmark"))
    click(60, 135)  # Outside the menu, on another actionable row.
    wait("outside click restores video selection", lambda: picture(layer, source))
    assert not contains_text(layer, "Bookmark"), "outside click left the action menu open"
    key("Return", "shift")
    wait("menu before Escape", lambda: contains_text(layer, "Bookmark"))
    key("Escape")
    wait("Escape dismissed only the menu", lambda: not contains_text(layer, "Bookmark"))
    key("Return", "shift")
    wait("secondary actions popover", lambda: contains_text(layer, "Bookmark")).save(args.captures / "actions.png")
    key("Down")
    key("Return")
    selected = receive()
    assert (selected["type"], selected["query_id"], selected["result_id"], selected["action"],
            selected["offer_id"], selected["no_frecency"]) == ("select", "files", "clip.mp4", "bookmark", "offered", True), selected
    send(type="select_response", success=True, message="Saved")
    wait("keep-open action feedback", lambda: contains_text(layer, "Saved"))
    key("Return", "shift")
    wait("reopened popover", lambda: contains_text(layer, "Bookmark"))
    key("Return")
    scoped = query("", "episodes")
    assert (scoped["plugin"], scoped["context"]) == ("local", "episode:1"), scoped
    click(35, 45)
    end = json.loads(incoming.readline(65537))
    assert end == {"type": "end", "query_id": "episodes"}, end
    wait("parent preview restored", lambda: picture(layer, source))
    key("F5")
    assert receive()["type"] == "reload"
    send(type="reload_response", success=False, message="Reload refused")
    wait("reload error feedback", lambda: contains_text(layer, "Reload refused"))
    click(layer["w"] - 72, 45)
    assert receive()["type"] == "reload"
    send(type="reload_response", success=True)
    assert receive()["type"] == "status", "successful reload must refresh the shell's TarraGon status"
    send(type="status")
    wait("reload button feedback", lambda: contains_text(layer, "TarraGon reloaded"))
    key("o", "ctrl", "shift")
    regular = wait("detached focus", detached_window)
    image, _, _ = wait("video thumbnail on detached host", lambda: picture(regular, source))
    image.save(args.captures / "video-detached.png")
    output("wtype", "-k", "Return")
    select = receive()
    assert (select["type"], select["query_id"], select["result_id"]) == ("select", "files", "clip.mp4"), select
    send(type="select_response", success=True, message="Video picked")
    wait("detached action confirmation", lambda: contains_text(regular, "Video picked"))
    key("a", "ctrl")
    paste("A🙂e\u0301Z")
    query("A🙂e\u0301Z", "detached-text")
    key("End")
    key("Left")
    key("Left", "shift")
    key("Left", "shift")
    output("wtype", "--", "漢")
    query("A漢Z", "detached-edited")
    key("Escape")
    assert json.loads(incoming.readline(65537)) == {"type": "end", "query_id": "detached-edited"}
    wait("closed regular window", lambda: not any(c["class"] == "mithshell-launcher" for c in json.loads(output("hyprctl", "-j", "clients"))))
    menus = "right-click and keyboard menus" if args.right_click else "keyboard menus"
    print(f"PASS local RGB/RGBA/text/video/generic/error, rapid focus, stale offers, {menus}, "
          "scoped Back, reload, outside dismissal and detach")
    print("PASS detached editor replaces the selected emoji and combining grapheme via native input")

    primary, = json.loads(output("hyprctl", "-j", "monitors"))
    assert (primary["x"], primary["y"], primary["scale"]) == (0, 0, 1)
    position = f'{primary["width"]}x0'
    if (runtime / "hyprland.lua").is_file():
        output("hyprctl", "eval", f'hl.monitor({{output="{SECOND_OUTPUT}", mode="1920x1080@60", '
               f'position="{position}", scale=1}})')
    else:
        output("hyprctl", "keyword", "monitor", f"{SECOND_OUTPUT},1920x1080@60,{position},1")
    output("hyprctl", "output", "create", "headless", SECOND_OUTPUT)
    wait("separate second output", lambda: any(m["name"] == SECOND_OUTPUT and m["x"] == primary["width"]
         for m in json.loads(output("hyprctl", "-j", "monitors"))))
    wait("island on second private output", lambda: SECOND_OUTPUT in mapped(smoke["ISLAND"]))
    open_launcher(args.binary, SECOND_OUTPUT, args.integrated)
    key("Up", "alt")  # A new output has no entries.
    paste("second")
    query("second", "second")
    key("Escape")
    open_launcher(args.binary, connector, args.integrated)
    paste("draft")
    query("draft", "draft")
    key("Up", "alt")
    query("A漢Z", "recalled")
    key("Down", "alt")
    query("draft", "restored")
    key("Escape")
    open_launcher(args.binary, SECOND_OUTPUT, args.integrated)
    key("Up", "alt")
    query("second", "other-recalled")
    print("PASS history after close/reopen on both outputs and exact draft restoration")

    # Disconnect mid-query. After recovery the worker replays the original query,
    # and typing one more character tests the actual editor contents.
    incoming.close()
    peer.close()
    server.close()
    path = Path(os.environ["TARRAGON_UI_SOCKET"])
    path.unlink()
    def connected():
        return json.loads(output(args.binary, "status", "--json"))["data"]["tarragon"]["connected"]
    wait("connection lost", lambda: not connected())
    key("BackSpace")
    paste("offline")
    server = stack.enter_context(socket.socket(socket.AF_UNIX))
    server.bind(str(path))
    server.listen(1)
    server.settimeout(10)
    peer = stack.enter_context(server.accept()[0])
    peer.settimeout(5)
    incoming = stack.enter_context(peer.makefile("rb"))
    assert receive()["type"] == "status"
    send(type="status")
    query("second", "replay")
    wait("reconnected editor", connected)
    key("x")
    query("secondx", "after-offline")
    print("PASS offline edits ignored; native entry accepts input again on reconnect")

    key("Escape")
    assert json.loads(incoming.readline(65537)) == {"type": "end", "query_id": "after-offline"}
    for monitor, name in ((connector, "first"), (SECOND_OUTPUT, "second")):
        host = open_launcher(args.binary, monitor, args.integrated)
        paste("same")
        query("same", name)
        label = f"{name.title()} shelf"
        results("same", name, [dict(id=name, plugin="local", label=label, actions=[dict(name="choose")])])
        wait(f"painted {label} on {monitor}", lambda: contains_text(host, label, panel=True)).save(
            args.captures / f"same-{name}.png")
    output(args.binary, "close", "--monitor", connector)
    assert json.loads(incoming.readline(65537)) == {"type": "end", "query_id": "first"}
    key("Return")
    select = receive()
    assert (select["query_id"], select["result_id"], select["action"]) == ("second", "second", "choose"), select
    print("PASS closing one of two identical queries kept the other output's row actionable")
    send(type="select_response", success=True)
    wait("second launcher closed", lambda: not search_surface(SECOND_OUTPUT, args.integrated))
    assert json.loads(incoming.readline(65537)) == {"type": "end", "query_id": "second"}

    if not args.integrated:
        config = runtime / "launcher.toml"
        config.write_text(config.read_text().replace("scale = 1.0", "scale = 1.25"))
        output(args.binary, "reload")
        scaled = open_launcher(args.binary, connector, False)
        assert (scaled["w"], scaled["h"]) == (1025, 775), scaled
        paste("scaled")
        query("scaled", "scaled")
        results("scaled", "scaled", rows[:1])
        image, _, _ = wait("scaled image preview", lambda: picture(scaled, source))
        image.save(args.captures / "scale-125.png")
        print("PASS shell scale 1.25: 1025×775 independent launcher with the selected image")


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    p.add_argument("captures", type=Path)
    p.add_argument("--integrated", action="store_true")
    p.add_argument("--anime", type=Path, nargs=3)
    p.add_argument("--ime", type=Path, nargs="?", const=ROOT / "scripts/fixtures/wayland_ime.py")
    p.add_argument("--right-click", action="store_true")
    p.add_argument("--dismissal-only", action="store_true")
    args = p.parse_args()
    args.captures.mkdir(parents=True, exist_ok=True)
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    compositor_pid = os.environ.get("MITHSHELL_NESTED_PID")
    smoke["private_environment"](runtime)
    connector, = (m["name"] for m in json.loads(output("hyprctl", "-j", "monitors")))
    with contextlib.ExitStack() as stack:
        try:
            if args.anime:
                live_anime(args, runtime, connector, stack)
            else:
                fixture(args, runtime, connector, stack, int(compositor_pid))
        except Exception:
            layer = search_surface(connector, args.integrated)
            if layer:
                frame(layer, args.captures / "failure.png")
            raise


if __name__ == "__main__":
    def timed_out(*_):
        raise TimeoutError("private launcher exercise exceeded 75 seconds")
    signal.signal(signal.SIGALRM, timed_out)
    signal.alarm(75)
    main()

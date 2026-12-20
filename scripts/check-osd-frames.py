#!/usr/bin/env python3
"""Check shell binaries on the benchmark's private, single output.

    python3 scripts/check-osd-frames.py --rune /path/to/rune [--gpui /path/to/gpui] [--gtk /path/to/gtk]

Repeat with --osd-only to omit the dashboard before priming. Each backend gets
two fresh compositors: ordinary rendering with grim, then WAYLAND_DEBUG without
screencopy. JSON goes to stdout; a failed pixel or frame check exits nonzero.
The wire probe requires one live layer surface that painted the final reference
and stays mapped throughout the 64 updates. GTK must also present all 64 frames.
Use --benchmark /other/worktree/scripts/benchmark-frontends.py if running separately.
"""
import argparse
from contextlib import suppress
from dataclasses import dataclass
import io
import json
import os
from pathlib import Path
import re
import runpy
import signal
import socket
import subprocess
import sys
import time

from PIL import Image, ImageChops


HERE = Path(__file__).resolve()
UPDATES = 64


def crop(output, env):
    raw = subprocess.check_output(["grim", "-s", "1", "-o", output, "-t", "ppm", "-"], env=env, timeout=6)
    with Image.open(io.BytesIO(raw)) as image:
        x = image.width // 2
        return image.crop((x - 550, 0, x + 550, min(image.height, 660))).convert("RGB")


def changes(a, b):
    r, g, blue = ImageChops.difference(a, b).split()
    return ImageChops.lighter(ImageChops.lighter(r, g), blue).point(lambda v: 255 if v >= 8 else 0)


def pixel_counts(images):
    first = changes(images["10"], images["90"])
    second = changes(images["10again"], images["90"])
    drift = changes(images["10"], images["10again"])
    # Count a value-dependent change even if the first resize also changed the shadow.
    stable = ImageChops.subtract(ImageChops.darker(first, second), drift)
    n = stable.histogram()[255]
    last = changes(images["10again"], images["after_stream"]).histogram()[255]
    result = {"changed_10_to_90": first.histogram()[255], "changed_10_to_10": drift.histogram()[255],
              "repeatable_changed_pixels": n, "changed_10_to_final_75": last, "ok": n >= 64 and last >= 64}
    if "dashboard" in images:
        result["changed_compact_to_dashboard"] = changes(images["compact"], images["dashboard"]).histogram()[255]
    return result


@dataclass
class LayerSurface:
    role: str
    attached: bool | None = None
    damaged: bool = False
    mapped: bool = False


def frame_counts(setup, painted, measured, namespace, backend, updates):
    layer = re.compile(r'\bzwlr_layer_shell_v1[#@]\d+\.get_layer_surface\('
                       r'new id zwlr_layer_surface_v1[#@](\d+),\s*wl_surface[#@](\d+),[^"\n]*"([^"]+)"')
    operation = re.compile(r"\bwl_surface[#@](\d+)\.(attach|damage_buffer|damage|commit|destroy|frame)\(([^)]*)\)")
    close = re.compile(r"\bzwlr_layer_surface_v1[#@](\d+)\.(?:destroy|closed)\(")
    feedback = re.compile(r"\bwp_presentation[#@]\d+\.feedback\(wl_surface[#@](\d+),"
                          r"\s*new id wp_presentation_feedback[#@](\d+)")
    callback_id = re.compile(r"new id wl_callback[#@](\d+)")
    done_event = re.compile(r"\bwl_callback[#@](\d+)\.done\(")
    feedback_event = re.compile(r"\bwp_presentation_feedback[#@](\d+)\.(presented|discarded)\(")
    created = re.compile(r"\bwl_compositor[#@]\d+\.create_surface\(new id wl_surface[#@](\d+)")
    deleted = re.compile(r"\bwl_display[#@]\d+\.delete_id\((\d+)\)")
    live, roles = {}, {}
    seen, reused, assigned, matched, painters = set(), set(), set(), set(), set()
    callbacks, feedbacks = set(), set()
    commits = frames = done = presented = discarded = 0
    recipient = None

    def retire(surface):
        if surface == recipient:
            raise ValueError(f"measured {namespace} surface {surface} was retired")
        roles.pop(live.pop(surface).role, None)

    def mapped():
        return {surface for surface, state in live.items() if state.mapped}

    for phase, trace in (("setup", setup), ("painted", painted), ("measured", measured)):
        if phase == "measured":
            candidates = mapped()
            if len(candidates) != 1 or candidates != painters:
                raise ValueError(f"{namespace}: expected one mapped surface that painted the final reference; "
                                 f"mapped={sorted(candidates)}, painted={sorted(painters)}")
            recipient, = candidates
            if recipient in reused:
                raise ValueError(f"measured {namespace} surface id {recipient} was reused")
        for line in trace.splitlines():
            if m := created.search(line):
                surface = m[1]
                if surface in seen:
                    reused.add(surface)
                seen.add(surface)
                if surface in live:
                    retire(surface)
            elif m := layer.search(line):
                role, surface, name = m.groups()
                if role in roles or surface in live:
                    raise ValueError(f"duplicate live layer role or surface: {role}, {surface}")
                if surface in assigned:
                    reused.add(surface)
                assigned.add(surface)
                if name == namespace:
                    matched.add(surface)
                    live[surface] = LayerSurface(role)
                    roles[role] = surface
            elif (m := close.search(line)) and m[1] in roles:
                retire(roles[m[1]])
            elif m := deleted.search(line):
                if m[1] in live:
                    retire(m[1])
                elif m[1] in roles:
                    retire(roles[m[1]])
            elif m := operation.search(line):
                surface, name, args = m.groups()
                state = live.get(surface)
                if state is None:
                    if recipient is not None and surface in matched and name != "destroy":
                        raise ValueError(f"operation on retired {namespace} surface {surface}: {name}")
                    continue
                if name == "destroy":
                    retire(surface)
                elif name == "attach":
                    state.attached = "wl_buffer" in args
                elif name.startswith("damage"):
                    state.damaged = True
                elif name == "commit":
                    if state.attached is not None:
                        state.mapped = state.attached
                    if phase == "painted" and state.attached and state.damaged:
                        painters.add(surface)
                    if recipient is not None:
                        if surface != recipient and state.mapped:
                            raise ValueError(f"concurrent mapped {namespace} surface {surface}")
                        if surface == recipient:
                            if not state.mapped:
                                raise ValueError(f"measured {namespace} surface {surface} unmapped")
                            commits += int(bool(state.attached and state.damaged))
                    state.attached, state.damaged = None, False
                elif surface == recipient:
                    match = callback_id.fullmatch(args)
                    if match is None:
                        raise ValueError(f"unrecognized frame callback: {line}")
                    callback = match[1]
                    if callback in callbacks:
                        raise ValueError(f"duplicate measured frame callback {callback}")
                    callbacks.add(callback)
                    frames += 1
            elif (m := feedback.search(line)) and m[1] == recipient:
                if m[2] in feedbacks:
                    raise ValueError(f"duplicate measured presentation feedback {m[2]}")
                feedbacks.add(m[2])
            elif (m := done_event.search(line)) and m[1] in callbacks:
                done += 1
                callbacks.remove(m[1])
            elif (m := feedback_event.search(line)) and m[1] in feedbacks:
                presented += m[2] == "presented"
                discarded += m[2] == "discarded"
                feedbacks.remove(m[1])
        if recipient is not None and mapped() != {recipient}:
            raise ValueError(f"{namespace}: measured recipient changed; mapped={sorted(mapped())}")
    return {"updates": updates, "surface": int(recipient), "damaged_buffer_commits": commits,
             "frame_requests": frames, "frame_callbacks": done,
             "presented": presented, "discarded": discarded,
             "ok": updates == commits == frames == done == UPDATES and not discarded and not feedbacks
                   and (backend != "gtk" or presented == UPDATES)}


def private_run(benchmark, binary, backend, probe, sequence):
    b = runpy.run_path(benchmark)
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    if (not os.environ.get("MITHSHELL_NESTED_PID") or not os.environ["DBUS_SESSION_BUS_ADDRESS"].startswith("unix:")
            or Path(f"/proc/{os.getppid()}/exe").resolve().name != "dbus-run-session"):
        raise RuntimeError("requires the private-client harness and its activation-free session bus")
    ctl, compositor_pid, monitor = b["private_compositor"](runtime)  # verifies both sockets with SO_PEERCRED
    output = monitor["name"]
    namespace = "mithshell" if backend == "gtk" else b["ISLAND"]
    config = runtime / "osd.toml"
    config.write_text(b["CONFIG"])
    path = runtime / "daemon.sock"
    cmd = [binary, "--socket", path, "daemon", "--config", config, "--no-global-services", "--no-animations"]
    env = dict(os.environ, HYPRLAND_INSTANCE_SIGNATURE=ctl.parent.name, XDG_DATA_DIRS=b["DATA_DIRS"],
               XDG_SESSION_TYPE="wayland", PULSE_SERVER=f"unix:{runtime}/no-pulse",
               PIPEWIRE_RUNTIME_DIR=str(runtime), PIPEWIRE_REMOTE="no-pipewire",
               MITHSHELL_TARRAGON_TRANSPORT="unix", TARRAGON_UI_SOCKET=str(runtime / "no-tarragon"))
    for key in ("NO_PROXY", "no_proxy", "WAYLAND_DEBUG"):
        env.pop(key, None)
    log = runtime / "daemon.log"
    with socket.socket() as refused, log.open("wb") as sink:
        refused.bind(("127.0.0.1", 0))
        for key in ("http_proxy", "https_proxy", "all_proxy"):
            env[key] = env[key.upper()] = f"http://127.0.0.1:{refused.getsockname()[1]}"
        daemon_env = dict(env, WAYLAND_DEBUG="client") if probe == "wire" else env
        process = subprocess.Popen(cmd, env=daemon_env, stdout=sink, stderr=subprocess.STDOUT, start_new_session=True)
        try:
            def mapped():
                layers = b["hypr_json"](ctl, compositor_pid, "layers")
                return b["island_layer"](layers, output, namespace, process.pid, ("2", "3"))

            def call(command, **fields):
                return b["ipc"](path, process.pid, command, **fields)

            images = {}

            def state(view, seconds, label=None):
                time.sleep(seconds)
                actual = call("status")["data"]["windows"][output]["view"]
                if actual != view:
                    raise RuntimeError(f"expected {view}, got {actual}")
                if probe == "pixels" and label:
                    images[label] = crop(output, env)

            def osd(value):
                call("osd", monitor="all", kind="volume", value=value, timeout_ms=2000)

            b["observe"](mapped, time.monotonic(), 20, process)
            state("compact", .8, "compact")
            if sequence == "dashboard":
                call("open", monitor="all")
                state("dashboard", .4, "dashboard")
            else:
                state("compact", .4)  # Equal elapsed time, no dashboard request.
            call("close", monitor="all")
            state("compact", .4)
            osd(50)
            state("osd", .5)
            call("close", monitor="all")
            state("compact", .3)
            for value, label in ((10, "10"), (90, "90"), (10, "10again")):
                if label == "10again":
                    paint_start = log.stat().st_size
                osd(value)
                state("osd", .4, label)

            start = log.stat().st_size
            origin = time.monotonic()
            updates = 0
            for i in range(UPDATES):
                time.sleep(max(0, origin + i / 8 - time.monotonic()))
                osd(75 if i % 2 else 25)
                updates += 1
            state("osd", .15, "after_stream")
            if probe == "pixels":
                return pixel_counts(images)
            with log.open("rb") as trace:
                return frame_counts(trace.read(paint_start).decode("latin-1"),
                                    trace.read(start - paint_start).decode("latin-1"),
                                    trace.read().decode("latin-1"), namespace, backend, updates)
        finally:
            with suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGTERM)
            with suppress(subprocess.TimeoutExpired):
                process.wait(timeout=3)
            with suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGKILL)
            process.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for backend in ("gtk", "gpui", "rune"):
        parser.add_argument("--" + backend, type=Path)
    parser.add_argument("--benchmark", type=Path, default=HERE.with_name("benchmark-frontends.py"))
    parser.add_argument("--osd-only", action="store_true", help="prime from compact without ever opening dashboard")
    args = parser.parse_args()
    benchmark = args.benchmark.resolve()
    if not benchmark.is_file():
        parser.error("supply the benchmark's scripts/benchmark-frontends.py via --benchmark")
    b = runpy.run_path(str(benchmark))
    keep = ("PATH", "TMPDIR", "MITHSHELL_TEST_WESTON", "MITHSHELL_TEST_NESTED_COMPAT", *b["DRIVER_ENV"])
    env = {k: os.environ[k] for k in keep if k in os.environ}
    env.update(HOME=env.get("TMPDIR", "/tmp"), LC_ALL="C.UTF-8")
    sequence = "osd-only" if args.osd_only else "dashboard"
    binaries = {k: v.resolve() for k in ("gtk", "gpui", "rune") if (v := getattr(args, k))}
    if not binaries:
        parser.error("supply --rune, --gpui or --gtk with executable paths")
    for binary in binaries.values():
        if not binary.is_file() or not os.access(binary, os.X_OK):
            parser.error(f"not an executable: {binary}")
    results = {}
    for backend, binary in binaries.items():
        results[backend] = {}
        for probe in ("pixels", "wire"):
            cmd = [sys.executable, benchmark.with_name("run-outside-dismiss-hyprland.py"), "--private-client",
                   "dbus-run-session", f"--config-file={benchmark.with_name('test-session-bus.conf')}", "--",
                   sys.executable, HERE, "--inside", benchmark, binary, backend, probe, sequence]
            try:
                results[backend][probe] = json.loads(subprocess.check_output(cmd, env=env))
            except subprocess.CalledProcessError as error:
                results[backend][probe] = {"ok": False, "private_runner_exit": error.returncode}
    print(json.dumps({"sequence": sequence, "binaries": {k: b["binary_info"](v) for k, v in binaries.items()},
                      "results": results}, indent=2))
    return int(not all(probe["ok"] for backend in results.values() for probe in backend.values()))


if __name__ == "__main__":
    if sys.argv[1:2] == ["--inside"]:
        def timeout(_signal, _frame):
            raise TimeoutError("OSD check exceeded the private-client time budget")

        signal.signal(signal.SIGALRM, timeout)
        signal.alarm(75)
        print(json.dumps(private_run(*sys.argv[2:])))
    else:
        sys.exit(main())

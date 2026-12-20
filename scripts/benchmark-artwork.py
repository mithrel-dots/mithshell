#!/usr/bin/env python3
r"""Exercise the native artwork workloads. Without --measure-frozen this checks pixels and input only.

    python3 -B scripts/benchmark-artwork.py --gtk "$GTK_BIN" --gpui "$GPUI_BIN"
    # Only after parity and the release freeze are confirmed:
    python3 -B scripts/benchmark-artwork.py --measure-frozen --gtk "$GTK_BIN" \
        --gpui "$GPUI_BIN" --runs 3 > artwork-samples.json

Uses the dependencies and Weston/Hyprland overrides of check-native-parity.py.
Each path has a static phase and a separate phase with repeated real inputs:
cached file-backed poster selection, or playback clicks with the same sleeve hovered.
These are warm display/interaction costs, not uncached decoding or track changes.
Only the daemon PID is sampled; fixture, compositor and decoder helper processes are excluded.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import math
import os
from pathlib import Path
import runpy
import subprocess
import sys
import time
from types import SimpleNamespace


HERE = Path(__file__).resolve()
native = SimpleNamespace(**runpy.run_path(str(HERE.with_name("check-native-parity.py"))))
bench = SimpleNamespace(**runpy.run_path(str(HERE.with_name("benchmark-frontends.py"))))
BACKENDS = "gtk", "gpui"
SECONDS, WARMUP, INTERVAL = 8, 2, 1
# An odd count makes a frozen first frame fail the final source/selection check.
INPUT_TIMES = tuple(range(1, SECONDS))


def drive(origin, change):
    events = []
    for index, offset in enumerate(INPUT_TIMES):
        time.sleep(max(0, origin + offset - time.monotonic()))
        actual = time.monotonic() - origin
        if actual - offset > .25:
            raise RuntimeError(f"missed input at {offset}s; cannot compare workloads")
        state = change(index)
        events.append({"state": state, "sent_s": actual, "returned_s": time.monotonic() - origin})
    return events


def sample(pid, devices, change):
    # The caller owns all screencopy. Even the end evidence runs after the last GPU query.
    with ThreadPoolExecutor(max_workers=1) as pool:
        origin = time.monotonic()
        driver = pool.submit(drive, origin, change) if change else None
        samples = [bench.snapshot(pid, origin, devices)]
        while samples[-1]["at_s"] < SECONDS:
            tick = min(SECONDS, (math.floor(samples[-1]["at_s"] / INTERVAL) + 1) * INTERVAL)
            time.sleep(max(0, origin + tick - time.monotonic()))
            samples.append(bench.snapshot(pid, origin, devices))
        events = driver.result() if driver else []
    if events and not (samples[0]["at_s"] < events[0]["sent_s"] <= events[-1]["returned_s"] < samples[-1]["at_s"]):
        raise RuntimeError("inputs fell outside the sampled interval")
    return {**bench.phase_metrics(samples, devices), "samples": samples, "inputs": events}


def phases(ctx, job, check, change):
    result = {}
    for name, repeated in (("static", False), ("repeated", True)):
        before = check(0)
        count = len(INPUT_TIMES) if repeated else 0
        if job["measure"]:
            time.sleep(WARMUP)
            data = sample(ctx.daemon_peer[0], job["devices"], change if repeated else None)
        else:
            # In gate mode verify every transition. Measured runs use the same inputs without screencopy.
            data = {"checked_inputs": []}
            for index in range(count):
                action = change(index)
                data["checked_inputs"].append({"input": action, "painted": check(index + 1)})
        after = check(count)
        result[name] = {"before": before, "after": after, **data}
    return result


def anime(ctx, job, poster_size, box, activate):
    def check(count):
        index = count % 2
        row = ("media:1", "media:5")[index]
        activate(row)  # Verify the actual TarraGon selection, returning a negative fixture receipt.
        size = native.wait(f"full focused {row} poster", lambda: poster_size(index, box))
        return {"selected": row, "poster_px": size}

    def change(index):
        native.output("wtype", "-k", "Down" if index % 2 == 0 else "Up")
        return ("media:5", "media:1")[index % 2]

    # The shared gate has already shown the series and then its alternate.
    native.output("wtype", "-k", "Up")
    native.wait("return to series poster", lambda: poster_size(0, box))
    return phases(ctx, job, check, change)


def media(ctx, job, painted, track, events, open_transport):
    _, _, button = open_transport()

    def playback(count):
        history = ["Paused" if i % 2 == 0 else "Playing" for i in range(count)]
        state = history[-1] if history else "Playing"
        return events.read_text().splitlines() == history and track(state)

    def click(index):
        ctx.point(*button, click=True)
        return ("Paused", "Playing")[index % 2]

    for index in range(2):
        click(index)
        native.wait("private player and shell acknowledge the painted transport", lambda: playback(index + 1))
        native.wait("hovered sleeve retained across playback change", lambda: painted(True))

    def check(count):
        native.wait("exact playback history and track", lambda: playback(2 + count))
        _, (_, _, diameter) = native.wait("hovered source-matched sleeve", lambda: painted(True))
        return {"hover_diameter_px": diameter, "player_events": events.read_text().splitlines()}

    return phases(ctx, job, check, click)


SCENES = {"anime": anime, "media": media}


def inside(job):
    backend, scene = job["backend"], job["scene"]

    def workload(ctx, *controls):
        # The socket peer is the daemon, not bwrap's Popen PID. Check the running
        # inode, not just a pathname that could have been replaced since preflight.
        info = bench.binary_info(Path(f"/proc/{ctx.daemon_peer[0]}/exe"))
        native.require(info == job["binary_info"], "running daemon differs from the gated binary")
        monitor = ctx.monitors()[ctx.monitor]
        native.require(ctx.size == (3840, 2160) and abs(monitor["refreshRate"] - 60) < .1,
                       "expected the matched 4K/60 output")
        files = ("1.jpg", "5.jpg") if scene == "anime" else ("night-transit.png",)
        sources = {name: bench.binary_info(ctx.runtime / name) for name in files}
        if job["measure"]:
            native.require(sources == job["sources"], "artwork sources changed since the parity gate")
        return {"backend": backend, "scene": scene, "pid": ctx.daemon_peer[0],
                "sources": sources, "refresh_hz": monitor["refreshRate"],
                "output": ctx.monitor, "output_px": ctx.size, "workloads": SCENES[scene](ctx, job, *controls)}

    return native.inside(backend, job["binary"], scene, artwork=workload)


def private_job(job):
    keep = ("PATH", "TMPDIR", "MITHSHELL_TEST_WESTON", "MITHSHELL_TEST_NESTED_COMPAT",
            "LD_LIBRARY_PATH", "VK_DRIVER_FILES", "VK_ICD_FILENAMES", "LIBGL_ALWAYS_SOFTWARE")
    env = {k: os.environ[k] for k in keep if k in os.environ}
    env.update(HOME=env.get("TMPDIR", "/tmp"), LC_ALL="C.UTF-8", PYTHONDONTWRITEBYTECODE="1",
               MITHSHELL_TEST_CLIENT_TIMEOUT="150")
    cmd = [sys.executable, HERE.with_name("run-outside-dismiss-hyprland.py"), "--private-client",
           sys.executable, HERE, "--inside", json.dumps(job)]
    return json.loads(subprocess.check_output(cmd, env=env, text=True))


def run(binaries, measure, runs):
    identities = {backend: bench.binary_info(path) for backend, path in binaries.items()}
    hashes = {info["sha256"] for info in identities.values()}
    if measure and (set(binaries) != set(BACKENDS) or len(hashes) != 2):
        raise ValueError("measurement requires two distinct release binaries")

    def launch(backend, scene, sources=None, devices=()):
        return private_job({"backend": backend, "binary": str(binaries[backend]), "binary_info": identities[backend],
                            "scene": scene, "measure": sources is not None, "sources": sources, "devices": devices})

    # Both paths on *both* frozen binaries must pass before the first resource probe.
    gates = [launch(b, scene) for b in binaries for scene in SCENES]
    result = {"binaries": identities, "gates": gates}
    if measure:
        sources = {}
        for scene in SCENES:
            gtk, gpui = (gate for gate in gates if gate["scene"] == scene)
            native.require(gtk["sources"] == gpui["sources"], f"{scene}: inputs differ between releases")
            sources[scene] = gtk["sources"]
        machine = bench.hardware()
        result.update(hardware=machine, parameters={"seconds": SECONDS, "warmup_s": WARMUP, "interval_s": INTERVAL,
                                                    "runs_per_binary": runs, "input_offsets_s": INPUT_TIMES,
                                                    "nested_compat": os.environ.get("MITHSHELL_TEST_NESTED_COMPAT") == "1"},
                      runs=[])
        for pair in range(runs):
            for scene in SCENES:
                for backend in (list(binaries) if pair % 2 == 0 else reversed(binaries)):
                    record = launch(backend, scene, sources[scene], machine["nvidia"])
                    result["runs"].append({"pair": pair + 1, **record})
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for backend in BACKENDS:
        parser.add_argument("--" + backend, type=Path)
    parser.add_argument("--measure-frozen", action="store_true", help="enable sampling of the confirmed frozen pair")
    parser.add_argument("--runs", type=int, default=3, help="pairs of fresh measured runs (default: 3)")
    args = parser.parse_args()
    binaries = {k: path.resolve() for k in BACKENDS if (path := getattr(args, k))}
    if not binaries or not all(path.is_file() and os.access(path, os.X_OK) for path in binaries.values()):
        parser.error("supply an executable --gtk and/or --gpui")
    if args.runs < 1 or (args.measure_frozen and len(binaries) != 2):
        parser.error("sampling requires two distinct frozen binaries and a positive run count")
    print(json.dumps(run(binaries, args.measure_frozen, args.runs), indent=2, allow_nan=False))


if __name__ == "__main__":
    if sys.argv[1:2] == ["--inside"]:
        print(json.dumps(inside(json.loads(sys.argv[2])), allow_nan=False))
    else:
        main()

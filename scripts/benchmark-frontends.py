#!/usr/bin/env python3
r"""Compare two built mithshell frontends, each in fresh private Weston -> Hyprland sessions.

    taskset -c 6-11,18-23 python3 scripts/benchmark-frontends.py \
        --gpui /path/to/gpui/mithshell --rune /path/to/rune/mithshell \
        --noise aa.json --output results.json      # also writes results.md
    ... --gpui BIN --aa --output aa.json           # same binary twice: the noise floor
    ... --smoke                                    # under two minutes, plumbing check only

Uses the same Weston/compatibility environment switches as run-outside-dismiss-hyprland.py.
No build, host compositor, service activation or hardware control command is used.
What is measured, how repaints are proven and which traps to avoid: docs/benchmarks/README.md.
"""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, suppress
import base64
import csv
import hashlib
from itertools import combinations
import json
import math
import os
from pathlib import Path
import platform
import random
import re
import runpy
import signal
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from xml.etree import ElementTree


SCRIPTS = Path(__file__).resolve().parent
ISLAND = "mithshell-island"
# WAYLAND-1 reports any mode it is given but its Weston parent paces it at 60 Hz.
# Only a headless output really runs at 144 or 240 Hz.
OUTPUT, WIDTH, HEIGHT = "DP-1", 3840, 2160
CONFIG = """[shell]
monitors = ["*"]
[shell.motion]
duration_scale = 1.0
[circles]
right = "media"
[weather]
provider = "wttr"
[tray]
enabled = false
[media]
visualizer = true
[voice]
enabled = false
"""
DATA_DIRS = "/usr/local/share:/usr/share"
POLL = .015
OSD_HZ = 8
TOGGLE_S = .8  # Longer than the 500 ms expansion and the 400 ms collapse.
BUSY_PERCENT = 5
DRIVER_ENV = ("LD_LIBRARY_PATH", "VK_DRIVER_FILES", "VK_ICD_FILENAMES", "DRI_PRIME",
              "__NV_PRIME_RENDER_OFFLOAD", "__VK_LAYER_NV_optimus", "LIBGL_ALWAYS_SOFTWARE",
              "MESA_VK_DEVICE_SELECT", "GBM_BACKEND")


@contextmanager
def peer_socket(path, pid, timeout=2):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(timeout)
        sock.connect(str(path))
        peer, uid, _ = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        if (peer, uid) != (pid, os.getuid()):
            raise RuntimeError(f"{path}: unexpected peer pid/uid {peer}/{uid}, expected {pid}/{os.getuid()}")
        yield sock


def hypr(path, pid, request):
    # Same requests as hyprctl; avoid forking a CLI at each readiness poll.
    with peer_socket(path, pid) as sock:
        sock.sendall(request.encode())
        sock.shutdown(socket.SHUT_WR)
        with sock.makefile("rb") as stream:
            return stream.read()


def hypr_json(path, pid, command):
    return json.loads(hypr(path, pid, f"j/{command}"))


def ipc(path, pid, command, **fields):
    request = {"version": 1, "command": {"command": command, **fields}}
    with peer_socket(path, pid) as sock:
        sock.sendall(json.dumps(request).encode() + b"\n")
        with sock.makefile("rb") as stream:
            line = stream.readline(1024 * 1024 + 1)
    if len(line) > 1024 * 1024 or not line.endswith(b"\n"):
        raise ValueError("incomplete or oversized mithshell IPC response")
    reply = json.loads(line)
    if reply.get("ok") is not True:
        raise ValueError(f"{command}: {reply.get('message')}")
    return reply


def island_layer(layers, output, namespace, pid, levels):
    seen = []
    for level in levels:
        for layer in layers.get(output, {}).get("levels", {}).get(level, []):
            seen.append(layer.get("namespace"))
            if (layer.get("namespace") == namespace and layer.get("pid") in (None, -1, pid)
                    and layer["w"] > 0 and layer["h"] > 0 and layer.get("mapped", True)
                    and layer.get("alpha", 1) > 0):
                keys = ("namespace", "pid", "x", "y", "w", "h", "mapped", "alpha")
                return {"output": output, "level": level, **{k: layer[k] for k in keys if k in layer}}
    raise ValueError(f"{output}: no mapped {namespace!r} on levels {levels}; saw {seen}")


def observe(probe, origin, timeout, process=None, poll=POLL):
    last_start = None
    attempts = 0
    error = "no observation"
    while time.monotonic() < origin + timeout:
        if process and process.poll() is not None:
            raise RuntimeError(f"daemon exited ({process.returncode}): {error}")
        start = time.monotonic()
        attempts += 1
        try:
            value = probe()
        except (OSError, ValueError) as exc:
            error = str(exc)
            last_start = start
        else:
            finish = time.monotonic()
            last_ms = 1000 * (last_start - origin) if last_start is not None else None
            return value, {"attempts": attempts, "last_negative_start_ms": last_ms,
                           "successful_probe_start_ms": 1000 * (start - origin),
                           "observed_ms": 1000 * (finish - origin),
                           "observation_window_ms": 1000 * (finish - (last_start or origin))}
        time.sleep(poll)
    raise RuntimeError(f"probe timed out after {timeout:g}s: {error}")


def private_compositor(runtime):
    pid = int(os.environ["MITHSHELL_NESTED_PID"])
    if Path(os.environ["HOME"]) != runtime or os.environ["DBUS_SYSTEM_BUS_ADDRESS"] != "disabled:":
        raise RuntimeError("expected the private-client runtime")
    with peer_socket(runtime / os.environ["WAYLAND_DISPLAY"], pid):
        pass

    def find():
        paths = list(runtime.glob("hypr/*/.socket.sock"))
        if len(paths) != 1:
            raise ValueError(f"expected a single private Hyprland control socket, got {paths}")
        monitors = hypr_json(paths[0], pid, "monitors")
        if len(monitors) != 1 or not monitors[0]["width"] or not monitors[0]["height"]:
            raise ValueError(f"expected one active benchmark output, got {monitors}")
        keys = ("name", "width", "height", "scale", "refreshRate", "x", "y", "transform")
        return paths[0], {k: monitors[0][k] for k in keys if k in monitors[0]}

    (path, monitor), _ = observe(find, time.monotonic(), 15)
    return path, pid, monitor


def command_output(args):
    try:
        result = subprocess.run(args, capture_output=True, text=True, timeout=5)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return "", str(exc)
    if result.returncode:
        # Even partial pmon stdout can contain unrelated process names.
        return "", f"{' '.join(args)} exited {result.returncode}"
    return result.stdout, None


def nvidia_devices():
    text, error = command_output(["nvidia-smi", "--query-gpu=index,pci.bus_id,name,driver_version,memory.total",
                                  "--format=csv,noheader,nounits"])
    keys = ("index", "pci_bus_id", "name", "driver_version", "memory_total_mib")
    return [dict(zip(keys, row)) for row in csv.reader(text.splitlines(), skipinitialspace=True)], error


def pmon_rows(text, pid):
    columns = []
    rows = {}
    for line in text.splitlines():
        fields = line.split()
        if fields[:3] == ["#", "gpu", "pid"]:
            columns = fields[1:]
        elif fields and fields[0].isdigit():
            row = dict(zip(columns, fields))
            if row.get("pid") == str(pid):
                sm, fb = row.get("sm", ""), row.get("fb", "")
                rows[row["gpu"]] = {"type": row.get("type"),
                                    "sm_percent": int(sm) if sm.isdigit() else None,
                                    "fb_bytes": int(fb) * 2**20 if fb.isdigit() else None}
    return rows, None if "sm" in columns else "pmon did not expose its per-process SM column"


def nvidia_sample(pid, devices):
    if not devices:
        return {"rows": {}, "notes": ["no queryable NVIDIA device"]}
    text, error = command_output(["nvidia-smi", "pmon", "-c", "1", "-s", "um"])
    rows, header_error = pmon_rows(text, pid)
    notes = [error or header_error] if error or header_error else []
    if not rows:
        notes.append("pmon returned no row for this PID")
    elif any(row["sm_percent"] is None for row in rows.values()):
        notes.append("pmon did not report SM utilization for this PID (-/unsupported is not zero)")
    if not rows or any(row["fb_bytes"] is None for row in rows.values()):
        # The ordinary process list includes graphics clients; --query-compute-apps does not.
        xml, error = command_output(["nvidia-smi", "-q", "-x"])
        by_pci = {dev["pci_bus_id"].lower(): dev["index"] for dev in devices}
        try:
            for gpu in ElementTree.fromstring(xml).findall("gpu"):
                index = by_pci.get(gpu.get("id", "").lower())
                for process in gpu.findall("processes/process_info"):
                    memory = re.fullmatch(r"(\d+) MiB", process.findtext("used_memory", ""))
                    if index is not None and process.findtext("pid") == str(pid) and memory:
                        row = rows.setdefault(index, {"type": process.findtext("type"), "sm_percent": None})
                        if row.get("fb_bytes") is None:
                            row.update(fb_bytes=int(memory[1]) * 2**20, fb_source="nvidia-smi -q -x")
        except ElementTree.ParseError as exc:
            notes.append(error or str(exc))
    return {"rows": rows, "notes": notes}


def drm_fields(text):
    fields = dict(line.split(":", 1) for line in text.splitlines() if ":" in line)
    fields = {key: value.strip() for key, value in fields.items()}
    engines = {}
    memory = {}
    for key, value in fields.items():
        if key.startswith("drm-engine-") and (match := re.fullmatch(r"(\d+) ns", value)):
            engines[key.removeprefix("drm-engine-")] = int(match[1])
        if re.fullmatch(r"drm-(resident|total|memory)-(vram|local)\d*", key):
            if match := re.fullmatch(r"(\d+)(?: (B|KiB|MiB|GiB|bytes))?", value):
                factor = {"KiB": 2**10, "MiB": 2**20, "GiB": 2**30}.get(match[2], 1)
                memory[key] = int(match[1]) * factor
    return fields.get("drm-driver"), fields.get("drm-pdev"), fields.get("drm-client-id"), engines, memory


def drm_sample(proc):
    clients, nodes, notes = {}, set(), set()
    try:
        for fd in (proc / "fd").iterdir():
            try:
                node = os.readlink(fd)
                if node.startswith("/dev/nvidia"):
                    nodes.add(node)
                if not node.startswith("/dev/dri/"):
                    continue
                nodes.add(node)
                fields = drm_fields((proc / "fdinfo" / fd.name).read_text())
                driver, pdev, client, engines, memory = fields
                if not driver or not client:
                    notes.add(f"{node}: missing drm-driver or drm-client-id; cannot attribute counters")
                    continue
                if not pdev:
                    pdev = (Path("/sys/class/drm") / Path(node).name / "device").resolve(strict=True).name
                device = f"{driver}@{pdev}"
                # dup() and inherited FDs can otherwise count the same DRM client multiple times.
                clients.setdefault(f"{device}/{client}", {"device": device, "engine_ns": engines,
                                                          "vram_bytes": memory})
            except FileNotFoundError:
                continue  # An FD closed between directory enumeration and read.
            except OSError as exc:
                notes.add(str(exc))
    except OSError as exc:
        notes.add(str(exc))
    return {"clients": clients, "nodes": sorted(nodes), "notes": sorted(notes)}


def cpu_ns(pid):
    # The process's own CPUCLOCK_SCHED: nanoseconds, including threads that already exited.
    return time.clock_gettime_ns((~pid << 3) | 2)


def tasks(proc):
    """Voluntary and forced context switches and run-queue wait of every live thread."""
    result = {}
    for task in (proc / "task").iterdir():
        with suppress(FileNotFoundError, ProcessLookupError):
            switches = re.findall(r"^\w*voluntary_ctxt_switches:\s+(\d+)$", (task / "status").read_text(), re.M)
            wait = (task / "schedstat").read_text().split()[1]
            result[task.name] = [*map(int, switches), int(wait)]
    return result


def task_delta(before, after):
    # A thread that exits inside the interval takes its last counts with it.
    return [sum(row[i] - before.get(tid, (0, 0, 0))[i] for tid, row in after.items()) for i in range(3)]


def smaps(proc):
    try:
        try:
            text = (proc / "smaps_rollup").read_text()
        except FileNotFoundError:
            text = (proc / "smaps").read_text(errors="replace")
        values = {}
        for key, size in re.findall(r"^(Rss|Pss|Private_Clean|Private_Dirty):\s+(\d+) kB$", text, re.M):
            values[key] = values.get(key, 0) + int(size)
        uss = values["Private_Clean"] + values["Private_Dirty"] if len(values) == 4 else None
        return values.get("Rss"), values.get("Pss"), uss, None if len(values) == 4 else "missing smaps fields"
    except OSError as exc:
        return None, None, None, str(exc)


def snapshot(pid, origin, devices):
    proc = Path(f"/proc/{pid}")
    cpu = cpu_ns(pid)
    at = time.monotonic() - origin
    rss, pss, uss, memory_error = smaps(proc)
    drm = drm_sample(proc)
    drm_at = time.monotonic() - origin
    nvidia = nvidia_sample(pid, devices)
    return {"at_s": at, "cpu_ns": cpu, "rss_kib": rss, "pss_kib": pss, "uss_kib": uss,
            "smaps_error": memory_error, "drm_at_s": drm_at, "drm": drm, "nvidia": nvidia, "finished_s": time.monotonic() - origin}


def client_fields(sample, field):
    groups = {}
    for client, row in sample["drm"]["clients"].items():
        for name, value in row[field].items():
            groups.setdefault(f"drm/{row['device']}/{name}", {})[client] = value
    return groups


def median(values):
    present = [v for v in values if v is not None]
    return statistics.median(present) if present else None


def phase_metrics(samples, devices):
    if len(samples) < 2:
        raise ValueError("need at least two timed samples")
    first, last = samples[0], samples[-1]
    elapsed = last["at_s"] - first["at_s"]
    gauges = {key: [s[key] for s in samples] for key in ("rss_kib", "pss_kib", "uss_kib")}
    rates = {}
    for sample in samples:
        rows = sample["nvidia"]["rows"]
        for index in {dev["index"] for dev in devices} | rows.keys():
            row = rows.get(index, {})
            gauges.setdefault(f"nvidia/{index}/fb_bytes", []).append(row.get("fb_bytes"))
            value = row.get("sm_percent")
            rates.setdefault(f"nvidia/{index}/sm_percent", [])
            if value is not None:
                rates[f"nvidia/{index}/sm_percent"].append((value, 1))
        for key, clients in client_fields(sample, "vram_bytes").items():
            gauges.setdefault(f"{key}_bytes", []).append(sum(clients.values()))
    for before, after in zip(samples, samples[1:]):
        dt = after["drm_at_s"] - before["drm_at_s"]
        if dt <= 0 or after["at_s"] <= before["at_s"] or after["cpu_ns"] < before["cpu_ns"]:
            raise ValueError("non-monotonic sampling times or process CPU time")
        old, new = (client_fields(s, "engine_ns") for s in (before, after))
        for key in old.keys() | new.keys():
            intervals = rates.setdefault(f"{key}_percent", [])
            a, b = old.get(key, {}), new.get(key, {})
            if a.keys() == b.keys() and all(b[c] >= a[c] for c in a):
                intervals.append((100 * (sum(b.values()) - sum(a.values())) / (1e9 * dt), dt))
    metrics = {key: median(values) for key, values in gauges.items()}
    valid = {key: sum(value is not None for value in values) for key, values in gauges.items()}
    for key, values in rates.items():
        metrics[key] = (sum(v * w for v, w in values) / sum(w for _, w in values)) if values else None
        valid[key] = len(values)
    metrics["cpu_percent"] = 100 * (last["cpu_ns"] - first["cpu_ns"]) / (1e9 * elapsed)
    valid["cpu_percent"] = len(samples) - 1
    notes = {note for s in samples for source in ("nvidia", "drm") for note in s[source]["notes"]}
    gpu = {"engine_percent": any(metrics[key] is not None for key in rates),
           "vram_bytes": any(metrics[key] is not None for key in gauges if key.endswith("_bytes"))}
    if not gpu["engine_percent"]:
        notes.add("No attributable PID GPU engine rate: no valid pmon SM sample or stable DRM engine ns delta.")
    if not gpu["vram_bytes"]:
        notes.add("No PID VRAM measurement: no NVIDIA FB or DRM VRAM/local memory counter; system RAM excluded.")
    return {"elapsed_s": elapsed, "metrics": metrics, "valid_samples_or_intervals": valid,
            "gpu_available": gpu, "gpu_notes": sorted(notes)}


def drive_osd(call, stop, origin):
    events = []
    due = time.monotonic()
    while not stop.wait(max(0, due - time.monotonic())):
        sent = time.monotonic()
        value = 25 if len(events) % 2 == 0 else 75
        call("osd", monitor="all", kind="volume", value=value, timeout_ms=2000)
        ack = time.monotonic()
        events.append({"sent_s": sent - origin, "ack_s": ack - origin, "value": value})
        due += max(1, math.floor((ack - due) * OSD_HZ) + 1) / OSD_HZ
    return events


def prime_osd(call, mapped):
    # A frontend can acknowledge OSD updates without repainting them; the GTK one did
    # until its first OSD had closed. Require pixels before timing anything.
    def volume(value):
        call("osd", monitor="all", kind="volume", value=value, timeout_ms=2000)

    call("close", monitor="all")
    time.sleep(.4)
    volume(50)
    time.sleep(.5)
    call("close", monitor="all")
    time.sleep(.3)
    samples = []
    for value in (10, 90, 10):
        volume(value)
        time.sleep(.3)
        layer = mapped()
        w, h = min(layer["w"], 320), min(layer["h"], 44)
        region = f"{layer['x'] + (layer['w'] - w) // 2},{layer['y']} {w}x{h}"
        ppm = subprocess.check_output(["grim", "-s", "1", "-g", region, "-t", "ppm", "-"], timeout=5)
        magic, size, limit, rgb = ppm.split(b"\n", 3)
        if (magic, size, limit) != (b"P6", f"{w} {h}".encode(), b"255") or len(rgb) != 3 * w * h:
            raise ValueError("invalid OSD screencopy from private compositor")
        samples.append(rgb)
    first, high, last = samples
    if not len(first) == len(high) == len(last):
        raise RuntimeError("OSD crop changed size")
    channels = [abs(a - b) >= 8 and abs(a - c) <= 4 for a, b, c in zip(first, high, last)]
    changed = sum(any(channels[i:i + 3]) for i in range(0, len(channels), 3))
    if changed < 32:
        raise RuntimeError(f"volume 10 → 90 → 10 did not visibly repaint the OSD ({changed} pixels)")
    return {"volume_values": [10, 90, 10], "crop": region, "reversible_changed_pixels": changed}


class Trace:
    """Painted commits of every layer surface, read from the compositor's own protocol log.

    WAYLAND_DEBUG on the compositor instead of the daemon keeps the tracing cost out of the
    measured process, so the same daemon can be traced while its CPU time is sampled.
    """
    STAMP = re.compile(r"\[(\d\d):(\d\d):(\d\d\.\d+)\] (?!\s*->)(.*)")
    LAYER = re.compile(r'get_layer_surface\(new id zwlr_layer_surface_v1[#@]\d+, wl_surface[#@](\d+),.*"([^"]+)"\)')
    CHILD = re.compile(r"get_subsurface\(new id wl_subsurface[#@]\d+, wl_surface[#@](\d+), wl_surface[#@](\d+)\)")
    REQUEST = re.compile(r"wl_surface[#@](\d+)\.(attach|damage|damage_buffer|commit|destroy)\((\w*)")

    def __init__(self, path):
        self.file, self.rest = path.open("rb"), b""
        self.names, self.pending, self.commits = {}, {}, []

    def read(self):
        """Every painted commit so far, as (monotonic seconds, layer namespace)."""
        *lines, self.rest = (self.rest + self.file.read()).split(b"\n")
        now, wall = time.monotonic(), time.time()
        for line in lines:
            if match := self.STAMP.search(line.decode(errors="replace")):
                hour, minute, second, request = match.groups()
                stamp = (int(hour) * 60 + int(minute)) * 60 + float(second)
                # Whole quarter hours cancel out, and with them the log's time zone.
                self.request(request, now - (wall - stamp) % 900)
        return self.commits

    def request(self, request, at):
        if match := self.LAYER.search(request):
            self.names[match[1]] = match[2]
        elif match := self.CHILD.search(request):
            self.names[match[1]] = self.names.get(match[2])
        elif match := self.REQUEST.search(request):
            surface, verb, argument = match.groups()
            state = self.pending.setdefault(surface, set())
            if verb == "destroy":
                self.names.pop(surface, None)
                del self.pending[surface]
            elif verb == "commit":
                if state >= {"attach", "damage"} and self.names.get(surface):
                    self.commits.append((at, self.names[surface]))
                state.clear()
            elif verb == "attach":
                (state.add if argument == "wl_buffer" else state.discard)("attach")
            else:
                state.add("damage")

    def between(self, start, end, namespace=None):
        return [at for at, name in self.read() if start <= at <= end and namespace in (None, name)]


def gaps(stamps):
    return [round(b - a, 3) for a, b in zip(stamps, stamps[1:])]


def interval_stats(values, hz):
    ordered = sorted(values)

    def rank(quantile):
        return ordered[math.ceil(quantile * len(ordered)) - 1]

    return {"median_ms": statistics.median(ordered), "p95_ms": rank(.95), "p99_ms": rank(.99), "worst_ms": ordered[-1],
            "over_percent": 100 * sum(v > 1500 / hz for v in ordered) / len(ordered)}


def transition(frames, commits, at, hz):
    """One transition from captured output frames and painted commits, all in monotonic ms.

    A frame is (presented, _, silhouette, content, _, painted samples). Cadence is judged on the
    middle 90% of the travel: near its ends an eased edge rests on the same pixel for several
    correctly delivered frames.
    """
    times = [frame[0] / 1e6 for frame in frames]
    start = next((i for i, stamp in enumerate(times) if stamp >= at), len(times))
    if not 2 <= start < len(times) - 1:
        raise RuntimeError("the capture does not surround the input")
    changed = [i for i in range(start, len(frames)) if frames[i][3] != frames[i - 1][3]]
    if not changed:
        raise RuntimeError("acknowledged, but no pixel changed")
    painted = [frame[5] for frame in frames]
    before, after = painted[start - 1], painted[-1]
    edge = .05 * abs(after - before)
    moving = [i for i in range(start, len(frames)) if min(abs(painted[i] - before), abs(painted[i] - after)) > edge]
    during = [c for c in commits if c >= at]
    result = {"static_before": len({frame[3] for frame in frames[:start]}) == 1,
              "first_frame_ms": round(times[changed[0]] - at, 3),
              "first_commit_ms": round(during[0] - at, 3) if during else None,
              "travel_samples": after - before, "visual": [], "output": [], "commit": []}
    if moving:
        first, last = moving[0], min(moving[-1] + 1, len(frames) - 1)
        settled = times[max(i for i in changed if frames[i][2] != frames[i - 1][2])] + 1000 / hz
        result.update(visual=gaps([times[i] for i in changed if first <= i <= last]),
                      output=gaps(times[first:last + 1]),
                      commit=gaps([c for c in during if c <= settled]))
    return result


def tarragon(server):
    """Answer the launcher as TarraGon would, with invented results."""
    rows = [{"id": f"app:{n}", "plugin": "apps", "category": "apps", "label": label, "description": "Invented result",
             "icon": "application-x-executable", "score": 1 - n / 10, "actions": [{"name": "open", "default": True}]}
            for n, label in enumerate(("Lantern", "Paper Boat", "Night Transit", "Orchard", "Tidewater", "Field Notes"))]

    def serve(sock):
        with suppress(OSError, ValueError), sock, sock.makefile("rb") as stream:
            def send(**message):
                sock.sendall(json.dumps(message).encode() + b"\n")

            for number, line in enumerate(stream):
                request = json.loads(line)
                if request["type"] == "status":
                    send(type="status", connected=["apps"], total=1)
                elif request["type"] == "query":
                    query = f"bench-{number}"
                    snapshot = {"query_id": query, "input": request["text"], "list": rows if request["text"] else [],
                                "plugins": {"apps": {"state": "done", "count": len(rows)}}}
                    send(type="ack", query_id=query)
                    send(type="update", query_id=query, payload=base64.b64encode(json.dumps(snapshot).encode()).decode())

    with suppress(OSError):  # The listening socket closes with the run.
        while True:
            threading.Thread(target=serve, args=(server.accept()[0],), daemon=True).start()


def stop(process):
    # A passive worker can leave a pactl/cava subprocess behind after SIGTERM.
    with suppress(ProcessLookupError):
        os.killpg(process.pid, signal.SIGTERM)
    with suppress(subprocess.TimeoutExpired):
        process.wait(timeout=3)
    with suppress(ProcessLookupError):
        os.killpg(process.pid, signal.SIGKILL)
    process.wait()


class Run:
    """One binary's workloads in one fresh private compositor."""
    DASHBOARD = (WIDTH // 2 - 32, 0, 64, 1000)  # A narrow strip keeps 240 Hz readback cheap.
    LAUNCHER = (WIDTH // 2 - 32, 0, 64, HEIGHT - 60)
    PILL = (WIDTH // 2 - 160, 0, 320, 64)
    PARKED = 60, HEIGHT - 60

    def __init__(self, job, runtime):
        self.job, self.runtime = job, runtime
        self.ctl, self.compositor, _ = private_compositor(runtime)
        self.trace = Trace(runtime / "hyprland.log")
        self.metrics, self.raw, self.errors, self.seconds = {}, {}, {}, {}
        self.process = self.player = None
        self.notification = 0
        self.env = dict(os.environ, PATH=f"{job['tools']}:{os.environ['PATH']}", XDG_DATA_DIRS=DATA_DIRS,
                        HYPRLAND_INSTANCE_SIGNATURE=self.ctl.parent.name, XDG_SESSION_TYPE="wayland",
                        PULSE_SERVER=f"unix:{runtime}/no-pulse", PIPEWIRE_RUNTIME_DIR=str(runtime),
                        PIPEWIRE_REMOTE="no-pipewire", MITHSHELL_TARRAGON_TRANSPORT="unix",
                        TARRAGON_UI_SOCKET=str(runtime / "tarragon"), NO_PROXY="", no_proxy="")
        self.hypr("output create headless " + OUTPUT)
        self.hypr('eval hl.monitor({output="WAYLAND-1",disabled=true});hl.config({animations={enabled=false},'
                  'misc={background_color=0xff303645,disable_watchdog_warning=true},debug={suppress_errors=true},'
                  'decoration={blur={enabled=false},shadow={enabled=false}}})')
        self.set_hz(60)

    def hypr(self, request):
        return hypr(self.ctl, self.compositor, request)

    def set_hz(self, hz):
        self.hypr(f'eval hl.monitor({{output="{OUTPUT}",mode="{WIDTH}x{HEIGHT}@{hz}",position="0x0",scale=1}})')

        def ready():
            monitors = hypr_json(self.ctl, self.compositor, "monitors")
            if [(m["name"], m["width"], round(m["refreshRate"])) for m in monitors] != [(OUTPUT, WIDTH, hz)]:
                raise ValueError(f"output did not become {hz} Hz")
        observe(ready, time.monotonic(), 5)
        self.hypr("dismissnotify -1")
        time.sleep(.5)
        # The advertised mode proves nothing; time the frames.
        cadence = statistics.median(gaps([frame[0] / 1e6 for frame in self.capture(self.PILL, .5, hz)[0]]))
        if abs(cadence * hz / 1000 - 1) > .05:
            raise RuntimeError(f"a {hz} Hz output presents every {cadence:.2f} ms")
        self.hz = hz

    def call(self, command, **fields):
        return ipc(self.socket, self.process.pid, command, **fields)

    def send(self, command, **fields):
        at = time.monotonic_ns()
        self.call(command, monitor="all", **fields)
        return at

    def osd(self, value=50, kind="volume", timeout=2000):
        return self.send("osd", kind=kind, value=value, timeout_ms=timeout)

    def point(self, x, y, action="move-only"):
        return int(subprocess.check_output(
            [self.env["MITHSHELL_PRIVATE_POINTER"], *map(str, (round(x), round(y), WIDTH, HEIGHT)), action],
            env=dict(self.env, MITHSHELL_TEST_POINTER_TIMESTAMP="1"), timeout=5))

    def window(self):
        data = self.call("status")["data"]
        if data.get("backend") != self.job["backend"]:
            raise RuntimeError(f"{self.job['label']}: expected a {self.job['backend']} daemon, "
                               f"got {data.get('backend')!r}")
        return data["windows"][OUTPUT]

    def await_window(self, message, check, timeout=5):
        def probe():
            window = self.window()
            if not check(window):
                raise ValueError(f"{message}: view {window['view']}, search_open {window.get('search_open')}")
            return window
        return observe(probe, time.monotonic(), timeout, self.process)[0]

    def view(self, name):
        return self.await_window(f"expected {name}", lambda w: w["view"] == name)

    def layer(self):
        layers = hypr_json(self.ctl, self.compositor, "layers")
        return island_layer(layers, OUTPUT, ISLAND, self.process.pid, ("2", "3"))

    def capture(self, region, seconds, hz=None, action=None):
        hz = hz or self.hz
        command = [f"{self.job['tools']}/capture", *map(str, (max(8, round(hz * seconds)), *region)), OUTPUT]
        with subprocess.Popen(command, env=dict(self.env, MITHSHELL_TEST_CAPTURE_DIGEST="1"),
                              stdout=subprocess.PIPE, text=True) as process:
            try:
                # Wait for still frames, however busy the machine, then for a random point of the refresh cycle.
                text = "".join(process.stdout.readline() for _ in range(4))
                time.sleep(random.random() / hz)
                at = action() if action else None
                text += process.communicate(timeout=10 + 4 * seconds)[0]
            finally:
                process.kill()
        if process.returncode:
            raise RuntimeError("screencopy failed")
        return [tuple(map(int, line.split())) for line in text.splitlines()], at

    def repaints(self, region, seconds):
        frames, _ = self.capture(region, seconds)
        return sum(a[3] != b[3] for a, b in zip(frames, frames[1:]))

    def record(self, region, action, seconds=.9):
        frames, at = self.capture(region, seconds, action=action)
        at /= 1e6
        commits = [(1000 * t, name) for t, name in self.trace.read() if 1000 * t >= at - 50]
        during = [name for t, name in commits if at <= t <= frames[-1][0] / 1e6]
        if not during:
            raise RuntimeError("acknowledged, but no buffer was committed")
        # The surface that animates, not a one-off neighbour such as the outside-click catcher.
        surface = Counter(during).most_common(1)[0][0]
        return {"surface": surface, **transition(frames, [t for t, name in commits if name == surface], at, self.hz)}

    def phase(self, name, work):
        start = time.monotonic()
        try:
            self.raw[name] = work()
        except Exception as exc:
            if self.process.poll() is not None:
                raise RuntimeError(f"daemon exited ({self.process.returncode}) during {name}") from exc
            traceback.print_exc()
            self.errors[name] = f"{type(exc).__name__}: {exc}"
        self.media(False)
        self.point(*self.PARKED)
        self.send("close")
        self.view("compact")
        time.sleep(.5)
        self.seconds[name] = round(time.monotonic() - start, 1)

    def start(self):
        """Launch the daemon; time its first IPC reply and its first painted island."""
        self.socket = self.runtime / f"daemon-{time.monotonic_ns()}.sock"
        self.trace.read()
        origin = time.monotonic()
        self.process = subprocess.Popen(
            [self.job["binary"], "--socket", str(self.socket), "daemon", "--config", self.job["config"]],
            env=self.env, stdout=self.log, stderr=subprocess.STDOUT, start_new_session=True)
        reply, times = observe(lambda: self.call("status"), origin, self.job["startup_timeout"], self.process, .002)

        def mapped():
            if not (commits := self.trace.between(origin, math.inf, ISLAND)):
                raise ValueError("no painted island yet")
            return commits[0]
        first = observe(mapped, origin, self.job["startup_timeout"], self.process)[0]
        observe(self.layer, time.monotonic(), 2, self.process)
        self.window()
        return {"ipc_ms": times["observed_ms"], "mapped_ms": 1000 * (first - origin)}

    def startup(self):
        starts = [self.start()]
        for _ in range(self.job["warm_starts"]):
            time.sleep(.7)
            stop(self.process)
            starts.append(self.start())
        for key in starts[0]:
            self.metrics[f"startup.cold_{key}"] = starts[0][key]
            self.metrics[f"startup.warm_{key}"] = median(row[key] for row in starts[1:])
        self.raw["startup"] = starts
        observe(self.connected, time.monotonic(), 8, self.process)

    def connected(self):
        if not self.call("status")["data"]["tarragon"]["connected"]:
            raise ValueError("launcher backend is not connected")

    def memory(self, name):
        sample = snapshot(self.process.pid, time.monotonic(), self.job["nvidia"])
        for key in ("rss_kib", "pss_kib", "uss_kib"):
            self.metrics[f"memory.{name}.{key}"] = sample[key]
        framebuffer = [row["fb_bytes"] for row in sample["nvidia"]["rows"].values() if row["fb_bytes"] is not None]
        self.metrics[f"memory.{name}.vram_bytes"] = sum(framebuffer) if framebuffer else None
        return sample

    def measure(self, name, seconds, view):
        """Sample the running workload; the caller then proves that it repainted."""
        time.sleep(self.job["warmup"])
        self.view(view)
        pid, proc = self.process.pid, Path(f"/proc/{self.process.pid}")
        origin = time.monotonic()
        before = tasks(proc)
        samples = [snapshot(pid, origin, self.job["nvidia"])]
        start = samples[0]["at_s"]
        while (at := samples[-1]["at_s"]) < start + seconds:
            tick = math.floor((time.monotonic() - origin - start) / self.job["interval"]) + 1
            due = start + min(tick * self.job["interval"], seconds)
            time.sleep(max(0, origin + due - time.monotonic()))
            samples.append(snapshot(pid, origin, self.job["nvidia"]))
        after = tasks(proc)
        window = origin + start, origin + at
        self.view(view)
        result = phase_metrics(samples, self.job["nvidia"])
        elapsed = result["elapsed_s"]
        voluntary, forced, waited = task_delta(before, after)
        commits = self.trace.between(*window)
        result["metrics"].update(wakeups_per_s=voluntary / elapsed, preemptions_per_s=forced / elapsed,
                                 runq_wait_percent=waited / 1e7 / elapsed, commits_per_s=len(commits) / elapsed)
        for key, value in result["metrics"].items():
            key = f"{name}.{re.sub(r'^nvidia/.*/', 'gpu_', key)}"
            if value is not None or key not in self.metrics:  # Several GPUs: keep the one in use.
                self.metrics[key] = value
        return {**result, "samples": samples, "window": window, "commits": len(commits)}

    def idle(self):
        result = self.measure("idle", 3 * self.job["seconds"], "compact")
        start, end = (at - time.monotonic() + time.time() for at in result["window"])
        ticks = int(end // 60 - start // 60)
        self.metrics["idle.commits_beyond_clock"] = max(0, result["commits"] - ticks)
        return {**result, "clock_ticks": ticks}

    def dashboard(self):
        self.raw["first_dashboard"] = first = self.record(self.DASHBOARD, lambda: self.send("open"))
        self.metrics["latency.first_dashboard_ms"] = first["first_frame_ms"]
        result = self.measure("dashboard", self.job["seconds"], "dashboard")
        changed = self.repaints((WIDTH // 2 - 340, 0, 680, 400), 3)
        if not result["commits"] or not changed:
            raise RuntimeError(f"telemetry did not repaint: {result['commits']} commits, {changed} changed frames")
        return {**result, "changed_frames_after": changed}

    def driven(self, name, seconds, view, drive, least):
        """Measure while `drive(stop)` sends commands, and require a repaint after each of them."""
        halt = threading.Event()
        with ThreadPoolExecutor(1) as pool:
            driver = pool.submit(drive, halt)
            try:
                result = self.measure(name, seconds, view)
            finally:
                halt.set()
            start, end = result["window"]
            sent = [at for at in driver.result() if start <= at < end]
        time.sleep(TOGGLE_S)
        painted = [len(self.trace.between(a, b)) for a, b in zip(sent, sent[1:])]
        if len(painted) < 2 or sorted(painted)[len(painted) // 20] < least:
            raise RuntimeError(f"{name}: commands without {least} repaints, commits per command {painted}")
        return {**result, "commands": len(sent), "commits_per_command": painted}

    def volume(self):
        proof = prime_osd(self.call, self.layer)

        def drive(halt):
            return [event["sent_s"] for event in drive_osd(self.call, halt, 0)]
        return {**self.driven("osd", self.job["seconds"], "osd", drive, 1), "pixel_preflight": proof}

    def toggling(self):
        sent = []

        def drive(halt):
            due = time.monotonic()
            while not halt.wait(max(0, due - time.monotonic())):
                sent.append(self.send("close" if len(sent) % 2 else "open") / 1e9)
                due += TOGGLE_S
            return sent
        # Either view is right while toggling, so ask for the one that is there.
        view, self.view = self.view, lambda _: None
        try:
            result = self.driven("toggle", max(3, 2 * self.job["seconds"]), None, drive, 3)
        finally:
            self.view = view
        self.metrics["toggle.cpu_ms_per_cycle"] = 20 * TOGGLE_S * self.metrics["toggle.cpu_percent"]
        return result

    def media(self, on):
        flag = self.runtime / "cava-on"
        if on and not self.player:
            address = os.environ["DBUS_SESSION_BUS_ADDRESS"]
            path = re.search(r"unix:(path|abstract)=([^,]+)", address)
            with socket.socket(socket.AF_UNIX) as sock:
                sock.connect("\0" * (path[1] == "abstract") + path[2])
                bus = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))[0]
            self.player = subprocess.Popen([sys.executable, SCRIPTS / "native_parity/player.py",
                                            f"{self.job['tools']}/sleeve.png", str(bus)], stdout=subprocess.DEVNULL)
            flag.touch()
        elif not on and self.player:
            flag.unlink()
            self.player.kill()
            self.player.wait()
            self.player = None

    def circle(self):
        def frame(window):
            return next((slot["frame"] for slot in window["circles"].get("slots", ())
                         if slot["module"] == "media" and slot["mode"] == "compact"), None)
        return frame(self.await_window("no compact media circle", frame))

    def visualizer(self):
        self.media(True)
        self.circle()
        result = self.measure("visualizer", self.job["seconds"], "compact")
        changed = self.repaints(self.PILL, 1)
        if result["metrics"]["commits_per_s"] < 10 or changed < 10:
            raise RuntimeError(f"spectrum did not repaint: {result['commits']} commits, {changed} changed frames")
        return {**result, "changed_frames_after": changed}

    def launcher(self):
        self.media(False)  # The spectrum's own frames would pass for the launcher's first one.
        time.sleep(1.5)
        self.raw["first_launcher"] = first = self.record(self.LAUNCHER, lambda: self.send("search"))
        if not first["static_before"]:
            raise RuntimeError("the screen was still moving before the launcher opened")
        self.metrics["latency.first_launcher_ms"] = first["first_frame_ms"]
        self.await_window("launcher did not open", lambda w: w["search_open"])
        listed = self.capture(self.LAUNCHER, .1)[0][-1][3]
        subprocess.run(["wtype", "-d", "12", "--", "lan"], env=self.env, check=True, timeout=5)
        time.sleep(.6)
        if self.capture(self.LAUNCHER, .1)[0][-1][3] == listed:
            raise RuntimeError("typing a query did not repaint the launcher")
        result = self.measure("launcher", self.job["seconds"], "compact")
        self.await_window("launcher closed itself", lambda w: w["search_open"])
        return result

    def workout(self):
        self.memory("startup")

        def cycle():
            for command in ("open", "weather", "close"):
                self.send(command)
                time.sleep(.45)
            for kind in ("volume", "brightness", "workspace"):
                self.osd(60, kind, 400)
                time.sleep(.2)
            self.send("search")
            time.sleep(.5)
            self.send("close")
            note = subprocess.check_output(
                ["gdbus", "call", "--session", "--dest", "org.freedesktop.Notifications", "--object-path",
                 "/org/freedesktop/Notifications", "--method", "org.freedesktop.Notifications.Notify", "bench",
                 str(self.notification), "dialog-information", "Benchmark", "Invented notification", "[]", "{}", "300"],
                env=self.env, text=True, timeout=5)
            # Replace the same notification, so retained history cannot look like a leak.
            self.notification = int(re.search(r"uint32 (\d+)", note)[1])
            self.media(True)
            box = self.circle()
            self.point(box["x"] + box["width"] / 2, box["y"] + box["height"] / 2)
            time.sleep(.6)
            self.point(*self.PARKED)
            time.sleep(.3)
            self.media(False)
            rss, pss, uss, _ = smaps(Path(f"/proc/{self.process.pid}"))
            return uss

        start = time.monotonic()
        uss = [cycle() for _ in range(self.job["cycles"])]
        commits = len(self.trace.between(start, math.inf))
        if commits < 40 * len(uss):
            raise RuntimeError(f"{len(uss)} workout cycles painted only {commits} frames")
        self.send("close")
        time.sleep(1)
        self.memory("workout")
        time.sleep(self.job["rest"])
        self.memory("rest")
        # Caches fill during the first cycles; a leak keeps growing in the second half.
        half = uss[len(uss) // 2:]
        self.metrics["memory.leak_kib_per_cycle"] = (half[-1] - half[0]) / max(1, len(half) - 1)
        return {"uss_kib_after_cycle": uss, "commits": commits}

    def animations(self, hz):
        reps = self.job["repeats"]
        pill = WIDTH // 2, 26
        takes = {}

        def take(label, region, action, settle=.25):
            takes.setdefault(label, []).append(self.record(region, action))
            time.sleep(settle)

        def dashboards():
            for _ in range(reps):
                take("dashboard_open", self.DASHBOARD, lambda: self.send("open"))
                take("dashboard_close", self.DASHBOARD, lambda: self.send("close"))

        def clicks():
            for _ in range(reps):
                self.point(*pill)
                time.sleep(.7)  # Finish the hover animation, so the first change belongs to the press.
                take("dashboard_click", self.DASHBOARD, lambda: self.point(*pill, "tap"))
                self.view("dashboard")
                self.point(*self.PARKED)
                self.send("close")
                time.sleep(.9)

        def launchers():
            for _ in range(reps):
                take("launcher_open", self.LAUNCHER, lambda: self.send("search"))
                take("launcher_close", self.LAUNCHER, lambda: self.send("close"))

        def feedback():
            for n in range(reps):
                take("osd", self.PILL, lambda: self.osd(25 + 50 * (n % 2), timeout=500), .7)

        def circles():
            self.media(True)
            self.circle()
            time.sleep(.6)
            box = self.circle()
            x, y = box["x"] + box["width"] / 2, box["y"] + box["height"] / 2
            left = max(0, round(box["x"]) - 14)
            region = left, 0, min(820, WIDTH - left), 360
            for _ in range(reps):
                take("circle_open", region, lambda: self.point(x, y))
                take("circle_close", region, lambda: self.point(*self.PARKED))

        self.phase(f"output_{hz}", lambda: self.set_hz(hz))
        if f"output_{hz}" in self.errors:
            return
        for work in (dashboards, clicks, launchers, feedback, circles):
            self.phase(f"{work.__name__}_{hz}", work)
        for label, rows in takes.items():
            if label in ("dashboard_open", "dashboard_click", "launcher_open", "osd"):
                still = [row["first_frame_ms"] for row in rows if row["static_before"]]
                self.metrics[f"latency.{hz}.{label}_ms"] = median(still)
                self.metrics[f"latency.{hz}.{label}_worst_ms"] = max(still, default=None)
            if label in ("dashboard_click", "osd"):
                continue
            for series in ("visual", "commit", "output"):
                pooled = [gap for row in rows for gap in row[series]]
                if not pooled:
                    self.errors[f"{label}_{hz}"] = f"did not animate: no {series} interval"
                    continue
                for key, value in interval_stats(pooled, hz).items():
                    self.metrics[f"pace.{hz}.{label}.{series}_{key}"] = value
        self.raw[f"takes_{hz}"] = takes

    def everything(self):
        with (self.runtime / "benchmark-daemon.log").open("w") as self.log, \
                socket.socket() as dead_proxy, socket.socket(socket.AF_UNIX) as server:
            # Weather has no off switch. Reserve a loopback port without listening, so its requests
            # fail locally even if another service happens to be running on port 9.
            dead_proxy.bind(("127.0.0.1", 0))
            for key in ("http_proxy", "https_proxy", "all_proxy"):
                self.env[key] = self.env[key.upper()] = f"http://127.0.0.1:{dead_proxy.getsockname()[1]}"
            server.bind(self.env["TARRAGON_UI_SOCKET"])
            server.listen()
            threading.Thread(target=tarragon, args=(server,), daemon=True).start()
            origin = time.monotonic()
            try:
                self.point(*self.PARKED)
                self.startup()
                window = self.window()
                for work in (self.idle, self.dashboard, self.volume, self.visualizer, self.launcher, self.toggling,
                             self.workout):
                    self.phase(work.__name__, work)
                for hz in self.job["hz"]:
                    self.animations(hz)
            except Exception:
                self.log.flush()
                print(Path(self.log.name).read_text(errors="replace")[-5000:], file=sys.stderr)
                raise
            finally:
                self.media(False)
                if self.process:
                    stop(self.process)
        version = hypr_json(self.ctl, self.compositor, "version")
        return {"renderer": {key: window[key] for key in ("renderer", "adapter") if key in window},
                "compositor": {k: version[k] for k in ("version", "commit", "tag") if k in version},
                "seconds": time.monotonic() - origin, "phase_seconds": self.seconds, "metrics": self.metrics, "errors": self.errors, "raw": self.raw}


def hardware():
    devices, error = nvidia_devices()
    cards = []
    for path in sorted(Path("/sys/class/drm").glob("card[0-9]*")):
        if not path.name[4:].isdigit():
            continue
        device = path / "device"
        cards.append({"card": path.name, "bus_id": device.resolve().name,
                      "driver": (device / "driver").resolve().name,
                      **{p: (device / p).read_text().strip() for p in ("vendor", "device") if (device / p).is_file()}})
    governor = Path("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
    cpu = re.search(r"^model name\s*:\s*(.+)$", Path("/proc/cpuinfo").read_text(), re.M)
    return {"kernel": platform.release(), "machine": platform.machine(), "python": platform.python_version(),
            "cpu": cpu[1] if cpu else None, "logical_cpus": os.cpu_count(),
            "allowed_cpus": sorted(os.sched_getaffinity(0)), "governor": governor.read_text().strip() if governor.is_file() else None,
            "monotonic_resolution_s": time.get_clock_info("monotonic").resolution,
            "drm_cards": cards, "nvidia": devices, "nvidia_discovery_error": error}


def busy_percent(seconds=1):
    """How busy the CPUs this benchmark may use already are. Call it before starting anything."""
    allowed = {f"cpu{n}" for n in os.sched_getaffinity(0)}

    def read():
        rows = [line.split() for line in Path("/proc/stat").read_text().splitlines()]
        rows = [list(map(int, row[1:9])) for row in rows if row[0] in allowed]
        return sum(map(sum, rows)), sum(row[3] + row[4] for row in rows)
    (total, idle), _ = read(), time.sleep(seconds)
    later, rested = read()
    return 100 * (1 - (rested - idle) / max(1, later - total))


def gpu_busy_percent():
    text, _ = command_output(["nvidia-smi", "--query-gpu=utilization.gpu", "--format=csv,noheader,nounits"])
    return max(map(int, re.findall(r"^\d+$", text, re.M)), default=None)


def regrouped_noise(values):
    """Largest difference of medians from splitting same-binary runs into any two equal groups."""
    values = [v for v in values if v is not None]
    half = len(values) // 2
    if not half:
        return None
    return max(abs(median(values[i] for i in pick) - median(v for i, v in enumerate(values) if i not in pick))
               for pick in combinations(range(len(values)), half))


def compare(runs, labels, noise=None):
    """Median of the runs per metric and binary. Without known noise both sides must be the same binary."""
    rows = {}
    for key in sorted(set().union(*(run["metrics"] for run in runs))):
        groups = [[run["metrics"].get(key) for run in runs if run["label"] == label] for label in labels]
        first, second = map(median, groups)
        floor = regrouped_noise(sum(groups, [])) if noise is None else noise.get(key)
        rows[key] = {"values": dict(zip(labels, groups)), "medians": dict(zip(labels, (first, second))),
                     "difference": second - first if None not in (first, second) else None, "noise_floor": floor}
    return rows


WORKLOADS = {"idle": "Compact idle", "dashboard": "Dashboard with telemetry", "osd": "Volume OSD at 8 Hz",
             "visualizer": "Media visualizer", "launcher": "Launcher open and idle",
             "toggle": "Dashboard opening and closing"}
USAGE = (("cpu_percent", "CPU, % of one core", 1), ("wakeups_per_s", "voluntary switches/s", 1),
         ("preemptions_per_s", "forced switches/s", 1), ("commits_per_s", "painted commits/s", 1),
         ("gpu_sm_percent", "GPU busy, %", 1), ("gpu_fb_bytes", "VRAM, MiB", 2**20),
         ("runq_wait_percent", "waiting for a CPU, %", 1))
MEMORY = {"startup": "After startup", "workout": "After the workout", "rest": "After the rest"}
STAGES = {"dashboard_open": "Dashboard expand", "dashboard_close": "Dashboard collapse",
          "launcher_open": "Launcher open", "launcher_close": "Launcher close",
          "circle_open": "Circle expand", "circle_close": "Circle collapse"}
LATENCY = {"dashboard_open": "Dashboard, command", "dashboard_click": "Dashboard, click",
           "launcher_open": "Launcher, repeated", "osd": "Volume OSD"}
INTERVALS = (("visual_median_ms", "shown frames, median ms"), ("visual_p95_ms", "shown frames, p95 ms"),
             ("visual_p99_ms", "shown frames, p99 ms"), ("visual_worst_ms", "shown frames, worst ms"),
             ("visual_over_percent", "shown frames over 1.5x, %"), ("commit_p99_ms", "commits, p99 ms"),
             ("commit_over_percent", "commits over 1.5x, %"), ("output_over_percent", "compositor over 1.5x, %"))


def sections(rates):
    """Table layout: (title, [(metric key, label, divisor)])."""
    yield "Startup, ms", [(f"startup.{kind}_{key}_ms", f"{what}, {kind} shader cache", 1)
                          for kind in ("cold", "warm") for key, what in (("ipc", "First IPC reply"),
                                                                         ("mapped", "First painted island"))]
    yield "Workloads", [(f"{name}.{key}", f"{title}: {label}", scale)
                        for name, title in WORKLOADS.items() for key, label, scale in USAGE] + [
        ("idle.commits_beyond_clock", "Compact idle: commits beyond the clock tick", 1),
        ("toggle.cpu_ms_per_cycle", "Dashboard opening and closing: CPU ms per cycle", 1)]
    yield "Memory, MiB", [(f"memory.{stage}.{key}", f"{title}: {label}", scale) for stage, title in MEMORY.items()
                          for key, label, scale in (("rss_kib", "RSS", 1024), ("pss_kib", "PSS", 1024),
                                                    ("uss_kib", "USS", 1024), ("vram_bytes", "VRAM", 2**20))] + [
        ("memory.leak_kib_per_cycle", "USS growth per workout cycle", 1024)]
    yield "Input to first changed frame, ms", [
        ("latency.first_dashboard_ms", "Dashboard, first open, 60 Hz", 1),
        ("latency.first_launcher_ms", "Launcher, first open, 60 Hz", 1)] + [
        (f"latency.{hz}.{key}{tail}_ms", f"{title}, {hz} Hz{', worst' if tail else ''}", 1)
        for hz in rates for key, title in LATENCY.items() for tail in ("", "_worst")]
    for hz in rates:
        yield f"Frame pacing at {hz} Hz (refresh {1000 / hz:.2f} ms)", [
            (f"pace.{hz}.{stage}.{key}", f"{title}: {label}", 1)
            for stage, title in STAGES.items() for key, label in INTERVALS]
    yield "Build", [("build.binary_bytes", "Binary, MiB", 2**20), ("build.clean_target_s", "Clean release build, s", 1),
                    ("build.warm_dependencies_s", "Release rebuild of Mithshell alone, s", 1),
                    ("build.dev_clean_s", "Clean dev build, s", 1), ("build.dev_touch_s", "Incremental dev build, s", 1)]


def markdown(report):
    rows, labels = report["comparison"], report["labels"]

    def cell(value, scale):
        return "–" if value is None else f"{value / scale:,.{2 if abs(value / scale) < 100 else 0}f}"

    lines = [f"# {labels[0]} against {labels[1]}", "",
             f"{report['parameters']['runs']} alternating runs per binary, medians of the runs. Lower is better except "
             "for commits, which follow the workload. **Bold** marks a difference beyond the noise floor, the largest "
             "difference two groups of runs of the same binary showed.", ""]
    lines += [f"> **Warning:** {text}" for text in report["warnings"]] + [""] * bool(report["warnings"])
    for title, entries in sections(report["parameters"]["hz"]):
        entries = [entry for entry in entries if entry[0] in rows]
        if not entries:
            continue
        lines += [f"## {title}", "", f"| | {labels[0]} | {labels[1]} | Difference | Noise floor |", "|---|---:|---:|---:|---:|"]
        for key, label, scale in entries:
            row = rows[key]
            difference, floor = row["difference"], row["noise_floor"]
            text = cell(difference, scale)
            if difference and difference > 0:
                text = "+" + text
            if difference and floor is not None and abs(difference) > floor:
                text = f"**{text}**"
            lines.append(f"| {label} | {' | '.join(cell(v, scale) for v in row['medians'].values())} | {text} "
                         f"| {cell(floor, scale)} |")
        lines.append("")
    return "\n".join(lines)


def binary_info(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return {"size_bytes": path.stat().st_size, "sha256": digest.hexdigest()}


def prepare(tools):
    """Build the capture client once, and stand-ins for the two audio helpers the daemon runs."""
    registry = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")) / "registry/src"
    name = "unstable/wlr-screencopy-unstable-v1.xml"
    protocol = next((path for path in (Path("/usr/share/wlr-protocols") / name,
                                       *sorted(registry.glob(f"*/wayland-protocols-wlr-*/wlr-protocols/{name}")))
                     if path.is_file()), None)
    if protocol is None:
        sys.exit("wlr-screencopy-unstable-v1.xml not found; run cargo fetch or install wlr-protocols")
    for mode, target in (("client-header", "wlr-screencopy.h"), ("private-code", "wlr-screencopy.c")):
        subprocess.run(["wayland-scanner", mode, protocol, tools / target], check=True)
    subprocess.run(["cc", "-O2", "-I", tools, SCRIPTS / "test-rollout-screencopy.c", tools / "wlr-screencopy.c",
                    "-lwayland-client", "-o", tools / "capture"], check=True)
    runpy.run_path(str(SCRIPTS / "native_parity/art.py"))["sleeve"]().save(tools / "sleeve.png")
    # The spectrum must not depend on what is playing on the host, and must be silent when idle.
    (tools / "cava").write_text(f"""#!{sys.executable}
import math, os, time
flag, n = os.environ["XDG_RUNTIME_DIR"] + "/cava-on", 0
while True:
    if os.path.exists(flag):
        print(";".join(str(round(50 + 45 * math.sin(n / 5 + bar))) for bar in range(7)), flush=True)
        n += 1
    time.sleep(1 / 30)
""")
    # Without a sound server the real pactl exits at once and the daemon restarts it every two seconds.
    (tools / "pactl").write_text('#!/bin/sh\n[ "$1" = subscribe ] && exec sleep infinity\nexit 1\n')
    for helper in ("cava", "pactl"):
        (tools / helper).chmod(0o755)


def warnings(report):
    runs = report["runs"]
    if len(report["hardware"]["allowed_cpus"]) == os.cpu_count():
        yield "not pinned: run under taskset, or migrations between CPU chiplets add noise"
    busy = [run["busy_percent"] for run in runs]
    if max(busy, default=0) > BUSY_PERCENT:
        yield (f"other processes kept the pinned CPUs up to {max(busy):.0f}% busy (median {median(busy):.0f}%) before a "
               "run: CPU, startup, latency and pacing are unreliable")
    gpu = max((run["gpu_busy_percent"] or 0 for run in runs), default=0)
    if gpu > BUSY_PERCENT:
        yield f"the GPU was up to {gpu}% busy before a run: pacing and latency are unreliable"
    waits = [value for run in runs for key, value in run["metrics"].items() if key.endswith("runq_wait_percent")]
    if max(waits, default=0) > 1:
        yield (f"the daemon waited for a CPU up to {max(waits):.1f}% of a workload: other processes ran on the pinned "
               "CPUs during the measurement")
    yield from (f"failed: {text}" for text in report["failures"])


def save(report, output, noise):
    report["warnings"] = list(warnings(report))
    if report["runs"]:
        report["comparison"] = compare(report["runs"], report["labels"], noise)
        write(output.with_suffix(".md"), markdown(report))
    write(output, json.dumps(report, indent=1) + "\n")


def write(path, text):
    with tempfile.NamedTemporaryFile(dir=path.parent, mode="w", delete=False) as output:
        output.write(text)
    os.replace(output.name, path)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--gpui", required=True, type=Path)
    other = parser.add_mutually_exclusive_group(required=True)
    other.add_argument("--rune", type=Path)
    other.add_argument("--aa", action="store_true", help="run the GPUI binary as both sides, to find the noise floor")
    parser.add_argument("--output", required=True, type=Path, help="JSON destination; the table goes beside it as .md")
    parser.add_argument("--noise", type=Path, help="results of an earlier --aa run, for the noise floor column")
    parser.add_argument("--gpui-build", type=Path, help="JSON printed by time-shell-build.py")
    parser.add_argument("--rune-build", type=Path, help="JSON printed by time-shell-build.py")
    parser.add_argument("--smoke", action="store_true", help="one short run per binary; the numbers mean nothing")
    parser.add_argument("--runs", type=int, help="independent runs per binary (default: 4)")
    parser.add_argument("--seconds", type=float, help="measured seconds per workload; idle takes three times as long "
                                                      "(default: 10)")
    parser.add_argument("--repeats", type=int, help="repeats of every animation per run and refresh rate (default: 8)")
    parser.add_argument("--hz", type=lambda text: [int(v) for v in text.split(",")],
                        help="refresh rates for pacing and latency (default: 60,240; smoke: 240)")
    parser.add_argument("--startup-timeout", type=float, default=25)
    args = parser.parse_args()
    defaults = (dict(runs=1, seconds=1, repeats=1, hz=[240], warmup=.2, interval=.5, cycles=1, rest=0, warm_starts=1)
                if args.smoke else dict(runs=4, seconds=10, repeats=8, hz=[60, 240], warmup=2, interval=1, cycles=10,
                                        rest=20, warm_starts=5))
    timing = {key: value if getattr(args, key, None) is None else getattr(args, key) for key, value in defaults.items()}
    timing["startup_timeout"] = args.startup_timeout
    if timing["runs"] < 1 or timing["repeats"] < 1 or not timing["interval"] <= timing["seconds"] < 600:
        parser.error("need at least one run and repeat, and a sane number of seconds")
    second = "gpui-again" if args.aa else "rune"
    binaries = {"gpui": args.gpui.resolve(), second: (args.gpui if args.aa else args.rune).resolve()}
    for path in binaries.values():
        if not path.is_file() or not os.access(path, os.X_OK):
            parser.error(f"not an executable file: {path}")
        if args.output.resolve() == path:
            parser.error("output would overwrite a benchmark executable")
    noise = None if args.aa else {}
    if args.noise:
        noise = {key: row["noise_floor"] for key, row in json.loads(args.noise.read_text())["comparison"].items()}
    builds = {}
    for label, path in (("gpui", args.gpui_build), (second, args.gpui_build if args.aa else args.rune_build)):
        builds[label] = json.loads(path.read_text()) if path else {}
    keep = ("PATH", "TMPDIR", "MITHSHELL_TEST_WESTON", "MITHSHELL_TEST_NESTED_COMPAT", *DRIVER_ENV)
    env = {k: os.environ[k] for k in keep if k in os.environ}
    machine = hardware()
    report = {"schema_version": 3, "labels": list(binaries), "hardware": machine,
              "binaries": {label: binary_info(path) for label, path in binaries.items()}, "builds": builds,
              "parameters": {**timing, "config_toml": CONFIG, "osd_hz": OSD_HZ, "toggle_s": TOGGLE_S,
                             "output": [OUTPUT, WIDTH, HEIGHT], "smoke": args.smoke, "noise_from_aa": bool(noise),
                             "driver_overrides_set": [key for key in DRIVER_ENV if key in env]},
              "warnings": [], "failures": [], "runs": []}
    with tempfile.TemporaryDirectory(prefix="ms-bench-") as name:
        temp = Path(name)
        prepare(temp)
        config, result, job_path = (temp / file for file in ("config.toml", "run.json", "job.json"))
        config.write_text(CONFIG)
        env.update(HOME=name, LC_ALL="C.UTF-8", MITHSHELL_TEST_CLIENT_TIMEOUT="1800", MITHSHELL_TEST_TRACE_SERVER="1")
        for n in range(timing["runs"]):
            for label in (list(binaries) if n % 2 == 0 else reversed(binaries)):
                busy, gpu_busy = busy_percent(), gpu_busy_percent()
                print(f"run {n + 1}/{timing['runs']}: {label}; busy beforehand: CPUs {busy:.0f}%, GPU {gpu_busy}%",
                      file=sys.stderr, flush=True)
                job = {**timing, "label": label, "backend": "rune" if label == "rune" else "gpui",
                       "binary": str(binaries[label]), "config": str(config), "tools": name, "nvidia": machine["nvidia"]}
                job_path.write_text(json.dumps({**job, "result": str(result)}))
                result.unlink(missing_ok=True)
                run = subprocess.run([sys.executable, SCRIPTS / "run-outside-dismiss-hyprland.py", "--private-client",
                                      "dbus-run-session", f"--config-file={SCRIPTS / 'test-session-bus.conf'}", "--",
                                      sys.executable, Path(__file__).resolve(), "--inside", job_path],
                                     env=env, stdout=sys.stderr)
                if run.returncode or not result.is_file():
                    report["failures"].append(f"run {n + 1} of {label} exited {run.returncode}")
                    save(report, args.output, noise)
                    continue
                measured = json.loads(result.read_text())
                measured["metrics"]["build.binary_bytes"] = binaries[label].stat().st_size
                measured["metrics"].update({f"build.{key}": value for key, value in builds[label].items()
                                            if key.endswith("_s")})
                report["runs"].append({"run": n + 1, "label": label, "backend": job["backend"], "busy_percent": busy,
                                       "gpu_busy_percent": gpu_busy, **measured})
                report["failures"] += [f"run {n + 1} of {label}, {phase}: {error}"
                                       for phase, error in measured["errors"].items()]
                save(report, args.output, noise)  # An interrupted session keeps its finished runs.
    for text in report["warnings"]:
        print(f"warning: {text}", file=sys.stderr)
    return int(bool(report["failures"]))


if __name__ == "__main__":
    if sys.argv[1:2] == ["--inside"]:
        job = json.loads(Path(sys.argv[2]).read_text())
        Path(job["result"]).write_text(json.dumps(Run(job, Path(os.environ["XDG_RUNTIME_DIR"])).everything()))
    else:
        sys.exit(main())

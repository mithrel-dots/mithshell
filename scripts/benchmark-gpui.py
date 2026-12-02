#!/usr/bin/env python3
r"""Compare two built mithshell daemons, each in a fresh private Weston -> Hyprland.

    python3 scripts/benchmark-gpui.py --gtk /path/to/gtk/mithshell \
        --gpui /path/to/gpui/mithshell --output comparison.json
    # Smoke: append --runs 1 --seconds 2 --warmup 1 --interval .5

Uses the same Weston/compatibility environment switches as run-outside-dismiss-hyprland.py.
No build, host compositor, service activation or hardware control command is used.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, suppress
import csv
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import signal
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
from xml.etree import ElementTree


SCRIPTS = Path(__file__).resolve().parent
NAMESPACES = {"gtk": "mithshell", "gpui": "mithshell-island"}
CONFIG = """[shell]
monitors = ["*"]
[weather]
provider = "wttr"
[tray]
enabled = false
[media]
visualizer = false
[voice]
enabled = false
"""
DATA_DIRS = "/usr/local/share:/usr/share"
POLL = .015
OSD_HZ = 8
HZ = os.sysconf("SC_CLK_TCK")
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


def hypr_json(path, pid, command):
    # Same j/ query as hyprctl -j; avoid forking a CLI at each readiness poll.
    with peer_socket(path, pid) as sock:
        sock.sendall(f"j/{command}".encode())
        sock.shutdown(socket.SHUT_WR)
        with sock.makefile("rb") as stream:
            return json.load(stream)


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


def observe(probe, origin, timeout, process=None):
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
        time.sleep(POLL)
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


def cpu_ticks(text):
    # The parenthesized comm field can itself contain spaces and parentheses.
    fields = text.rsplit(")", 1)[1].split()
    return int(fields[11]) + int(fields[12])


def smaps(proc):
    try:
        try:
            text = (proc / "smaps_rollup").read_text()
        except FileNotFoundError:
            text = (proc / "smaps").read_text(errors="replace")
        values = {}
        for key, size in re.findall(r"^(Rss|Pss):\s+(\d+) kB$", text, re.M):
            values[key] = values.get(key, 0) + int(size)
        return values.get("Rss"), values.get("Pss"), None if len(values) == 2 else "missing Rss/Pss"
    except OSError as exc:
        return None, None, str(exc)


def snapshot(pid, origin, devices):
    proc = Path(f"/proc/{pid}")
    ticks = cpu_ticks((proc / "stat").read_text())
    at = time.monotonic() - origin
    rss, pss, memory_error = smaps(proc)
    drm = drm_sample(proc)
    drm_at = time.monotonic() - origin
    nvidia = nvidia_sample(pid, devices)
    return {"at_s": at, "cpu_ticks": ticks, "rss_kib": rss, "pss_kib": pss, "smaps_error": memory_error,
            "drm_at_s": drm_at, "drm": drm, "nvidia": nvidia, "finished_s": time.monotonic() - origin}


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
    gauges = {key: [s[key] for s in samples] for key in ("rss_kib", "pss_kib")}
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
        if dt <= 0 or after["at_s"] <= before["at_s"] or after["cpu_ticks"] < before["cpu_ticks"]:
            raise ValueError("non-monotonic sampling times or process CPU ticks")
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
    metrics["cpu_percent"] = 100 * (last["cpu_ticks"] - first["cpu_ticks"]) / (HZ * elapsed)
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
    # GTK can acknowledge the first OSD session without repainting subsequent
    # values in nested Wayland. Exercise the same open/close cycle on both.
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


def workload(view, call, layer, job, process, origin):
    def evidence():
        data = call("status")["data"]
        mapped = layer(("2", "3"))
        window = data["windows"].get(mapped["output"], {})
        if (window.get("view") != view or not window.get(f"{view}_visible", True)
                or window.get(f"{view}_opacity", 1) <= 0):
            raise ValueError(f"expected {view}, got {window.get('view')}, outputs {list(data['windows'])}")
        if isinstance(data.get("config"), str) and data["config"] != job["config"]:
            raise RuntimeError("status did not report the supplied benchmark config")
        if data.get("weather") is not None:
            raise RuntimeError("weather responded despite offline benchmark environment")
        keys = ("view", "width", "height", "surface_width", "surface_height", "dashboard_visible",
                "dashboard_opacity", "osd_visible", "osd_opacity", "tray_item_count")
        renderer = {}
        for key in ("renderer", "adapter", "backend", "gpu_name"):
            value = window.get(key) or data.get(key)
            if isinstance(value, str):
                renderer[key] = value
            elif isinstance(value, dict):
                for field in ("name", "backend", "device_name", "driver_name", "driver_info"):
                    if isinstance(value.get(field), str):
                        renderer[f"{key}.{field}"] = value[field]
        return {"layer": mapped, "window": {k: window[k] for k in keys if k in window},
                "reported_renderer": renderer or None}

    if view == "dashboard":
        call("open", monitor="all")
    elif view == "osd":
        preflight = prime_osd(call, lambda: layer(("2", "3")))
    stop = threading.Event()
    with ThreadPoolExecutor(max_workers=1) as pool:
        driver = pool.submit(drive_osd, call, stop, origin) if view == "osd" else None
        try:
            observe(evidence, time.monotonic(), 6, process)
            warm = time.monotonic()
            time.sleep(job["warmup"])
            start_view = evidence()
            warmup = time.monotonic() - warm
            samples = [snapshot(process.pid, origin, job["nvidia"])]
            start = origin + samples[0]["at_s"]
            end = start + job["seconds"]
            while origin + samples[-1]["at_s"] < end:
                tick = math.floor((time.monotonic() - start) / job["interval"]) + 1
                time.sleep(max(0, min(start + tick * job["interval"], end) - time.monotonic()))
                samples.append(snapshot(process.pid, origin, job["nvidia"]))
            end_view = evidence()
        finally:
            stop.set()
        events = driver.result() if driver else []
    result = phase_metrics(samples, job["nvidia"])
    result.update(samples=samples, warmup_s=warmup, start_view=start_view, end_view=end_view)
    if driver:
        events = [e for e in events if samples[0]["at_s"] <= e["sent_s"] < samples[-1]["at_s"]]
        if not events:
            raise RuntimeError("no successful OSD updates in measured interval")
        result.update(pixel_preflight=preflight, osd_requests=events, actual_osd_hz=len(events) / result["elapsed_s"])
    return result


def private_run(job):
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    ctl, compositor_pid, monitor = private_compositor(runtime)
    namespace = NAMESPACES[job["backend"]]
    path = runtime / "daemon.sock"
    cmd = [job["binary"], "--socket", str(path), "daemon", "--config", job["config"],
           "--no-global-services", "--no-animations"]
    env = dict(os.environ, HYPRLAND_INSTANCE_SIGNATURE=ctl.parent.name, XDG_DATA_DIRS=DATA_DIRS,
               XDG_SESSION_TYPE="wayland", PULSE_SERVER=f"unix:{runtime}/no-pulse",
               PIPEWIRE_RUNTIME_DIR=str(runtime), PIPEWIRE_REMOTE="no-pipewire")
    log = runtime / "benchmark-daemon.log"
    # GTK has no weather-off config. Reserve a loopback port without listening so both
    # HTTP clients fail locally, even if another service happens to be running on port 9.
    with socket.socket() as dead_proxy, log.open("w") as output:
        dead_proxy.bind(("127.0.0.1", 0))
        proxy = f"http://127.0.0.1:{dead_proxy.getsockname()[1]}"
        for key in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"):
            env[key] = proxy
        origin = time.monotonic()
        process = subprocess.Popen(cmd, env=env, stdout=output, stderr=subprocess.STDOUT, start_new_session=True)
        try:
            def call(command, **fields):
                return ipc(path, process.pid, command, **fields)

            def layer(levels):
                return island_layer(hypr_json(ctl, compositor_pid, "layers"), monitor["name"],
                                    namespace, process.pid, levels)

            with ThreadPoolExecutor(max_workers=2) as pool:
                ipc_probe = pool.submit(observe, lambda: call("status"), origin, job["startup_timeout"], process)
                layer_probe = pool.submit(observe, lambda: layer(("2",)), origin, job["startup_timeout"], process)
                _, ipc_time = ipc_probe.result()
                mapped, layer_time = layer_probe.result()
            startup = {"ready_ms": max(ipc_time["observed_ms"], layer_time["observed_ms"]),
                       "ipc": ipc_time, "mapped_top": layer_time, "layer": mapped}
            phases = {view: workload(view, call, layer, job, process, origin)
                      for view in ("compact", "dashboard", "osd")}
            version = hypr_json(ctl, compositor_pid, "version")
            return {"backend": job["backend"], "pid": process.pid, "monitor": monitor,
                    "daemon_observed_s": time.monotonic() - origin,
                    "compositor": {k: version[k] for k in ("version", "commit", "tag") if k in version},
                    "startup": startup, "workloads": phases}
        except Exception:
            print(log.read_text(errors="replace")[-5000:], file=sys.stderr)
            raise
        finally:
            # A passive worker can leave a pactl/cava subprocess behind after SIGTERM.
            with suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGTERM)
            with suppress(subprocess.TimeoutExpired):
                process.wait(timeout=3)
            with suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGKILL)
            process.wait()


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
    cpu = re.search(r"^model name\s*:\s*(.+)$", Path("/proc/cpuinfo").read_text(), re.M)
    return {"kernel": platform.release(), "machine": platform.machine(), "python": platform.python_version(),
            "cpu": cpu[1] if cpu else None, "logical_cpus": os.cpu_count(), "clk_tck": HZ,
            "monotonic_resolution_s": time.get_clock_info("monotonic").resolution,
            "drm_cards": cards, "nvidia": devices, "nvidia_discovery_error": error}


def medians(runs):
    result = {}
    for backend in NAMESPACES:
        group = [r for r in runs if r["backend"] == backend]
        if not group:
            continue
        summary = {"ready_ms": median(r["startup"]["ready_ms"] for r in group),
                   "ipc_ms": median(r["startup"]["ipc"]["observed_ms"] for r in group),
                   "mapped_top_ms": median(r["startup"]["mapped_top"]["observed_ms"] for r in group),
                   "runs": len(group), "workloads": {}}
        for view in group[0]["workloads"]:
            rows = [r["workloads"][view]["metrics"] for r in group]
            fields = {}
            for key in sorted(set().union(*rows)):
                values = [r.get(key) for r in rows]
                fields[key] = {"median": median(values), "runs_with_data": sum(v is not None for v in values)}
            summary["workloads"][view] = fields
        result[backend] = summary
    return result


def binary_info(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return {"size_bytes": path.stat().st_size, "sha256": digest.hexdigest()}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--gtk", required=True, type=Path)
    parser.add_argument("--gpui", required=True, type=Path)
    parser.add_argument("--runs", type=int, default=3, help="independent runs per binary (default: 3)")
    parser.add_argument("--seconds", type=float, default=8, help="measured seconds per workload (default: 8)")
    parser.add_argument("--warmup", type=float, default=2, help="unmeasured seconds per workload (default: 2)")
    parser.add_argument("--interval", type=float, default=1, help="resource sample interval in seconds (default: 1)")
    parser.add_argument("--startup-timeout", type=float, default=25)
    parser.add_argument("--output", type=Path, help="JSON destination (default: stdout); includes partial runs on failure")
    args = parser.parse_args()
    timing = {k: getattr(args, k) for k in ("seconds", "warmup", "interval", "startup_timeout")}
    if (not all(map(math.isfinite, timing.values())) or args.runs < 1 or args.warmup < 0 or args.seconds < .25
            or not 0 < args.interval <= args.seconds or args.startup_timeout <= 0):
        parser.error("need finite times, runs >= 1, seconds >= .25, 0 < interval <= seconds, warmup >= 0, timeout > 0")
    binaries = {k: getattr(args, k).resolve() for k in NAMESPACES}
    for path in binaries.values():
        if not path.is_file() or not os.access(path, os.X_OK):
            parser.error(f"not an executable file: {path}")
        if args.output and args.output.resolve() == path:
            parser.error("output would overwrite a benchmark executable")
    keep = ("PATH", "TMPDIR", "MITHSHELL_TEST_WESTON", "MITHSHELL_TEST_NESTED_COMPAT", *DRIVER_ENV)
    env = {k: os.environ[k] for k in keep if k in os.environ}
    machine = hardware()
    report = {"schema_version": 2, "hardware": machine, "binaries": {k: binary_info(p) for k, p in binaries.items()},
              "parameters": {**timing, "runs_per_binary": args.runs, "startup_poll_sleep_s": POLL,
                             "osd_target_hz": OSD_HZ, "xdg_data_dirs": DATA_DIRS, "config_toml": CONFIG,
                             "daemon_argv": ["mithshell", "--socket", "$PRIVATE/daemon.sock", "daemon", "--config",
                                             "$BENCH/config.toml", "--no-global-services", "--no-animations"],
                             "nested_compat": env.get("MITHSHELL_TEST_NESTED_COMPAT") == "1",
                             "driver_overrides_set": [key for key in DRIVER_ENV if key in env]}, "runs": [], "notes": [
                  "Fresh daemon, private XDG caches, compositor and activation-free D-Bus per run. Both binaries are "
                  "read for SHA-256 first; kernel page caches are shared, not flushed.",
                  "Startup: before Popen to later of independent successful status and compositor j/layers Top observations; "
                  "mapped positive geometry is a proxy for visibility, not pixel presentation time.",
                  "reported_renderer is allowlisted from the daemon's status. null means not reported; "
                  "host GPU inventory and open device nodes are not evidence that a particular renderer was selected.",
                  "Production passive workers enabled; isolated MPRIS, PulseAudio and PipeWire; Cava display disabled. "
                  "Weather has no off flag: HTTP(S) fails at a reserved dead loopback proxy; the poller may still wake.",
                  "Resources are the daemon PID only, excluding helpers and compositors. CPU 100% = one logical core; "
                  "CPU and DRM engine deltas use actual monotonic elapsed time. RSS/PSS and VRAM are sample medians.",
                  "NVIDIA SM is mean available per-PID pmon utilization, a driver-defined rolling window (samples may "
                  "overlap); FB is process framebuffer allocation in MiB converted to bytes, not memory-controller busy.",
                  "DRM reports each engine separately; parallel engines/clients may exceed 100%. Distinct clients' "
                  "memory counters can include shared buffers. Resident/total/legacy region counters are separate.",
                  "null or absent counter = unavailable, never idle zero. No machine/board utilization used. "
                  "Across-run fields are medians of the per-run statistics; coverage is explicit."]}
    with tempfile.TemporaryDirectory(prefix="ms-bench-") as name:
        temp = Path(name)
        config = temp / "config.toml"
        config.write_text(CONFIG)
        result = temp / "run.json"
        job_path = temp / "job.json"
        env.update(HOME=name, LC_ALL="C.UTF-8", MITHSHELL_TEST_CLIENT_TIMEOUT=str(
            90 + args.startup_timeout + 3 * (args.seconds + args.warmup)))
        for n in range(args.runs):
            for backend in (list(NAMESPACES) if n % 2 == 0 else list(reversed(NAMESPACES))):
                print(f"pair {n + 1}/{args.runs}: {backend}", file=sys.stderr, flush=True)
                job = {**timing, "backend": backend, "binary": str(binaries[backend]), "config": str(config),
                       "nvidia": machine["nvidia"], "result": str(result)}
                job_path.write_text(json.dumps(job))
                run = subprocess.run([sys.executable, SCRIPTS / "run-outside-dismiss-hyprland.py", "--private-client",
                                      "dbus-run-session", f"--config-file={SCRIPTS / 'test-session-bus.conf'}", "--",
                                      sys.executable, Path(__file__).resolve(), "--inside", job_path],
                                     env=env, stdout=sys.stderr)
                if run.returncode:
                    report["failure"] = {"backend": backend, "pair": n + 1, "exit_code": run.returncode}
                    break
                measured = json.loads(result.read_text())
                report["runs"].append({"pair": n + 1, **measured})
                for phase, data in measured["workloads"].items():
                    if data["gpu_notes"]:
                        print(f"  {phase}: {'; '.join(data['gpu_notes'])}", file=sys.stderr)
            if "failure" in report:
                break
    report["medians"] = medians(report["runs"])
    text = json.dumps(report, indent=2, allow_nan=False) + "\n"
    if args.output:
        with tempfile.NamedTemporaryFile(dir=args.output.parent, mode="w", delete=False) as output:
            try:
                output.write(text)
                output.flush()
                os.replace(output.name, args.output)
            finally:
                Path(output.name).unlink(missing_ok=True)
    else:
        sys.stdout.write(text)
    return int("failure" in report)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--inside"]:
        job = json.loads(Path(sys.argv[2]).read_text())
        Path(job["result"]).write_text(json.dumps(private_run(job), allow_nan=False))
    else:
        sys.exit(main())

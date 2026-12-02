#!/usr/bin/env python3
r"""Optional Nsight Systems Vulkan trial, independent of the resource benchmark.

python3 scripts/profile-vulkan-osd.py --nsys /path/to/nsys --gtk /path/to/gtk/mithshell \
    --gpui /path/to/gpui/mithshell --output /path/to/new-results-directory

Uses the same MITHSHELL_TEST_WESTON / MITHSHELL_TEST_NESTED_COMPAT switches as
benchmark-gpui.py. Keeps the original .nsys-rep, UTC-normalized SQLite, logs,
IPC timestamps and per-trial JSON. Summed workload spans may overlap across
queues; GPU workload ms/s is neither utilization nor time per displayed frame.
The path-free summary.json can be shared independently of the raw reports.
Run with --check-sql for the in-memory attribution and interval test.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import runpy
import socket
import sqlite3
import struct
import subprocess
import sys
import threading
import time
from types import SimpleNamespace


SCRIPT = Path(__file__).resolve()
bench = SimpleNamespace(**runpy.run_path(str(SCRIPT.with_name("benchmark-gpui.py"))))
FLAGS = ["--trace=vulkan", "--vulkan-gpu-workload=individual", "--sample=none",
         "--cpuctxsw=none", "--gpuctxsw=false", "--gpu-metrics-devices=none", "--wait=primary"]
PID_SQL = "((globalTid >> 24) & 0xffffff) = :pid"
# Exclude nested debug labels: VULKAN_WORKLOAD also holds annotated GPU subranges.
SUBMIT = "s.value IN ('vkQueueSubmit','vkQueueSubmit2','vkQueueSubmit2KHR')"
GPU_FROM = f"""FROM VULKAN_WORKLOAD w JOIN StringIds s ON s.id = w.nameId
               WHERE {PID_SQL} AND {SUBMIT} AND w.textId IS NULL AND w.end > w.start
                 AND EXISTS (SELECT 1 FROM VULKAN_API a
                              WHERE ((a.globalTid >> 24) & 0xffffff) = :pid
                                AND a.contextId = w.contextId AND a.nameId = w.nameId
                                AND w.correlationId BETWEEN a.correlationId AND a.endCorrelationId)"""
GPU_SQL = f"""
    SELECT gpu, contextId, eventClass, s.value AS workload, count(*) AS periods,
           min(w.start) AS first_start_utc_ns, max(w.end) AS last_end_utc_ns,
           sum(min(w.end, :hi) - max(w.start, :lo)) AS clipped_gpu_ns
     {GPU_FROM} AND w.start < :hi AND w.end > :lo
     GROUP BY gpu, contextId, eventClass, s.value
     ORDER BY gpu, contextId, eventClass, workload
"""


def stamp():
    return {"utc_ns": time.time_ns(), "raw_ns": time.clock_gettime_ns(time.CLOCK_MONOTONIC_RAW),
            "monotonic_s": time.monotonic()}


def summarize(db, trial):
    db.row_factory = sqlite3.Row
    start, end = trial["start"], trial["end"]
    params = {"pid": trial["daemon_pid"], "lo": start["utc_ns"], "hi": end["utc_ns"]}
    elapsed = end["raw_ns"] - start["raw_ns"]
    if elapsed <= 0 or abs(params["hi"] - params["lo"] - elapsed) > 5_000_000:
        raise ValueError("UTC/monotonic-raw elapsed times disagree by more than 5 ms")
    # Linux CLOCK_MONOTONIC tracks normal wall-clock slewing but does not take wall-clock steps.
    offsets = [p["utc_ns"] - round(p["monotonic_s"] * 1e9) for p in (trial["profile_launch"], start, end)]
    if max(offsets) - min(offsets) > 1_000_000:
        raise ValueError("UTC stepped relative to CLOCK_MONOTONIC between launch and the OSD interval")
    tables = {r[0] for r in db.execute("SELECT name FROM sqlite_schema WHERE type='table'")}
    result = {"positive_periods": None, "clipped_gpu_ns": None, "gpu_workload_ms_per_s": None}
    if "DIAGNOSTIC_EVENT" in tables:
        result["possible_incomplete_vulkan_trace"] = bool(db.execute("""
            SELECT EXISTS(SELECT 1 FROM DIAGNOSTIC_EVENT WHERE ((globalPid >> 24) & 0xffffff) = :pid
                           AND text = 'Not all Vulkan events might have been collected.')
        """, params).fetchone()[0])
    if "VULKAN_API" not in tables:
        return {**result, "unavailable": "no Vulkan API trace"}
    first, last, calls, submits, presents = db.execute(f"""
        SELECT min(start), max(end), count(*) FILTER (WHERE start >= :lo AND start < :hi),
               count(*) FILTER (WHERE start >= :lo AND start < :hi AND {SUBMIT}),
               count(*) FILTER (WHERE start >= :lo AND start < :hi AND s.value = 'vkQueuePresentKHR')
          FROM VULKAN_API LEFT JOIN StringIds s ON s.id = nameId WHERE {PID_SQL}
    """, params).fetchone()
    result.update(daemon_api_calls_in_window=calls, daemon_submit_calls_in_window=submits,
                  daemon_present_calls_in_window=presents)
    if first is None:
        return {**result, "unavailable": "no Vulkan API trace for the verified daemon PID"}
    if not trial["profile_launch"]["utc_ns"] <= first <= last <= trial["profile_finished_utc_ns"]:
        raise ValueError("exported Vulkan API timestamps are outside this launch's UTC lifetime")
    if "VULKAN_WORKLOAD" not in tables:
        return {**result, "unavailable": "no Vulkan GPU workload table in this capture"}
    result["daemon_positive_periods_entire_capture"] = db.execute(f"SELECT count(*) {GPU_FROM}", params).fetchone()[0]
    groups = [dict(row) for row in db.execute(GPU_SQL, params)]
    result.update(groups=groups, positive_periods=sum(row["periods"] for row in groups))
    if not groups:
        return {**result, "unavailable": "no positive daemon GPU periods intersect the OSD interval"}
    total = sum(row["clipped_gpu_ns"] for row in groups)
    assert 0 < total <= result["positive_periods"] * (params["hi"] - params["lo"])
    return {**result, "clipped_gpu_ns": total, "gpu_workload_ms_per_s": 1000 * total / elapsed}


def check_sql():
    with sqlite3.connect(":memory:") as db:
        db.executescript("""
            CREATE TABLE StringIds(id, value);
            INSERT INTO StringIds VALUES (1,'vkQueueSubmit');
            CREATE TABLE VULKAN_API(start,end,globalTid,nameId,contextId,correlationId,endCorrelationId);
            INSERT INTO VULKAN_API VALUES (101,102,(42 << 24) | 99,1,1,8,10);
            CREATE TABLE VULKAN_WORKLOAD(start,end,globalTid,gpu,contextId,eventClass,nameId,textId,correlationId);
            INSERT INTO VULKAN_WORKLOAD VALUES (100,200,42 << 24,0,1,1,1,2,9), (100,200,42 << 24,0,1,1,1,NULL,11);
        """)
        periods = [(90, 105, 42), (190, 220, 42), (1, 100, 42), (200, 210, 42),
                   (110, 110, 42), (100, 200, 7)]
        db.executemany("INSERT INTO VULKAN_WORKLOAD VALUES (?,?,(? << 24),0,1,1,1,NULL,9)", periods)
        trial = {"daemon_pid": 42, "profile_launch": {"utc_ns": 0, "monotonic_s": 0},
                 "profile_finished_utc_ns": 300, "start": {"utc_ns": 100, "raw_ns": 10, "monotonic_s": 1e-7},
                 "end": {"utc_ns": 200, "raw_ns": 110, "monotonic_s": 2e-7}}
        stats = summarize(db, trial)
        assert (stats["positive_periods"], stats["clipped_gpu_ns"], stats["gpu_workload_ms_per_s"]) == (2, 15, 150)
        db.execute("DELETE FROM VULKAN_WORKLOAD")
        assert summarize(db, trial)["gpu_workload_ms_per_s"] is None


def identify_daemon(path, binary):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(1)
        sock.connect(str(path))
        pid, uid, _ = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    if uid != os.getuid() or not Path(f"/proc/{pid}/exe").samefile(binary):
        raise RuntimeError("unexpected daemon socket UID or executable")
    return pid


def measure(profile, binary, path, ctl, compositor, output, backend):
    pid, _ = bench.observe(lambda: identify_daemon(path, binary), time.monotonic(), 12, profile)

    def call(command, **fields):
        return bench.ipc(path, pid, command, **fields)

    def mapped():
        layers = bench.hypr_json(ctl, compositor, "layers")
        return bench.island_layer(layers, output, bench.NAMESPACES[backend], pid, ("2", "3"))

    def evidence():
        status = call("status")["data"]
        window = status["windows"].get(output, {})
        if (window.get("view") != "osd" or not window.get("osd_visible", True)
                or window.get("osd_opacity", 1) <= 0):
            raise ValueError("OSD not visible")
        renderer = window.get("renderer")
        if renderer != {"gtk": "GskVulkanRenderer", "gpui": "GPUI/WGPU"}[backend]:
            raise RuntimeError(f"unexpected {backend} renderer: {renderer!r}")
        return {"view": window["view"], "renderer": renderer, "adapter": window.get("adapter"), "layer": mapped()}

    bench.observe(mapped, time.monotonic(), 5, profile)
    call("open", monitor="all")
    time.sleep(.5)
    preflight = bench.prime_osd(call, mapped)
    stop = threading.Event()
    with ThreadPoolExecutor(max_workers=1) as pool:
        # With origin zero the shared driver's sent_s / ack_s are absolute CLOCK_MONOTONIC seconds.
        driver = pool.submit(bench.drive_osd, call, stop, 0)
        try:
            bench.observe(evidence, time.monotonic(), 4, profile)
            time.sleep(2)
            before = evidence()
            start = stamp()
            time.sleep(8)
            end = stamp()
            after = evidence()
        finally:
            stop.set()
        events = [e for e in driver.result()
                  if start["monotonic_s"] <= e["sent_s"] <= e["ack_s"] < end["monotonic_s"]]
    if not events:
        raise RuntimeError("no acknowledged OSD updates inside the measured window")
    elapsed = (end["raw_ns"] - start["raw_ns"]) / 1e9
    return {"backend": backend, "daemon_pid": pid, "start": start, "end": end, "elapsed_s": elapsed,
             "before": before, "after": after, "osd_updates": events, "pixel_preflight": preflight,
            "acknowledged_updates": len(events), "actual_osd_hz": len(events) / elapsed}


def private_trial(nsys, backend, binary, dest):
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    ctl, compositor, monitor = bench.private_compositor(runtime)
    if not os.environ["DBUS_SESSION_BUS_ADDRESS"].startswith("unix:"):
        raise RuntimeError("expected a private dbus-run-session bus")
    path = runtime / "osd.sock"
    config = runtime / "osd.toml"
    config.write_text(bench.CONFIG)
    env = dict(os.environ, XDG_DATA_DIRS=bench.DATA_DIRS, HYPRLAND_INSTANCE_SIGNATURE=ctl.parent.name,
               XDG_SESSION_TYPE="wayland", PIPEWIRE_RUNTIME_DIR=str(runtime), PIPEWIRE_REMOTE="no-pipewire",
               PULSE_SERVER=f"unix:{runtime}/no-pulse", GSK_RENDERER="vulkan", NO_PROXY="", no_proxy="")
    # Bound capture also cleans up the isolated target if peer/readiness checks fail.
    command = [nsys, "profile", *FLAGS, "--duration=25", "--kill=sigterm", "-o", str(dest / "capture"),
               binary, "--socket", path, "daemon", "--config", config, "--no-global-services", "--no-animations"]
    with socket.socket() as proxy, (dest / "nsys.log").open("w") as log:
        proxy.bind(("127.0.0.1", 0))  # Reserved, never listening.
        for key in ("http_proxy", "https_proxy", "all_proxy", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"):
            env[key] = f"http://127.0.0.1:{proxy.getsockname()[1]}"
        launched = stamp()
        with subprocess.Popen(command, cwd=runtime, env=env, stdout=log, stderr=subprocess.STDOUT) as profile:
            try:
                trial = measure(profile, binary, path, ctl, compositor, monitor["name"], backend)
            finally:
                try:
                    code = profile.wait(timeout=65)
                except subprocess.TimeoutExpired:
                    profile.kill()
                    raise
        trial.update(profile_launch=launched, profile_finished_utc_ns=time.time_ns(), monitor=monitor, flags=FLAGS)
        (dest / "interval.json").write_text(json.dumps(trial, indent=2) + "\n")
        # nsys propagates the target's SIGTERM status when its own capture duration expires.
        if code not in (0, 143) or not (dest / "capture.nsys-rep").is_file():
            raise RuntimeError(f"nsys profile exited {code}: {dest / 'nsys.log'}")
        database = dest / "capture.sqlite"
        subprocess.run([nsys, "export", "--type=sqlite", "--ts-normalize=true", "-o", database,
                        dest / "capture.nsys-rep"], env=env, cwd=runtime, stdout=log,
                       stderr=subprocess.STDOUT, timeout=50, check=True)
    with sqlite3.connect(database.as_uri() + "?mode=ro", uri=True) as db:
        stats = summarize(db, trial)
    (dest / "gpu.json").write_text(json.dumps(stats, indent=2, allow_nan=False) + "\n")
    message = stats.get("unavailable") or f"{stats['gpu_workload_ms_per_s']:.4g} GPU ms/s"
    print(f"{dest.name}: {message}", flush=True)
    if stats.get("unavailable"):
        log = (dest / "nsys.log").read_text(errors="replace").lower()
        denied = ("permission denied", "insufficient permission", "not permitted", "insufficient privilege")
        if "err_nvgpuctrperm" in log or any("vulkan" in line and any(s in line for s in denied)
                                            for line in log.splitlines()):
            raise RuntimeError(f"Vulkan profiling permission denied; stopped: {dest / 'nsys.log'}")


def write_summary(dest):
    binaries = json.loads((dest / "binaries.json").read_text())
    report = {"nsys_version": binaries["nsys"]["version"], "profiling_flags": FLAGS,
              "sha256": {name: info["sha256"] for name, info in binaries.items()}, "runs": [],
              "metric": "Summed positive daemon GPU spans matched to a Vulkan queue submit and clipped to "
                        "the warmed OSD interval. "
                        "Overlapping spans add. No qualifying rows means unavailable, not zero GPU work."}
    for folder in sorted(dest.glob("[1-4]-*")):
        interval = json.loads((folder / "interval.json").read_text())
        gpu = json.loads((folder / "gpu.json").read_text())
        report["runs"].append({"trial": folder.name, "backend": interval["backend"],
                               "pixel_preflight": interval["pixel_preflight"],
                               "start_utc_ns": interval["start"]["utc_ns"],
                               "end_utc_ns": interval["end"]["utc_ns"], "elapsed_s": interval["elapsed_s"],
                               "updates": interval["acknowledged_updates"], "actual_osd_hz": interval["actual_osd_hz"],
                               **{k: v for k, v in gpu.items() if k != "groups"}})
    report["coverage"] = {}
    for backend in ("gtk", "gpui"):
        runs = [r for r in report["runs"] if r["backend"] == backend]
        covered = [r for r in runs if r["clipped_gpu_ns"] is not None]
        gpu_ms = sum(r["clipped_gpu_ns"] for r in covered) / 1e6
        rate = gpu_ms / sum(r["elapsed_s"] for r in covered) if covered else None
        report["coverage"][backend] = {"runs": len(runs), "runs_with_positive_gpu_periods": len(covered),
                                       "pooled_gpu_workload_ms_per_s_in_covered_runs": rate}
    (dest / "summary.json").write_text(json.dumps(report, indent=2, allow_nan=False) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for name in ("nsys", "gtk", "gpui", "output"):
        parser.add_argument("--" + name, type=Path, required=True)
    args = parser.parse_args()
    nsys, gtk, gpui = (p.resolve(strict=True) for p in (args.nsys, args.gtk, args.gpui))
    for p in (nsys, gtk, gpui):
        if not p.is_file() or not os.access(p, os.X_OK):
            parser.error(f"not an executable: {p}")
    dest = args.output.resolve()
    dest.mkdir(mode=0o700, parents=True, exist_ok=False)
    binaries = {"gtk": gtk, "gpui": gpui, "nsys": nsys}
    keys = ("PATH", "TMPDIR", "MITHSHELL_TEST_WESTON", "MITHSHELL_TEST_NESTED_COMPAT", *bench.DRIVER_ENV)
    env = {key: os.environ[key] for key in keys if key in os.environ}
    env.update(HOME=str(dest), LC_ALL="C.UTF-8", MITHSHELL_TEST_CLIENT_TIMEOUT="150", PYTHONDONTWRITEBYTECODE="1")
    info = {k: {"path": str(p), **bench.binary_info(p)} for k, p in binaries.items()}
    info["nsys"]["version"] = subprocess.check_output([nsys, "--version"], env=env, cwd=dest, text=True).strip()
    (dest / "binaries.json").write_text(json.dumps(info, indent=2) + "\n")
    for number, backend in enumerate(("gtk", "gpui", "gtk", "gpui"), 1):
        folder = dest / f"{number}-{backend}"
        folder.mkdir(mode=0o700)
        subprocess.run([sys.executable, SCRIPT.with_name("run-outside-dismiss-hyprland.py"), "--private-client",
                        "dbus-run-session", f"--config-file={SCRIPT.with_name('test-session-bus.conf')}", "--",
                        sys.executable, SCRIPT, "--inside", nsys, backend, binaries[backend], folder],
                       env=env, check=True)
    write_summary(dest)


if __name__ == "__main__":
    if sys.argv[1:] == ["--check-sql"]:
        check_sql()
    elif sys.argv[1:2] == ["--inside"]:
        private_trial(Path(sys.argv[2]), sys.argv[3], Path(sys.argv[4]), Path(sys.argv[5]))
    else:
        main()

#!/usr/bin/env python3
"""Benchmark measurement/attribution regressions. No GPU, compositor or daemons required."""
import contextlib
import io
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch


bench = SimpleNamespace(**runpy.run_path(str(Path(__file__).with_name("benchmark-frontends.py"))))
PMON = "# gpu pid type sm mem enc dec jpg ofa fb ccpm command\n"
NVIDIA = [{"index": "0", "pci_bus_id": "00000000:01:00.0"}]


def sample(t, ticks, *, sm=None, fb=None, engine=None, client="42", rss=None):
    clients = {}
    if engine is not None:
        clients[client] = {"device": "test", "engine_ns": {"gfx": engine}, "vram_bytes": {}}
    return {"at_s": t, "drm_at_s": t, "cpu_ns": ticks * 10**9, "rss_kib": rss, "pss_kib": None, "uss_kib": None,
            "nvidia": {"rows": {"0": {"sm_percent": sm, "fb_bytes": fb}}, "notes": []},
            "drm": {"clients": clients, "notes": []}}


class Measurements(unittest.TestCase):
    def test_osd_requires_actual_reversible_pixels_before_measuring(self):
        mapped = lambda: {"x": 0, "y": 0, "w": 8, "h": 5}
        low = b"P6\n8 5\n255\n" + bytes(120)
        high = b"P6\n8 5\n255\n" + b"\x18" * 120
        with patch.object(bench.time, "sleep"), patch.object(subprocess, "check_output") as capture:
            capture.side_effect = [low, high, low]
            self.assertEqual(bench.prime_osd(Mock(), mapped)["reversible_changed_pixels"], 40)
            for captures in ([low, low, low], [low, high, high]):
                capture.side_effect = captures
                with self.assertRaisesRegex(RuntimeError, "did not visibly repaint"):
                    bench.prime_osd(Mock(), mapped)

    def test_pmon_selects_only_target_and_never_confuses_mem_with_fb_or_dash_with_zero(self):
        text = PMON + "0 99 G 95 88 0 0 - - 999 0 other\n0 42 G - 17 - - - - 0 0 target\n"
        rows, error = bench.pmon_rows(text, 42)
        self.assertIsNone(error)
        self.assertEqual(rows, {"0": {"type": "G", "sm_percent": None, "fb_bytes": 0}})
        rows, _ = bench.pmon_rows(PMON + "0 42 G 0 5 - - - - 13 0 target\n", 42)
        self.assertEqual(rows["0"]["sm_percent"], 0)
        self.assertEqual(rows["0"]["fb_bytes"], 13 * 2**20)
        self.assertEqual(bench.pmon_rows(text, 41)[0], {})

    def test_xml_graphics_fb_fallback_does_not_invent_sm_or_use_another_pid(self):
        xml = """<nvidia_smi_log><gpu id="00000000:01:00.0"><processes>
        <process_info><pid>99</pid><type>G</type><used_memory>90 MiB</used_memory></process_info>
        <process_info><pid>42</pid><type>G</type><used_memory>17 MiB</used_memory></process_info>
        </processes></gpu></nvidia_smi_log>"""
        with patch.dict(bench.nvidia_sample.__globals__, command_output=Mock(side_effect=[(PMON, None), (xml, None)])):
            result = bench.nvidia_sample(42, NVIDIA)
        self.assertIsNone(result["rows"]["0"]["sm_percent"])
        self.assertEqual(result["rows"]["0"]["fb_bytes"], 17 * 2**20)
        self.assertIn("no row for this PID", " ".join(result["notes"]))

    def test_rates_use_real_elapsed_and_count_only_available_samples(self):
        rows = [sample(15, 0, sm=None, engine=100, rss=1000),
                sample(15.5, 1, sm=0, fb=0, engine=100, rss=2000),
                sample(17.5, 1, sm=40, fb=256, engine=250_000_100)]
        result = bench.phase_metrics(rows, NVIDIA)
        m = result["metrics"]
        self.assertEqual(result["elapsed_s"], 2.5)
        self.assertEqual(m["cpu_percent"], 40)
        self.assertEqual(m["rss_kib"], 1500)
        self.assertIsNone(m["pss_kib"])
        self.assertEqual(m["nvidia/0/sm_percent"], 20)
        self.assertEqual(m["nvidia/0/fb_bytes"], 128)
        self.assertEqual(m["drm/test/gfx_percent"], 10)
        self.assertEqual(result["valid_samples_or_intervals"]["nvidia/0/sm_percent"], 2)
        for after in [sample(15, 0), sample(16, -1)]:
            with self.assertRaises(ValueError):
                bench.phase_metrics([rows[0], after], NVIDIA)
        with self.assertRaises(ValueError):
            bench.phase_metrics(rows[:1], NVIDIA)

    def test_missing_drm_client_changed_counter_reset_and_explicit_idle_zero(self):
        before = sample(0, 10, engine=50)
        for after in [sample(1, 10), sample(1, 10, engine=49), sample(1, 10, engine=50, client="43")]:
            result = bench.phase_metrics([before, after], NVIDIA)
            self.assertIsNone(result["metrics"]["drm/test/gfx_percent"])
            self.assertIsNone(result["metrics"]["nvidia/0/sm_percent"])
            self.assertEqual(result["gpu_available"], {"engine_percent": False, "vram_bytes": False})
            self.assertTrue(result["gpu_notes"])
        idle = bench.phase_metrics([before, sample(1, 10, engine=50, fb=0)], NVIDIA)
        self.assertEqual(idle["metrics"]["drm/test/gfx_percent"], 0)
        self.assertEqual(idle["metrics"]["nvidia/0/fb_bytes"], 0)
        self.assertEqual(idle["gpu_available"], {"engine_percent": True, "vram_bytes": True})

    def test_duplicate_drm_fds_are_one_client_and_system_memory_is_not_vram(self):
        with tempfile.TemporaryDirectory() as name:
            proc = Path(name)
            (proc / "fd").mkdir()
            (proc / "fdinfo").mkdir()
            info = ("drm-driver: amdgpu\ndrm-pdev: 0000:01:00.0\ndrm-client-id: 0\n"
                    "drm-engine-gfx: 200 ns\ndrm-engine-capacity-gfx: 1\n"
                    "drm-memory-gtt: 400 KiB\ndrm-resident-vram: 6 KiB\ndrm-total-vram: 0 KiB\n")
            for fd in ("8", "9"):
                (proc / "fd" / fd).symlink_to("/dev/dri/renderD160")
                (proc / "fdinfo" / fd).write_text(info)
            clients = bench.drm_sample(proc)["clients"]
        self.assertEqual(len(clients), 1)
        row = clients["amdgpu@0000:01:00.0/0"]
        self.assertEqual(row["engine_ns"], {"gfx": 200})
        self.assertEqual(row["vram_bytes"], {"drm-resident-vram": 6144, "drm-total-vram": 0})

    def test_smaps_fallback_and_uss(self):
        with tempfile.TemporaryDirectory() as name:
            proc = Path(name)
            block = "Rss: {} kB\nPss: 1 kB\nPrivate_Clean: 1 kB\nPrivate_Dirty: {} kB\nPrivate_Hugetlb: 9 kB\n"
            (proc / "smaps").write_text(block.format(2, 0) + block.format(5, 3))
            self.assertEqual(bench.smaps(proc), (7, 2, 5, None))
            (proc / "smaps_rollup").write_text("Rss: 0 kB\n")
            self.assertEqual(bench.smaps(proc)[:3], (0, None, None))

    def test_layer_endpoint_requires_correct_top_namespace_pid_and_positive_geometry(self):
        row = {"pid": 42, "namespace": "mithshell", "x": 10, "y": 6, "w": 120, "h": 42,
               "title": "not for publication"}
        for changes in ({"namespace": "mithshell-dismiss"}, {"pid": 9}, {"w": 0}, {"alpha": 0}, {"mapped": False}):
            layers = {"OUT": {"levels": {"2": [{**row, **changes}], "3": [row]}}}
            with self.assertRaises(ValueError):
                bench.island_layer(layers, "OUT", "mithshell", 42, ("2",))
            mapped = bench.island_layer(layers, "OUT", "mithshell", 42, ("2", "3"))
            self.assertEqual(mapped["level"], "3")
            self.assertNotIn("title", mapped)

    def test_cpu_clock_reads_another_process_and_tasks_ignore_threads_that_ended(self):
        with subprocess.Popen([sys.executable, "-c", "while True: pass"]) as child:
            try:
                before = bench.cpu_ns(child.pid)
                time.sleep(.2)
                self.assertGreater(bench.cpu_ns(child.pid), before)
                self.assertEqual([len(row) for row in bench.tasks(Path(f"/proc/{child.pid}")).values()], [3])
            finally:
                child.kill()
        self.assertEqual(bench.task_delta({"1": [5, 5, 5], "2": [9, 9, 9]}, {"1": [6, 7, 8], "3": [1, 0, 2]}),
                         [2, 2, 5])


def log_line(at, text):
    wall = time.time() - time.monotonic() + at
    return time.strftime("[%H:%M:", time.gmtime(wall)) + f"{wall % 60:09.6f}] {text}\n"


def frame(ms, painted, content=None, silhouette=None):
    return ms * 10**6, 0, painted if silhouette is None else silhouette, painted if content is None else content, 0, painted


class Repaints(unittest.TestCase):
    def test_trace_counts_only_painted_commits_of_live_layer_surfaces(self):
        now = time.monotonic() - 1
        with tempfile.TemporaryDirectory() as name:
            log = Path(name) / "log"
            log.write_text("")
            trace = bench.Trace(log)

            def commits(*requests):
                with log.open("a") as stream:
                    stream.writelines(log_line(now, request) for request in requests)
                count = len(trace.commits)
                return trace.read()[count:]

            paint = ("wl_surface#7.attach(wl_buffer#3, 0, 0)", "wl_surface#7.damage_buffer(0, 0, 9, 9)",
                     "wl_surface#7.commit()")
            self.assertEqual(commits(*paint), [])  # No role yet: a cursor, for example.
            create = 'zwlr_layer_shell_v1#4.get_layer_surface(new id zwlr_layer_surface_v1#8, wl_surface#7, nil, 2, "mithshell-island")'
            (at, namespace), = commits(create, "wl_surface#7.commit()", *paint)
            self.assertEqual(namespace, "mithshell-island")
            self.assertAlmostEqual(at, now, delta=.01)
            self.assertEqual(commits("wl_surface#7.commit()", *paint[1:]), [])  # Acknowledged without a buffer.
            self.assertEqual(commits(paint[0], paint[2]), [])  # A buffer without damage.
            self.assertEqual(commits("wl_surface#7.attach(nil, 0, 0)", *paint[1:]), [])  # Unmapping.
            self.assertEqual(commits(*(" -> " + line for line in paint)), [])
            child = "wl_subcompositor#5.get_subsurface(new id wl_subsurface#9, wl_surface#6, wl_surface#7)"
            self.assertEqual(len(commits(child, *(line.replace("#7", "#6") for line in paint))), 1)
            self.assertEqual(commits("wl_surface#7.destroy()", *paint), [])
            # A half-written line waits for the rest of it.
            half = log_line(now, paint[2])
            commits(create, *paint[:2])
            with log.open("a") as stream:
                stream.write(half[:12])
            self.assertEqual(len(trace.read()), 2)
            with log.open("a") as stream:
                stream.write(half[12:])
            self.assertEqual(len(trace.read()), 3)

    def test_transition_needs_changed_pixels_not_just_commits(self):
        still = [frame(4 * n, 100) for n in range(40)]
        with self.assertRaisesRegex(RuntimeError, "acknowledged, but no pixel changed"):
            bench.transition(still, [30, 34, 38], 25, 250)
        with self.assertRaisesRegex(RuntimeError, "does not surround"):
            bench.transition(still, [], 500, 250)

    def test_transition_judges_the_travel_and_finds_a_skipped_frame(self):
        # Input at 10 ms, first change at 20 ms, 40 px a frame, one refresh missed at 40 ms, then a
        # late text update that belongs to neither the travel nor the commit cadence.
        painted = [0, 0, 0, 0, 0, 40, 80, 120, 160, 200, 200, 240, 280, 320, 360, 400, 400, 400, 400, 400]
        frames = [frame(4 * n, value) for n, value in enumerate(painted)] + [frame(4 * n, 400, 1, 400) for n in (20, 21)]
        commits = [18, 22, 26, 30, 34, 42, 46, 50, 54, 58, 79]
        result = bench.transition(frames, commits, 10, 250)
        self.assertEqual((result["first_frame_ms"], result["first_commit_ms"], result["static_before"]), (10, 8, True))
        self.assertEqual(result["visual"], [4, 4, 4, 4, 8, 4, 4, 4, 4])
        self.assertEqual(result["output"], [4] * 10)
        self.assertEqual(result["commit"], [4, 4, 4, 4, 8, 4, 4, 4, 4])
        stats = bench.interval_stats(result["visual"], 250)
        self.assertEqual((stats["median_ms"], stats["worst_ms"], stats["over_percent"]), (4, 8, 100 / 9))

    def test_acknowledged_commands_without_a_repaint_fail_the_workload(self):
        run = object.__new__(bench.Run)
        sent = [100 + n / 8 for n in range(24)]
        run.measure = lambda name, seconds, view: {"window": (100, 103)}
        run.trace = SimpleNamespace(between=lambda a, b: [at for at in run.painted if a <= at <= b])
        with patch.object(bench.time, "sleep"):
            run.painted = [at + .01 for at in sent]
            self.assertEqual(run.driven("osd", 3, "osd", lambda halt: sent, 1)["commands"], 24)
            for painted in ([], [at + .01 for at in sent[::2]]):
                run.painted = painted
                with self.assertRaisesRegex(RuntimeError, "without 1 repaints"):
                    run.driven("osd", 3, "osd", lambda halt: sent, 1)

    def test_a_daemon_of_the_wrong_backend_is_refused(self):
        run = object.__new__(bench.Run)
        run.job = {"label": "rune", "backend": "rune"}
        run.call = lambda command: {"data": {"backend": "gpui", "windows": {bench.OUTPUT: {}}}}
        with self.assertRaisesRegex(RuntimeError, "expected a rune daemon, got 'gpui'"):
            run.window()


class Comparison(unittest.TestCase):
    def test_noise_floor_is_the_worst_regrouping_and_missing_runs_do_not_count(self):
        self.assertEqual(bench.regrouped_noise([1, 1, 5, 5]), 4)
        self.assertEqual(bench.regrouped_noise([3, None, 3]), 0)
        self.assertIsNone(bench.regrouped_noise([None, 3]))
        runs = [{"label": label, "metrics": {"idle.cpu_percent": value}}
                for label, value in (("gpui", 4), ("rune", 1), ("rune", None), ("gpui", 6))]
        row = bench.compare(runs, ["gpui", "rune"], {"idle.cpu_percent": 5})["idle.cpu_percent"]
        self.assertEqual((row["medians"], row["difference"], row["noise_floor"]), ({"gpui": 5, "rune": 1}, -4, 5))
        report = {"labels": ["gpui", "rune"], "parameters": {"runs": 2, "hz": [60]}, "warnings": [],
                  "comparison": {"idle.cpu_percent": row}}
        line = "| Compact idle: CPU, % of one core | 5.00 | 1.00 | {} | {:.2f} |"
        self.assertIn(line.format("-4.00", 5), bench.markdown(report))
        row["noise_floor"] = 3
        self.assertIn(line.format("**-4.00**", 3), bench.markdown(report))

    def test_runs_alternate_with_the_same_config_and_no_host_endpoints_or_paths_in_the_report(self):
        host = dict.fromkeys(("WAYLAND_DISPLAY", "HYPRLAND_INSTANCE_SIGNATURE", "PULSE_SERVER", "PIPEWIRE_RUNTIME_DIR",
                              "DBUS_SESSION_BUS_ADDRESS", "DBUS_SYSTEM_BUS_ADDRESS", "NO_PROXY",
                              "TARRAGON_UI_SOCKET", "XDG_CONFIG_HOME"), "private-sentinel")
        order = []

        def simulate(command, env, **kwargs):
            self.assertEqual(command[2:4], ["--private-client", "dbus-run-session"])
            self.assertTrue(host.keys().isdisjoint(env))
            job = json.loads(Path(command[-1]).read_text())
            self.assertEqual(Path(job["config"]).read_text(), bench.CONFIG)
            order.append((job["label"], job["backend"]))
            crashed = order == [("gpui", "gpui"), ("rune", "rune")]
            if not crashed:
                Path(job["result"]).write_text(json.dumps({"metrics": {"idle.cpu_percent": 1}, "errors": {}}))
            return subprocess.CompletedProcess(command, int(crashed))

        def bench_main(*flags):
            args = ["bench", "--gpui", sys.executable, *flags, "--smoke", "--runs", "2", "--output", str(result)]
            with patch.object(sys, "argv", args), patch.dict(os.environ, {**host, "PATH": "/private-sentinel/bin"}), \
                    patch.dict(bench.main.__globals__, hardware=lambda: {"nvidia": [], "allowed_cpus": [0]},
                               prepare=lambda tools: None, busy_percent=lambda: 40, gpu_busy_percent=lambda: None), \
                    patch.object(subprocess, "run", side_effect=simulate), contextlib.redirect_stderr(io.StringIO()):
                return bench.main()

        with tempfile.TemporaryDirectory() as name:
            result = Path(name) / "result.json"
            self.assertEqual(bench_main("--rune", sys.executable), 1)  # One run crashed; the others survive.
            report = json.loads(result.read_text())
            self.assertEqual(len(report["runs"]), 3)
            self.assertIn("run 1 of rune exited 1", report["failures"])
            self.assertTrue(any("40% busy" in text for text in report["warnings"]))
            self.assertIsNone(report["comparison"]["idle.cpu_percent"]["noise_floor"])
            for text in (result.read_text(), result.with_suffix(".md").read_text()):
                self.assertNotIn("private-sentinel", text)
                self.assertNotIn(sys.executable, text)
            self.assertEqual(order, [("gpui", "gpui"), ("rune", "rune"), ("rune", "rune"), ("gpui", "gpui")])
            order[:] = [None]
            self.assertEqual(bench_main("--aa"), 0)
            self.assertEqual(order[1:], [("gpui", "gpui"), ("gpui-again", "gpui"), ("gpui-again", "gpui"), ("gpui", "gpui")])
            self.assertEqual(json.loads(result.read_text())["comparison"]["idle.cpu_percent"]["noise_floor"], 0)


if __name__ == "__main__":
    unittest.main()

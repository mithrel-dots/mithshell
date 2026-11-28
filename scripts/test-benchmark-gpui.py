#!/usr/bin/env python3
"""Benchmark measurement/attribution regressions. No GPU, compositor or daemons required."""
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import threading
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch


bench = SimpleNamespace(**runpy.run_path(str(Path(__file__).with_name("benchmark-gpui.py"))))
PMON = "# gpu pid type sm mem enc dec jpg ofa fb ccpm command\n"
NVIDIA = [{"index": "0", "pci_bus_id": "00000000:01:00.0"}]


def sample(t, ticks, *, sm=None, fb=None, engine=None, client="42", rss=None):
    clients = {}
    if engine is not None:
        clients[client] = {"device": "test", "engine_ns": {"gfx": engine}, "vram_bytes": {}}
    return {"at_s": t, "drm_at_s": t, "cpu_ticks": ticks, "rss_kib": rss, "pss_kib": None,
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
                sample(15.5, bench.HZ, sm=0, fb=0, engine=100, rss=2000),
                sample(17.5, bench.HZ, sm=40, fb=256, engine=250_000_100)]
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

    def test_smaps_fallback_and_stat_comm(self):
        with tempfile.TemporaryDirectory() as name:
            proc = Path(name)
            (proc / "smaps").write_text("Rss:   2 kB\nPss: 0 kB\nRss: 5 kB\nPss: 1 kB\n")
            self.assertEqual(bench.smaps(proc), (7, 1, None))
            (proc / "smaps_rollup").write_text("Rss: 0 kB\n")
            self.assertEqual(bench.smaps(proc)[:2], (0, None))
        text = "123 (space and ) here) R " + "0 " * 10 + "12 20 900 900"
        self.assertEqual(bench.cpu_ticks(text), 32)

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

    def test_across_run_medians_keep_missing_runs_out_of_denominator(self):
        def run(value):
            return {"backend": "gtk", "startup": {"ready_ms": 8, "ipc": {"observed_ms": 6},
                                                 "mapped_top": {"observed_ms": 8}},
                    "workloads": {"compact": {"metrics": {"gpu": value, "unknown": None}}}}
        result = bench.medians([run(0), run(None), run(50)])["gtk"]["workloads"]["compact"]
        self.assertEqual(result["gpu"], {"median": 25, "runs_with_data": 2})
        self.assertEqual(result["unknown"], {"median": None, "runs_with_data": 0})

    def test_pairs_alternate_with_same_config_and_no_host_endpoints_or_private_paths_in_json(self):
        order, configs = [], set()
        host = dict.fromkeys(("WAYLAND_DISPLAY", "HYPRLAND_INSTANCE_SIGNATURE", "PULSE_SERVER",
                              "PIPEWIRE_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", "DBUS_SYSTEM_BUS_ADDRESS",
                              "NO_PROXY", "TARRAGON_UI_SOCKET", "XDG_CONFIG_HOME"), "private-sentinel")

        def simulate(command, env, **kwargs):
            self.assertEqual(command[2:4], ["--private-client", "dbus-run-session"])
            self.assertTrue(host.keys().isdisjoint(env))
            job = json.loads(Path(command[-1]).read_text())
            cfg = Path(job["config"])
            self.assertEqual(cfg.read_text(), bench.CONFIG)
            configs.add(cfg)
            order.append(job["backend"])
            measured = {"backend": job["backend"], "startup": {"ready_ms": 1, "ipc": {"observed_ms": 1},
                                                               "mapped_top": {"observed_ms": 1}},
                        "workloads": {"compact": {"metrics": {}, "gpu_notes": []}}}
            Path(job["result"]).write_text(json.dumps(measured))
            return subprocess.CompletedProcess(command, 0)

        with tempfile.TemporaryDirectory() as name:
            result = Path(name) / "result"
            args = ["bench", "--gtk", sys.executable, "--gpui", sys.executable, "--runs", "2", "--output", str(result)]
            with patch.object(sys, "argv", args), patch.dict(os.environ, {**host, "PATH": "/private-sentinel/bin"}), \
                    patch.dict(bench.main.__globals__, hardware=lambda: {"nvidia": []}), \
                    patch.object(subprocess, "run", side_effect=simulate):
                self.assertEqual(bench.main(), 0)
            self.assertNotIn("private-sentinel", result.read_text())
            self.assertNotIn(sys.executable, result.read_text())
        self.assertEqual(order, ["gtk", "gpui", "gpui", "gtk"])
        self.assertEqual(len(configs), 1)

    def test_private_launch_restores_driver_dirs_and_checks_layer_while_status_is_blocked(self):
        for name, namespace in bench.NAMESPACES.items():
            with self.subTest(name=name), tempfile.TemporaryDirectory() as temp:
                seen = threading.Event()
                proc = Mock(pid=42)
                proc.poll.return_value = None
                popen = Mock(return_value=proc)
                runtime = Path(temp)
                job = {"backend": name, "binary": "/daemon", "config": str(runtime / "config"),
                       "startup_timeout": 1}

                def status(path, pid, command):
                    self.assertEqual((path, pid, command), (runtime / "daemon.sock", 42, "status"))
                    self.assertTrue(seen.wait(1), "layer query waited for IPC readiness")
                    return {"ok": True}

                def hypr(path, pid, command):
                    if command == "version":
                        return {"version": "test"}
                    seen.set()
                    row = {"namespace": namespace, "pid": 42, "w": 10, "h": 5}
                    return {"OUT": {"levels": {"2": [row]}}}

                with patch.dict(os.environ, XDG_RUNTIME_DIR=temp), patch.object(subprocess, "Popen", popen), \
                        patch.object(os, "killpg") as killpg, \
                        patch.dict(bench.private_run.__globals__, ipc=status, hypr_json=hypr,
                                   workload=lambda *args: {}, private_compositor=lambda path: (
                                       runtime / "hypr/test/.socket.sock", 9, {"name": "OUT"})):
                    result = bench.private_run(job)
                cmd = popen.call_args.args[0]
                env = popen.call_args.kwargs["env"]
                self.assertEqual(cmd, ["/daemon", "--socket", str(runtime / "daemon.sock"), "daemon",
                                       "--config", job["config"], "--no-global-services", "--no-animations"])
                self.assertEqual(env["XDG_DATA_DIRS"], "/usr/local/share:/usr/share")
                self.assertEqual(env["HYPRLAND_INSTANCE_SIGNATURE"], "test")
                self.assertTrue(env["HTTPS_PROXY"].startswith("http://127.0.0.1:"))
                self.assertEqual(env["PULSE_SERVER"], f"unix:{runtime}/no-pulse")
                self.assertEqual(env["PIPEWIRE_RUNTIME_DIR"], temp)
                times = result["startup"]
                self.assertEqual(times["ready_ms"], max(times[k]["observed_ms"] for k in ("ipc", "mapped_top")))
                self.assertEqual(times["layer"]["namespace"], namespace)
                self.assertTrue(popen.call_args.kwargs["start_new_session"])
                self.assertEqual([c.args for c in killpg.call_args_list],
                                 [(42, bench.signal.SIGTERM), (42, bench.signal.SIGKILL)])


if __name__ == "__main__":
    unittest.main()

#!/usr/bin/env python3
"""Artwork workload boundaries and freeze interlock; never reads resource counters."""
from pathlib import Path
import runpy
from types import SimpleNamespace
import unittest
from unittest.mock import patch


driver = SimpleNamespace(**runpy.run_path(str(Path(__file__).with_name("benchmark-artwork.py"))))


class ArtworkWorkloads(unittest.TestCase):
    def test_both_artwork_gates_precede_any_resource_discovery(self):
        def fail_last(job):
            self.assertFalse(job["measure"])
            if (job["backend"], job["scene"]) == ("gpui", "media"):
                raise RuntimeError("missing sleeve pixels")
            return job

        with patch.object(driver.bench, "binary_info", side_effect=lambda p: {"sha256": p}), \
                patch.object(driver.bench, "hardware") as hardware, \
                patch.dict(driver.run.__globals__, private_job=fail_last):
            with self.assertRaisesRegex(RuntimeError, "missing sleeve pixels"):
                driver.run({"gtk": "a", "gpui": "b"}, True, 1)
            hardware.assert_not_called()

    def test_positive_single_binary_gate_cannot_sample_or_inspect_gpu(self):
        with patch.object(driver.bench, "binary_info", return_value={"sha256": "a"}), \
                patch.object(driver.bench, "hardware") as hardware, \
                patch.dict(driver.run.__globals__, private_job=lambda job: job):
            gates = driver.run({"gtk": "a"}, False, 3)["gates"]
            self.assertEqual([(g["scene"], g["measure"]) for g in gates], [("anime", False), ("media", False)])
            hardware.assert_not_called()

    def test_only_endpoints_capture_and_only_repeated_phase_changes_input(self):
        steps = []

        def fake_sample(pid, devices, change):
            self.assertEqual(pid, 42)
            steps.append("sample")
            inputs = [change(i) for i in range(7)] if change else []
            steps.append("last sample returned")
            return {"inputs": inputs}

        ctx = SimpleNamespace(daemon_peer=(42, 123))
        with patch.dict(driver.phases.__globals__, sample=fake_sample), \
                patch.object(driver.time, "sleep", side_effect=lambda _: steps.append("settle")):
            driver.phases(ctx, {"measure": True, "devices": []}, lambda n: steps.append(("capture", n)),
                          lambda i: steps.append(("input", i)))
        self.assertEqual(steps, [("capture", 0), "settle", "sample", "last sample returned", ("capture", 0),
                                 ("capture", 0), "settle", "sample", *(("input", i) for i in range(7)),
                                 "last sample returned", ("capture", 7)])

    def test_only_identical_inputs_reach_paired_runs_in_alternating_order(self):
        measured = []
        different = True

        def launch(job):
            if not job["measure"]:
                source = job["backend"] if different else "same"
                return {"scene": job["scene"], "sources": {"file": source}}
            self.assertEqual(job["sources"], {"file": "same"})
            measured.append((job["scene"], job["backend"]))
            return {}

        with patch.dict(driver.run.__globals__, private_job=launch), \
                patch.object(driver.bench, "binary_info", side_effect=lambda p: {"sha256": p}), \
                patch.object(driver.bench, "hardware", return_value={"nvidia": []}) as hardware:
            with self.assertRaisesRegex(AssertionError, "inputs differ"):
                driver.run({"gtk": "a", "gpui": "b"}, True, 2)
            hardware.assert_not_called()
            different = False
            driver.run({"gtk": "a", "gpui": "b"}, True, 2)
            self.assertEqual(measured, [(scene, backend) for pair in [("gtk", "gpui"), ("gpui", "gtk")]
                                        for scene in ["anime", "media"] for backend in pair])


if __name__ == "__main__":
    unittest.main()

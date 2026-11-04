#!/usr/bin/env python3
"""Safe tooling regressions: no real builds, UI clients, or services are run."""

import os
from pathlib import Path
import runpy
import shutil
import tempfile
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[1]


class BoundaryReached(Exception):
    """Stop a runner before it executes any external command."""


class GtkIsolationTests(unittest.TestCase):
    def test_all_xdg_paths_are_private_and_state_sentinel_survives(self):
        for inherited_state in (False, True):
            with self.subTest(inherited_state=inherited_state), tempfile.TemporaryDirectory() as name:
                sandbox = Path(name)
                scripts = sandbox / "scripts"
                scripts.mkdir()
                runner = scripts / "run-ui-regressions-gtk.py"
                shutil.copy2(ROOT / "scripts" / runner.name, runner)
                home = sandbox / "home"
                real_state = home / ".local/state"
                real_state.mkdir(parents=True)
                sentinel = real_state / "sentinel"
                sentinel.write_text("untouched")
                keys = ("XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME",
                        "XDG_STATE_HOME", "XDG_RUNTIME_DIR")
                env = {"HOME": str(home)}
                env.update({key: str(real_state) for key in keys if key != "XDG_STATE_HOME"})
                if inherited_state:
                    env["XDG_STATE_HOME"] = str(real_state)

                def inspect_boundary(command, **kwargs):
                    self.assertEqual(command[0], "cargo")
                    isolated = kwargs["env"]
                    for key in (*keys, "TMPDIR"):
                        path = Path(isolated[key])
                        self.assertTrue(path.is_dir(), key)
                        self.assertTrue(path.is_relative_to(sandbox / "target"), key)
                        self.assertEqual(path.stat().st_mode & 0o777, 0o700)
                    # Model the state export performed by reload fixtures.
                    (Path(isolated["XDG_STATE_HOME"]) / "sentinel").write_text("export")
                    self.assertEqual(sentinel.read_text(), "untouched")
                    raise BoundaryReached

                with mock.patch.dict(os.environ, env, clear=True), \
                        mock.patch("subprocess.run", side_effect=inspect_boundary) as run:
                    with self.assertRaises(BoundaryReached):
                        runpy.run_path(str(runner), run_name="__main__")
                    run.assert_called_once()
                self.assertEqual(sentinel.read_text(), "untouched")
                self.assertEqual(list((sandbox / "target").iterdir()),
                                 [sandbox / "target/ui-regressions-cargo"])


if __name__ == "__main__":
    unittest.main()

"""Deterministic wire gate checks, with no compositor or shell processes."""
from pathlib import Path
import runpy
import unittest


gate = runpy.run_path(str(Path(__file__).with_name("check-gpui-osd-frames.py")))
count, UPDATES = gate["frame_counts"], gate["UPDATES"]
NAMESPACE = "mithshell-island"


def layer(surface, role, namespace=NAMESPACE):
    return (f'wl_compositor#3.create_surface(new id wl_surface#{surface})\n'
            f'zwlr_layer_shell_v1#4.get_layer_surface(new id zwlr_layer_surface_v1#{role}, '
            f'wl_surface#{surface}, wl_output#6, 2, "{namespace}")\n')


def paint(surface, callbacks=False):
    def request(call):
        return f"wl_surface#{surface}.{call}\n"

    trace = request("attach(wl_buffer#10, 0, 0)") + request("damage_buffer(0, 0, 100, 30)")
    if callbacks:
        trace += request("frame(new id wl_callback#20)")
        trace += f"wp_presentation#21.feedback(wl_surface#{surface}, new id wp_presentation_feedback#22)\n"
    trace += request("commit()")
    if callbacks:
        trace += ("wl_display#1.delete_id(20)\nwl_callback#20.done(42)\n"
                  "wp_presentation_feedback#22.presented(0, 0, 0, 0, 0, 0, 0)\n")
    return trace


class WireSurfaceTest(unittest.TestCase):
    setup = (layer(30, 31) + paint(30) + "zwlr_layer_surface_v1#31.destroy()\n"
             + "wl_surface#30.destroy()\nwl_display#1.delete_id(30)\n"
             + layer(40, 41) + layer(50, 51, "unrelated") + paint(50))
    painted = paint(40)
    measured = paint(40, callbacks=True) * UPDATES

    def run_trace(self, setup=setup, painted=painted, measured=measured, updates=UPDATES):
        return count(setup, painted, measured, NAMESPACE, "gtk", updates)

    def test_selects_live_painted_surface_and_ignores_unrelated_frames(self):
        result = self.run_trace(measured=paint(50, callbacks=True) + self.measured)
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["surface"], 40)
        self.assertFalse(self.run_trace(updates=63)["ok"])
        self.assertFalse(self.run_trace(measured=self.measured.replace("wl_callback#20.done(42)\n", "", 1)
                                       .replace("wl_surface#40.frame(new id wl_callback#20)\n", "", 1))["ok"])
        self.assertFalse(self.run_trace(measured=self.measured.replace(
            "wp_presentation_feedback#22.presented(0, 0, 0, 0, 0, 0, 0)\n",
            "wp_presentation_feedback#22.discarded()\n", 1))["ok"])

    def test_refuses_missing_ambiguous_changed_or_reused_recipient(self):
        for setup, painted, measured in (
            (self.setup, "", self.measured),
            (self.setup + layer(60, 61) + paint(60), self.painted, self.measured),
            (self.setup, self.painted, paint(30) + self.measured),
            (self.setup, self.painted, self.measured + layer(60, 61) + paint(60)),
            (self.setup, self.painted, "wl_surface#40.attach(nil, 0, 0)\nwl_surface#40.commit()\n"
             + self.measured),
            (self.setup, self.painted, "zwlr_layer_surface_v1#41.closed()\n"
             + layer(60, 61) + paint(60, callbacks=True) * UPDATES),
            (self.setup + layer(30, 32), paint(30), paint(30, callbacks=True) * UPDATES),
        ):
            with self.subTest(painted=painted, extra=measured[:70]):
                with self.assertRaises(ValueError):
                    self.run_trace(setup, painted, measured)


if __name__ == "__main__":
    unittest.main()

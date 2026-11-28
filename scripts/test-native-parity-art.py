#!/usr/bin/env python3
"""Check the pixel assertions against known native crops and false positives."""
from pathlib import Path
import unittest

import numpy as np
from PIL import Image

from native_parity import art


class ArtworkTests(unittest.TestCase):
    def test_full_selected_poster(self):
        source = art.poster(False)
        frame = np.asarray(source.resize((115, 160)), dtype=np.int16)
        self.assertEqual(art.poster_box(frame, source), (0, 0, 115, 160))
        self.assertIsNone(art.poster_box(frame, art.poster(True)))  # stale
        self.assertIsNone(art.poster_box(frame[:, :95], source))  # cropped
        self.assertIsNone(art.poster_box(np.full_like(frame, frame[0, 0]), source))  # placeholder

    def test_native_clipped_sleeve_and_unclipped_impostor(self):
        renders = Path(__file__).resolve().parents[1] / "docs/renders/focused"
        source = art.sleeve()
        for state, diameter in (("compact", 42), ("expanded", 126)):
            with self.subTest(state=state), Image.open(renders / f"gtk-media-{state}.png") as native:
                frame = np.array(native.convert("RGB"), dtype=np.int16)
                card = art.painted_boxes(frame)[-1]
                match = art.circular_art(frame, card, source)
                self.assertIsNotNone(match)
                x, y, d = match
                self.assertEqual(d, diameter)
                frame[y:y + d, x:x + d] = source.resize((d, d), Image.Resampling.LANCZOS)
                self.assertIsNone(art.circular_art(frame, card, source))


if __name__ == "__main__":
    unittest.main()

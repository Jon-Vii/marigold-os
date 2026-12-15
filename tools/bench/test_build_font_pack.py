"""Unit tests for tools/build_font_pack.py threshold selection and validation."""

from __future__ import annotations

from pathlib import Path
import sys
import unittest

TOOLS_DIR = Path(__file__).resolve().parents[1]
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import build_font_pack as bfp  # noqa: E402


class TestBuildFontPackThresholds(unittest.TestCase):
    def test_defaults_match_builtin_literata_thresholds(self) -> None:
        self.assertEqual(bfp.DEFAULT_THRESHOLD, 128)
        self.assertEqual(bfp.ITALIC_THRESHOLD, 104)

    def test_italic_and_bold_italic_use_italic_threshold_when_not_synthetic(self) -> None:
        dummy = Path("dummy.ttf")
        self.assertEqual(
            bfp.threshold_for_source(bfp.SourceFace(bfp.STYLE_REGULAR, dummy, False), 128, 104),
            128,
        )
        self.assertEqual(
            bfp.threshold_for_source(bfp.SourceFace(bfp.STYLE_BOLD, dummy, False), 128, 104),
            128,
        )
        self.assertEqual(
            bfp.threshold_for_source(bfp.SourceFace(bfp.STYLE_ITALIC, dummy, False), 128, 104),
            104,
        )
        self.assertEqual(
            bfp.threshold_for_source(bfp.SourceFace(bfp.STYLE_BOLD_ITALIC, dummy, False), 128, 104),
            104,
        )

    def test_synthetic_upright_fallbacks_keep_upright_threshold(self) -> None:
        dummy = Path("dummy.ttf")
        self.assertEqual(
            bfp.threshold_for_source(bfp.SourceFace(bfp.STYLE_ITALIC, dummy, True), 128, 104),
            128,
        )
        self.assertEqual(
            bfp.threshold_for_source(bfp.SourceFace(bfp.STYLE_BOLD_ITALIC, dummy, True), 128, 104),
            128,
        )

    def test_cli_override_and_validation(self) -> None:
        self.assertEqual(bfp.checked_threshold(0, "--threshold"), 0)
        self.assertEqual(bfp.checked_threshold(255, "--italic-threshold"), 255)
        with self.assertRaises(ValueError):
            bfp.checked_threshold(-1, "--italic-threshold")
        with self.assertRaises(ValueError):
            bfp.checked_threshold(256, "--threshold")


if __name__ == "__main__":
    unittest.main()

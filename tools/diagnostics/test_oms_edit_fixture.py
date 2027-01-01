"""Validator unit tests (NOT a substitute for the native OMS smoke test)."""
from pathlib import Path
import unittest
from unittest.mock import patch
import oms_edit_fixture as fixture

class TestFixtureValidation(unittest.TestCase):
    def test_incomplete_scope_or_old_output_cannot_pass(self):
        for wrong in ["[LSP php: PHP single-file syntax]", "[LSP x.php: unavailable]",
                      "[LSP x.php: 0 new, 0 cleared]\n[LSP diagnostics unavailable: timeout]",
                      "[LSP x.php: 1 new, 0 cleared]\n[LSP x.php: 0 new, 1 cleared]"]:
            with self.assertRaises(RuntimeError):
                fixture.tool_output_counts(wrong,"x.php")
        self.assertEqual((0,1),fixture.tool_output_counts(
            "[LSP php: PHP single-file syntax]\n[LSP x.php: 0 new, 1 cleared]", "x.php"))

    def test_reject_partial_or_wrong_position_repair(self):
        created="[LSP x.php: 0 new, 0 cleared]"
        broken="[LSP x.php: 2 new, 0 cleared]\n  x.php:2:4-2:5 error: syntax"
        with patch.object(fixture,"run_scripted",return_value=(created,"read",broken,"[LSP x.php: 0 new, 1 cleared]")):
            with self.assertRaises(RuntimeError):
                fixture.run_case(Path("oms"),"x.php","a","b",expected_location=(2,4))
        with patch.object(fixture,"run_scripted",return_value=(created,"read",broken,"[LSP x.php: 0 new, 2 cleared]")):
            with self.assertRaises(RuntimeError):
                fixture.run_case(Path("oms"),"x.php","a","b",expected_location=(2,5))
            self.assertEqual(2,fixture.run_case(Path("oms"),"x.php","a","b",expected_location=(2,4)))

    def test_source_paths_are_relative(self):
        for absolute in ["/outside","../outside", ""]:
            with self.assertRaises(ValueError):
                fixture._under(Path("/temp"),absolute)

if __name__=="__main__":
    unittest.main()

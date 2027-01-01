"""Regression coverage for neutral review evidence."""
import unittest


class BlindPriorVerdictsTest(unittest.TestCase):
    def test_unresolved_findings_omit_repair_history(self):
        from pathlib import Path
        source = (Path(__file__).resolve().parents[2] / "crates/augmentagent-cli/src/autoship_review.rs").read_text()
        self.assertNotIn('"unresolved_findings": unresolved', source)


if __name__ == "__main__":
    unittest.main()

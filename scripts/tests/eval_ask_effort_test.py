"""#3408 — the ask effort eval runner: grading, the public-repo guard, the
quota guards and the --effort flag it passes. Uses a fake `augmentagent`."""
import importlib.util
import json
import pathlib
import stat
import subprocess
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
SCRIPT = HERE.parent / "eval_ask_effort.py"
spec = importlib.util.spec_from_file_location("eval_ask_effort", SCRIPT)
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)

FAKE = """#!/usr/bin/env python3
import json, os, sys
question = sys.stdin.read()
with open(os.environ["FAKE_LOG"], "a") as log:
    log.write(json.dumps({"args": sys.argv[1:], "question": question}) + "\\n")
if os.environ.get("FAKE_QUOTA"):
    print("You've hit your session limit · resets 9:30am (America/New_York)")
    sys.exit(0)
if "harbor" in question.lower():
    print("The Harbor cutover is on June 9.")
else:
    print("I could not find that.")
"""

CASES = {
    "cases": [
        {"id": "c1", "question": "When is the Harbor cutover?", "expected_facts": ["June 9"]},
        {"id": "c2", "question": "Who owns Bluefin?", "expected_facts": ["Cy Dale"],
         "accepted_paraphrases": {"Cy Dale": ["Cy"]}},
        {"id": "c3", "question": "Harbor again?", "expected_facts": ["June 9"], "must_not": ["Harbor cutover"]},
    ]
}


class EvalAskEffortTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.tmp.name)
        self.bin = self.root / "augmentagent"
        self.bin.write_text(FAKE)
        self.bin.chmod(self.bin.stat().st_mode | stat.S_IEXEC)
        self.log = self.root / "log.jsonl"
        self.cases = self.root / "private" / "cases.json"
        self.cases.parent.mkdir()
        self.cases.write_text(json.dumps(CASES))
        self.cooldowns = self.root / "cooldowns.json"
        self.repo = self.root / "repo"
        self.repo.mkdir()

    def tearDown(self):
        self.tmp.cleanup()

    def run_cli(self, *extra, env=None):
        import os
        environment = dict(os.environ, FAKE_LOG=str(self.log), **(env or {}))
        return subprocess.run(
            [sys.executable, str(SCRIPT), "--cases", str(self.cases), "--bin", str(self.bin),
             "--wiki-dir", str(self.root / "wiki"), "--cooldowns", str(self.cooldowns),
             "--repo-root", str(self.repo), *extra],
            capture_output=True, text=True, env=environment)

    def calls(self):
        return [json.loads(line) for line in self.log.read_text().splitlines()]

    def test_grading_counts_facts_paraphrases_and_forbidden_text(self):
        case = {"expected_facts": ["Cy Dale"], "accepted_paraphrases": {"Cy Dale": ["Cy"]}}
        self.assertTrue(runner.grade(case, "It is cy, the designer."))
        self.assertFalse(runner.grade(case, "Nobody knows."))
        self.assertFalse(runner.grade({"expected_facts": ["June 9"], "must_not": ["July"]}, "June 9 or July"))

    def test_a_run_asks_each_case_at_each_level_on_stdin_and_reports_per_level(self):
        out = self.run_cli("--levels", "default,medium")
        self.assertEqual(out.returncode, 0, out.stderr)
        calls = self.calls()
        self.assertEqual(len(calls), 6)
        # Questions go on stdin, never in argv.
        self.assertTrue(all(c["question"] and "--stdin" in c["args"] for c in calls))
        self.assertTrue(all(c["question"] not in " ".join(c["args"]) for c in calls))
        default = [c for c in calls[:3]]
        medium = [c for c in calls[3:]]
        self.assertTrue(all("--effort" not in c["args"] for c in default))
        self.assertTrue(all(c["args"][c["args"].index("--effort") + 1] == "medium" for c in medium))
        self.assertIn("default: 1/3 passed", out.stdout)
        self.assertIn("medium: 1/3 passed", out.stdout)
        self.assertIn("c1 PASS", out.stdout)
        self.assertIn("c3 FAIL", out.stdout)

    def test_a_db_is_passed_through_when_given(self):
        out = self.run_cli("--levels", "default", "--db", str(self.root / "scratch.db"))
        self.assertEqual(out.returncode, 0, out.stderr)
        args = self.calls()[0]["args"]
        self.assertEqual(args[args.index("--db") + 1], str(self.root / "scratch.db"))
        self.assertLess(args.index("--db"), args.index("wiki"))

    def test_cases_inside_the_public_checkout_are_refused(self):
        inside = self.repo / "eval" / "cases.json"
        inside.parent.mkdir()
        inside.write_text(json.dumps(CASES))
        self.cases = inside
        out = self.run_cli()
        self.assertNotEqual(out.returncode, 0)
        self.assertIn("could be committed", out.stderr)
        self.assertFalse(self.log.exists())

    def test_cases_in_an_ignored_folder_of_the_checkout_are_allowed(self):
        # The private wiki is a separate repo nested in the checkout and
        # ignored by it; the public repo can never commit a file there.
        subprocess.run(["git", "init", "-q", str(self.repo)], check=True)
        (self.repo / ".gitignore").write_text("wiki/*\n")
        inside = self.repo / "wiki" / "evals" / "cases.json"
        inside.parent.mkdir(parents=True)
        inside.write_text(json.dumps(CASES))
        self.cases = inside
        out = self.run_cli("--levels", "default")
        self.assertEqual(out.returncode, 0, out.stderr)

    def test_cases_the_checkout_could_commit_are_still_refused(self):
        subprocess.run(["git", "init", "-q", str(self.repo)], check=True)
        (self.repo / ".gitignore").write_text("wiki/*\n")
        inside = self.repo / "eval" / "cases.json"
        inside.parent.mkdir(parents=True)
        inside.write_text(json.dumps(CASES))
        self.cases = inside
        out = self.run_cli()
        self.assertNotEqual(out.returncode, 0)
        self.assertIn("could be committed", out.stderr)
        self.assertFalse(self.log.exists())

    def test_an_active_claude_latch_stops_before_any_run(self):
        self.cooldowns.write_text(json.dumps({"claude": {"until": "2999-01-01T00:00:00Z", "reason": "quota"}}))
        out = self.run_cli()
        self.assertNotEqual(out.returncode, 0)
        self.assertIn("Claude is latched", out.stderr)
        self.assertFalse(self.log.exists())

    def test_a_latch_written_with_rust_nanoseconds_still_blocks(self):
        self.cooldowns.write_text(json.dumps({"claude": {"until": "2999-11-29T05:23:53.903378701Z", "reason": "quota"}}))
        out = self.run_cli()
        self.assertNotEqual(out.returncode, 0)
        self.assertIn("Claude is latched until 2999-11-29T05:23:53.903378+00:00", out.stderr)

    def test_an_expired_latch_or_another_provider_does_not_block(self):
        self.cooldowns.write_text(json.dumps({
            "claude": {"until": "2000-01-01T00:00:00Z", "reason": "old"},
            "cerebras": {"until": "2999-01-01T00:00:00Z", "reason": "billing"},
        }))
        self.assertEqual(self.run_cli("--levels", "default").returncode, 0)

    def test_more_runs_than_the_cap_are_refused(self):
        out = self.run_cli("--levels", "default,high,medium,low", "--max-runs", "11")
        self.assertNotEqual(out.returncode, 0)
        self.assertIn("12 runs exceed --max-runs 11", out.stderr)
        self.assertFalse(self.log.exists())

    def test_a_quota_refusal_stops_the_run(self):
        out = self.run_cli("--levels", "default,medium", env={"FAKE_QUOTA": "1"})
        self.assertNotEqual(out.returncode, 0)
        self.assertIn("quota refusal", out.stderr)
        self.assertEqual(len(self.calls()), 1)

    def test_unknown_levels_are_refused(self):
        out = self.run_cli("--levels", "default,extreme")
        self.assertNotEqual(out.returncode, 0)
        self.assertIn("extreme", out.stderr)


if __name__ == "__main__":
    unittest.main()

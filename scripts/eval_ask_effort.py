#!/usr/bin/env python3
"""#3408 — ask-quality eval across Claude CLI effort levels.

Runs each owner-graded case through `augmentagent wiki ask --stdin` at each
effort level (`default` passes no flag, which is what every daemon turn
uses), grades the answer by string match, and prints a pass rate and p50/p90
latency per level, plus each case's PASS/FAIL for the owner to confirm.

The cases are the owner's real questions, so they never live in this public
repository: `--cases` (and `--out`) must be a path the checkout cannot
commit, outside it or git-ignored by it, such as the private wiki repo's
`wiki/evals/ask-effort.json`. See
`eval/wiki-ask-effort.example.json` for the schema with a synthetic case.

Guards, because every run spends the owner's Claude subscription:
- refuses to start while Claude is latched in the reasoner cooldown file;
- refuses more than `--max-runs` runs (cases x levels; default 80);
- stops at the first quota refusal.

Case schema: {"cases": [{"id", "question", "expected_facts": [..],
"accepted_paraphrases": {fact: [alternatives]}, "must_not": [..]}]}.
A case passes when every expected fact (or one of its paraphrases) appears
in the answer, case-insensitively, and no `must_not` text does.
"""
import argparse
import datetime as dt
import json
import pathlib
import re
import subprocess
import sys
import time

LEVELS = ("default", "low", "medium", "high", "xhigh", "max")
QUOTA_MARKERS = ("hit your session limit", "hit your weekly limit", "out of usage credits")


def grade(case, answer):
    text = answer.lower()
    paraphrases = case.get("accepted_paraphrases", {})
    for fact in case.get("expected_facts", []):
        options = [fact, *paraphrases.get(fact, [])]
        if not any(option.lower() in text for option in options):
            return False
    return not any(bad.lower() in text for bad in case.get("must_not", []))


def percentile(samples, percent):
    if not samples:
        return None
    ordered = sorted(samples)
    rank = max(1, -(-len(ordered) * percent // 100))
    return ordered[rank - 1]


def claude_latched(cooldowns):
    try:
        entries = json.loads(pathlib.Path(cooldowns).read_text())
    except (OSError, ValueError):
        return None
    entry = entries.get("claude") if isinstance(entries, dict) else None
    if not entry or "until" not in entry:
        return None
    until = dt.datetime.fromisoformat(_trim(entry["until"]))
    return until if until > dt.datetime.now(dt.timezone.utc) else None


def _trim(stamp):
    # Rust writes nanoseconds; Python parses at most microseconds.
    stamp = stamp.replace("Z", "+00:00")
    match = re.fullmatch(r"(.*?\.)(\d+)(.*)", stamp)
    if match:
        head, digits, zone = match.groups()
        stamp = f"{head}{digits[:6]}{zone}"
    return stamp


def committable(repo, path):
    """Whether the checkout at `repo` could commit `path`: inside it and not
    git-ignored. Without git (or outside a work tree) anything inside counts."""
    if not path.is_relative_to(repo):
        return False
    ignored = subprocess.run(["git", "-C", str(repo), "check-ignore", "-q", str(path)],
                             capture_output=True)
    return ignored.returncode != 0


def fail(message):
    print(message, file=sys.stderr)
    sys.exit(2)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--cases", required=True, help="case file, outside this repository")
    parser.add_argument("--levels", default="default,high,medium,low")
    parser.add_argument("--bin", default=str(pathlib.Path.home() / "AugmentAgent/target/release/augmentagent"))
    parser.add_argument("--wiki-dir", default=str(pathlib.Path.home() / "AugmentAgent/wiki"))
    parser.add_argument("--cooldowns",
                        default=str(pathlib.Path.home() / ".local/state/augmentagent/reasoner-cooldowns.json"))
    parser.add_argument("--db", help="sqlite db for the asks (default: the CLI's own)")
    parser.add_argument("--max-runs", type=int, default=80)
    parser.add_argument("--repo-root", default=str(pathlib.Path(__file__).resolve().parent.parent))
    parser.add_argument("--out", help="optional JSON results file, outside this repository")
    args = parser.parse_args(argv)

    repo = pathlib.Path(args.repo_root).resolve()
    for label, path in (("--cases", args.cases), ("--out", args.out)):
        if path and committable(repo, pathlib.Path(path).resolve()):
            fail(f"{label} could be committed to the public repository ({repo}); keep the owner's "
                 "questions outside it or in a git-ignored folder such as wiki/")

    levels = [level.strip() for level in args.levels.split(",") if level.strip()]
    unknown = [level for level in levels if level not in LEVELS]
    if unknown:
        fail(f"unknown effort level(s): {', '.join(unknown)}; use {', '.join(LEVELS)}")

    cases = json.loads(pathlib.Path(args.cases).read_text())["cases"]
    total = len(cases) * len(levels)
    if total > args.max_runs:
        fail(f"{total} runs exceed --max-runs {args.max_runs}")
    latched = claude_latched(args.cooldowns)
    if latched:
        fail(f"Claude is latched until {latched.isoformat()}; not starting")

    results = {}
    for level in levels:
        rows = []
        for case in cases:
            command = [args.bin, *(["--db", args.db] if args.db else []),
                       "--wiki-dir", args.wiki_dir, "wiki", "ask", "--stdin"]
            if level != "default":
                command += ["--effort", level]
            started = time.monotonic()
            done = subprocess.run(command, input=case["question"], capture_output=True, text=True)
            seconds = time.monotonic() - started
            answer = done.stdout.strip()
            if any(marker in (answer + done.stderr).lower() for marker in QUOTA_MARKERS):
                fail(f"quota refusal at level {level}, case {case['id']}; stopping")
            passed = done.returncode == 0 and grade(case, answer)
            rows.append({"id": case["id"], "passed": passed, "seconds": round(seconds, 2),
                         "exit": done.returncode})
        results[level] = rows

    for level, rows in results.items():
        passed = sum(row["passed"] for row in rows)
        times = [row["seconds"] for row in rows]
        print(f"{level}: {passed}/{len(rows)} passed; latency p50 {percentile(times, 50)} s, "
              f"p90 {percentile(times, 90)} s")
        for row in rows:
            print(f"  {row['id']} {'PASS' if row['passed'] else 'FAIL'} {row['seconds']} s")
    if args.out:
        pathlib.Path(args.out).write_text(json.dumps(results, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())

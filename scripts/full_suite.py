#!/usr/bin/env python3
"""Run every test suite in the repository and list what failed (#2986).

Used by .github/workflows/full-suite.yml on macOS and Linux. Every suite runs
even when an earlier one fails. Logs and summary.md go to --out, and the
summary is rewritten after each suite so a timeout still leaves one behind.
"""
import argparse
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
FAILED = re.compile(r'^(?:test (?P<rust>.+?) \.\.\. FAILED|(?:FAIL|ERROR): (?P<python>\S+ \(.+\)))\s*$', re.M)


def suites():
    shell = sorted((ROOT / 'scripts/tests').glob('*.test.sh'))
    return [
        ('cargo', ['cargo', 'test', '--workspace', '--locked', '--no-fail-fast']),
        ('python', [sys.executable, '-m', 'unittest', 'discover', '-s', 'scripts/tests', '-p', '*_test.py']),
    ] + [('shell-' + path.name, ['bash', str(path)]) for path in shell]


def failures(text):
    """Names of the failed tests in a cargo or unittest log, in log order."""
    return list(dict.fromkeys(m['rust'] or m['python'] for m in FAILED.finditer(text)))


def run(todo, out):
    out.mkdir(parents=True, exist_ok=True)
    lines, red = [f'# Full suite on {sys.platform}', ''], 0
    for name, command in todo:
        print('::group::' + name, flush=True)
        log = out / (name + '.log')
        with log.open('w') as stream:
            try:
                code = subprocess.run(command, cwd=ROOT, stdin=subprocess.DEVNULL, stdout=stream,
                                      stderr=subprocess.STDOUT).returncode
                why = f'exit {code}'
            except OSError:
                code, why = 1, 'could not start'
        text = log.read_text(errors='replace')
        print(text[-20000:], flush=True)
        print('::endgroup::', flush=True)
        lines.append(f'- {name}: ' + ('passed' if code == 0 else f'failed ({why})'))
        if code:
            red = 1
            lines += ['  - ' + test for test in failures(text)]
        (out / 'summary.md').write_text('\n'.join(lines) + '\n')
    print((out / 'summary.md').read_text(), flush=True)
    return red


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--out', type=Path, required=True)
    sys.exit(run(suites(), parser.parse_args().out))

#!/usr/bin/env python3
"""Run every test suite in the repository and list what failed (#2986).

Used by .github/workflows/full-suite.yml on macOS and Linux. Every suite runs
even when an earlier one fails or hangs. Logs and summary.md go to --out, and
the summary is rewritten after each suite so a timeout still leaves one behind.
The Rust suite takes most of the time, so it runs last.
"""
import argparse
import os
import re
import signal
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
FAILED = re.compile(r'^(?:test (?P<rust>.+?) \.\.\. FAILED|(?:FAIL|ERROR): (?P<python>\S+ \(.+\)))\s*$', re.M)


# Longest a suite may take; any other suite gets OTHER_SECS.
LIMIT_SECS = {'python': 15 * 60, 'cargo': 80 * 60}
OTHER_SECS = 5 * 60


def suites():
    shell = sorted((ROOT / 'scripts/tests').glob('*.test.sh'))
    return [
        ('python', [sys.executable, '-m', 'unittest', 'discover', '-s', 'scripts/tests', '-p', '*_test.py']),
    ] + [('shell-' + path.name, ['bash', str(path)]) for path in shell] + [
        ('cargo', ['cargo', 'test', '--workspace', '--locked', '--no-fail-fast']),
    ]


def environment():
    """The environment for the suites.

    macOS temporary paths go through a symlink (/var, /tmp). The product opens
    its databases and checks its directories without following links, so tests
    that put them in such a path fail for a reason no installation has.
    """
    env = dict(os.environ)
    if sys.platform == 'darwin':
        env['TMPDIR'] = os.path.realpath(tempfile.mkdtemp(prefix='suite-', dir='/tmp'))
    return env


def call(command, stream, env, limit):
    """`(exit code, reason)`. A suite over its limit is killed with its children."""
    child = subprocess.Popen(command, cwd=ROOT, env=env, stdin=subprocess.DEVNULL, stdout=stream,
                             stderr=subprocess.STDOUT, start_new_session=True)
    try:
        code = child.wait(timeout=limit)
        return code, f'exit {code}'
    except subprocess.TimeoutExpired:
        os.killpg(child.pid, signal.SIGKILL)
        child.wait()
        return 1, f'stopped after {limit} s'


def failures(text):
    """Names of the failed tests in a cargo or unittest log, in log order."""
    return list(dict.fromkeys(m['rust'] or m['python'] for m in FAILED.finditer(text)))


def run(todo, out):
    out.mkdir(parents=True, exist_ok=True)
    lines, red = [f'# Full suite on {sys.platform}', ''], 0
    env = environment()
    for name, command in todo:
        print('::group::' + name, flush=True)
        log = out / (name + '.log')
        with log.open('w') as stream:
            try:
                code, why = call(command, stream, env, LIMIT_SECS.get(name, OTHER_SECS))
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

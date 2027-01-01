"""The nightly Rust health report (#288) checks what it says it checks."""
import json
from pathlib import Path
import re
import tomllib
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[2]
SCANNER = yaml.safe_load((ROOT / '.github/workflows/autonomous-code-scanner.yml').read_text())
STEPS = [step for job in SCANNER['jobs'].values() for step in job['steps']]


def crates(command):
    return set(re.findall(r'-p (\S+)', command))


class DenyPolicyTests(unittest.TestCase):
    def setUp(self):
        self.deny = tomllib.loads((ROOT / 'deny.toml').read_text())
        self.audit = tomllib.loads((ROOT / '.cargo/audit.toml').read_text())

    def test_advisory_exceptions_are_the_audited_ones_each_with_a_reason(self):
        ignored = self.deny['advisories']['ignore']
        self.assertEqual(sorted(entry['id'] for entry in ignored), sorted(self.audit['advisories']['ignore']))
        for entry in ignored:
            self.assertGreater(len(entry['reason']), 20, entry['id'])

    def test_copyleft_is_never_allowed_for_every_crate(self):
        copyleft = {'GPL-2.0', 'GPL-3.0', 'AGPL-3.0', 'LGPL-2.1-or-later', 'LGPL-3.0', 'MPL-2.0'}
        self.assertFalse(copyleft & set(self.deny['licenses']['allow']))

    def test_every_workspace_crate_declares_a_license(self):
        for manifest in sorted((ROOT / 'crates').glob('*/Cargo.toml')):
            package = tomllib.loads(manifest.read_text())['package']
            self.assertIn('license', package, manifest)


class ScannerTests(unittest.TestCase):
    def step(self, name):
        return next(step for step in STEPS if step.get('id') == name)

    def test_format_check_covers_the_crates_ci_keeps_formatted(self):
        """Not the whole workspace: most crates were never run through rustfmt."""
        checked = self.step('fmt')['run']
        self.assertNotIn('--all', checked)
        contract = json.loads((ROOT / 'scripts/ci-contract.json').read_text())['commands']
        gated = {crate for command in contract.values() for line in command['body'].splitlines()
                 if line.startswith('cargo fmt') for crate in crates(line)}
        self.assertTrue(gated)
        self.assertLessEqual(gated, crates(checked))
        for crate in crates(checked):
            self.assertTrue((ROOT / 'crates' / crate / 'Cargo.toml').is_file(), crate)

    def test_a_check_piped_into_a_log_still_reports_its_own_failure(self):
        """`shell: bash` adds pipefail; the default shell reports tee's exit code."""
        piped = [step for step in STEPS if '| tee' in step.get('run', '')]
        self.assertTrue(piped)
        for step in piped:
            self.assertEqual(step.get('shell'), 'bash', step['run'])


if __name__ == '__main__':
    unittest.main()

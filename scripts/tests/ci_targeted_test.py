#!/usr/bin/env python3
"""scripts/ci-targeted.py: planner rules, agreement with the full-suite path
filters, cross-crate file references, and the wait verdict. No CI runs."""
import importlib.util, json, re, subprocess, unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
def load(name, path):
    spec = importlib.util.spec_from_file_location(name, ROOT / path)
    module = importlib.util.module_from_spec(spec); spec.loader.exec_module(module)
    return module
targeted = load('ci_targeted', 'scripts/ci-targeted.py')
ci = load('ci_contract_for_targeted', 'scripts/ci-contract.py')
CONTRACT = json.loads((ROOT / 'scripts/ci-contract.json').read_text())
CONTRACT_INPUTS = ['scripts/ci-contract.py', 'scripts/ci-contract.json', 'scripts/ci-contract-sync.py', 'scripts/tests/ci_contract_test.py', 'scripts/ci-pinned-tools.py', 'scripts/tests/ci_pinned_tools_test.py']
FIXTURE = {
    'core': {'dir': 'crates/core', 'deps': set()},
    'store': {'dir': 'crates/store', 'deps': {'core'}},
    'cli': {'dir': 'crates/cli', 'deps': {'store'}},
    'other': {'dir': 'crates/other', 'deps': set()},
}

class Planner(unittest.TestCase):
    def test_crate_changes_select_owner_and_transitive_dependents(self):
        plan = targeted.classify(['crates/core/src/lib.rs', 'crates/other/tests/x.rs'], FIXTURE)
        self.assertEqual(plan['mode'], 'targeted')
        self.assertEqual(plan['crates'], ['core', 'other'])
        self.assertEqual(plan['affected'], ['cli', 'core', 'other', 'store'])
        self.assertEqual(targeted.classify(['crates/cli/src/main.rs'], FIXTURE)['affected'], ['cli'])

    def test_anything_outside_crate_sources_runs_full(self):
        for path in ['Cargo.lock', 'Cargo.toml', 'crates/core/Cargo.toml', 'crates/core/build.rs',
                     'crates/core/python/convert.py', 'crates/core/tests/run.sh',
                     'crates/core/sub/build.rs', 'crates/unknown/src/lib.rs', 'crates/README.md',
                     '.github/workflows/rust.yml', 'scripts/ci-contract.json', 'docs/x.md',
                     'schema/wiki-ask.md', 'rust-toolchain.toml', '.cargo/config.toml', 'src/app.ts']:
            plan = targeted.classify(['crates/core/src/lib.rs', path], FIXTURE)
            self.assertEqual(plan['mode'], 'full', path)
        self.assertEqual(targeted.classify([], FIXTURE)['mode'], 'none')

class AgreesWithWorkflows(unittest.TestCase):
    def test_full_suites_trigger_on_exactly_the_full_mode_paths(self):
        for name in ['rust.yml', 'platform.yml']:
            paths = CONTRACT['workflows']['.github/workflows/' + name]['events']['pull_request']['paths']
            self.assertEqual([p for p in paths if p not in CONTRACT_INPUTS], targeted.FULL_SUITE_PATHS, name)
        self.assertEqual(CONTRACT['workflows'][targeted.SELF_WORKFLOW]['events'], {'pull_request': None, 'merge_group': MERGE_GROUP})

    def test_every_tracked_file_is_full_exactly_when_the_full_suites_run(self):
        crates = targeted.workspace(ROOT)
        events = CONTRACT['workflows']['.github/workflows/rust.yml']['events']
        files = subprocess.check_output(['git', 'ls-files'], cwd=ROOT, text=True).splitlines()
        files += ['crates/augmentagent-store/build.rs', 'crates/augmentagent-store/Cargo.toml', 'new-top-level-file']
        disagree = [f for f in files if (targeted.owner(f, crates) is None) != ci.applicable(events, [f])]
        self.assertEqual(disagree, [])
        # Every directory under crates/ is a workspace member, so `!crates/**`
        # never hides a change the planner would call full.
        self.assertEqual(sorted(p.name for p in (ROOT / 'crates').iterdir()),
                         sorted(Path(row['dir']).name for row in crates.values()))

    def test_cross_crate_file_references_are_covered_by_dependents(self):
        # A crate that embeds, includes or reads another crate's files must be
        # one of its dependents, or a change there would not re-run the reader.
        # Deliberately broader patterns than the planner's FILE_REFERENCE.
        crates = targeted.workspace(ROOT)
        by_dir = {row['dir']: name for name, row in crates.items()}
        relative = re.compile(r'"((?:\.\./)+[^"]*)"')
        named = re.compile(r'augmentagent-[a-z0-9-]+')
        missing, scanners = set(), set()
        for reader, row in crates.items():
            for source in (ROOT / row['dir']).rglob('*.rs'):
                text = source.read_text(errors='replace')
                if re.search(r'"crates"', text):
                    scanners.add(reader)
                targets = set()
                for literal in relative.findall(text):
                    target = (source.parent / literal).resolve()
                    if target.is_relative_to(ROOT / 'crates'):
                        targets.add('/'.join(target.relative_to(ROOT).parts[:2]))
                for literal in re.findall(r'"crates/(augmentagent-[a-z0-9-]+)', text):
                    targets.add('crates/' + literal)
                for target_dir in targets:
                    owner = by_dir.get(target_dir)
                    if owner and owner != reader and reader not in targeted.dependents(crates, {owner}):
                        missing.add(reader + ' reads ' + owner)
        self.assertEqual(sorted(missing), [])
        # Any crate whose sources name the crates/ directory itself walks the
        # workspace and must be a declared scanner (re-run on every change).
        self.assertEqual(sorted(scanners - targeted.WORKSPACE_SCANNERS), [])
        for scanner in targeted.WORKSPACE_SCANNERS:
            self.assertIn(scanner, targeted.dependents(crates, {'augmentagent-store'}))

class Wait(unittest.TestCase):
    def expected(self, changed):
        return targeted.expected_jobs(CONTRACT, changed, ci)

    def test_expected_jobs_follow_path_filters_and_skip_macos_and_self(self):
        crate_only = self.expected(['crates/augmentagent-store/src/lib.rs'])
        self.assertNotIn('.github/workflows/rust.yml', crate_only)
        self.assertNotIn('.github/workflows/platform.yml', crate_only)
        self.assertNotIn(targeted.SELF_WORKFLOW, crate_only)
        self.assertIn('privacy', crate_only['.github/workflows/privacy.yml'])
        full = self.expected(['scripts/check-for-updates.sh'])
        self.assertTrue({'channels (ubuntu-latest)', 'channels-bridges (ubuntu-latest)', 'phone', 'agents', 'cli', 'legacy-python', 'pdf'} <= full['.github/workflows/rust.yml'])
        self.assertEqual(full['.github/workflows/platform.yml'], {'platform (ubuntu-latest)', 'platform-surfaces (ubuntu-latest)', 'platform-host (ubuntu-latest)'})
        for names in full.values():
            self.assertFalse(any('macos' in n for n in names), names)
        self.assertNotIn('.github/workflows/macos.yml', full)

    def test_full_mode_always_requires_the_full_suites(self):
        plan = {'mode': 'full', 'changed': ['crates/not-a-member/src/lib.rs']}
        required = targeted.required_jobs([CONTRACT], plan, ci)
        self.assertIn('phone', required['.github/workflows/rust.yml'])
        self.assertEqual(required['.github/workflows/platform.yml'], {'platform (ubuntu-latest)', 'platform-surfaces (ubuntu-latest)', 'platform-host (ubuntu-latest)'})
        targeted_plan = {'mode': 'targeted', 'changed': ['crates/augmentagent-store/src/lib.rs']}
        self.assertNotIn('.github/workflows/rust.yml', targeted.required_jobs([CONTRACT], targeted_plan, ci))

    def test_base_contract_checks_cannot_be_dropped_by_the_head(self):
        head = json.loads(json.dumps(CONTRACT))
        del head['workflows']['.github/workflows/privacy.yml']
        plan = {'mode': 'targeted', 'changed': ['crates/augmentagent-store/src/lib.rs']}
        self.assertNotIn('.github/workflows/privacy.yml', targeted.required_jobs([head], plan, ci))
        self.assertIn('.github/workflows/privacy.yml', targeted.required_jobs([head, CONTRACT], plan, ci))

    def test_a_workflow_the_pr_deletes_is_not_awaited(self):
        # A workflow file the PR deletes can never run, so waiting on it
        # would fail every PR that retires a workflow. Only that workflow is
        # dropped: the base contract still binds every other one.
        head = json.loads(json.dumps(CONTRACT))
        del head['workflows']['.github/workflows/privacy.yml']
        plan = {'mode': 'targeted', 'changed': ['.github/workflows/privacy.yml']}
        gone = {'.github/workflows/privacy.yml'}
        required = targeted.required_jobs([head, CONTRACT], plan, ci, deleted=gone)
        self.assertNotIn('.github/workflows/privacy.yml', required)
        self.assertIn('.github/workflows/privacy.yml', targeted.required_jobs([head, CONTRACT], plan, ci))

    def test_deleted_workflows_are_only_workflow_files_missing_from_the_head(self):
        changed = ['.github/workflows/retired.yml', '.github/workflows/privacy.yml', 'scripts/retired.py']
        self.assertEqual(targeted.deleted_workflows(changed, ROOT), {'.github/workflows/retired.yml'})

    def test_empty_diff_requires_only_unfiltered_workflows(self):
        required = targeted.required_jobs([CONTRACT], {'mode': 'none', 'changed': []}, ci)
        self.assertIn('.github/workflows/privacy.yml', required)
        self.assertNotIn('.github/workflows/rust.yml', required)
        self.assertNotIn('.github/workflows/apple-notes.yml', required)

    def test_cli_binary_tests_run_in_parallel_under_nextest_like_the_suites(self):
        # Each nextest test is its own process, so tests that touch process
        # state (env, cwd) no longer need --test-threads=1.
        commands = targeted.test_commands(['augmentagent-cli', 'augmentagent-store'])
        self.assertEqual(commands[0][-2:], ['-p', 'augmentagent-store'])
        self.assertIn(['cargo', 'nextest', 'run', '--locked', '--no-fail-fast', '-p', 'augmentagent-cli', '--bin', 'augmentagent'], commands)
        self.assertFalse(any('--test-threads=1' in c for c in commands))
        self.assertIn(['--test', '*'], [c[-2:] for c in commands])
        self.assertEqual(targeted.test_commands([]), [])

    def test_nextest_never_lists_a_harness_free_binary(self):
        # nextest lists tests by running each selected binary with
        # `--list --format terse`. A `harness = false` binary (autoship_case,
        # autoship_sync_log_rotation) just runs its main() and prints its
        # observation, so nextest fails to parse the list and the whole run
        # errors (#3561 broke targeted this way). Select the CLI's test
        # binaries by name, the same ones rust.yml's cli job runs.
        import tomllib
        manifest = tomllib.loads((ROOT / 'crates/augmentagent-cli/Cargo.toml').read_text())
        harness_free = {b['name'] for b in manifest.get('bin', []) if b.get('harness', True) is False}
        self.assertIn('autoship_case', harness_free)
        every_bin = {b['name'] for b in manifest.get('bin', [])}
        for command in targeted.test_commands(['augmentagent-cli']):
            if command[1] != 'nextest':
                continue
            self.assertNotIn('--bins', command, command)
            selected = {command[i + 1] for i, a in enumerate(command) if a == '--bin'}
            self.assertTrue(selected, command)
            self.assertEqual(selected & harness_free, set(), command)
            self.assertLessEqual(selected, every_bin, command)
        suite = CONTRACT['commands']['rust/cli/7']['body']
        self.assertIn('cargo nextest run -p augmentagent-cli --bin augmentagent ', suite)

    def test_verdict_uses_latest_attempt_and_fails_closed(self):
        expected = {'w.yml': {'a', 'b'}}
        run = lambda i, n, attempt, **extra: {'id': i, 'path': 'w.yml', 'event': 'pull_request', 'run_number': n, 'run_attempt': attempt, 'status': 'completed', 'pull_requests': [{'number': 7}], **extra}
        job = lambda name, status='completed', conclusion='success': {'name': name, 'status': status, 'conclusion': conclusion}
        check = lambda runs, jobs, pr=7: targeted.verdict(expected, targeted.latest_runs(expected, runs, pr), jobs)
        self.assertEqual(check([], {})[0], 'pending')
        self.assertEqual(check([run(1, 1, 1)], {})[0], 'pending')  # run not finished yet
        self.assertEqual(check([run(1, 1, 1)], {1: [job('a'), job('b')]}), ('pass', []))
        self.assertEqual(check([run(1, 1, 1)], {1: [job('a')]})[0], 'fail')  # finished without a required job
        self.assertEqual(check([run(1, 1, 1, status='in_progress')], {1: [job('a')]})[0], 'pending')  # job not created yet
        # Required Linux jobs done while the run's macOS jobs still run: green now.
        self.assertEqual(check([run(1, 1, 1, status='in_progress')], {1: [job('a'), job('b'), job('b (macos-latest)', 'queued', None)]}), ('pass', []))
        for conclusion in ['failure', 'cancelled', 'skipped', 'timed_out', None]:
            self.assertEqual(check([run(1, 1, 1)], {1: [job('a'), job('b', conclusion=conclusion)]})[0], 'fail', conclusion)
        # A newer attempt supersedes the earlier failure; push runs and runs for another PR never count.
        runs = [run(1, 1, 1), run(1, 1, 2), {**run(3, 9, 1), 'event': 'push'}, run(4, 10, 1, pull_requests=[{'number': 8}])]
        self.assertEqual(check(runs, {1: [job('a'), job('b')], 3: [job('a', conclusion='failure')], 4: [job('a', conclusion='failure')]}), ('pass', []))
        self.assertEqual(check([run(1, 1, 1, path='w.yml@refs/pull/7/merge')], {1: [job('a'), job('b')]}), ('pass', []))

MERGE_GROUP = {'types': ['checks_requested']}
PR_OR_GROUP_INPUTS = ('--input-base "${{ github.event.pull_request.base.sha || github.event.merge_group.base_sha }}" '
                      '--input-head "${{ github.event.pull_request.head.sha || github.event.merge_group.head_sha }}"')

class MergeQueue(unittest.TestCase):
    """The merge queue runs the required checks on a `merge_group` event: the
    group commit is main plus the queued PR(s), and there is no pull request."""

    def test_every_workflow_with_a_linux_job_runs_for_merge_groups(self):
        # GitHub ignores path filters for merge_group, so each of these runs
        # for every group; `wait` then requires the ones the diff applies to.
        # A workflow targeted can require that never ran would wedge the queue.
        with_linux, mac_only = [], []
        for path, workflow in CONTRACT['workflows'].items():
            if workflow['role'] != 'validation':
                continue
            linux = any(ci.resolve(job['runs-on'], {'matrix.' + k: v for k, v in row.items()}).startswith('ubuntu-')
                        for job in workflow['jobs'].values() for row in ci.matrices(job))
            (with_linux if linux else mac_only).append(path)
            if linux:
                self.assertEqual(workflow['events'].get('merge_group'), MERGE_GROUP, path)
            else:
                self.assertNotIn('merge_group', workflow['events'], path)
        for required in ['privacy.yml', 'security.yml', 'targeted.yml', 'rust.yml', 'platform.yml']:
            self.assertIn('.github/workflows/' + required, with_linux)
        self.assertEqual(mac_only, ['.github/workflows/macos.yml'])

    def test_sha_inputs_fall_back_to_the_merge_group(self):
        seen = 0
        for path, workflow in CONTRACT['workflows'].items():
            if workflow['role'] != 'validation':
                continue
            for line in (ROOT / path).read_text().splitlines():
                if '--input-base' in line:
                    seen += 1
                    self.assertIn(PR_OR_GROUP_INPUTS, line.replace('\\"', '"'), path)
        self.assertGreaterEqual(seen, 3)  # targeted plan + wait, no-gmail-authors

    def test_trigger_event_is_the_pull_request_or_the_merge_group(self):
        self.assertEqual(targeted.trigger_event({'GITHUB_EVENT_NAME': 'merge_group'}), 'merge_group')
        self.assertEqual(targeted.trigger_event({'GITHUB_EVENT_NAME': 'pull_request'}), 'pull_request')
        self.assertEqual(targeted.trigger_event({}), 'pull_request')
        for other in ['push', 'pull_request_target', 'workflow_dispatch']:
            with self.assertRaises(ValueError, msg=other):
                targeted.trigger_event({'GITHUB_EVENT_NAME': other})
        self.assertEqual(targeted.runs_url('https://api.github.com/repos/o/r', 'merge_group', 'abc'),
                         'https://api.github.com/repos/o/r/actions/runs?event=merge_group&per_page=100&head_sha=abc')

    def test_merge_group_waits_on_merge_group_runs_only(self):
        expected = {'w.yml': {'a'}}
        run = lambda i, event, prs: {'id': i, 'path': 'w.yml', 'event': event, 'run_number': i, 'run_attempt': 1,
                                     'status': 'completed', 'pull_requests': prs}
        runs = [run(1, 'merge_group', []), run(2, 'pull_request', [{'number': 7}]), run(3, 'push', [])]
        self.assertEqual(targeted.latest_runs(expected, runs, None, 'merge_group')['w.yml']['id'], 1)
        self.assertEqual(targeted.latest_runs(expected, runs, 7, 'pull_request')['w.yml']['id'], 2)
        self.assertEqual(targeted.latest_runs(expected, runs, 7)['w.yml']['id'], 2)  # default stays the PR
        self.assertEqual(targeted.latest_runs(expected, [run(2, 'pull_request', [])], None, 'merge_group'), {})

    def test_plan_diffs_a_merge_group_against_its_base(self):
        import tempfile
        with tempfile.TemporaryDirectory() as d:
            repo = Path(d)
            git = lambda *a: subprocess.run(['git', '-c', 'user.name=t', '-c', 'user.email=t@example.invalid', '-c', 'commit.gpgsign=false', *a],
                                            cwd=repo, check=True, capture_output=True, text=True).stdout.strip()
            def commit(path):
                (repo / path).parent.mkdir(parents=True, exist_ok=True); (repo / path).write_text(path + '\n')
                git('add', '.'); git('commit', '-qm', path); return git('rev-parse', 'HEAD')
            git('init', '-q', '-b', 'main'); base = commit('README.md')
            git('checkout', '-qb', 'pr1'); commit('crates/core/src/lib.rs')
            git('checkout', '-qb', 'pr2', 'main'); commit('docs/x.md')
            # gh-readonly-queue: main + pr1, then that group + pr2.
            git('checkout', '-q', '--detach', base); git('merge', '-q', '--no-ff', '-m', 'g1', 'pr1'); group1 = git('rev-parse', 'HEAD')
            git('merge', '-q', '--no-ff', '-m', 'g2', 'pr2'); group2 = git('rev-parse', 'HEAD')
            self.assertEqual(targeted.changed_files(repo, base, group1), ['crates/core/src/lib.rs'])
            self.assertEqual(sorted(targeted.changed_files(repo, base, group2)), ['crates/core/src/lib.rs', 'docs/x.md'])
            self.assertEqual(targeted.changed_files(repo, group1, group2), ['docs/x.md'])

if __name__ == '__main__':
    unittest.main()

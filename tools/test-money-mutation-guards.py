"""Local, synthetic guard tests; never execute cargo, Rust, or a real mutation."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().with_name("check-money-mutation.sh")
GIT = r'''#!/usr/bin/python3
import os, sys
from pathlib import Path
args = sys.argv[1:]
mode = os.environ['MODE']
if args == ['rev-parse', '--show-toplevel']:
    print(os.environ['ROOT'])
elif args == ['rev-parse', '--verify', 'HEAD']:
    print('pretend-commit')
elif args[:2] == ['symbolic-ref', '--quiet']:
    sys.exit(128 if mode == 'symbolic-error' else 0 if mode == 'attached' else 1)
elif args[:1] == ['status']:
    counter = Path(os.environ['CONTROL']) / 'status-count'
    count = int(counter.read_text()) + 1 if counter.exists() else 1
    counter.write_text(str(count))
    phase = 'pre' if count == 1 else 'post'
    if mode == phase + '-error':
        sys.exit(128)
    if mode == phase + '-dirty':
        print('?? fake')
else:
    sys.exit(99)
'''
CARGO = r'''#!/usr/bin/python3
import json, os, sys
from pathlib import Path
args = sys.argv[1:]
trace = Path(os.environ['CONTROL']) / 'calls'
with trace.open('a') as f:
    if args == ['mutants', '--version']:
        f.write('version\n')
        print('cargo-mutants 27.1.0')
    elif '--list' in args:
        f.write('list\n')
        print('src/money.rs:43:43: replace / with % in share')
    else:
        f.write('run\n')
        out = Path(args[args.index('--output') + 1])
        Path(os.environ['CONTROL'], 'run.json').write_text(json.dumps({'out': str(out), 'target': os.environ.get('CARGO_TARGET_DIR'), 'offline': os.environ.get('CARGO_NET_OFFLINE'), 'db': 'EMBRYO_DB' in os.environ or 'EMBRYO_TEST_DB' in os.environ, 'args': args}))
        (out / 'mutants.out').mkdir()
        (out / 'mutants.out' / 'caught.txt').write_text('src/money.rs:43:43: replace / with % in share\n')
'''


class Guards(unittest.TestCase):
    def run_case(self, mode='normal', location='outside', alias_root=False):
        with tempfile.TemporaryDirectory(prefix='mutation-guard-') as temp:
            area = Path(temp).resolve()
            root = area / 'checkout with space'
            root.mkdir()
            (root / 'target').mkdir()
            outside = area / 'checkout with space-evidence'
            outside.mkdir()
            alias = area / 'alias'
            alias.symlink_to(root, target_is_directory=True)
            inside_alias = area / 'inside-alias'
            inside_alias.symlink_to(root / 'target', target_is_directory=True)
            outside_alias = area / 'outside-alias'
            outside_alias.symlink_to(outside, target_is_directory=True)
            bin_dir = area / 'bin'
            bin_dir.mkdir()
            for name, source in (('git', GIT), ('cargo', CARGO)):
                path = bin_dir / name
                path.write_text(source)
                path.chmod(0o755)
            choices = {'outside': outside, 'inside': root / 'target', 'equal': root,
                       'inside-symlink': inside_alias, 'outside-symlink': outside_alias,
                       'relative-inside': 'target', 'missing': area / 'missing'}
            env = {'PATH': f'{bin_dir}:/usr/bin:/bin', 'ROOT': str(alias if alias_root else root),
                   'CONTROL': str(area), 'MODE': mode, 'TMPDIR': str(choices[location]),
                   'EMBRYO_DB': 'fictional', 'EMBRYO_TEST_DB': 'fictional'}
            result = subprocess.run(['bash', str(SCRIPT), '--disposable-checkout'], cwd=root,
                                    env=env, text=True, capture_output=True)
            calls = (area / 'calls').read_text().splitlines() if (area / 'calls').exists() else []
            details = json.loads((area / 'run.json').read_text()) if (area / 'run.json').exists() else {}
            if details:
                self.assertEqual(details['target'], str(root / 'target'))
                self.assertEqual(details['offline'], 'true')
                self.assertFalse(details['db'])
                self.assertIn('--cargo-arg=--lib', details['args'])
                self.assertEqual(details['args'][-1], 'money::tests::money_is_handed_out_in_kyat_and_the_last_piece_gets_the_rest')
            # No evidence directory may be created in the checkout; it is ignored by mock status.
            created_inside = bool(list(root.rglob('embryo-money-mutant.*')))
            return result, calls, details, created_inside, outside

    def test_failed_pre_status_refuses_before_cargo(self):
        result, calls, *_ = self.run_case('pre-error')
        self.assertEqual(result.returncode, 2)
        self.assertEqual(calls, [])
        self.assertNotIn('source clean', result.stdout)

    def test_failed_post_status_cannot_report_clean(self):
        result, calls, *_ = self.run_case('post-error')
        self.assertEqual(result.returncode, 1)
        self.assertEqual(calls, ['version', 'list', 'run'])
        self.assertNotIn('source clean', result.stdout)

    def test_symbolic_ref_error_refuses(self):
        result, calls, *_ = self.run_case('symbolic-error')
        self.assertEqual(result.returncode, 2)
        self.assertEqual(calls, [])

    def test_inside_report_paths_refuse_before_cargo(self):
        for location in ('inside', 'equal', 'inside-symlink', 'relative-inside', 'missing'):
            with self.subTest(location=location):
                result, calls, _, created_inside, _ = self.run_case(location=location, alias_root=True)
                self.assertEqual(result.returncode, 2)
                self.assertEqual(calls, [])
                self.assertFalse(created_inside)

    def test_sibling_and_external_symlink_work(self):
        for location in ('outside', 'outside-symlink'):
            with self.subTest(location=location):
                result, calls, details, created_inside, outside = self.run_case(location=location, alias_root=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(calls, ['version', 'list', 'run'])
                self.assertEqual(Path(details['out']).parent, outside)
                self.assertFalse(created_inside)
                self.assertIn('source clean', result.stdout)

    def test_previous_dirty_and_attached_guards_preserved(self):
        for mode, code, calls in (('attached', 2, []), ('pre-dirty', 2, []),
                                  ('post-dirty', 1, ['version', 'list', 'run'])):
            with self.subTest(mode=mode):
                result, actual, *_ = self.run_case(mode)
                self.assertEqual(result.returncode, code)
                self.assertEqual(actual, calls)
                self.assertNotIn('source clean', result.stdout)


if __name__ == '__main__':
    unittest.main()

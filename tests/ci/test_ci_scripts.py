"""Unit tests for scripts/ci-contract.py and scripts/coverage-floors.py (run in the CI repository gate)."""

import importlib.util
import tempfile
import textwrap
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def load(name: str):
    spec = importlib.util.spec_from_file_location(name.replace('-', '_'), ROOT / 'scripts' / f'{name}.py')
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


contract = load('ci-contract')
error_contracts = load('check-error-contracts')
floors = load('coverage-floors')

SHA = 'a' * 40
GOOD = textwrap.dedent(f'''\
    name: CI
    on:
      push:
    permissions:
      contents: read
    concurrency:
      group: ci
    jobs:
      build:
        runs-on: ubuntu-latest
        timeout-minutes: 5
        steps:
          - uses: actions/checkout@{SHA} # v7
            with:
              persist-credentials: false
      deep:
        uses: ./.github/workflows/deep.yml
      ci-gate:
        if: always()
        needs: [build]
        runs-on: ubuntu-latest
        timeout-minutes: 5
        steps:
          - run: true
    ''')


class ContractTest(unittest.TestCase):
    def repo(self, workflow: str, extra: dict[str, str] | None = None) -> Path:
        root = Path(tempfile.mkdtemp())
        (root / '.github/workflows').mkdir(parents=True)
        (root / '.github/workflows/ci.yml').write_text(workflow)
        for name, text in (extra or {}).items():
            (root / name).parent.mkdir(parents=True, exist_ok=True)
            (root / name).write_text(text)
        return root

    def test_the_repository_keeps_its_contract(self) -> None:
        self.assertEqual(contract.check(ROOT), [])

    def test_a_good_workflow_passes(self) -> None:
        self.assertEqual(contract.check(self.repo(GOOD)), [])

    def test_violations_are_reported(self) -> None:
        cases = {
            'tag pin': (GOOD.replace(f'@{SHA} # v7', '@v7'), 'not pinned'),
            'credentials': (GOOD.replace('persist-credentials: false', 'fetch-depth: 1'), 'persist-credentials'),
            'schedule': (GOOD.replace('  push:', '  schedule:\n    - cron: "0 0 * * *"'), 'scheduled'),
            'permissions': (GOOD.replace('permissions:\n  contents: read\n', ''), 'permissions'),
            'concurrency': (GOOD.replace('concurrency:\n  group: ci\n', ''), 'concurrency'),
            'timeout': (GOOD.replace('    timeout-minutes: 5\n    steps:\n      - uses', '    steps:\n      - uses', 1), 'timeout-minutes'),
            'gate needs': (GOOD.replace('needs: [build]', 'needs: []'), 'ci-gate does not need build'),
            'gate always': (GOOD.replace('    if: always()\n', ''), 'if: always()'),
            'image digest': (GOOD.replace('    runs-on: ubuntu-latest\n    timeout-minutes: 5\n    steps:\n      - uses', '    runs-on: ubuntu-latest\n    timeout-minutes: 5\n    services:\n      pg:\n        image: postgres:17\n    steps:\n      - uses', 1), 'sha256 digest'),
            'http download': (GOOD.replace('- run: true', '- run: curl -fsSL http://example.test/x'), 'plain http'),
        }
        for name, (workflow, needle) in cases.items():
            with self.subTest(name):
                problems = contract.check(self.repo(workflow))
                self.assertTrue(any(needle in problem for problem in problems), problems)

    def test_dependabot_config_fails(self) -> None:
        problems = contract.check(self.repo(GOOD, {'.github/dependabot.yml': 'version: 2\n'}))
        self.assertTrue(any('Dependabot' in problem for problem in problems), problems)


class CoverageFloorsTest(unittest.TestCase):
    def clover(self, root: Path) -> Path:
        report = root / 'clover.xml'
        report.write_text(textwrap.dedent(f'''\
            <coverage><project>
              <file name="{root}/src/A/One.php"><metrics statements="10" coveredstatements="9"/></file>
              <file name="{root}/src/A/Two.php"><metrics statements="10" coveredstatements="7"/></file>
              <file name="{root}/src/AB/Three.php"><metrics statements="10" coveredstatements="0"/></file>
            </project></coverage>
            '''))
        return report

    def test_prefixes_match_whole_path_segments(self) -> None:
        root = Path(tempfile.mkdtemp())
        measured = floors.measure(self.clover(root), ['src/A', 'src'], root)
        self.assertEqual(measured, {'src/A': (16, 20), 'src': (16, 30)})

    def test_below_raise_and_missing(self) -> None:
        _, problems = floors.check({'a': (79, 100), 'b': (90, 100), 'c': (0, 0), 'd': (81, 100)}, {'a': 80.0, 'b': 85.0, 'c': 10.0, 'd': 80.0})
        self.assertEqual(len(problems), 3)
        self.assertIn('< floor', problems[0])
        self.assertIn('raise the floor', problems[1])
        self.assertIn('no statements', problems[2])

    def test_floors_file_covers_existing_paths(self) -> None:
        import json
        document = json.loads((ROOT / 'tests/coverage-floors.json').read_text())
        self.assertEqual(document['format'], floors.FORMAT)
        for prefix in document['floors']:
            self.assertTrue((ROOT / prefix).is_dir(), prefix)


class ErrorContractsTest(unittest.TestCase):
    def copy_contract_files(self) -> Path:
        import shutil
        root = Path(tempfile.mkdtemp())
        for rel in (
            'packages/core/resources/contracts/error-codes.json',
            'packages/core/src/Errors/BrowseHubErrorCode.php',
            'packages/core/src/Infrastructure/Repositories/TaskRepository.php',
            'worker/tests/fixtures/api-error-vectors.json',
            'worker/tests/fixtures/worker-failure-codes.json',
            'worker/crates/browsehub-core/src/upload_failure.rs',
            'worker/crates/browsehub-core/src/driver/mod.rs',
            'worker/extension/background.js',
            'worker/extension/offscreen.js',
            'worker/extension/download-utils.mjs',
        ):
            src = ROOT / rel
            dst = root / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src, dst)
        return root

    def test_the_repository_error_contracts_are_aligned(self) -> None:
        self.assertEqual(error_contracts.check(ROOT), [])

    def test_reports_unsupported_php_to_rust_code_with_direction_and_name(self) -> None:
        import json
        root = self.copy_contract_files()
        catalog_path = root / 'packages/core/resources/contracts/error-codes.json'
        catalog = json.loads(catalog_path.read_text(encoding='utf-8'))
        catalog['codes'].append({
            'code': 'browsehub.invented_api_code',
            'status': 422,
            'retryable': False,
            'category': 'validation',
        })
        catalog_path.write_text(json.dumps(catalog), encoding='utf-8')
        problems = error_contracts.check(root)
        self.assertTrue(
            any('php_to_rust' in p and 'invented_api_code' in p for p in problems),
            problems,
        )

    def test_reports_unsupported_rust_to_php_code_with_direction_and_name(self) -> None:
        root = self.copy_contract_files()
        repo_path = root / 'packages/core/src/Infrastructure/Repositories/TaskRepository.php'
        text = repo_path.read_text(encoding='utf-8')
        repo_path.write_text(
            text.replace("'multipart_conflict',", "'multipart_conflict',\n        'invented_worker_code',"),
            encoding='utf-8',
        )
        problems = error_contracts.check(root)
        self.assertTrue(
            any('rust_to_php' in p and 'invented_worker_code' in p for p in problems),
            problems,
        )


if __name__ == '__main__':
    unittest.main()

#!/usr/bin/env python3
"""Bidirectional error-code contract checker for BrowseHub (no network, no DB).

    check-error-contracts.py [--root DIR]

Checks both wire directions independently and names the direction and code on mismatch:
- php_to_rust: packages/core/resources/contracts/error-codes.json,
  packages/core/src/Errors/BrowseHubErrorCode.php,
  worker/tests/fixtures/api-error-vectors.json,
  worker/crates/browsehub-core/src/upload_failure.rs
- rust_to_php: worker/tests/fixtures/worker-failure-codes.json,
  packages/core/src/Infrastructure/Repositories/TaskRepository.php (PERMANENT_ERROR_CODES),
  worker/crates/browsehub-core/src/upload_failure.rs (UploadFailure::error_code),
  worker/crates/browsehub-core/src/driver/mod.rs (DriverDownloadError::error_code),
  worker/extension/{background.js,offscreen.js,download-utils.mjs}
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PREFIX = 'browsehub.'


def _extract_php_enum_codes(text: str) -> set[str]:
    return set(re.findall(r"case\s+[A-Za-z0-9_]+\s*=\s*'browsehub\.([a-z0-9_.-]+)'", text))


def _extract_php_permanent_codes(text: str) -> set[str]:
    match = re.search(r'PERMANENT_ERROR_CODES\s*=\s*\[(.*?)\];', text, re.S)
    if not match:
        return set()
    return set(re.findall(r"'([a-z0-9_.-]+)'", match.group(1)))


def _extract_rust_known_standard_codes(text: str) -> set[str]:
    match = re.search(r'pub fn is_known_standard_code\([^)]*\)\s*->\s*bool\s*\{(.*?)\n\}', text, re.S)
    if not match:
        return set()
    return set(re.findall(r'"([a-z0-9_.-]+)"', match.group(1)))


def _extract_rust_upload_failure_codes(text: str) -> set[str]:
    match = re.search(r'pub const fn error_code\(self\)\s*->\s*Option<&\'static str>\s*\{(.*?)\n    \}', text, re.S)
    if not match:
        return set()
    return set(re.findall(r'Some\("([a-z0-9_.-]+)"\)', match.group(1)))


def _extract_rust_driver_codes(text: str) -> set[str]:
    match = re.search(r'impl DriverDownloadError\s*\{(.*?)\n\}', text, re.S)
    if not match:
        return set()
    block = re.search(r'pub fn error_code\(self\)\s*->\s*String\s*\{(.*?)\n    \}', match.group(1), re.S)
    if not block:
        return set()
    return set(re.findall(r'"([a-z0-9_.-]+)"\.to_string\(\)', block.group(1)))


def _extract_extension_error_codes(root: Path) -> set[str]:
    codes: set[str] = set()
    for rel in (
        'worker/extension/background.js',
        'worker/extension/offscreen.js',
        'worker/extension/download-utils.mjs',
    ):
        path = root / rel
        if not path.is_file():
            continue
        text = path.read_text(encoding='utf-8')
        codes.update(re.findall(r"(?:error_code|errorCode)\s*:\s*'([a-z0-9_.-]+)'", text))
        codes.update(re.findall(r"new DownloadError\('([a-z0-9_.-]+)'", text))
    return codes


def check_php_to_rust(root: Path) -> list[str]:
    problems: list[str] = []

    catalog_path = root / 'packages/core/resources/contracts/error-codes.json'
    enum_path = root / 'packages/core/src/Errors/BrowseHubErrorCode.php'
    fixture_path = root / 'worker/tests/fixtures/api-error-vectors.json'
    rust_path = root / 'worker/crates/browsehub-core/src/upload_failure.rs'

    for path in (catalog_path, enum_path, fixture_path, rust_path):
        if not path.is_file():
            problems.append(f'php_to_rust: missing file {path.relative_to(root)}')
    if problems:
        return problems

    catalog = json.loads(catalog_path.read_text(encoding='utf-8'))
    catalog_codes = {
        entry['code'][len(PREFIX):]
        for entry in catalog.get('codes', [])
        if isinstance(entry.get('code'), str) and entry['code'].startswith(PREFIX)
    }
    enum_codes = _extract_php_enum_codes(enum_path.read_text(encoding='utf-8'))
    fixture = json.loads(fixture_path.read_text(encoding='utf-8'))
    if fixture.get('direction') != 'php_to_rust':
        problems.append(f"php_to_rust: fixture direction must be 'php_to_rust', got {fixture.get('direction')!r}")
    fixture_codes = {entry['code'] for entry in fixture.get('standard_codes', []) if isinstance(entry.get('code'), str)}
    vector_codes = {
        vec['expected_code']
        for vec in fixture.get('vectors', [])
        if isinstance(vec.get('expected_code'), str)
    }
    rust_codes = _extract_rust_known_standard_codes(rust_path.read_text(encoding='utf-8'))

    for code in sorted(enum_codes - catalog_codes):
        problems.append(f'php_to_rust: {code} is in BrowseHubErrorCode.php but missing from error-codes.json')
    for code in sorted(catalog_codes - enum_codes):
        problems.append(f'php_to_rust: {code} is in error-codes.json but missing from BrowseHubErrorCode.php')
    for code in sorted(catalog_codes - fixture_codes):
        problems.append(f'php_to_rust: {code} is in error-codes.json but missing from api-error-vectors.json standard_codes')
    for code in sorted(fixture_codes - catalog_codes):
        problems.append(f'php_to_rust: {code} is in api-error-vectors.json standard_codes but missing from error-codes.json')
    for code in sorted(catalog_codes - vector_codes):
        problems.append(f'php_to_rust: {code} is missing a test vector in api-error-vectors.json')
    for code in sorted(catalog_codes - rust_codes):
        problems.append(f'php_to_rust: {code} is missing from upload_failure.rs is_known_standard_code()')
    for code in sorted(rust_codes - catalog_codes):
        problems.append(f'php_to_rust: {code} is in upload_failure.rs is_known_standard_code() but missing from error-codes.json')

    return problems


def check_rust_to_php(root: Path) -> list[str]:
    problems: list[str] = []

    fixture_path = root / 'worker/tests/fixtures/worker-failure-codes.json'
    repo_path = root / 'packages/core/src/Infrastructure/Repositories/TaskRepository.php'
    upload_failure_path = root / 'worker/crates/browsehub-core/src/upload_failure.rs'
    driver_path = root / 'worker/crates/browsehub-core/src/driver/mod.rs'

    for path in (fixture_path, repo_path, upload_failure_path, driver_path):
        if not path.is_file():
            problems.append(f'rust_to_php: missing file {path.relative_to(root)}')
    if problems:
        return problems

    fixture = json.loads(fixture_path.read_text(encoding='utf-8'))
    if fixture.get('direction') != 'rust_to_php':
        problems.append(f"rust_to_php: fixture direction must be 'rust_to_php', got {fixture.get('direction')!r}")

    contract_entries = fixture.get('codes', [])
    contract_codes = {entry['code'] for entry in contract_entries if isinstance(entry.get('code'), str)}
    contract_permanent = {
        entry['code']
        for entry in contract_entries
        if entry.get('server_policy') == 'force_permanent' and isinstance(entry.get('code'), str)
    }

    php_permanent = _extract_php_permanent_codes(repo_path.read_text(encoding='utf-8'))
    rust_upload_codes = _extract_rust_upload_failure_codes(upload_failure_path.read_text(encoding='utf-8'))
    rust_driver_codes = _extract_rust_driver_codes(driver_path.read_text(encoding='utf-8'))
    ext_codes = _extract_extension_error_codes(root)

    for code in sorted(contract_permanent - php_permanent):
        problems.append(f'rust_to_php: {code} is force_permanent in worker-failure-codes.json but missing from TaskRepository::PERMANENT_ERROR_CODES')
    for code in sorted(php_permanent - contract_permanent):
        problems.append(f'rust_to_php: {code} is in TaskRepository::PERMANENT_ERROR_CODES but not force_permanent in worker-failure-codes.json')

    for code in sorted(rust_upload_codes - contract_codes):
        problems.append(f'rust_to_php: {code} is emitted by UploadFailure::error_code() but missing from worker-failure-codes.json')
    for code in sorted(rust_driver_codes - contract_codes):
        problems.append(f'rust_to_php: {code} is emitted by DriverDownloadError::error_code() but missing from worker-failure-codes.json')
    for code in sorted(ext_codes - contract_codes):
        problems.append(f'rust_to_php: {code} is emitted by worker/extension/ but missing from worker-failure-codes.json')

    for entry in contract_entries:
        code = entry.get('code')
        if entry.get('server_policy') == 'force_permanent' and entry.get('worker_retryable') is True:
            problems.append(f'rust_to_php: {code} cannot be both worker_retryable=true and server_policy=force_permanent')

    return problems


def check(root: Path) -> list[str]:
    return [*check_php_to_rust(root), *check_rust_to_php(root)]


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--root', type=Path, default=ROOT)
    args = parser.parse_args(argv)
    problems = check(args.root)
    for problem in problems:
        print(f'error-contracts: {problem}', file=sys.stderr)
    if not problems:
        print('error-contracts: ok (php_to_rust and rust_to_php aligned)')
    return 1 if problems else 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))

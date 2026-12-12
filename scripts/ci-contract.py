#!/usr/bin/env python3
"""Repository CI contract: the rules the workflows must keep, checked without network access.

    ci-contract.py [--root DIR]

- every remote action (workflows and local composite actions) is pinned to a full commit SHA
  with a version comment, and every service/container image to a sha256 digest;
- no scheduled workflows and no Dependabot configuration (dependency updates are manual, deep
  checks start by hand);
- every workflow declares top-level permissions and concurrency;
- every actions/checkout disables credential persistence;
- every job that runs steps has timeout-minutes;
- the ci.yml `ci-gate` job needs every other job except the optional deep-checks call;
- workflows, scripts and the Makefile download over https only.
"""

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
USES = re.compile(r'^\s*(?:-\s+)?uses:\s*(\S+)(.*)$')
PINNED = re.compile(r'^[A-Za-z0-9_.-]+/[A-Za-z0-9_./-]+@[0-9a-f]{40}$')
IMAGE = re.compile(r'^\s*image:\s*(\S+)')
DIGEST = re.compile(r'@sha256:[0-9a-f]{64}$')
JOB = re.compile(r'^  ([A-Za-z0-9_-]+):\s*$')
PLAIN_HTTP = re.compile(r'http://(?!127\.0\.0\.1|localhost)')


def job_blocks(text: str) -> dict[str, str]:
    """Split the top-level `jobs:` mapping of a workflow into job id -> job text."""
    blocks: dict[str, list[str]] = {}
    current: str | None = None
    in_jobs = False
    for line in text.splitlines():
        if not line.startswith(' ') and line.strip():
            in_jobs = line.rstrip() == 'jobs:'
            current = None
            continue
        if not in_jobs:
            continue
        match = JOB.match(line)
        if match:
            current = match.group(1)
            blocks[current] = []
        elif current is not None:
            blocks[current].append(line)
    return {job: '\n'.join(lines) for job, lines in blocks.items()}


def gate_needs(block: str) -> list[str]:
    match = re.search(r'^    needs:\s*\[([^\]]*)\]', block, re.M)
    return [item.strip() for item in match.group(1).split(',')] if match else []


def check_uses(path: Path, text: str) -> list[str]:
    problems = []
    lines = text.splitlines()
    for number, line in enumerate(lines, 1):
        match = USES.match(line)
        if not match:
            continue
        target, rest = match.group(1), match.group(2)
        if target.startswith('./'):
            continue
        if not PINNED.match(target) or '#' not in rest:
            problems.append(f'{path}:{number}: {target} is not pinned to a full SHA with a version comment')
        if target.startswith('actions/checkout@'):
            window = '\n'.join(lines[number:number + 8])
            if not re.search(r'persist-credentials:\s*false', window):
                problems.append(f'{path}:{number}: actions/checkout without persist-credentials: false')
    return problems


def check_workflow(path: Path, text: str) -> list[str]:
    problems = []
    if re.search(r'^\s*schedule:', text, re.M):
        problems.append(f'{path}: scheduled triggers are not allowed; deep checks start by hand')
    if not re.search(r'^permissions:', text, re.M):
        problems.append(f'{path}: missing top-level permissions')
    if not re.search(r'^concurrency:', text, re.M):
        problems.append(f'{path}: missing top-level concurrency')
    for number, line in enumerate(text.splitlines(), 1):
        image = IMAGE.match(line)
        if image and '${{' not in image.group(1) and not DIGEST.search(image.group(1)):
            problems.append(f'{path}:{number}: image {image.group(1)} is not pinned to a sha256 digest')
    jobs = job_blocks(text)
    for job, block in jobs.items():
        calls_workflow = re.search(r'^    uses:\s*\./', block, re.M)
        if not calls_workflow and not re.search(r'^    timeout-minutes:', block, re.M):
            problems.append(f'{path}: job {job} has no timeout-minutes')
    if path.name == 'ci.yml':
        if 'ci-gate' not in jobs:
            problems.append(f'{path}: no ci-gate job')
        else:
            expected = {job for job, block in jobs.items() if job != 'ci-gate' and not re.search(r'^    uses:\s*\./', block, re.M)}
            missing = sorted(expected - set(gate_needs(jobs['ci-gate'])))
            if missing:
                problems.append(f'{path}: ci-gate does not need {", ".join(missing)}')
            if not re.search(r'^    if:\s*always\(\)', jobs['ci-gate'], re.M):
                problems.append(f'{path}: ci-gate must run with if: always()')
    return problems


def check(root: Path) -> list[str]:
    problems = []
    github = root / '.github'
    for name in ('dependabot.yml', 'dependabot.yaml'):
        if (github / name).exists():
            problems.append(f'.github/{name}: Dependabot is not used; dependency updates are manual')
    workflows = sorted((github / 'workflows').glob('*.y*ml'))
    if not workflows:
        problems.append('.github/workflows: no workflows')
    for path in workflows:
        text = path.read_text()
        relative = path.relative_to(root)
        problems += check_uses(relative, text)
        problems += check_workflow(relative, text)
    for path in sorted((github / 'actions').glob('*/action.y*ml')):
        problems += check_uses(path.relative_to(root), path.read_text())
    downloads = [*workflows, *sorted((root / 'scripts').glob('*')), root / 'Makefile', *sorted((root / 'worker/packaging').glob('*.sh'))]
    for path in downloads:
        if not path.is_file():
            continue
        for number, line in enumerate(path.read_text().splitlines(), 1):
            if PLAIN_HTTP.search(line) and re.search(r'\b(curl|wget|Invoke-WebRequest|urlopen)\b', line):
                problems.append(f'{path.relative_to(root)}:{number}: download over plain http')
    return problems


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--root', type=Path, default=ROOT)
    args = parser.parse_args(argv)
    problems = check(args.root)
    for problem in problems:
        print(f'ci-contract: {problem}', file=sys.stderr)
    if not problems:
        print('ci-contract: ok')
    return 1 if problems else 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))

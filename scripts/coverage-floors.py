#!/usr/bin/env python3
"""Statement-coverage floors per source path, read from a Clover report.

    coverage-floors.py CLOVER [--floors FILE] [--summary FILE]

tests/coverage-floors.json maps repository-relative path prefixes to the minimum share of
covered statements. Floors sit just under the value the full suite (unit + PostgreSQL) measures
on PHP 8.4 and only move up: a floor 2+ points below its measurement fails too, so a coverage
gain is locked in by the change that earns it.
"""

import argparse
import json
import sys
import xml.etree.ElementTree as ET
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FLOORS = ROOT / 'tests/coverage-floors.json'
FORMAT = 'coverage-floors/v1'
SLACK = 2.0


def relative_name(name: str, root: Path = ROOT) -> str:
    path = Path(name)
    try:
        return path.resolve().relative_to(root.resolve()).as_posix()
    except ValueError:
        return path.as_posix()


def measure(clover: Path, prefixes: list[str], root: Path = ROOT) -> dict[str, tuple[int, int]]:
    totals = {prefix: [0, 0] for prefix in prefixes}
    for node in ET.parse(clover).getroot().iter('file'):
        relative = relative_name(node.get('name', ''), root)
        metrics = node.find('metrics')
        if metrics is None:
            continue
        for prefix in prefixes:
            if relative == prefix or relative.startswith(prefix.rstrip('/') + '/'):
                totals[prefix][0] += int(metrics.get('coveredstatements', 0))
                totals[prefix][1] += int(metrics.get('statements', 0))
    return {prefix: (covered, statements) for prefix, (covered, statements) in totals.items()}


def check(measured: dict[str, tuple[int, int]], floors: dict[str, float]) -> tuple[list[str], list[str]]:
    rows: list[str] = []
    problems: list[str] = []
    for prefix, floor in floors.items():
        covered, statements = measured[prefix]
        if statements == 0:
            problems.append(f'{prefix}: no statements in the report (path moved or suite did not run)')
            continue
        percent = 100.0 * covered / statements
        status = 'ok'
        if percent < floor:
            status = 'BELOW'
            problems.append(f'{prefix}: {percent:.2f}% < floor {floor:.2f}%')
        elif percent - floor >= SLACK:
            status = 'RAISE'
            problems.append(f'{prefix}: {percent:.2f}% is {percent - floor:.2f} points over floor {floor:.2f}%; raise the floor')
        rows.append(f'| {prefix} | {covered}/{statements} | {percent:.2f}% | {floor:.2f}% | {status} |')
    return rows, problems


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('clover', type=Path)
    parser.add_argument('--floors', type=Path, default=FLOORS)
    parser.add_argument('--summary', type=Path)
    args = parser.parse_args(argv)
    document = json.loads(args.floors.read_text())
    if document.get('format') != FORMAT:
        raise SystemExit(f'coverage-floors: {args.floors} is not {FORMAT}')
    floors = {prefix: float(value) for prefix, value in document['floors'].items()}
    rows, problems = check(measure(args.clover, list(floors)), floors)
    table = '| Path | Statements | Covered | Floor | Status |\n|---|---|---|---|---|\n' + '\n'.join(rows) + '\n'
    print(table)
    if args.summary is not None:
        with args.summary.open('a') as handle:
            handle.write('### Coverage floors\n\n' + table)
    for problem in problems:
        print(f'coverage-floors: {problem}', file=sys.stderr)
    return 1 if problems else 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))

#!/usr/bin/env python3
"""Portable domain-leak and Cyrillic gate for the public browsehub repository."""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

LEAK_RE = re.compile(
    r"agelto|zakupki|anubis|techaro|within\.website|44-?fz|reg_?number|"
    r"html_card|card\.mjs|prc_desktop|varnish|(?:^|[^a-z0-9])eis(?:[^a-z0-9]|$)",
    re.IGNORECASE,
)
CYRILLIC_RE = re.compile(r"[\u0400-\u04FF]")

SCAN_PREFIXES = ("worker/", "packages/", ".github/")
SCAN_EXACT = {"README.md", "AGENTS.md"}
EXCLUDE_PREFIXES = (
    "worker/target/",
    "vendor/",
    "node_modules/",
    "packages/filament/resources/lang/ru/",
    "tests/leak-gate/",
)
EXCLUDE_EXACT = {"worker/Cargo.lock", "scripts/check-domain-leaks.py"}


def should_scan(rel_path: str) -> bool:
    norm = rel_path.replace("\\", "/")
    if norm in EXCLUDE_EXACT or any(norm.startswith(p) for p in EXCLUDE_PREFIXES):
        return False
    if "/target/" in norm or "/node_modules/" in norm or "/vendor/" in norm:
        return False
    return norm in SCAN_EXACT or any(norm.startswith(p) for p in SCAN_PREFIXES)


def scan_text(rel_path: str, text: str) -> list[str]:
    findings: list[str] = []
    check_cyrillic = rel_path.startswith("worker/")
    for lineno, line in enumerate(text.splitlines(), start=1):
        for match in LEAK_RE.finditer(line):
            findings.append(f"{rel_path}:{lineno}: domain leak '{match.group(0)}'")
        if check_cyrillic and CYRILLIC_RE.search(line):
            findings.append(f"{rel_path}:{lineno}: Cyrillic character in worker/")
    return findings


def run_self_test() -> int:
    positive = ROOT / "tests" / "leak-gate" / "positive.txt"
    if not positive.is_file():
        print(f"ERROR: missing self-test fixture {positive}", file=sys.stderr)
        return 1
    findings = scan_text("tests/leak-gate/positive.txt", positive.read_text(encoding="utf-8"))
    if len(findings) != 3:
        print(
            f"ERROR: leak-gate self-test expected 3 matches, got {len(findings)}: {findings}",
            file=sys.stderr,
        )
        return 1
    print("leak-gate self-test OK (3/3 positive matches detected)")
    return 0


def git_files() -> list[str]:
    out = subprocess.check_output(
        ["git", "-C", str(ROOT), "ls-files", "--cached", "--others", "--exclude-standard"],
        text=True,
    )
    return [line.strip() for line in out.splitlines() if line.strip()]


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--self-test", action="store_true", help="Run fixture self-test only")
    args = parser.parse_args()

    if args.self_test:
        return run_self_test()

    if run_self_test() != 0:
        return 1

    all_findings: list[str] = []
    for rel in git_files():
        if not should_scan(rel):
            continue
        full = ROOT / rel
        if not full.is_file():
            continue
        try:
            text = full.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue
        all_findings.extend(scan_text(rel, text))

    if all_findings:
        for item in all_findings:
            print(f"LEAK: {item}", file=sys.stderr)
        print(f"FAILED: {len(all_findings)} domain-leak finding(s)", file=sys.stderr)
        return 1

    print("leak-gate OK (0 domain leaks)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

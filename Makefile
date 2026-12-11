.PHONY: leak-gate env-grep rust-test rust-clippy ext-test test

leak-gate:
	python3 scripts/check-domain-leaks.py

env-grep:
	! git grep -nE 'std::env::var|env::var_os' -- 'worker/crates/*/src' ':!worker/crates/browsehub-core/src/env.rs'

rust-test:
	cd worker && cargo test --workspace

rust-clippy:
	cd worker && cargo clippy --workspace --all-targets -- -D warnings

ext-test:
	node --test worker/tests/extension-download-utils.test.mjs

test: rust-test rust-clippy ext-test leak-gate env-grep

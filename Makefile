.PHONY: leak-gate env-grep rust-test rust-clippy rust-fmt rust-deny rust-machete rust-quality ext-lint ext-test lint lint-check analyse refactor-check gate php-api error-codes config-schema php-test php-test-pg ci-contract ci-lint coverage-floors quality test

leak-gate:
	python3 scripts/check-domain-leaks.py

# Environment variables are read only through browsehub_core::env, so every key is documented
# and validated in one place; `use std::env` imports are refused too, so an aliased
# `env::var(...)` cannot slip past. The pathspec needs :(glob) and a trailing /** because a
# wildcard pathspec matches whole paths, not directory prefixes: the previous
# 'worker/crates/*/src' form matched no file at all, so the gate could never fail.
env-grep:
	! git grep -nE 'std::env::(var|vars|var_os|vars_os|set_var|remove_var)\b|use std::env\b|use std::\{[^}]*\benv\b' -- ':(glob)worker/crates/*/src/**' ':(exclude)worker/crates/browsehub-core/src/env.rs'

rust-test:
	cd worker && cargo test --workspace

rust-clippy:
	cd worker && cargo clippy --workspace --all-targets --locked -- -D warnings

rust-fmt:
	cd worker && cargo fmt --all --check

rust-deny:
	cd worker && cargo deny --locked check

rust-machete:
	cd worker && cargo machete

rust-quality: rust-fmt rust-clippy rust-deny rust-machete

ext-lint:
	@set -eu; \
	for file in $$(find worker/extension worker/tests -type f \( -name '*.js' -o -name '*.mjs' \) | sort); do \
		node --check "$$file"; \
	done
	./node_modules/.bin/eslint worker/extension worker/tests

ext-test:
	@set -eu; \
	files=$$(find worker/tests -type f -name '*.test.mjs' | sort); \
	test -n "$$files" && node --test $$files

lint:
	./bin/php85 vendor/bin/pint

lint-check:
	./bin/php85 vendor/bin/pint --test

analyse:
	./bin/php85 env DB_CONNECTION=pgsql vendor/bin/phpstan analyse --memory-limit=1G --no-progress

refactor-check:
	./bin/php85 vendor/bin/rector process --dry-run

gate:
	./bin/php85 env DB_CONNECTION=pgsql vendor/bin/packman gate

php-api:
	./bin/php85 env DB_CONNECTION=pgsql vendor/bin/packman php-api --check

error-codes:
	./bin/php85 env DB_CONNECTION=pgsql vendor/bin/packman error-codes --check

config-schema:
	./bin/php85 env DB_CONNECTION=pgsql vendor/bin/packman config-schema --check

php-test:
	./bin/php85 vendor/bin/pest --exclude-group=pg --exclude-group=docker-rig

php-test-pg:
	./bin/php85 vendor/bin/pest --group=pg

# Same contract, workflow lint and security audit as the CI repository gate.
ci-contract:
	python3 -B scripts/ci-contract.py
	python3 -B scripts/check-error-contracts.py
	python3 -B -m unittest discover -s tests/ci -p 'test_*.py'

ci-lint: ci-contract
	actionlint
	zizmor --offline --config .github/zizmor.yml .github

# Full suite with coverage (pcov) against PostgreSQL, then the per-path floors CI enforces.
coverage-floors:
	./bin/php85 vendor/bin/pest --coverage-clover build/coverage/clover.xml
	python3 -B scripts/coverage-floors.py build/coverage/clover.xml

quality:
	composer validate --no-check-publish
	composer validate --no-check-publish --working-dir=packages/core
	composer validate --no-check-publish --working-dir=packages/filament
	composer validate --no-check-publish --working-dir=packages/proxyma-bridge
	$(MAKE) lint-check
	$(MAKE) analyse
	$(MAKE) refactor-check
	$(MAKE) gate
	$(MAKE) php-api
	$(MAKE) error-codes
	$(MAKE) config-schema
	$(MAKE) leak-gate
	$(MAKE) env-grep
	$(MAKE) ext-lint
	$(MAKE) ci-contract

test: rust-test rust-quality ext-lint ext-test php-test leak-gate env-grep

.PHONY: leak-gate env-grep rust-test rust-clippy ext-test lint lint-check analyse gate php-api error-codes config-schema php-test php-test-pg quality test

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

lint:
	./bin/php84 vendor/bin/pint

lint-check:
	./bin/php84 vendor/bin/pint --test

analyse:
	./bin/php84 env DB_CONNECTION=pgsql vendor/bin/phpstan analyse --memory-limit=1G --no-progress

gate:
	./bin/php84 env DB_CONNECTION=pgsql vendor/bin/packman gate

php-api:
	./bin/php84 env DB_CONNECTION=pgsql vendor/bin/packman php-api --check

error-codes:
	./bin/php84 env DB_CONNECTION=pgsql vendor/bin/packman error-codes --check

config-schema:
	./bin/php84 env DB_CONNECTION=pgsql vendor/bin/packman config-schema --check

php-test:
	./bin/php84 vendor/bin/pest --exclude-group=pg --exclude-group=docker-rig

php-test-pg:
	./bin/php84 vendor/bin/pest --group=pg

quality:
	composer validate --no-check-publish
	composer validate --no-check-publish --working-dir=packages/core
	composer validate --no-check-publish --working-dir=packages/filament
	composer validate --no-check-publish --working-dir=packages/proxyma-bridge
	$(MAKE) lint-check
	$(MAKE) analyse
	$(MAKE) gate
	$(MAKE) php-api
	$(MAKE) error-codes
	$(MAKE) config-schema
	$(MAKE) leak-gate

test: rust-test rust-clippy ext-test php-test leak-gate env-grep

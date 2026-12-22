# BrowseHub

BrowseHub is a modular workstation browser automation and control-plane system consisting of:

- **`worker/`**: Rust workspace (`browsehub-core` library and `browsehub-worker` daemon/CLI), MV3 browser extension, and deployment packaging templates.
- **`packages/`**: Laravel / Packman control-plane packages (`axiomasoft/browsehub-core`, `axiomasoft/browsehub-filament`, `axiomasoft/browsehub-proxyma-bridge`).

## Quick Check (`browsehub-core`)

```sh
cd worker
cargo test -p browsehub-core
cargo clippy -p browsehub-core -- -D warnings
cargo check -p browsehub-core --no-default-features
cargo check -p browsehub-core --target x86_64-pc-windows-gnu
```

## Запуск `browsehub-worker` (локально / Yandex MV3)

- **Управление на стороне Laravel:** `php artisan browsehub:workstation status|bind|start-profiles|stop-profiles|release-profiles|set-driver`
- **Переменные окружения демона:** `BROWSEHUB_SYNC_URL`, `BROWSEHUB_SYNC_TOKEN`, `BROWSEHUB_TRUSTED_CA_PEM` (путь к PEM-бандлу CA), `BROWSEHUB_SESSION_BROKER_MODE` (`auto` | `broker_only` | `browser_only`)
- **Установка политики и локального `.crx`** (policy `browsehub-extension.json`, native host `org.axiomasoft.browsehub`):
  ```sh
  sudo ./worker/packaging/install-yandex-policy.sh \
    --extension-id <32-char-id> \
    --dev-unpacked \
    --crx /path/to/browsehub-extension.crx
  ```
- **Запуск демона и профилей** (не используйте `profile-open` в процессе агента):
  ```sh
  browsehub-worker daemon --driver yandex_mv3 --interval-ms 3000 --max-open-profiles 10
  browsehub-worker doctor
  browsehub-worker profile-start <profile>|--all
  browsehub-worker profiles
  browsehub-worker sessions
  ```

## Quality checks and CI

`.github/workflows/ci.yml` runs on every branch push and on `main`. It is a job graph:

| Stage | Jobs | What they check |
|---|---|---|
| Scope | `changes` | Which areas a branch touches compared with `main` (PHP, Rust); `main`, manual runs and CI changes test everything |
| Quality gates | `quality-repo` | CI contract (`scripts/ci-contract.py`), actionlint with shellcheck, zizmor, shellcheck of shell scripts, domain-leak and environment-access gates, extension syntax and tests |
| | `quality-php` | Composer validate and audit, database-free challenge and retry contracts, Pint, PHPStan (max + strict rules), Rector, Packman gates (manifest, public API, error codes, config schema) |
| | `quality-rust` | rustfmt, clippy `-D warnings` (all features, minimal core, CDP with session broker), cargo-deny, cargo-machete |
| Tests and builds | `php-tests` | Unit + PostgreSQL suites on PHP 8.5/PostgreSQL 17 (with coverage floors), 8.5/18 and 8.6/18 |
| | `rust-tests` | `cargo test` on Linux and Windows (Linux requires Chrome for the loopback CDP tests, Windows also runs clippy over its platform code) |
| | `rust-msrv`, `worker-build` | `cargo check` on the declared MSRV (1.94); release worker binaries for Linux and Windows |
| Gate | `ci-gate` | The one required check: fails on any failed, cancelled or unexpectedly skipped job |

Every action is pinned to a commit SHA and every service image to a digest; there are no
scheduled runs and no Dependabot (dependency updates are manual). Deep checks run only on
demand: `deep-checks.yml` repeats the PostgreSQL race suites and the Rust tests N times and runs
Pest mutation testing over the task, lease and profile-sync code. Start it from the Actions tab,
with `gh workflow run deep-checks.yml -f check=all -f flaky-runs=5`, or through the
`deep-checks` input of `ci.yml` for a branch whose copy is not on `main` yet.

Locally, with PHP 8.4 (`bin/php84`), a PostgreSQL test database (`PGSQL_*` variables) and the
Rust toolchain from `worker/rust-toolchain.toml`:

```sh
npm ci --ignore-scripts # pinned ESLint tooling for the MV3 extension (not packaged in .crx)
make ext-lint         # recursive node --check and ESLint over worker/extension and worker/tests
make ext-test         # auto-discovered *.test.mjs suites under worker/tests
make quality          # Composer, Pint, PHPStan, Rector, Packman gates, leak/env gates, ext-lint, CI contract
make test             # Rust tests and lint, extension lint and tests, PHP unit tests, gates
make php-test-pg      # PostgreSQL suites
make coverage-floors  # full suite with pcov, then the floors in tests/coverage-floors.json
make ci-lint          # CI contract, actionlint and zizmor (offline)
```

Coverage floors only move up: a floor two or more points below its measurement fails the job
until it is raised. Improvement proposals that are out of scope for routine changes live in
[QUALITY-PROPOSALS.md](QUALITY-PROPOSALS.md). The [implementation backlog](backlog/README.md)
tracks worker and API tasks with acceptance criteria and verification steps.

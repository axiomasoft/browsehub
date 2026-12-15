# Quality proposals

Larger changes found during the December 2026 audit that are deliberately not implemented in the
CI/polish branch, because each changes behaviour, an API or the architecture and needs an owner
decision. Fixed issues are described in the commit messages, not here.

## 1. Resolve target hosts before the SSRF check

`TaskQueueService::assertSafeOutboundUrl()` rejects `localhost`, `*.localhost` and literal
private/loopback IPs, but a hostname that resolves to a private address (or a decimal/octal IPv4
spelling such as `http://2130706433/`, which `FILTER_VALIDATE_IP` does not parse) is accepted.
The worker then fetches it from inside the workstation network.

Proposal: resolve A/AAAA records at enqueue time and reject private answers, normalise numeric
IPv4 spellings, and repeat the check in the worker right before connecting (DNS rebinding), with
redirect targets checked the same way. Needs a decision on where resolution happens and how a
resolver failure is reported.

## 2. Coverage of the Filament and Proxyma bridge packages

Measured statement coverage: `packages/filament/src` 8%, `packages/proxyma-bridge/src` 34%
(core 79%). The Filament workstation resource (pages, actions, table filters) and the bridge
registrars are almost untested; `packman.json` asks for 90%. Proposal: Livewire/Filament page
tests for the workstation resource actions (token rotation, enable/disable, binding changes) and
bridge registrar tests, raising the floors in `tests/coverage-floors.json` as they land.

## 3. Retiring an uploaded task loses its artifact reference

`TaskRepository::retireMismatchedActiveTask()` clears `artifact_*` columns and passes the fresh
row to `TaskLifecycleObserver::onFailed()`, so neither the observer nor the caller learns which
stored object to delete; the artifact stays in storage. Proposal: hand the observer the
pre-update snapshot (as `reconcileOrphanedTasks()` now does for the lease identity) or delete the
object after commit, outside the transaction (invariant I3). This changes observer-visible data,
so it needs a contract decision.

## 4. Non-PostgreSQL enqueue path

`TaskQueueService::enqueue()` keeps a check-then-insert path for non-PostgreSQL connections; it
is not exercised by any test and the package otherwise requires PostgreSQL (advisory locks,
`FOR UPDATE SKIP LOCKED`, `jsonb`). Proposal: remove it and fail fast on other drivers in the
doctor check, or cover it with a dedicated suite if another database is meant to be supported.

## 5. Mutation baseline

`deep-checks.yml` runs Pest mutation testing over `Application\Tasks`, `Application\Sync` and
`Infrastructure\Repositories` without a minimum score, because no baseline is recorded yet (a
sample over `UploadLockGuard` and `Application\Control` scored 70%). Proposal: record the first
full score, kill the surviving mutants that point at real gaps, then add `--min` to the job.

## 6. Windows coverage in local development

DPAPI, job objects and the named-pipe control channel compile only on Windows, so they are linted
and tested only by the Windows CI jobs. Proposal: a `cargo xwin`/`x86_64-pc-windows-msvc`
`cargo check` target in the Makefile so Linux developers catch Windows build breaks before
pushing.

## 7. Abandoned transitive dev dependency

`composer audit` reports `symplify/rule-doc-generator-contracts` as abandoned without a
replacement. It comes only from the dev tool `driftingly/rector-laravel`, so CI runs the audit
with `--abandoned=report` (advisories still fail). Proposal: drop the CI exception once
rector-laravel releases without the dependency, or remove rector-laravel if its Laravel rules are
not used by `rector.php`.

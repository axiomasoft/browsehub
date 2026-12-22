<?php

declare(strict_types=1);

namespace BrowseHub\Infrastructure\Repositories;

use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Configuration\LocksOptions;
use BrowseHub\Configuration\TasksOptions;
use BrowseHub\Contracts\Storage\ArtifactStorage;
use BrowseHub\Contracts\Storage\MultipartArtifactStorage;
use BrowseHub\Contracts\Tasks\TaskLeaseGate;
use BrowseHub\Contracts\Tasks\TaskLifecycleObserver;
use BrowseHub\Database\SchemaTables;
use BrowseHub\Domain\Dto\StagedArtifact;
use BrowseHub\Domain\Dto\StoredArtifact;
use BrowseHub\Domain\Dto\TaskFailureResult;
use BrowseHub\Domain\Enums\TaskStatus;
use BrowseHub\Infrastructure\Eloquent\Task;
use Closure;
use Illuminate\Database\Connection;
use Illuminate\Database\ConnectionInterface;
use Illuminate\Database\Query\Builder;
use LogicException;
use Packman\Attributes\Api;
use Throwable;

/**
 * PostgreSQL-first task queue repository enforcing lock ordering (I1), lease fencing (I2),
 * transaction timeouts without I/O (I3), and single-task transactions in batch reconciliation (I4).
 */
#[Api(since: '1.0')]
final readonly class TaskRepository
{
    // Exact complement of expireExhaustedLeases() on the same PostgreSQL clock.
    private const string LIVE_LEASE_SQL = 'lease_until >= clock_timestamp() - make_interval(secs => ?)';

    // Matches canonical boolean `true` and legacy `1` / `"true"` / `"1"` without casting arbitrary values.
    private const string DIRECT_ELIGIBLE_SQL = "(t.route_pool_key = 'direct' OR t.context_payload->'allow_direct' IN ('true'::jsonb, '1'::jsonb) OR (jsonb_typeof(t.context_payload->'allow_direct') = 'string' AND lower(btrim(t.context_payload->>'allow_direct')) IN ('true', '1')))";

    /** @var list<string> */
    private const array PERMANENT_ERROR_CODES = [
        'payload_too_large',
        'max_bytes_exceeded',
        'redirect_disallowed',
        'protect_quarantined',
        'http_404',
        'http_410',
        'lease_superseded',
        'multipart_conflict',
    ];

    public function __construct(
        private ConnectionInterface $db,
        private TasksOptions $tasksOptions,
        private LocksOptions $locksOptions,
        private ControlOutbox $outbox,
        private ?ArtifactStorage $storage = null,
        private ?MultipartArtifactStorage $multipartStorage = null,
        private ?TaskLeaseGate $leaseGate = null,
        private ?TaskLifecycleObserver $observer = null,
    ) {}

    public function findById(string $taskId): ?Task
    {
        $query = Task::on($this->connectionName());
        $query->getQuery()->useWritePdo();
        $model = $query->find($taskId);

        return $model instanceof Task ? $model : null;
    }

    /**
     * Claim the next eligible pending task using CTE `FOR UPDATE OF t SKIP LOCKED` and `TaskLeaseGate`.
     *
     * @param  list<string>  $poolKeys
     * @param  list<string>  $allowedOperations
     */
    public function claimNext(
        string $workstationId,
        string $profileName,
        array $poolKeys,
        array $allowedOperations,
        ?string $bindingNamespace,
        int $leaseSeconds,
        bool $directOnly = false,
    ): ?Task {
        if ($poolKeys === [] || $allowedOperations === []) {
            return null;
        }

        $clampedLease = max(60, min($this->tasksOptions->maxLeaseSeconds, $leaseSeconds));

        // Expire stale leases in separate single-task transactions (I1 + I4) before claiming.
        $this->expireExhaustedLeases($poolKeys, $directOnly);

        $tasksTable = $this->table('tasks');
        $retries = max(1, $this->tasksOptions->claimRetries);
        $defaultMaxAttempts = max(1, min(10, $this->tasksOptions->maxAttempts));
        /** @var list<string> $excludedIds */
        $excludedIds = [];

        for ($attempt = 0; $attempt < $retries; $attempt++) {
            $this->db->beginTransaction();
            try {
                $this->applyTimeouts();

                // SKIP LOCKED separates tasks, but two requests for the same profile
                // could both see it idle. Serialize only that profile's claim check.
                $this->db->selectOne(
                    'SELECT pg_advisory_xact_lock(hashtextextended(?, 0))',
                    ['browsehub:claim:'.strtolower($workstationId).':'.$profileName],
                    false,
                );

                $activeLease = $this->db->table($tasksTable)
                    ->where('assigned_workstation_id', $workstationId)
                    ->where('assigned_profile_name', $profileName)
                    ->where('status', TaskStatus::Leased->value)
                    ->whereRaw(self::LIVE_LEASE_SQL, [$this->tasksOptions->leaseGraceSeconds])
                    ->limit(1)
                    ->first(['id']);

                if ($activeLease !== null) {
                    $this->db->commit();

                    return null;
                }

                $candidate = $this->db->table($tasksTable.' as t')
                    ->select('t.id')
                    ->where('t.status', TaskStatus::Pending->value)
                    ->whereIn('t.route_pool_key', $poolKeys)
                    ->whereIn('t.operation_kind', $allowedOperations)
                    // Same bounds as effectiveMaxAttempts(); TaskQueueService validates the hint.
                    ->whereRaw(
                        "t.attempts < CASE WHEN t.context_payload->>'max_attempts' ~ '^[0-9]{1,2}$' THEN LEAST(?, GREATEST(1, (t.context_payload->>'max_attempts')::int)) ELSE ? END",
                        [TasksOptions::MAX_ATTEMPTS_CEILING, $defaultMaxAttempts],
                    );

                if ($excludedIds !== []) {
                    $candidate->whereNotIn('t.id', $excludedIds);
                }

                if ($directOnly) {
                    $candidate->whereRaw(self::DIRECT_ELIGIBLE_SQL);
                }

                if ($bindingNamespace !== null && $bindingNamespace !== '') {
                    $candidate->where(static function (Builder $query) use ($bindingNamespace): void {
                        $query->whereNull('t.namespace')->orWhere('t.namespace', $bindingNamespace);
                    });
                }

                $this->leaseGate?->applyClaimFilter($candidate, 't');

                $candidateSql = $candidate->toSql().' ORDER BY t.created_at, t.id LIMIT 1 FOR UPDATE OF t SKIP LOCKED';
                $bindings = [
                    ...$candidate->getBindings(),
                    $workstationId,
                    $profileName,
                    $clampedLease,
                ];

                $claimed = $this->db->selectOne(
                    "WITH candidate AS (
                        {$candidateSql}
                    )
                    UPDATE {$tasksTable} t
                    SET status = 'leased',
                        attempts = t.attempts + 1,
                        assigned_workstation_id = ?,
                        assigned_profile_name = ?,
                        lease_until = clock_timestamp() + make_interval(secs => ?),
                        last_heartbeat_at = clock_timestamp(),
                        updated_at = clock_timestamp()
                    FROM candidate
                    WHERE t.id = candidate.id
                    RETURNING t.*,
                              to_char(t.lease_until AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS lease_until_iso",
                    $bindings,
                    false,
                );

                if (! is_object($claimed)) {
                    $this->db->commit();

                    return null;
                }

                $task = $this->hydrateTask($claimed);
                if ($this->leaseGate !== null && ! $this->leaseGate->isClaimableLocked($task)) {
                    $excludedIds[] = $task->id;
                    $this->db->rollBack();

                    continue;
                }

                $this->db->commit();

                return $task;
            } catch (Throwable $exception) {
                $this->db->rollBack();

                throw $exception;
            }
        }

        return null;
    }

    /**
     * Extend active lease strictly matching `(workstation_id, profile_name, attempts)` (fencing I2).
     *
     * @return array{outcome: 'renewed'|'not_found'|'forbidden'|'lease_superseded', lease_until?: string}
     */
    public function renewLease(
        string $taskId,
        string $workstationId,
        string $profileName,
        int $leaseAttempt,
        int $leaseSeconds,
        ?int $bytesTransferred,
    ): array {
        $clampedLease = max(60, min($this->tasksOptions->maxLeaseSeconds, $leaseSeconds));
        $tasksTable = $this->table('tasks');

        $liveLease = self::LIVE_LEASE_SQL;
        $row = $this->db->selectOne(
            "UPDATE {$tasksTable}
             SET lease_until = clock_timestamp() + make_interval(secs => ?),
                 last_heartbeat_at = clock_timestamp(),
                 bytes_transferred = GREATEST(COALESCE(bytes_transferred, 0), COALESCE(?, 0)),
                 updated_at = clock_timestamp()
             WHERE id = ?
               AND status = 'leased'
               AND assigned_workstation_id = ?
               AND assigned_profile_name = ?
               AND attempts = ?
               AND {$liveLease}
             RETURNING to_char(lease_until AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS lease_until_iso",
            [$clampedLease, $bytesTransferred, $taskId, $workstationId, $profileName, $leaseAttempt, $this->tasksOptions->leaseGraceSeconds],
            false,
        );

        if (is_object($row) && isset($row->lease_until_iso) && is_string($row->lease_until_iso)) {
            return [
                'outcome' => 'renewed',
                'lease_until' => $row->lease_until_iso,
            ];
        }

        $existing = $this->findById($taskId);
        if (! $existing instanceof Task) {
            return ['outcome' => 'not_found'];
        }

        if (
            $existing->status === TaskStatus::Leased
            && $existing->attempts === $leaseAttempt
            && ($existing->assigned_workstation_id !== $workstationId || $existing->assigned_profile_name !== $profileName)
        ) {
            return ['outcome' => 'forbidden'];
        }

        return ['outcome' => 'lease_superseded'];
    }

    /**
     * Pre-check upload ownership outside transaction before streaming bytes.
     *
     * @return array{outcome: 'ok'|'not_found'|'forbidden'|'lease_superseded', task?: Task}
     */
    public function checkUploadOwnership(
        string $taskId,
        string $workstationId,
        string $profileName,
        int $leaseAttempt,
    ): array {
        $task = $this->findById($taskId);
        if (! $task instanceof Task) {
            return ['outcome' => 'not_found'];
        }

        $guard = $this->checkLeaseAccess($task, $workstationId, $profileName, $leaseAttempt, beforeUpload: true);
        if ($guard !== null) {
            return ['outcome' => $guard];
        }

        return ['outcome' => 'ok', 'task' => $task];
    }

    /**
     * Commit a staged artifact atomically under pre-lock I1, I2 fencing, upload ownership verification, and I3 timeouts.
     *
     * @return array{outcome: 'uploaded'|'not_found'|'forbidden'|'lease_superseded'|'upload_in_progress', artifact?: StoredArtifact, task?: Task}
     */
    public function markUploaded(
        string $taskId,
        string $workstationId,
        string $profileName,
        int $leaseAttempt,
        StagedArtifact $staged,
        string $transportTier,
        bool $multipart = false,
        ?string $uploadOperationId = null,
    ): array {
        $snapshot = $this->findById($taskId);
        if (! $snapshot instanceof Task) {
            return ['outcome' => 'not_found'];
        }

        return $this->runLockedTransaction(function () use (
            $snapshot,
            $taskId,
            $workstationId,
            $profileName,
            $leaseAttempt,
            $staged,
            $transportTier,
            $multipart,
            $uploadOperationId,
        ): array {
            // Invariant I1: acquire host-domain locks BEFORE locking bh_tasks.
            $this->observer?->lockBeforeTask($snapshot, $staged);

            $tasksTable = $this->table('tasks');
            $lockedRow = $this->db->selectOne("SELECT * FROM {$tasksTable} WHERE id = ? FOR UPDATE", [$taskId]);
            $lockedTask = is_object($lockedRow) ? $this->hydrateTask($lockedRow) : null;

            $guard = $this->checkLeaseAccess($lockedTask, $workstationId, $profileName, $leaseAttempt);
            if ($guard !== null || ! $lockedTask instanceof Task) {
                return ['outcome' => $guard ?? 'not_found'];
            }

            // Staging is outside the transaction. Recheck after the host and task locks.
            if ($this->leaseGate !== null && ! $this->leaseGate->isClaimableLocked($lockedTask)) {
                return ['outcome' => 'lease_superseded'];
            }

            // Lock order: host_owner < bh_tasks < bh_task_upload_locks (no FK on bh_task_upload_locks).
            if ($uploadOperationId !== null && $this->isPgsql()) {
                $locksTable = $this->table('task_upload_locks');
                $lockRow = $this->db->selectOne(
                    "SELECT operation_id, (expires_at > clock_timestamp()) AS live
                     FROM {$locksTable}
                     WHERE task_id = ?
                     FOR UPDATE",
                    [$taskId],
                    false,
                );
                if (! is_object($lockRow) || ! ((bool) ($lockRow->live ?? false))) {
                    return ['outcome' => 'lease_superseded'];
                }
                if (($lockRow->operation_id ?? null) !== $uploadOperationId) {
                    return ['outcome' => 'upload_in_progress'];
                }
            }

            $stored = $this->storage?->commitLocked($lockedTask, $staged) ?? new StoredArtifact(
                artifactRef: $staged->stagingKey,
                filename: $staged->filename,
                mime: $staged->mime,
                sizeBytes: $staged->sizeBytes,
                sha256: $staged->sha256,
                detectedExtension: $staged->detectedExtension,
                metadata: $staged->metadata,
            );

            $updated = $this->db->update(
                "UPDATE {$tasksTable}
                 SET status = 'uploaded',
                     lease_until = NULL,
                     assigned_workstation_id = NULL,
                     assigned_profile_name = NULL,
                     transport_tier = ?,
                     bytes_transferred = ?,
                     artifact_ref = ?,
                     artifact_filename = ?,
                     artifact_mime = ?,
                     artifact_size_bytes = ?,
                     artifact_sha256 = decode(?, 'hex'),
                     error_code = NULL,
                     error_detail = NULL,
                     updated_at = clock_timestamp()
                 WHERE id = ?
                   AND status = 'leased'
                   AND assigned_workstation_id = ?
                   AND assigned_profile_name = ?
                   AND attempts = ?",
                [
                    $transportTier,
                    $stored->sizeBytes,
                    $stored->artifactRef,
                    $stored->filename,
                    $stored->mime,
                    $stored->sizeBytes,
                    $stored->sha256,
                    $taskId,
                    $workstationId,
                    $profileName,
                    $leaseAttempt,
                ],
            );

            if ($updated !== 1) {
                return ['outcome' => 'lease_superseded'];
            }

            if ($multipart) {
                $receiptJson = json_encode([
                    'task_id' => $taskId,
                    'artifact_ref' => $stored->artifactRef,
                    'size_bytes' => $stored->sizeBytes,
                    'sha256' => $stored->sha256,
                    'detected_extension' => $stored->detectedExtension,
                ], JSON_THROW_ON_ERROR);

                $this->db->update(
                    "UPDATE {$tasksTable}
                     SET multipart_upload = jsonb_set(COALESCE(multipart_upload, '{}'::jsonb), '{receipt}', ?::jsonb)
                     WHERE id = ?",
                    [$receiptJson, $taskId],
                );
            }

            $fresh = $this->findById($taskId) ?? $lockedTask;
            $this->observer?->onUploaded($this->observerSnapshot($fresh, $lockedTask), $stored);

            return [
                'outcome' => 'uploaded',
                'artifact' => $stored,
                'task' => $fresh,
            ];
        });
    }

    /**
     * Record a worker failure with a strongly typed {@see TaskFailureResult}.
     * Requeues to `pending` when retryable and attempts remain, or fails terminally.
     */
    public function recordFailure(
        string $taskId,
        string $workstationId,
        string $profileName,
        int $leaseAttempt,
        string $errorCode,
        ?string $detail,
        bool $retryable,
    ): TaskFailureResult {
        $snapshot = $this->findById($taskId);
        if (! $snapshot instanceof Task) {
            return TaskFailureResult::notFound();
        }

        /** @var array{key: string, upload_id: string}|null $abortTarget */
        $abortTarget = null;

        $result = $this->runLockedTransaction(function () use (
            $snapshot,
            $taskId,
            $workstationId,
            $profileName,
            $leaseAttempt,
            $errorCode,
            $detail,
            $retryable,
            &$abortTarget,
        ): TaskFailureResult {
            // Invariant I1: pre-lock before locking bh_tasks.
            $this->observer?->lockBeforeTask($snapshot, null);

            $tasksTable = $this->table('tasks');
            $lockedRow = $this->db->selectOne("SELECT * FROM {$tasksTable} WHERE id = ? FOR UPDATE", [$taskId]);
            $lockedTask = is_object($lockedRow) ? $this->hydrateTask($lockedRow) : null;

            $guard = $this->checkLeaseAccess($lockedTask, $workstationId, $profileName, $leaseAttempt);
            if ($guard !== null || ! $lockedTask instanceof Task) {
                return match ($guard) {
                    'forbidden' => TaskFailureResult::forbidden(),
                    'lease_superseded' => TaskFailureResult::leaseSuperseded(),
                    default => TaskFailureResult::notFound(),
                };
            }

            $attempts = $lockedTask->attempts;
            $maxAttempts = $this->effectiveMaxAttempts($lockedTask);

            $canRetry = $retryable && ! in_array($errorCode, self::PERMANENT_ERROR_CODES, true);
            $nextStatus = ($canRetry && $attempts < $maxAttempts)
                ? TaskStatus::Pending
                : TaskStatus::Failed;

            $updated = $this->db->update(
                "UPDATE {$tasksTable}
                 SET status = ?,
                     lease_until = NULL,
                     assigned_workstation_id = NULL,
                     assigned_profile_name = NULL,
                     multipart_upload = NULL,
                     error_code = ?,
                     error_detail = ?,
                     updated_at = clock_timestamp()
                 WHERE id = ?
                   AND status = 'leased'
                   AND assigned_workstation_id = ?
                   AND assigned_profile_name = ?
                   AND attempts = ?",
                [$nextStatus->value, $errorCode, $detail, $taskId, $workstationId, $profileName, $leaseAttempt],
            );

            if ($updated !== 1) {
                return TaskFailureResult::leaseSuperseded();
            }

            $abortTarget = $this->extractMultipartAbortTarget($lockedTask->multipart_upload);
            $fresh = $this->findById($taskId) ?? $lockedTask;

            if ($nextStatus === TaskStatus::Failed) {
                $this->observer?->onFailed($this->observerSnapshot($fresh, $lockedTask), $errorCode, $detail);

                return TaskFailureResult::failed($attempts);
            }

            $this->outbox->workAvailable($fresh->route_pool_key);

            return TaskFailureResult::requeued($attempts);
        });

        // Best-effort S3 multipart abort strictly outside the DB transaction (I3).
        if ($abortTarget !== null && $result->outcome->isTransitioned()) {
            $this->bestEffortAbortMultipart($abortTarget['key'], $abortTarget['upload_id']);
        }

        return $result;
    }

    /**
     * Record a worker failure: requeue to `pending` when retryable and attempts remain, or fail terminally.
     * Kept for v1.x public API compatibility; prefer {@see self::recordFailure()} for typed outcomes.
     *
     * @return array{outcome: 'requeued'|'failed'|'not_found'|'forbidden'|'lease_superseded', status?: string, attempts?: int}
     */
    public function markFailed(
        string $taskId,
        string $workstationId,
        string $profileName,
        int $leaseAttempt,
        string $errorCode,
        ?string $detail,
        bool $retryable,
    ): array {
        return $this->recordFailure(
            taskId: $taskId,
            workstationId: $workstationId,
            profileName: $profileName,
            leaseAttempt: $leaseAttempt,
            errorCode: $errorCode,
            detail: $detail,
            retryable: $retryable,
        )->toArray();
    }

    /**
     * Transition an uploaded task to `consumed` inside the caller's transaction.
     */
    public function markConsumedLocked(string $taskId): void
    {
        if ($this->db->transactionLevel() === 0) {
            throw new LogicException('TaskRepository::markConsumedLocked() requires an active transaction.');
        }

        $tasksTable = $this->table('tasks');
        $updated = $this->db->update(
            "UPDATE {$tasksTable}
             SET status = 'consumed',
                 updated_at = clock_timestamp()
             WHERE id = ? AND status = 'uploaded'",
            [$taskId],
        );

        if ($updated !== 1) {
            throw new LogicException("Expected uploaded BrowseHub task '{$taskId}'.");
        }

        $task = $this->findById($taskId);
        if ($task instanceof Task) {
            $this->observer?->onConsumed($task);
        }
    }

    /**
     * Retire a mismatched pending/uploaded task using pre-lock ordering (I1).
     */
    public function retireMismatchedActiveTask(string $taskId, string $errorCode, string $detail): bool
    {
        $snapshot = $this->findById($taskId);
        if (! $snapshot instanceof Task) {
            return false;
        }

        return $this->runLockedTransaction(function () use ($snapshot, $taskId, $errorCode, $detail): bool {
            $this->observer?->lockBeforeTask($snapshot, null);

            $tasksTable = $this->table('tasks');
            $lockedRow = $this->db->selectOne(
                "SELECT * FROM {$tasksTable} WHERE id = ? AND status IN ('pending', 'uploaded') FOR UPDATE",
                [$taskId],
            );
            if (! is_object($lockedRow)) {
                return false;
            }

            $updated = $this->db->update(
                "UPDATE {$tasksTable}
                 SET status = 'failed',
                     lease_until = NULL,
                     assigned_workstation_id = NULL,
                     assigned_profile_name = NULL,
                     artifact_ref = NULL,
                     artifact_filename = NULL,
                     artifact_mime = NULL,
                     artifact_size_bytes = NULL,
                     artifact_sha256 = NULL,
                     error_code = ?,
                     error_detail = ?,
                     updated_at = clock_timestamp()
                 WHERE id = ? AND status IN ('pending', 'uploaded')",
                [$errorCode, $detail, $taskId],
            );

            if ($updated !== 1) {
                return false;
            }

            $fresh = $this->findById($taskId) ?? $snapshot;
            $this->observer?->onFailed($fresh, $errorCode, $detail);

            return true;
        });
    }

    /**
     * Reconcile orphaned active tasks one task per transaction (I1 + I4).
     *
     * @param  (callable(Task): bool)|null  $isOrphaned
     */
    public function reconcileOrphanedTasks(int $limit = 50, ?callable $isOrphaned = null): int
    {
        $bounded = max(1, min(200, $limit));
        $tasksTable = $this->table('tasks');

        $candidates = $this->db->select(
            "SELECT *
             FROM {$tasksTable}
             WHERE status IN ('pending', 'leased', 'uploaded')
             ORDER BY updated_at, id
             LIMIT ?",
            [$bounded],
            false,
        );

        $reconciled = 0;

        foreach ($candidates as $candidate) {
            if (! is_object($candidate)) {
                continue;
            }

            $snapshot = $this->hydrateTask($candidate);
            $taskId = $snapshot->id;
            if ($taskId === '') {
                continue;
            }

            if ($isOrphaned !== null && ! $isOrphaned($snapshot)) {
                continue;
            }

            /** @var array{key: string, upload_id: string}|null $abortTarget */
            $abortTarget = null;

            $didReconcile = $this->runLockedTransaction(function () use ($snapshot, $taskId, $isOrphaned, &$abortTarget): bool {
                $this->observer?->lockBeforeTask($snapshot, null);

                $tasksTable = $this->table('tasks');
                $lockedRow = $this->db->selectOne(
                    "SELECT *
                     FROM {$tasksTable}
                     WHERE id = ? AND status IN ('pending', 'leased', 'uploaded')
                     FOR UPDATE SKIP LOCKED",
                    [$taskId],
                    false,
                );
                if (! is_object($lockedRow)) {
                    return false;
                }

                $lockedTask = $this->hydrateTask($lockedRow);
                if ($isOrphaned !== null && ! $isOrphaned($lockedTask)) {
                    return false;
                }

                $updated = $this->db->update(
                    "UPDATE {$tasksTable}
                     SET status = 'failed',
                         lease_until = NULL,
                         assigned_workstation_id = NULL,
                         assigned_profile_name = NULL,
                         artifact_ref = NULL,
                         artifact_filename = NULL,
                         artifact_mime = NULL,
                         artifact_size_bytes = NULL,
                         artifact_sha256 = NULL,
                         multipart_upload = NULL,
                         error_code = 'owner_terminal',
                         error_detail = 'Task owner reached terminal state during reconciliation.',
                         updated_at = clock_timestamp()
                     WHERE id = ? AND status IN ('pending', 'leased', 'uploaded')",
                    [$taskId],
                );

                if ($updated !== 1) {
                    return false;
                }

                $abortTarget = $this->extractMultipartAbortTarget($lockedTask->multipart_upload);
                $fresh = $this->findById($taskId) ?? $lockedTask;
                $this->observer?->onFailed(
                    $this->observerSnapshot($fresh, $lockedTask),
                    'owner_terminal',
                    'Task owner reached terminal state during reconciliation.',
                );

                return true;
            });

            if ($didReconcile) {
                $reconciled++;
                if ($abortTarget !== null) {
                    $this->bestEffortAbortMultipart($abortTarget['key'], $abortTarget['upload_id']);
                }
            }
        }

        return $reconciled;
    }

    /**
     * Expire timed-out leases one task per transaction (I1 + I4).
     *
     * @param  list<string>  $poolKeys
     */
    public function expireExhaustedLeases(array $poolKeys = [], bool $directOnly = false, int $limit = 10): int
    {
        $bounded = max(1, min(100, $limit));
        $tasksTable = $this->table('tasks');
        $grace = $this->tasksOptions->leaseGraceSeconds;

        $query = $this->db->table($tasksTable.' as t')
            ->useWritePdo()
            ->select('t.*')
            ->where('t.status', TaskStatus::Leased->value)
            ->whereRaw('t.lease_until < clock_timestamp() - make_interval(secs => ?)', [$grace])
            ->orderBy('t.lease_until')
            ->orderBy('t.id')
            ->limit($bounded);

        if ($poolKeys !== []) {
            $query->whereIn('t.route_pool_key', $poolKeys);
        }

        if ($directOnly) {
            $query->whereRaw(self::DIRECT_ELIGIBLE_SQL);
        }

        $candidateRows = $query->get();
        $expiredCount = 0;

        foreach ($candidateRows as $candidateRow) {
            $snapshot = $this->hydrateTask($candidateRow);
            $taskId = $snapshot->id;
            if ($taskId === '') {
                continue;
            }

            /** @var array{key: string, upload_id: string}|null $abortTarget */
            $abortTarget = null;

            $changed = $this->runLockedTransaction(function () use (
                $snapshot,
                $taskId,
                $grace,
                &$abortTarget,
            ): bool {
                $this->observer?->lockBeforeTask($snapshot, null);

                $tasksTable = $this->table('tasks');
                $lockedRow = $this->db->selectOne(
                    "SELECT *
                     FROM {$tasksTable}
                     WHERE id = ?
                       AND status = 'leased'
                       AND lease_until < clock_timestamp() - make_interval(secs => ?)
                     FOR UPDATE SKIP LOCKED",
                    [$taskId, $grace],
                    false,
                );
                if (! is_object($lockedRow)) {
                    return false;
                }

                $lockedTask = $this->hydrateTask($lockedRow);
                $maxAttempts = $this->effectiveMaxAttempts($lockedTask);

                if ($lockedTask->attempts < $maxAttempts) {
                    $updated = $this->db->update(
                        "UPDATE {$tasksTable}
                         SET status = 'pending',
                             lease_until = NULL,
                             assigned_workstation_id = NULL,
                             assigned_profile_name = NULL,
                             multipart_upload = NULL,
                             updated_at = clock_timestamp()
                         WHERE id = ? AND status = 'leased'",
                        [$taskId],
                    );

                    if ($updated === 1) {
                        $abortTarget = $this->extractMultipartAbortTarget($lockedTask->multipart_upload);
                        $this->outbox->workAvailable($lockedTask->route_pool_key);

                        return true;
                    }

                    return false;
                }

                $detail = 'BrowseHub task lease expired and reached maximum claim attempts.';
                $updated = $this->db->update(
                    "UPDATE {$tasksTable}
                     SET status = 'failed',
                         lease_until = NULL,
                         assigned_workstation_id = NULL,
                         assigned_profile_name = NULL,
                         multipart_upload = NULL,
                         error_code = 'lease_attempts_exhausted',
                         error_detail = ?,
                         updated_at = clock_timestamp()
                     WHERE id = ? AND status = 'leased'",
                    [$detail, $taskId],
                );

                if ($updated !== 1) {
                    return false;
                }

                $abortTarget = $this->extractMultipartAbortTarget($lockedTask->multipart_upload);
                $fresh = $this->findById($taskId) ?? $lockedTask;
                $this->observer?->onFailed($this->observerSnapshot($fresh, $lockedTask), 'lease_attempts_exhausted', $detail);

                return true;
            });

            if ($changed) {
                $expiredCount++;
                if ($abortTarget !== null) {
                    $this->bestEffortAbortMultipart($abortTarget['key'], $abortTarget['upload_id']);
                }
            }
        }

        return $expiredCount;
    }

    /**
     * Update `multipart_upload` session JSON strictly when leased to the active attempt (fencing I2)
     * and, when `$uploadOperationId` is provided on PostgreSQL, still owned by that live upload lock.
     *
     * @param  array<string, mixed>  $session
     */
    public function saveMultipartSession(
        string $taskId,
        string $workstationId,
        string $profileName,
        int $leaseAttempt,
        array $session,
        ?string $uploadOperationId = null,
    ): bool {
        $tasksTable = $this->table('tasks');
        $encoded = json_encode($session, JSON_THROW_ON_ERROR);
        $liveLease = self::LIVE_LEASE_SQL;
        $bindings = [$encoded, $taskId, $leaseAttempt, $workstationId, $profileName, $this->tasksOptions->leaseGraceSeconds];
        $lockClause = '';

        if ($uploadOperationId !== null && $this->isPgsql()) {
            $locksTable = $this->table('task_upload_locks');
            $lockClause = " AND EXISTS (SELECT 1 FROM {$locksTable} l WHERE l.task_id = {$tasksTable}.id AND l.operation_id = ? AND l.expires_at > clock_timestamp() FOR UPDATE)";
            $bindings[] = $uploadOperationId;
        }

        $save = fn (): bool => $this->db->update(
            "UPDATE {$tasksTable}
             SET multipart_upload = ?::jsonb,
                 updated_at = clock_timestamp()
             WHERE id = ?
               AND status = 'leased'
               AND attempts = ?
               AND assigned_workstation_id = ?
               AND assigned_profile_name = ?
               AND {$liveLease}{$lockClause}",
            $bindings,
        ) === 1;

        if ($lockClause === '') {
            return $save();
        }

        // Lock the task first, then pin the upload owner until the session update commits.
        // A plain EXISTS can see the previous owner while UPDATE waits on the task row.
        return $this->runLockedTransaction(function () use ($tasksTable, $taskId, $save): bool {
            $this->db->selectOne("SELECT id FROM {$tasksTable} WHERE id = ? FOR UPDATE", [$taskId], false);

            return $save();
        });
    }

    /**
     * Check whether a different live upload operation currently owns `$taskId` on PostgreSQL.
     */
    public function isUploadLockHeldByOther(string $taskId, string $uploadOperationId): bool
    {
        if (! $this->isPgsql()) {
            return false;
        }

        $locksTable = $this->table('task_upload_locks');
        $row = $this->db->selectOne(
            "SELECT operation_id
             FROM {$locksTable}
             WHERE task_id = ?
               AND operation_id <> ?
               AND expires_at > clock_timestamp()",
            [$taskId, $uploadOperationId],
            false,
        );

        return is_object($row);
    }

    private function isPgsql(): bool
    {
        return $this->db instanceof Connection && $this->db->getDriverName() === 'pgsql';
    }

    /** @return 'not_found'|'forbidden'|'lease_superseded'|null */
    private function checkLeaseAccess(
        ?Task $task,
        string $workstationId,
        string $profileName,
        int $leaseAttempt,
        bool $beforeUpload = false,
    ): ?string {
        if (! $task instanceof Task) {
            return 'not_found';
        }

        if ($task->status !== TaskStatus::Leased) {
            return 'lease_superseded';
        }

        if ($task->attempts !== $leaseAttempt) {
            return 'lease_superseded';
        }

        if ($task->assigned_workstation_id !== $workstationId || $task->assigned_profile_name !== $profileName) {
            return 'forbidden';
        }

        // A lease can expire while staging bytes or waiting for the host and task locks.
        $candidate = $this->db->table($this->table('tasks').' as t')
            ->useWritePdo()
            ->where('t.id', $task->id)
            ->where('t.status', TaskStatus::Leased->value)
            ->where('t.attempts', $leaseAttempt)
            ->whereRaw('t.'.self::LIVE_LEASE_SQL, [$this->tasksOptions->leaseGraceSeconds]);
        if ($beforeUpload) {
            $this->leaseGate?->applyClaimFilter($candidate, 't');
        }

        return $candidate->exists() ? null : 'lease_superseded';
    }

    /**
     * @template T
     *
     * @param  Closure(): T  $callback
     * @return T
     */
    private function runLockedTransaction(Closure $callback): mixed
    {
        return $this->db->transaction(function () use ($callback): mixed {
            $this->applyTimeouts();

            return $callback();
        });
    }

    private function applyTimeouts(): void
    {
        if (! ($this->db instanceof Connection) || $this->db->getDriverName() !== 'pgsql') {
            return;
        }

        $this->db->statement("SET LOCAL lock_timeout = '{$this->locksOptions->lockTimeout}'");
        $this->db->statement("SET LOCAL statement_timeout = '{$this->locksOptions->statementTimeout}'");
    }

    private function effectiveMaxAttempts(Task $task): int
    {
        $hint = $task->context_payload['max_attempts'] ?? null;

        return max(1, min(TasksOptions::MAX_ATTEMPTS_CEILING, is_int($hint) ? $hint : $this->tasksOptions->maxAttempts));
    }

    /** Only the event carries the completed lease identity. The persisted and returned rows stay unassigned. */
    private function observerSnapshot(Task $fresh, Task $locked): Task
    {
        $event = clone $fresh;
        $event->assigned_workstation_id = $locked->assigned_workstation_id;
        $event->assigned_profile_name = $locked->assigned_profile_name;

        return $event;
    }

    private function hydrateTask(object $row): Task
    {
        $attributes = get_object_vars($row);
        unset($attributes['lease_until_iso']);

        $task = new Task;
        $task->setConnection($this->connectionName());
        $task->setRawAttributes($attributes, sync: true);
        $task->exists = true;

        return $task;
    }

    /**
     * @param  array<string, mixed>|null  $multipart
     * @return array{key: string, upload_id: string}|null
     */
    private function extractMultipartAbortTarget(?array $multipart): ?array
    {
        if ($multipart === null) {
            return null;
        }

        $key = $multipart['key'] ?? null;
        $uploadId = $multipart['upload_id'] ?? null;
        if (! is_string($key) || $key === '' || ! is_string($uploadId) || $uploadId === '') {
            return null;
        }

        return ['key' => $key, 'upload_id' => $uploadId];
    }

    private function bestEffortAbortMultipart(string $key, string $uploadId): void
    {
        if ($this->multipartStorage === null) {
            return;
        }

        try {
            $this->multipartStorage->abort($key, $uploadId);
            $this->multipartStorage->deleteStaging($key);
        } catch (Throwable) {
            // Best-effort cleanup outside transaction; S3 lifecycle rules backstop orphans.
        }
    }

    private function table(string $noun): string
    {
        return SchemaTables::table($noun, $this->db instanceof Connection ? $this->db : null);
    }

    private function connectionName(): ?string
    {
        return $this->db instanceof Connection ? $this->db->getName() : null;
    }
}

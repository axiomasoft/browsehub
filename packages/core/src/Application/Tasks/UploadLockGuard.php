<?php

declare(strict_types=1);

namespace BrowseHub\Application\Tasks;

use ArrayObject;
use BrowseHub\Configuration\LocksOptions;
use BrowseHub\Database\SchemaTables;
use BrowseHub\Domain\Dto\UploadLockClaim;
use Illuminate\Database\Connection;
use Illuminate\Database\ConnectionInterface;
use Illuminate\Support\Str;
use Packman\Attributes\Api;

/**
 * Atomic PostgreSQL table-backed upload ownership guard (`bh_task_upload_locks`).
 * Unlike session-scoped advisory locks, ownership survives connection switching and
 * transaction-mode poolers because every operation checks `(task_id, operation_id)`
 * and expires strictly on PostgreSQL `clock_timestamp()`.
 *
 * All statements run on the write PDO (`useReadPdo: false`).
 */
#[Api(since: '1.0')]
final readonly class UploadLockGuard
{
    /** @var ArrayObject<string, UploadLockClaim> */
    private ArrayObject $activeClaims;

    public function __construct(
        private ConnectionInterface $db,
        private LocksOptions $locks,
    ) {
        $this->activeClaims = new ArrayObject($this->emptyClaims());
    }

    /** @return array<string, UploadLockClaim> */
    private function emptyClaims(): array
    {
        return [];
    }

    public function acquire(
        string $taskId,
        ?string $workstationId = null,
        ?string $profileName = null,
        ?int $leaseAttempt = null,
        ?int $ttlSeconds = null,
    ): ?UploadLockClaim {
        $effectiveTtl = max(5, min(3600, $ttlSeconds ?? $this->locks->uploadLockTtlSeconds));
        $operationId = (string) Str::uuid();

        if (! $this->isPgsql()) {
            return new UploadLockClaim(
                taskId: $taskId,
                operationId: $operationId,
                workstationId: $workstationId,
                profileName: $profileName,
                leaseAttempt: $leaseAttempt,
                ttlSeconds: $effectiveTtl,
            );
        }

        $table = $this->locksTable();
        $row = $this->db->selectOne(
            "INSERT INTO {$table} (
                task_id, operation_id, workstation_id, profile_name, lease_attempt, acquired_at, expires_at, updated_at
             ) VALUES (
                ?, ?, ?, ?, ?, clock_timestamp(), clock_timestamp() + make_interval(secs => ?), clock_timestamp()
             )
             ON CONFLICT (task_id) DO UPDATE SET
                operation_id = EXCLUDED.operation_id,
                workstation_id = EXCLUDED.workstation_id,
                profile_name = EXCLUDED.profile_name,
                lease_attempt = EXCLUDED.lease_attempt,
                acquired_at = clock_timestamp(),
                expires_at = EXCLUDED.expires_at,
                updated_at = clock_timestamp()
             WHERE {$table}.expires_at <= clock_timestamp()
             RETURNING operation_id",
            [$taskId, $operationId, $workstationId, $profileName, $leaseAttempt, $effectiveTtl],
            false,
        );

        if (! is_object($row) || ! isset($row->operation_id) || $row->operation_id !== $operationId) {
            return null;
        }

        return new UploadLockClaim(
            taskId: $taskId,
            operationId: $operationId,
            workstationId: $workstationId,
            profileName: $profileName,
            leaseAttempt: $leaseAttempt,
            ttlSeconds: $effectiveTtl,
        );
    }

    public function renew(UploadLockClaim $claim, ?int $ttlSeconds = null): bool
    {
        if (! $this->isPgsql()) {
            return true;
        }

        $effectiveTtl = max(5, min(3600, $ttlSeconds ?? $claim->ttlSeconds));
        $table = $this->locksTable();

        $affected = $this->db->update(
            "UPDATE {$table}
             SET expires_at = clock_timestamp() + make_interval(secs => ?),
                 updated_at = clock_timestamp()
             WHERE task_id = ?
               AND operation_id = ?
               AND expires_at > clock_timestamp()",
            [$effectiveTtl, $claim->taskId, $claim->operationId],
        );

        return $affected === 1;
    }

    public function renewForLease(
        string $taskId,
        string $workstationId,
        string $profileName,
        int $leaseAttempt,
        ?int $ttlSeconds = null,
    ): bool {
        if (! $this->isPgsql()) {
            return true;
        }

        $effectiveTtl = max(5, min(3600, $ttlSeconds ?? $this->locks->uploadLockTtlSeconds));
        $table = $this->locksTable();

        $affected = $this->db->update(
            "UPDATE {$table}
             SET expires_at = clock_timestamp() + make_interval(secs => ?),
                 updated_at = clock_timestamp()
             WHERE task_id = ?
               AND workstation_id = ?
               AND profile_name = ?
               AND lease_attempt = ?
               AND expires_at > clock_timestamp()",
            [$effectiveTtl, $taskId, $workstationId, $profileName, $leaseAttempt],
        );

        return $affected === 1;
    }

    public function isOwnedBy(UploadLockClaim $claim): bool
    {
        if (! $this->isPgsql()) {
            return true;
        }

        $table = $this->locksTable();
        $row = $this->db->selectOne(
            "SELECT operation_id
             FROM {$table}
             WHERE task_id = ?
               AND operation_id = ?
               AND expires_at > clock_timestamp()",
            [$claim->taskId, $claim->operationId],
            false,
        );

        return is_object($row) && isset($row->operation_id) && $row->operation_id === $claim->operationId;
    }

    public function releaseClaim(UploadLockClaim $claim): bool
    {
        if (! $this->isPgsql()) {
            return true;
        }

        $table = $this->locksTable();
        $deleted = $this->db->delete(
            "DELETE FROM {$table} WHERE task_id = ? AND operation_id = ?",
            [$claim->taskId, $claim->operationId],
        );

        return $deleted === 1;
    }

    /**
     * Backward-compatible v1.x wrapper around {@see self::acquire()}.
     */
    public function tryAcquire(string $taskId): bool
    {
        $claim = $this->acquire($taskId);
        if (! $claim instanceof UploadLockClaim) {
            return false;
        }

        $this->activeClaims[$taskId] = $claim;

        return true;
    }

    /**
     * Backward-compatible v1.x wrapper around {@see self::releaseClaim()}.
     */
    public function release(string $taskId): void
    {
        if (! $this->activeClaims->offsetExists($taskId)) {
            return;
        }

        $claim = $this->activeClaims->offsetGet($taskId);
        $this->activeClaims->offsetUnset($taskId);
        if ($claim instanceof UploadLockClaim) {
            $this->releaseClaim($claim);
        }
    }

    private function isPgsql(): bool
    {
        return $this->db instanceof Connection && $this->db->getDriverName() === 'pgsql';
    }

    private function locksTable(): string
    {
        return SchemaTables::table('task_upload_locks', $this->db instanceof Connection ? $this->db : null);
    }
}

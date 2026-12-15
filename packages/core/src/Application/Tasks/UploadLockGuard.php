<?php

declare(strict_types=1);

namespace BrowseHub\Application\Tasks;

use BrowseHub\Configuration\LocksOptions;
use Illuminate\Database\Connection;
use Illuminate\Database\ConnectionInterface;
use Packman\Attributes\Api;

/**
 * Session-scoped PostgreSQL advisory lock serializing concurrent uploads for the same task ID.
 * Both calls use the write PDO: with a read/write split, a lock taken on a replica (or a
 * different read host per request) would not exclude anything.
 */
#[Api(since: '1.0')]
final readonly class UploadLockGuard
{
    public function __construct(
        private ConnectionInterface $db,
        private LocksOptions $locks,
    ) {}

    public function tryAcquire(string $taskId): bool
    {
        if (! ($this->db instanceof Connection) || $this->db->getDriverName() !== 'pgsql') {
            return true;
        }

        $row = $this->db->selectOne(
            'SELECT pg_try_advisory_lock(hashtextextended(?, 0)) AS acquired',
            [$this->locks->uploadPrefix.$taskId],
            false,
        );

        return is_object($row) && isset($row->acquired) && (bool) $row->acquired === true;
    }

    public function release(string $taskId): void
    {
        if (! ($this->db instanceof Connection) || $this->db->getDriverName() !== 'pgsql') {
            return;
        }

        $this->db->select(
            'SELECT pg_advisory_unlock(hashtextextended(?, 0))',
            [$this->locks->uploadPrefix.$taskId],
            false,
        );
    }
}

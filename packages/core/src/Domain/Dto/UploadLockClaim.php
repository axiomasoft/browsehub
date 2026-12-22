<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Dto;

use Packman\Attributes\Api;

/**
 * Immutable ownership token for an in-flight task upload backed by `bh_task_upload_locks`.
 */
#[Api(since: '1.0')]
final readonly class UploadLockClaim
{
    public function __construct(
        public string $taskId,
        public string $operationId,
        public ?string $workstationId,
        public ?string $profileName,
        public ?int $leaseAttempt,
        public int $ttlSeconds,
    ) {}
}

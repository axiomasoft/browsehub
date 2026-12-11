<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Dto;

use BrowseHub\Infrastructure\Eloquent\Task;
use Packman\Attributes\Api;

/**
 * Result of idempotent task enqueueing.
 */
#[Api(since: '1.0')]
final readonly class EnqueueResult
{
    public function __construct(
        public Task $task,
        public bool $created,
    ) {}
}

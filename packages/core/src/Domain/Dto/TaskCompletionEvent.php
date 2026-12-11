<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Dto;

use BrowseHub\Infrastructure\Eloquent\Task;
use Packman\Attributes\Api;

/**
 * Event payload dispatched when a task artifact upload is committed.
 */
#[Api(since: '1.0')]
final readonly class TaskCompletionEvent
{
    public function __construct(
        public Task $task,
        public StoredArtifact $artifact,
    ) {}
}

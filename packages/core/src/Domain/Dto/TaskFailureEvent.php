<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Dto;

use BrowseHub\Infrastructure\Eloquent\Task;
use Packman\Attributes\Api;

/**
 * Event payload dispatched when a task transitions to terminal failed state.
 */
#[Api(since: '1.0')]
final readonly class TaskFailureEvent
{
    public function __construct(
        public Task $task,
        public string $errorCode,
        public ?string $detail = null,
    ) {}
}

<?php

declare(strict_types=1);

namespace BrowseHub\Contracts\Tasks;

use BrowseHub\Domain\Dto\StagedArtifact;
use BrowseHub\Domain\Dto\StoredArtifact;
use BrowseHub\Infrastructure\Eloquent\Task;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;

/**
 * Lifecycle observer enforcing canonical lock ordering before `bh_tasks FOR UPDATE`.
 */
#[Spi(kind: SpiKind::Implement, since: '1.0')]
interface TaskLifecycleObserver
{
    /**
     * Acquire host-domain locks BEFORE `SELECT ... FROM bh_tasks FOR UPDATE` to prevent deadlocks.
     */
    public function lockBeforeTask(Task $task, ?StagedArtifact $staged): void;

    public function onUploaded(Task $task, StoredArtifact $artifact): void;

    public function onFailed(Task $task, string $errorCode, ?string $detail): void;

    public function onConsumed(Task $task): void;
}

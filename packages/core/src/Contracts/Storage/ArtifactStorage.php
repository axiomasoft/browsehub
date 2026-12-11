<?php

declare(strict_types=1);

namespace BrowseHub\Contracts\Storage;

use BrowseHub\Domain\Dto\StagedArtifact;
use BrowseHub\Domain\Dto\StoredArtifact;
use BrowseHub\Infrastructure\Eloquent\Task;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;

/**
 * Two-phase streaming artifact storage SPI preventing DB locks during network/disk I/O.
 */
#[Spi(kind: SpiKind::Implement, since: '1.0')]
interface ArtifactStorage
{
    /**
     * Stream payload outside DB transactions, verifying size, SHA-256, and leading prefix before quota reservation.
     *
     * @param  resource  $stream
     */
    public function stageStream(
        Task $task,
        mixed $stream,
        int $expectedBytes,
        string $expectedSha256,
        ?string $filename,
        ?string $mime,
    ): StagedArtifact;

    /**
     * Commit a staged artifact inside the task upload transaction after `lockBeforeTask` and `bh_tasks FOR UPDATE`.
     */
    public function commitLocked(Task $task, StagedArtifact $staged): StoredArtifact;

    /**
     * Idempotently remove a staged artifact and release any temporary quota reservation.
     */
    public function cleanupStaged(StagedArtifact $staged): void;
}

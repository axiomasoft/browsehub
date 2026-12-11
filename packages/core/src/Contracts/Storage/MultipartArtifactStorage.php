<?php

declare(strict_types=1);

namespace BrowseHub\Contracts\Storage;

use BrowseHub\Domain\Dto\CompletedMultipart;
use BrowseHub\Domain\Dto\StagedArtifact;
use BrowseHub\Infrastructure\Eloquent\Task;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;

/**
 * Optional two-phase S3 multipart upload SPI avoiding PHP memory/stream pass-through for large payloads.
 */
#[Spi(kind: SpiKind::Implement, since: '1.0')]
interface MultipartArtifactStorage
{
    public function isEnabled(): bool;

    public function partSizeBytes(): int;

    public function maxBytes(): int;

    public function uploadTtlSeconds(): int;

    public function start(string $stagingKey): string;

    /**
     * @param  list<string>  $checksums  Base64 SHA-256 per part
     * @return list<array{number: int, bytes: int, url: string, headers: array<string, string>}>
     */
    public function signedParts(string $stagingKey, string $uploadId, int $bytes, array $checksums, int $expiresAt): array;

    /**
     * @param  list<string>  $checksums
     */
    public function completeStaging(string $stagingKey, string $uploadId, int $bytes, array $checksums): CompletedMultipart;

    public function readPrefix(CompletedMultipart $completed, int $bytes = 8192): string;

    public function promoteStaged(
        Task $task,
        CompletedMultipart $completed,
        string $sha256,
        int $bytes,
        string $filename,
        string $mime,
        ?string $detectedExtension = null,
    ): StagedArtifact;

    public function abort(string $stagingKey, string $uploadId): void;

    public function deleteStaging(string $stagingKey): void;
}

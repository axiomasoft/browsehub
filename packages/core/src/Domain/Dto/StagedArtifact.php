<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Dto;

use BrowseHub\Contracts\Storage\ArtifactStorage;
use Packman\Attributes\Api;

/**
 * Phase-1 staged artifact awaiting transactional commit via {@see ArtifactStorage::commitLocked()}.
 */
#[Api(since: '1.0')]
final readonly class StagedArtifact
{
    /**
     * @param  array<string, mixed>  $metadata
     */
    public function __construct(
        public string $stagingKey,
        public string $sha256,
        public int $sizeBytes,
        public string $filename,
        public string $mime,
        public ?string $detectedExtension = null,
        public array $metadata = [],
        public ?object $attachment = null,
    ) {}
}

<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Dto;

use Packman\Attributes\Api;

/**
 * Phase-2 committed artifact descriptor recorded in `bh_tasks`.
 */
#[Api(since: '1.0')]
final readonly class StoredArtifact
{
    /**
     * @param  array<string, mixed>  $metadata
     */
    public function __construct(
        public string $artifactRef,
        public string $filename,
        public string $mime,
        public int $sizeBytes,
        public string $sha256,
        public ?string $detectedExtension = null,
        public array $metadata = [],
    ) {}
}

<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Dto;

use Packman\Attributes\Api;

/**
 * Assembled multipart staging object verified by ETag before prefix inspection and promotion.
 */
#[Api(since: '1.0')]
final readonly class CompletedMultipart
{
    /**
     * @param  list<string>  $checksums
     */
    public function __construct(
        public string $disk,
        public string $key,
        public string $uploadId,
        public string $etag,
        public int $sizeBytes,
        public string $sha256,
        public array $checksums,
    ) {}
}

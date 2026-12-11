<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Dto;

use BrowseHub\Contracts\Challenges\PayloadValidator;
use Packman\Attributes\Api;

/**
 * Result of validating an uploaded artifact prefix via {@see PayloadValidator}.
 */
#[Api(since: '1.0')]
final readonly class PayloadValidationResult
{
    public function __construct(
        public bool $valid,
        public ?string $errorCode = null,
        public ?string $detail = null,
        public ?string $verdict = null,
    ) {}

    public static function ok(): self
    {
        return new self(valid: true, verdict: 'ok');
    }

    public static function rejected(string $errorCode, string $detail, ?string $verdict = null): self
    {
        return new self(valid: false, errorCode: $errorCode, detail: $detail, verdict: $verdict);
    }
}

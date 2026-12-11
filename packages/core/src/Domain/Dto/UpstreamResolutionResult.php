<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Dto;

use Packman\Attributes\Api;

/**
 * Outcome of resolving upstream proxy credentials for a profile binding on `/config`.
 */
#[Api(since: '1.0')]
final readonly class UpstreamResolutionResult
{
    public const string STATUS_OK = 'ok';

    public const string STATUS_DIRECT = 'direct';

    public const string STATUS_SECRET_UNAVAILABLE = 'secret_unavailable';

    public const string STATUS_SECRET_MISSING = 'secret_missing';

    public const string STATUS_BLOCKED = 'blocked';

    public function __construct(
        public string $status,
        public ?ResolvedUpstreamProxy $proxy = null,
        public ?string $blockReason = null,
    ) {}

    public static function ok(ResolvedUpstreamProxy $proxy): self
    {
        return new self(status: self::STATUS_OK, proxy: $proxy);
    }

    public static function direct(): self
    {
        return new self(status: self::STATUS_DIRECT);
    }

    public static function secretUnavailable(?string $reason = null): self
    {
        return new self(status: self::STATUS_SECRET_UNAVAILABLE, blockReason: $reason ?? 'secret_unavailable');
    }

    public static function secretMissing(?string $reason = null): self
    {
        return new self(status: self::STATUS_SECRET_MISSING, blockReason: $reason ?? 'secret_missing');
    }

    public static function blocked(string $reason): self
    {
        return new self(status: self::STATUS_BLOCKED, blockReason: $reason);
    }
}

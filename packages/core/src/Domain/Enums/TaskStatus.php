<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Enums;

use Packman\Attributes\Api;

/**
 * Lifecycle states of a BrowseHub task row.
 */
#[Api(since: '1.0')]
enum TaskStatus: string
{
    case Pending = 'pending';
    case Leased = 'leased';
    case Uploaded = 'uploaded';
    case Consumed = 'consumed';
    case Failed = 'failed';

    public function isActive(): bool
    {
        return in_array($this, [self::Pending, self::Leased, self::Uploaded], true);
    }

    public function isTerminal(): bool
    {
        return in_array($this, [self::Consumed, self::Failed], true);
    }
}

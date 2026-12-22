<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Enums;

use Packman\Attributes\Api;

/**
 * Exhaustive outcomes of recording a worker task failure report.
 */
#[Api(since: '1.0')]
enum TaskFailureOutcome: string
{
    case Requeued = 'requeued';
    case Failed = 'failed';
    case NotFound = 'not_found';
    case Forbidden = 'forbidden';
    case LeaseSuperseded = 'lease_superseded';

    public function isTransitioned(): bool
    {
        return $this === self::Requeued || $this === self::Failed;
    }
}

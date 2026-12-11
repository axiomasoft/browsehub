<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Enums;

use Packman\Attributes\Api;

/**
 * Neutral browser task operation kind.
 */
#[Api(since: '1.0')]
enum OperationKind: string
{
    case FetchBinary = 'fetch_binary';
    case FetchText = 'fetch_text';
    case BrowserNavigate = 'browser_navigate';

    /** @return list<string> */
    public static function values(): array
    {
        return array_map(static fn (self $case): string => $case->value, self::cases());
    }
}

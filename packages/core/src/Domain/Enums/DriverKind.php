<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Enums;

use Packman\Attributes\Api;

/**
 * Browser runtime driver supported by BrowseHub workstations.
 */
#[Api(since: '1.0')]
enum DriverKind: string
{
    case YandexMv3 = 'yandex_mv3';
    case ChromiumCdp = 'chromium_cdp';

    /** @return list<string> */
    public static function values(): array
    {
        return array_map(static fn (self $case): string => $case->value, self::cases());
    }
}

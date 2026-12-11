<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Enums;

use Packman\Attributes\Api;

/**
 * Transfer mechanism used by a worker to fetch and upload a task payload.
 */
#[Api(since: '1.0')]
enum TransferMode: string
{
    case SessionBroker = 'session_broker';
    case BrowserFetch = 'browser_fetch';
    case BrowserDownload = 'browser_download';
    case Mv3Loopback = 'mv3_loopback';
    case ChromeDownloads = 'chrome_downloads';

    /** @return list<string> */
    public static function values(): array
    {
        return array_map(static fn (self $case): string => $case->value, self::cases());
    }
}

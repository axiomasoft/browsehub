<?php

declare(strict_types=1);

namespace BrowseHub\Contracts\Routing;

use BrowseHub\Infrastructure\Eloquent\Task;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;

/**
 * Contributes exact lowercase redirect hostnames allowed for a task's target URL.
 */
#[Spi(kind: SpiKind::Implement, since: '1.0')]
interface AllowedHostsResolver
{
    /** @return list<string> */
    public function resolveForUrl(string $targetUrl, ?Task $task = null): array;
}

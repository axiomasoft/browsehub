<?php

declare(strict_types=1);

namespace BrowseHub\Contracts\Authorization;

use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;

/**
 * Resolves the active tenant scope for BrowseHub authorization checks.
 */
#[Spi(kind: SpiKind::Implement, since: '1.0')]
interface TenantContextResolver
{
    public function resolveTenantKey(): string;
}

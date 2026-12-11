<?php

declare(strict_types=1);

namespace BrowseHub\Infrastructure\Security;

use BrowseHub\Contracts\Authorization\TenantContextResolver;
use Override;
use Packman\Attributes\Api;

/**
 * Default single-tenant context resolver returning `'system'`.
 */
#[Api(since: '1.0')]
final class DefaultTenantContextResolver implements TenantContextResolver
{
    #[Override]
    public function resolveTenantKey(): string
    {
        return 'system';
    }
}

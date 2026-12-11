<?php

declare(strict_types=1);

namespace BrowseHub\Infrastructure\Security;

use BrowseHub\Contracts\Authorization\Authorizer;
use Override;
use Packman\Attributes\Api;
use RuntimeException;

/**
 * Fail-closed default authorizer denying all privileged panel actions until host overrides it.
 */
#[Api(since: '1.0')]
final class DenyAuthorizer implements Authorizer
{
    #[Override]
    public function authorize(string $actorKind, string $actorId, string $ability, ?string $resourceId = null): void
    {
        throw new RuntimeException("BrowseHub authorization denied for ability '{$ability}'.");
    }
}

<?php

declare(strict_types=1);

namespace BrowseHub\Contracts\Authorization;

use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;

/**
 * Host authorization boundary for BrowseHub control-plane panels and administrative actions.
 */
#[Spi(kind: SpiKind::Implement, since: '1.0')]
interface Authorizer
{
    public function authorize(string $actorKind, string $actorId, string $ability, ?string $resourceId = null): void;
}

<?php

declare(strict_types=1);

namespace BrowseHub\ProxymaBridge\Contracts;

use Closure;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;

/**
 * Reentrant authorization context runner granting Proxyma catalog read/credential-resolve access
 * across controller, CLI, and after-commit listener boundaries.
 */
#[Spi(kind: SpiKind::Implement, since: '1.0')]
interface CatalogAuthRunner
{
    /**
     * Execute `$callback` with catalog read abilities.
     * MUST be reentrant: nested invocations MUST call `$callback()` without failing on an active scope.
     *
     * @template T
     *
     * @param  Closure(): T  $callback
     * @return T
     */
    public function runWithCatalogReadAccess(Closure $callback): mixed;
}

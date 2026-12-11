<?php

declare(strict_types=1);

namespace BrowseHub\Contracts\Proxy;

use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;

/**
 * UI/CLI read-only catalog projection decoupling Filament and Artisan commands from Proxyma internals.
 */
#[Spi(kind: SpiKind::Implement, since: '1.0')]
interface RouteCatalogUiProvider
{
    /** @return array<string, string> */
    public function listActivePools(): array;

    /**
     * @param  list<string>  $routeRefs
     * @return array<string, string>
     */
    public function formatRouteLabels(array $routeRefs): array;

    /**
     * @param  list<string>  $excludedRouteRefs
     * @return array<string, string>
     */
    public function listAvailableRoutes(array $excludedRouteRefs = []): array;
}

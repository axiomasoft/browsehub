<?php

declare(strict_types=1);

namespace BrowseHub\Infrastructure\Proxy;

use BrowseHub\Contracts\Proxy\RouteCatalogUiProvider;
use Override;
use Packman\Attributes\Api;

/**
 * Fallback catalog UI provider when running in direct mode without an external route catalog.
 */
#[Api(since: '1.0')]
final readonly class NullRouteCatalogUiProvider implements RouteCatalogUiProvider
{
    /** @return array<string, string> */
    #[Override]
    public function listActivePools(): array
    {
        return ['direct' => 'direct'];
    }

    /**
     * @param  list<string>  $routeRefs
     * @return array<string, string>
     */
    #[Override]
    public function formatRouteLabels(array $routeRefs): array
    {
        $labels = [];
        foreach ($routeRefs as $ref) {
            $labels[$ref] = $ref;
        }

        return $labels;
    }

    /**
     * @param  list<string>  $excludedRouteRefs
     * @return array<string, string>
     */
    #[Override]
    public function listAvailableRoutes(array $excludedRouteRefs = []): array
    {
        return [];
    }
}

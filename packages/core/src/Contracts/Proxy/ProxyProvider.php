<?php

declare(strict_types=1);

namespace BrowseHub\Contracts\Proxy;

use BrowseHub\Domain\Dto\RouteDescriptor;
use BrowseHub\Domain\Dto\UpstreamResolutionResult;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;

/**
 * Pluggable egress route catalog and credential resolver for BrowseHub workstation bindings.
 */
#[Spi(kind: SpiKind::Implement, since: '1.0')]
interface ProxyProvider
{
    /**
     * Return available routes for the given pool key.
     *
     * @return list<RouteDescriptor>
     */
    public function listActiveRoutesForPool(string $routePoolKey, bool $includeDirect = false): array;

    /**
     * Return pool keys containing the given route reference.
     *
     * @return list<string>
     */
    public function listPoolKeysForRoute(string $routeRef): array;

    /**
     * Non-secret route descriptor; MUST NEVER resolve credentials or touch secrets.
     */
    public function describeRoute(string $routeRef): ?RouteDescriptor;

    /**
     * Batch non-secret route descriptors for reconcile, status, and claimNext without N+1 queries.
     *
     * @param  list<string>  $routeRefs
     * @return array<string, RouteDescriptor>
     */
    public function describeRoutes(array $routeRefs): array;

    /**
     * Resolve upstream proxy endpoint and secret credentials in memory (only called on `/config`).
     */
    public function resolveUpstream(string $routeRef): UpstreamResolutionResult;

    /**
     * Enforce strict 1:1 invariant (one routeRef -> at most one profile per workstation).
     */
    public function enforceUniqueRoutePerWorkstation(): bool;
}

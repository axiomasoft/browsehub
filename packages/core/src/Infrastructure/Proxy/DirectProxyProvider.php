<?php

declare(strict_types=1);

namespace BrowseHub\Infrastructure\Proxy;

use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Domain\Dto\RouteDescriptor;
use BrowseHub\Domain\Dto\UpstreamResolutionResult;
use Override;
use Packman\Attributes\Api;

/**
 * Standalone direct-egress proxy provider when `browsehub.proxy_mode === 'direct'`.
 */
#[Api(since: '1.0')]
final readonly class DirectProxyProvider implements ProxyProvider
{
    public const string DIRECT_ROUTE_REF = 'direct';

    /** @return list<RouteDescriptor> */
    #[Override]
    public function listActiveRoutesForPool(string $routePoolKey, bool $includeDirect = false): array
    {
        if (! $includeDirect && $routePoolKey !== 'direct') {
            return [];
        }

        return [$this->directDescriptor()];
    }

    /** @return list<string> */
    #[Override]
    public function listPoolKeysForRoute(string $routeRef): array
    {
        return $routeRef === self::DIRECT_ROUTE_REF ? ['direct'] : [];
    }

    #[Override]
    public function describeRoute(string $routeRef): ?RouteDescriptor
    {
        return $routeRef === self::DIRECT_ROUTE_REF ? $this->directDescriptor() : null;
    }

    /**
     * @param  list<string>  $routeRefs
     * @return array<string, RouteDescriptor>
     */
    #[Override]
    public function describeRoutes(array $routeRefs): array
    {
        $result = [];
        foreach ($routeRefs as $ref) {
            if ($ref === self::DIRECT_ROUTE_REF) {
                $result[$ref] = $this->directDescriptor();
            }
        }

        return $result;
    }

    #[Override]
    public function resolveUpstream(string $routeRef): UpstreamResolutionResult
    {
        if ($routeRef === self::DIRECT_ROUTE_REF) {
            return UpstreamResolutionResult::direct();
        }

        return UpstreamResolutionResult::blocked('route_missing');
    }

    #[Override]
    public function enforceUniqueRoutePerWorkstation(): bool
    {
        return false;
    }

    private function directDescriptor(): RouteDescriptor
    {
        return new RouteDescriptor(
            routeRef: self::DIRECT_ROUTE_REF,
            routeKey: 'direct',
            revision: 1,
            endpointRevision: 1,
            credentialVersion: 1,
            isDirect: true,
            enabled: true,
            isRetired: false,
            isUnhealthy: false,
        );
    }
}

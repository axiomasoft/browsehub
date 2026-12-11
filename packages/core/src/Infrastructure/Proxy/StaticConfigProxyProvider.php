<?php

declare(strict_types=1);

namespace BrowseHub\Infrastructure\Proxy;

use BrowseHub\Configuration\StaticProxyOptions;
use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Contracts\Proxy\RouteCatalogUiProvider;
use BrowseHub\Domain\Dto\ResolvedUpstreamProxy;
use BrowseHub\Domain\Dto\RouteDescriptor;
use BrowseHub\Domain\Dto\UpstreamResolutionResult;
use Override;
use Packman\Attributes\Api;

/**
 * Standalone config-driven proxy catalog with monotonic revision tuples and zero Proxyma dependency.
 */
#[Api(since: '1.0')]
final readonly class StaticConfigProxyProvider implements ProxyProvider, RouteCatalogUiProvider
{
    public function __construct(
        private StaticProxyOptions $options,
    ) {}

    /** @return list<RouteDescriptor> */
    #[Override]
    public function listActiveRoutesForPool(string $routePoolKey, bool $includeDirect = false): array
    {
        $refs = $this->options->pools[$routePoolKey] ?? [];
        $descriptors = [];

        foreach ($refs as $ref) {
            $descriptor = $this->describeRoute($ref);
            if ($descriptor === null || $descriptor->isRetired || ! $descriptor->enabled) {
                continue;
            }
            if ($descriptor->isDirect && ! $includeDirect) {
                continue;
            }
            $descriptors[] = $descriptor;
        }

        return $descriptors;
    }

    /** @return list<string> */
    #[Override]
    public function listPoolKeysForRoute(string $routeRef): array
    {
        $pools = [];
        foreach ($this->options->pools as $poolKey => $refs) {
            if (in_array($routeRef, $refs, true)) {
                $pools[] = $poolKey;
            }
        }
        sort($pools, SORT_STRING);

        return $pools;
    }

    #[Override]
    public function describeRoute(string $routeRef): ?RouteDescriptor
    {
        $raw = $this->options->routes[$routeRef] ?? null;
        if ($raw === null) {
            return null;
        }

        return new RouteDescriptor(
            routeRef: $routeRef,
            routeKey: $raw['route_key'],
            revision: $raw['revision'],
            endpointRevision: $raw['endpoint_revision'],
            credentialVersion: $raw['credential_version'],
            isDirect: $raw['is_direct'],
            enabled: $raw['enabled'],
            isRetired: $raw['is_retired'],
            isUnhealthy: $raw['is_unhealthy'],
        );
    }

    /**
     * @param  list<string>  $routeRefs
     * @return array<string, RouteDescriptor>
     */
    #[Override]
    public function describeRoutes(array $routeRefs): array
    {
        $result = [];
        foreach (array_unique($routeRefs) as $ref) {
            $descriptor = $this->describeRoute($ref);
            if ($descriptor !== null) {
                $result[$ref] = $descriptor;
            }
        }

        return $result;
    }

    #[Override]
    public function resolveUpstream(string $routeRef): UpstreamResolutionResult
    {
        $raw = $this->options->routes[$routeRef] ?? null;
        if ($raw === null) {
            return UpstreamResolutionResult::blocked('route_missing');
        }
        if ($raw['is_retired']) {
            return UpstreamResolutionResult::blocked('route_retired');
        }
        if (! $raw['enabled']) {
            return UpstreamResolutionResult::blocked('route_disabled');
        }
        if ($raw['is_unhealthy']) {
            return UpstreamResolutionResult::blocked('route_unhealthy');
        }
        if ($raw['is_direct']) {
            return UpstreamResolutionResult::direct();
        }

        return UpstreamResolutionResult::ok(new ResolvedUpstreamProxy(
            scheme: $raw['scheme'],
            host: $raw['host'],
            port: $raw['port'],
            username: $raw['username'],
            password: $raw['password'],
            credentialVersion: $raw['credential_version'],
        ));
    }

    #[Override]
    public function enforceUniqueRoutePerWorkstation(): bool
    {
        return $this->options->enforceUniqueRoutePerWorkstation;
    }

    /** @return array<string, string> */
    #[Override]
    public function listActivePools(): array
    {
        $pools = array_keys($this->options->pools);
        sort($pools, SORT_STRING);

        return array_combine($pools, $pools);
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
            $raw = $this->options->routes[$ref] ?? null;
            if ($raw === null) {
                continue;
            }
            $labels[$ref] = $raw['is_direct']
                ? $raw['route_key'].' (direct)'
                : sprintf('%s (%s://%s:%d)', $raw['route_key'], $raw['scheme'], $raw['host'], $raw['port']);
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
        $options = [];
        foreach ($this->options->routes as $ref => $raw) {
            if (in_array($ref, $excludedRouteRefs, true) || $raw['is_retired'] || ! $raw['enabled'] || $raw['is_direct']) {
                continue;
            }
            $options[$ref] = sprintf('%s (%s://%s:%d)', $raw['route_key'], $raw['scheme'], $raw['host'], $raw['port']);
        }

        return $options;
    }
}

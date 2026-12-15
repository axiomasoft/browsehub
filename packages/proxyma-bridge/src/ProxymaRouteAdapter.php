<?php

declare(strict_types=1);

namespace BrowseHub\ProxymaBridge;

use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Contracts\Proxy\RouteCatalogUiProvider;
use BrowseHub\Domain\Dto\ResolvedUpstreamProxy;
use BrowseHub\Domain\Dto\RouteDescriptor;
use BrowseHub\Domain\Dto\UpstreamResolutionResult;
use BrowseHub\ProxymaBridge\Contracts\CatalogAuthRunner;
use DateTimeImmutable;
use InvalidArgumentException;
use Override;
use Packman\Attributes\Api;
use Proxyma\Contracts\Catalog\CatalogQueries;
use Proxyma\Contracts\Health\DiagnosticsQueries;
use Proxyma\Contracts\Security\SecretResolver;
use Proxyma\Domain\Catalog\Endpoint;
use Proxyma\Domain\Catalog\ProxyProtocol;
use Proxyma\Domain\Catalog\Route;
use Proxyma\Domain\Catalog\RouteKind;
use Proxyma\Domain\Catalog\RouteProfile;
use Proxyma\Domain\Execution\Uuid;
use Proxyma\Domain\Health\CircuitState;
use Proxyma\Domain\Health\HealthSnapshot;
use Proxyma\Domain\Policy\TenantKey;
use Psr\Log\LoggerInterface;
use Throwable;

/**
 * Adapts `axiomasoft/proxyma-core` (^1.1) public catalog, health, and secret contracts
 * to BrowseHub's {@see ProxyProvider} and {@see RouteCatalogUiProvider} SPIs without internal imports.
 */
#[Api(since: '1.0')]
final readonly class ProxymaRouteAdapter implements ProxyProvider, RouteCatalogUiProvider
{
    public function __construct(
        private CatalogQueries $catalog,
        private DiagnosticsQueries $diagnostics,
        private SecretResolver $secrets,
        private CatalogAuthRunner $auth,
        private LoggerInterface $logger,
        private TenantKey $tenant = new TenantKey(TenantKey::SYSTEM),
    ) {}

    /** @return list<RouteDescriptor> */
    #[Override]
    public function listActiveRoutesForPool(string $routePoolKey, bool $includeDirect = false): array
    {
        return $this->auth->runWithCatalogReadAccess(function () use ($routePoolKey, $includeDirect): array {
            $profile = $this->catalog->findProfileByKey($this->tenant, $routePoolKey);
            if ($profile === null || $profile->memberRouteIds === []) {
                return [];
            }

            $routes = $this->catalog->routesForProfile($this->tenant, $profile->id);
            $filtered = array_values(array_filter(
                $routes,
                static fn (Route $route): bool => ! $route->isRetired()
                    && $route->enabled
                    && ($includeDirect || $route->kind === RouteKind::Proxy),
            ));

            return $this->buildDescriptorsFromRoutes($filtered);
        });
    }

    /** @return list<string> */
    #[Override]
    public function listPoolKeysForRoute(string $routeRef): array
    {
        $routeUuid = $this->tryUuid($routeRef);
        if ($routeUuid === null) {
            return [];
        }

        return $this->auth->runWithCatalogReadAccess(function () use ($routeUuid): array {
            $profiles = $this->catalog->profilesForRoute($this->tenant, $routeUuid);
            $keys = array_values(array_unique(array_map(
                static fn (RouteProfile $profile): string => $profile->profileKey,
                $profiles,
            )));
            sort($keys, SORT_STRING);

            return $keys;
        });
    }

    #[Override]
    public function describeRoute(string $routeRef): ?RouteDescriptor
    {
        $descriptors = $this->describeRoutes([$routeRef]);

        return $descriptors[$routeRef] ?? null;
    }

    /**
     * @param  list<string>  $routeRefs
     * @return array<string, RouteDescriptor>
     */
    #[Override]
    public function describeRoutes(array $routeRefs): array
    {
        if ($routeRefs === []) {
            return [];
        }

        return $this->auth->runWithCatalogReadAccess(function () use ($routeRefs): array {
            $routes = $this->findUniqueRoutes($routeRefs);

            $mapped = [];
            foreach ($this->buildDescriptorsFromRoutes($routes) as $descriptor) {
                $mapped[$descriptor->routeRef] = $descriptor;
            }

            return $mapped;
        });
    }

    #[Override]
    public function resolveUpstream(string $routeRef): UpstreamResolutionResult
    {
        $routeUuid = $this->tryUuid($routeRef);
        if ($routeUuid === null) {
            return UpstreamResolutionResult::blocked('route_missing');
        }

        return $this->auth->runWithCatalogReadAccess(function () use ($routeRef, $routeUuid): UpstreamResolutionResult {
            $route = $this->catalog->findRoute($this->tenant, $routeUuid);
            if ($route === null) {
                return UpstreamResolutionResult::blocked('route_missing');
            }

            if ($route->isRetired() || ! $route->enabled) {
                return UpstreamResolutionResult::blocked($route->isRetired() ? 'route_retired' : 'route_disabled');
            }

            if ($route->kind === RouteKind::Direct) {
                $health = $this->diagnostics->inspectRoutesHealth($this->tenant, [$route->id]);
                if ($this->isSnapshotUnhealthy($health[$route->id->value] ?? null)) {
                    return UpstreamResolutionResult::blocked('route_unhealthy');
                }

                return UpstreamResolutionResult::direct();
            }

            if ($route->endpointId === null) {
                return UpstreamResolutionResult::blocked('endpoint_retired');
            }

            $endpoint = $this->catalog->findEndpoint($this->tenant, $route->endpointId);
            if ($endpoint === null || $endpoint->isRetired()) {
                return UpstreamResolutionResult::blocked('endpoint_retired');
            }

            if (! in_array($endpoint->protocol, [ProxyProtocol::Http, ProxyProtocol::Https, ProxyProtocol::Socks5], true)) {
                return UpstreamResolutionResult::blocked('unsupported_protocol');
            }

            $health = $this->diagnostics->inspectRoutesHealth($this->tenant, [$route->id]);
            if ($this->isSnapshotUnhealthy($health[$route->id->value] ?? null)) {
                return UpstreamResolutionResult::blocked('route_unhealthy');
            }

            $username = null;
            $password = null;

            if ($endpoint->credential !== null) {
                try {
                    $secret = $this->secrets->resolve($endpoint->credential, $this->tenant);
                } catch (Throwable $failure) {
                    $this->logger->warning('BrowseHub proxy secret resolution failed', [
                        'route_ref' => $routeRef,
                        'endpoint_id' => $endpoint->id->value,
                        'exception_class' => $failure::class,
                    ]);

                    return UpstreamResolutionResult::secretUnavailable();
                }

                if ($secret === null) {
                    return UpstreamResolutionResult::secretMissing();
                }

                $username = $secret->username;
                $password = $secret->revealSecret();
            }

            return UpstreamResolutionResult::ok(new ResolvedUpstreamProxy(
                scheme: $endpoint->protocol->value,
                host: $endpoint->host,
                port: $endpoint->port,
                username: $username,
                password: $password,
                credentialVersion: $endpoint->credentialVersion(),
            ));
        });
    }

    #[Override]
    public function enforceUniqueRoutePerWorkstation(): bool
    {
        return true;
    }

    /** @return array<string, string> */
    #[Override]
    public function listActivePools(): array
    {
        return $this->auth->runWithCatalogReadAccess(function (): array {
            $options = [];
            foreach ($this->catalog->listActiveProfiles($this->tenant) as $profile) {
                $options[$profile->profileKey] = $profile->profileKey;
            }

            return $options;
        });
    }

    /**
     * @param  list<string>  $routeRefs
     * @return array<string, string>
     */
    #[Override]
    public function formatRouteLabels(array $routeRefs): array
    {
        if ($routeRefs === []) {
            return [];
        }

        return $this->auth->runWithCatalogReadAccess(function () use ($routeRefs): array {
            $routes = $this->findUniqueRoutes($routeRefs);
            $endpointIds = [];
            foreach ($routes as $route) {
                if ($route->endpointId !== null) {
                    $endpointIds[$route->endpointId->value] = $route->endpointId;
                }
            }

            $endpoints = $endpointIds !== []
                ? $this->catalog->findEndpointsByIds($this->tenant, array_values($endpointIds))
                : [];

            $labels = [];
            foreach ($routes as $route) {
                $endpoint = $route->endpointId !== null ? ($endpoints[$route->endpointId->value] ?? null) : null;
                $labels[$route->id->value] = $this->formatRoute($route, $endpoint);
            }

            return $labels;
        });
    }

    /**
     * @param  list<string>  $excludedRouteRefs
     * @return array<string, string>
     */
    #[Override]
    public function listAvailableRoutes(array $excludedRouteRefs = []): array
    {
        return $this->auth->runWithCatalogReadAccess(function () use ($excludedRouteRefs): array {
            $excludedSet = array_fill_keys($excludedRouteRefs, true);
            $routes = array_values(array_filter(
                $this->catalog->listActiveRoutes($this->tenant, RouteKind::Proxy),
                static fn (Route $route): bool => ! isset($excludedSet[$route->id->value]),
            ));

            $endpointIds = [];
            foreach ($routes as $route) {
                if ($route->endpointId !== null) {
                    $endpointIds[$route->endpointId->value] = $route->endpointId;
                }
            }

            $endpoints = $endpointIds !== []
                ? $this->catalog->findEndpointsByIds($this->tenant, array_values($endpointIds))
                : [];

            $options = [];
            foreach ($routes as $route) {
                $endpoint = $route->endpointId !== null ? ($endpoints[$route->endpointId->value] ?? null) : null;
                if ($endpoint === null || $endpoint->isRetired()) {
                    continue;
                }
                $options[$route->id->value] = $this->formatRoute($route, $endpoint);
            }

            return $options;
        });
    }

    /**
     * @param  list<Route>  $routes
     * @return list<RouteDescriptor>
     */
    private function buildDescriptorsFromRoutes(array $routes): array
    {
        if ($routes === []) {
            return [];
        }

        $routeIds = array_map(static fn (Route $route): Uuid => $route->id, $routes);
        $endpointIds = [];
        foreach ($routes as $route) {
            if ($route->endpointId !== null) {
                $endpointIds[$route->endpointId->value] = $route->endpointId;
            }
        }

        $endpoints = $endpointIds !== []
            ? $this->catalog->findEndpointsByIds($this->tenant, array_values($endpointIds))
            : [];
        $healthSnapshots = $this->diagnostics->inspectRoutesHealth($this->tenant, $routeIds);

        $descriptors = [];
        foreach ($routes as $route) {
            $endpoint = $route->endpointId !== null ? ($endpoints[$route->endpointId->value] ?? null) : null;
            $endpointMissingOrRetired = $route->kind === RouteKind::Proxy && ($endpoint === null || $endpoint->isRetired());
            $unsupportedProtocol = $endpoint !== null
                && ! in_array($endpoint->protocol, [ProxyProtocol::Http, ProxyProtocol::Https, ProxyProtocol::Socks5], true);

            $descriptors[] = new RouteDescriptor(
                routeRef: $route->id->value,
                routeKey: $route->routeKey,
                revision: $route->revision,
                endpointRevision: $endpoint->revision ?? ($route->endpointRevision ?? 1),
                credentialVersion: $endpoint?->credentialVersion() ?? $route->credentialVersion,
                isDirect: $route->kind === RouteKind::Direct,
                enabled: $route->enabled,
                isRetired: $route->isRetired() || $endpointMissingOrRetired,
                isUnhealthy: $this->isSnapshotUnhealthy($healthSnapshots[$route->id->value] ?? null),
                unsupportedProtocol: $unsupportedProtocol,
            );
        }

        return $descriptors;
    }

    private function isSnapshotUnhealthy(?HealthSnapshot $snapshot): bool
    {
        if ($snapshot === null || $snapshot->state !== CircuitState::Open) {
            return false;
        }

        if ($snapshot->openUntil === null || $snapshot->openUntil > new DateTimeImmutable('now')) {
            return true;
        }

        return $snapshot->reasonCode !== null && str_starts_with($snapshot->reasonCode, 'credential_hold');
    }

    private function formatRoute(Route $route, ?Endpoint $endpoint): string
    {
        if ($endpoint !== null) {
            return sprintf('%s (%s://%s:%d)', $route->routeKey, $endpoint->protocol->value, $endpoint->host, $endpoint->port);
        }

        return $route->routeKey;
    }

    /**
     * @param  list<string>  $routeRefs
     * @return list<Route>
     */
    private function findUniqueRoutes(array $routeRefs): array
    {
        /** @var array<string, true> $seen */
        $seen = [];
        $routes = [];
        foreach ($routeRefs as $ref) {
            $uuid = $this->tryUuid($ref);
            if ($uuid === null || isset($seen[$uuid->value])) {
                continue;
            }
            $seen[$uuid->value] = true;
            $route = $this->catalog->findRoute($this->tenant, $uuid);
            if ($route !== null) {
                $routes[] = $route;
            }
        }

        return $routes;
    }

    private function tryUuid(string $value): ?Uuid
    {
        try {
            return new Uuid($value);
        } catch (InvalidArgumentException) {
            return null;
        }
    }
}

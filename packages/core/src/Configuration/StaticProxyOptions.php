<?php

declare(strict_types=1);

namespace BrowseHub\Configuration;

use Packman\Attributes\Api;
use Packman\Config\Laravel\ConfigurationValidator;

/**
 * Compiled standalone static proxy catalog with monotonic revision tuples.
 */
#[Api(since: '1.0')]
final readonly class StaticProxyOptions
{
    /** @var list<string> */
    private const array KEYS = ['enforce_unique_route_per_workstation', 'pools', 'routes'];

    /** @var list<string> */
    private const array ROUTE_KEYS = [
        'route_key',
        'scheme',
        'host',
        'port',
        'username',
        'password',
        'revision',
        'endpoint_revision',
        'credential_version',
        'is_direct',
        'enabled',
        'is_retired',
        'is_unhealthy',
    ];

    /**
     * @param  array<string, list<string>>  $pools
     * @param  array<string, array{
     *     route_key: string,
     *     scheme: string,
     *     host: string,
     *     port: int,
     *     username: ?string,
     *     password: ?string,
     *     revision: int,
     *     endpoint_revision: int,
     *     credential_version: int,
     *     is_direct: bool,
     *     enabled: bool,
     *     is_retired: bool,
     *     is_unhealthy: bool,
     * }>  $routes
     */
    public function __construct(
        public bool $enforceUniqueRoutePerWorkstation = true,
        public array $pools = [],
        public array $routes = [],
    ) {}

    /** @param array<array-key, mixed> $config */
    public static function fromArray(array $config, string $path = 'browsehub.static_proxy'): self
    {
        $validator = new ConfigurationValidator;
        $validator->rejectUnknownKeys($config, self::KEYS, $path);

        $enforceUnique = $config['enforce_unique_route_per_workstation'] ?? true;
        if (! is_bool($enforceUnique)) {
            $validator->add($path.'.enforce_unique_route_per_workstation', 'must be a boolean');
            $enforceUnique = true;
        }

        $pools = [];
        $rawPools = $config['pools'] ?? [];
        if (! is_array($rawPools)) {
            $validator->add($path.'.pools', 'must be an associative map of pool key to list of route refs');
        } else {
            foreach ($rawPools as $poolKey => $refs) {
                if (! is_string($poolKey) || trim($poolKey) === '' || ! is_array($refs) || ! array_is_list($refs)) {
                    $validator->add($path.'.pools', 'must map non-empty pool keys to lists of route refs');
                    break;
                }
                $cleanRefs = [];
                foreach ($refs as $ref) {
                    if (! is_string($ref) || trim($ref) === '') {
                        $validator->add($path.'.pools.'.$poolKey, 'route refs must be non-empty strings');
                        break 2;
                    }
                    $cleanRefs[] = trim($ref);
                }
                $pools[$poolKey] = $cleanRefs;
            }
        }

        $routes = [];
        $rawRoutes = $config['routes'] ?? [];
        if (! is_array($rawRoutes)) {
            $validator->add($path.'.routes', 'must be an associative map of route ref to route definition');
        } else {
            foreach ($rawRoutes as $routeRef => $rawRoute) {
                if (! is_string($routeRef) || trim($routeRef) === '' || ! is_array($rawRoute)) {
                    $validator->add($path.'.routes', 'must map non-empty route refs to route arrays');

                    continue;
                }

                $routePath = $path.'.routes.'.$routeRef;
                $validator->rejectUnknownKeys($rawRoute, self::ROUTE_KEYS, $routePath);

                $isDirect = $rawRoute['is_direct'] ?? false;
                if (! is_bool($isDirect)) {
                    $validator->add($routePath.'.is_direct', 'must be a boolean');
                    $isDirect = false;
                }

                $scheme = $rawRoute['scheme'] ?? 'http';
                if (! is_string($scheme) || ! in_array($scheme, ['http', 'https', 'socks5'], true)) {
                    $validator->add($routePath.'.scheme', 'must be one of http, https, socks5');
                    $scheme = 'http';
                }

                $host = $rawRoute['host'] ?? ($isDirect ? 'direct' : '');
                if (! is_string($host) || (! $isDirect && trim($host) === '')) {
                    $validator->add($routePath.'.host', 'must be a non-empty host');
                    $host = '';
                }

                $port = $rawRoute['port'] ?? ($isDirect ? 0 : 3128);
                if (! is_int($port) || ($isDirect ? $port < 0 : ($port < 1 || $port > 65535))) {
                    $validator->add($routePath.'.port', 'must be a valid TCP port (1..65535)');
                    $port = 3128;
                }

                $revision = $rawRoute['revision'] ?? null;
                $endpointRevision = $rawRoute['endpoint_revision'] ?? null;
                $credentialVersion = $rawRoute['credential_version'] ?? null;

                if (! is_int($revision) || $revision < 1) {
                    $validator->add($routePath.'.revision', 'is required and must be a monotonic integer >= 1');
                    $revision = 1;
                }
                if (! is_int($endpointRevision) || $endpointRevision < 1) {
                    $validator->add($routePath.'.endpoint_revision', 'is required and must be a monotonic integer >= 1');
                    $endpointRevision = 1;
                }
                if (! is_int($credentialVersion) || $credentialVersion < 1) {
                    $validator->add($routePath.'.credential_version', 'is required and must be a monotonic integer >= 1');
                    $credentialVersion = 1;
                }

                $routeKey = is_string($rawRoute['route_key'] ?? null) && $rawRoute['route_key'] !== ''
                    ? $rawRoute['route_key']
                    : $routeRef;

                $routes[$routeRef] = [
                    'route_key' => $routeKey,
                    'scheme' => $scheme,
                    'host' => $host,
                    'port' => $port,
                    'username' => is_string($rawRoute['username'] ?? null) ? $rawRoute['username'] : null,
                    'password' => is_string($rawRoute['password'] ?? null) ? $rawRoute['password'] : null,
                    'revision' => $revision,
                    'endpoint_revision' => $endpointRevision,
                    'credential_version' => $credentialVersion,
                    'is_direct' => $isDirect,
                    'enabled' => is_bool($rawRoute['enabled'] ?? null) ? $rawRoute['enabled'] : true,
                    'is_retired' => is_bool($rawRoute['is_retired'] ?? null) ? $rawRoute['is_retired'] : false,
                    'is_unhealthy' => is_bool($rawRoute['is_unhealthy'] ?? null) ? $rawRoute['is_unhealthy'] : false,
                ];
            }
        }

        $validator->failIfAny();

        return new self(
            enforceUniqueRoutePerWorkstation: $enforceUnique,
            pools: $pools,
            routes: $routes,
        );
    }

    /** @return array<string, mixed> */
    public function __debugInfo(): array
    {
        $sanitizedRoutes = [];
        foreach ($this->routes as $routeRef => $route) {
            $sanitizedRoutes[$routeRef] = [
                ...$route,
                'username' => $route['username'] !== null ? '[redacted]' : null,
                'password' => $route['password'] !== null ? '[redacted]' : null,
            ];
        }

        return [
            'enforceUniqueRoutePerWorkstation' => $this->enforceUniqueRoutePerWorkstation,
            'pools' => $this->pools,
            'routes' => $sanitizedRoutes,
        ];
    }
}

<?php

declare(strict_types=1);

namespace BrowseHub\Core\Tests\Support;

use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Core\Tests\CoreTestCase;
use BrowseHub\Domain\Dto\ResolvedUpstreamProxy;
use BrowseHub\Domain\Dto\RouteDescriptor;
use BrowseHub\Domain\Dto\UpstreamResolutionResult;
use BrowseHub\Laravel\BrowseHubServiceProvider;
use Illuminate\Database\Connection;
use Illuminate\Foundation\Application;
use Illuminate\Support\Facades\Storage;
use Packman\PackmanServiceProvider;
use Packman\Panels\Laravel\PanelsServiceProvider;
use Packman\Plugins\Laravel\PluginsServiceProvider;
use Packman\Schema\Laravel\SchemaServiceProvider;
use Packman\Schema\Testing\MigratesSchemaSets;
use Packman\Testkit\Support\Database\SuiteDatabaseConnection;
use Packman\Testkit\Support\Database\TestDatabaseGuard;
use PDO;

abstract class PgTestCase extends CoreTestCase
{
    use MigratesSchemaSets;

    protected Connection $db;

    protected string $fixtureSchema;

    protected string $pgsqlDsn;

    protected string $pgsqlUser;

    protected string $pgsqlPassword;

    /** @param Application $app */
    protected function getPackageProviders($app): array
    {
        return [
            PackmanServiceProvider::class,
            SchemaServiceProvider::class,
            PluginsServiceProvider::class,
            PanelsServiceProvider::class,
            BrowseHubServiceProvider::class,
        ];
    }

    /** @param Application $app */
    protected function defineEnvironment($app): void
    {
        $identity = SuiteDatabaseConnection::pgsqlIdentity();
        TestDatabaseGuard::assertDestructiveSafe($identity);

        $app['config']->set('app.key', 'base64:'.base64_encode(str_repeat('p', 32)));
        $app['config']->set('database.default', 'pgsql');
        $app['config']->set('database.connections.pgsql', SuiteDatabaseConnection::laravelPgsqlConfig($identity));
        $app['config']->set('browsehub.connection', 'pgsql');
        $app['config']->set('browsehub.storage.disk', 'local');
        $app['config']->set('browsehub.storage.prefix', 'bh-pg-tests');
        $app['config']->set('browsehub.centrifugo.push_enabled', true);
        $app['config']->set('browsehub.centrifugo.channel_namespaces', ['browsehub', 'control_alt']);
        $app['config']->set('browsehub.centrifugo.proxy_token', 'pg-centrifugo-proxy-secret');
        $app['config']->set('browsehub.centrifugo.partitions', 4);
    }

    protected function setUp(): void
    {
        parent::setUp();

        $identity = SuiteDatabaseConnection::pgsqlIdentity();
        TestDatabaseGuard::assertDestructiveSafe($identity);

        $this->pgsqlDsn = SuiteDatabaseConnection::pgsqlDsn($identity);
        $this->pgsqlUser = $identity->username;
        $this->pgsqlPassword = SuiteDatabaseConnection::pgsqlPassword();

        $this->db = $this->app['db']->connection('pgsql');
        $this->fixtureSchema = 'bh_t_'.bin2hex(random_bytes(8));
        $this->db->statement('CREATE SCHEMA '.$this->fixtureSchema);
        $this->db->statement('SET search_path TO '.$this->fixtureSchema);

        Storage::fake('local');

        $this->bindPoolProxyProvider([
            'route-a' => new RouteDescriptor('route-a', 'route-alpha', 2, 3, 4, false, true, false, false, false),
            'route-b' => new RouteDescriptor('route-b', 'route-beta', 1, 1, 1, false, true, false, false, false),
        ], ['pool-alpha' => ['route-a', 'route-b']]);

        $this->migrateSchemaSets(['axiomasoft/browsehub-core:browsehub'], 'pgsql');
    }

    protected function tearDown(): void
    {
        try {
            if (isset($this->db, $this->fixtureSchema)) {
                while ($this->db->transactionLevel() > 0) {
                    $this->db->rollBack();
                }
                $this->db->statement('SET search_path TO public');
                $this->db->statement('DROP SCHEMA IF EXISTS '.$this->fixtureSchema.' CASCADE');
            }
        } finally {
            if (isset($this->db)) {
                $this->db->disconnect();
            }
            parent::tearDown();
        }
    }

    protected function connectionPdo(string $appName = 'browsehub-pg-test'): PDO
    {
        $pdo = new PDO($this->pgsqlDsn, $this->pgsqlUser, $this->pgsqlPassword, [
            PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION,
            PDO::ATTR_DEFAULT_FETCH_MODE => PDO::FETCH_ASSOC,
        ]);
        $pdo->exec('SET search_path TO '.$this->fixtureSchema);
        $pdo->exec("SET application_name TO '".str_replace("'", "''", $appName)."'");

        return $pdo;
    }

    /**
     * @param  array<string, RouteDescriptor>  $routes
     * @param  array<string, list<string>>  $pools
     */
    protected function bindPoolProxyProvider(array $routes, array $pools): void
    {
        $this->app->instance(ProxyProvider::class, new class($routes, $pools) implements ProxyProvider
        {
            /**
             * @param  array<string, RouteDescriptor>  $routes
             * @param  array<string, list<string>>  $pools
             */
            public function __construct(
                private array $routes,
                private array $pools,
            ) {}

            public function listActiveRoutesForPool(string $poolKey, bool $includeDirect = false): array
            {
                $refs = $this->pools[$poolKey] ?? [];
                $out = [];
                foreach ($refs as $ref) {
                    if (isset($this->routes[$ref])) {
                        $r = $this->routes[$ref];
                        if ($r->enabled && ! $r->isRetired && ($includeDirect || ! $r->isDirect)) {
                            $out[] = $r;
                        }
                    }
                }

                return $out;
            }

            public function listPoolKeysForRoute(string $routeRef): array
            {
                $keys = [];
                foreach ($this->pools as $poolKey => $refs) {
                    if (in_array($routeRef, $refs, true)) {
                        $keys[] = $poolKey;
                    }
                }

                return $keys;
            }

            public function describeRoute(string $routeRef): ?RouteDescriptor
            {
                return $this->routes[$routeRef] ?? null;
            }

            public function describeRoutes(array $routeRefs): array
            {
                $out = [];
                foreach ($routeRefs as $ref) {
                    if (isset($this->routes[$ref])) {
                        $out[$ref] = $this->routes[$ref];
                    }
                }

                return $out;
            }

            public function resolveUpstream(string $routeRef): UpstreamResolutionResult
            {
                $r = $this->routes[$routeRef] ?? null;
                if ($r === null) {
                    return UpstreamResolutionResult::blocked('route_not_found');
                }
                if ($r->isDirect) {
                    return UpstreamResolutionResult::direct($r->credentialVersion);
                }

                return UpstreamResolutionResult::ok(new ResolvedUpstreamProxy(
                    scheme: 'http',
                    host: '198.51.100.25',
                    port: 3128,
                    username: 'worker',
                    password: 'secret',
                    credentialVersion: $r->credentialVersion,
                ));
            }

            public function enforceUniqueRoutePerWorkstation(): bool
            {
                return true;
            }
        });
    }
}

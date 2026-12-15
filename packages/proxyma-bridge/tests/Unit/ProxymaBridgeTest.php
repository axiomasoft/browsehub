<?php

declare(strict_types=1);

use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Configuration\CentrifugoOptions;
use BrowseHub\Configuration\ChallengeProfilesOptions;
use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Infrastructure\Challenges\ConfigChallengeProfileProvider;
use BrowseHub\Infrastructure\Repositories\WorkstationRepository;
use BrowseHub\ProxymaBridge\Filament\BrowseHubCatalogExtension;
use BrowseHub\ProxymaBridge\ProxymaRouteAdapter;
use BrowseHub\ProxymaBridge\ReentrantCatalogAuthRunner;
use Illuminate\Database\ConnectionInterface;
use Illuminate\Database\Query\Builder;
use Proxyma\Contracts\Catalog\CatalogQueries;
use Proxyma\Contracts\Health\DiagnosticsQueries;
use Proxyma\Contracts\Security\SecretResolver;
use Proxyma\Domain\Catalog\CredentialRef;
use Proxyma\Domain\Catalog\EgressIdentity;
use Proxyma\Domain\Catalog\Endpoint;
use Proxyma\Domain\Catalog\ProxyProtocol;
use Proxyma\Domain\Catalog\Route;
use Proxyma\Domain\Catalog\RouteKind;
use Proxyma\Domain\Execution\ResolvedSecret;
use Proxyma\Domain\Execution\Uuid;
use Proxyma\Domain\Policy\TenantKey;
use Psr\Log\NullLogger;

it('loads the required catalog contract in the bridge', function (): void {
    expect(interface_exists(CatalogQueries::class))->toBeTrue();
});

it('has zero imports of Proxyma\\Infrastructure\\* in browsehub-proxyma-bridge', function (): void {
    $srcDir = dirname(__DIR__, 2).'/src';
    $iterator = new RecursiveIteratorIterator(new RecursiveDirectoryIterator($srcDir));
    $violations = [];

    foreach ($iterator as $file) {
        if (! $file instanceof SplFileInfo || ! $file->isFile() || $file->getExtension() !== 'php') {
            continue;
        }
        $contents = (string) file_get_contents($file->getPathname());
        if (str_contains($contents, 'Proxyma\\Infrastructure\\')) {
            $violations[] = $file->getPathname();
        }
    }

    expect($violations)->toBe([]);
});

it('keeps BrowseHubProxymaBridgeServiceProvider within 80 lines', function (): void {
    $lines = file(dirname(__DIR__, 2).'/src/BrowseHubProxymaBridgeServiceProvider.php');
    expect($lines)->toBeArray()
        ->and(count($lines))->toBeLessThanOrEqual(80);
});

it('handles nested reentrant CatalogAuthRunner calls and resets depth when an exception is thrown', function (): void {
    $opens = 0;
    $closes = 0;
    $runner = new ReentrantCatalogAuthRunner(function () use (&$opens, &$closes): Closure {
        $opens++;

        return function () use (&$closes): void {
            $closes++;
        };
    });

    $result = $runner->runWithCatalogReadAccess(fn (): string => $runner->runWithCatalogReadAccess(static fn (): string => 'nested-ok'));

    expect($result)->toBe('nested-ok')
        ->and($opens)->toBe(1)
        ->and($closes)->toBe(1);

    expect(fn (): mixed => $runner->runWithCatalogReadAccess(static function () use ($runner): never {
        $runner->runWithCatalogReadAccess(static function (): never {
            throw new RuntimeException('boom');
        });
    }))->toThrow(RuntimeException::class, 'boom');

    expect($opens)->toBe(2)
        ->and($closes)->toBe(2);

    $after = $runner->runWithCatalogReadAccess(static fn (): string => 'recovered');
    expect($after)->toBe('recovered')
        ->and($opens)->toBe(3)
        ->and($closes)->toBe(3);

    // Mutable object state instead of a by-reference flag: static analysis (and Rector's dead-code
    // rules) narrow a captured reference to its last assigned value and would fold the branch away.
    $openGate = new class
    {
        public bool $failOpen = true;
    };
    $flakyRunner = new ReentrantCatalogAuthRunner(function () use ($openGate, &$opens, &$closes): Closure {
        if ($openGate->failOpen) {
            throw new LogicException('Conflicting maintenance context');
        }
        $opens++;

        return function () use (&$closes): void {
            $closes++;
        };
    });

    expect(fn (): mixed => $flakyRunner->runWithCatalogReadAccess(static fn (): string => 'unreachable'))
        ->toThrow(LogicException::class, 'Conflicting maintenance context');

    $openGate->failOpen = false;
    expect($flakyRunner->runWithCatalogReadAccess(static fn (): string => 'reopened'))->toBe('reopened')
        ->and($opens)->toBe(4)
        ->and($closes)->toBe(4);
});

it('never resolves secrets in describeRoute/describeRoutes and resolves upstream on resolveUpstream', function (): void {
    $endpointId = new Uuid('11111111-1111-4111-8111-111111111111');
    $routeId = new Uuid('22222222-2222-4222-8222-222222222222');
    $tenant = TenantKey::system();
    $cred = new CredentialRef('cred-main', 4);

    $endpoint = new Endpoint($endpointId, $tenant, ProxyProtocol::Http, '198.51.100.20', 3128, $cred, revision: 2);
    $route = new Route($routeId, $tenant, 'route-main', RouteKind::Proxy, $endpointId, true, new EgressIdentity('egress-main'), credentialVersion: 4, revision: 3, endpointRevision: 2);

    $catalog = Mockery::mock(CatalogQueries::class);
    $catalog->shouldReceive('findRoute')->andReturn($route);
    $catalog->shouldReceive('findEndpointsByIds')->andReturn([$endpointId->value => $endpoint]);
    $catalog->shouldReceive('findEndpoint')->andReturn($endpoint);

    $diagnostics = Mockery::mock(DiagnosticsQueries::class);
    $diagnostics->shouldReceive('inspectRoutesHealth')->andReturn([]);

    $secrets = Mockery::mock(SecretResolver::class);
    $secrets->shouldNotReceive('resolve');

    $adapter = new ProxymaRouteAdapter(
        catalog: $catalog,
        diagnostics: $diagnostics,
        secrets: $secrets,
        auth: new ReentrantCatalogAuthRunner,
        logger: new NullLogger,
        tenant: $tenant,
    );

    $descriptor = $adapter->describeRoute($routeId->value);
    expect($descriptor)->not->toBeNull()
        ->and($descriptor?->revision)->toBe(3)
        ->and($descriptor?->endpointRevision)->toBe(2)
        ->and($descriptor?->credentialVersion)->toBe(4)
        ->and($descriptor?->isUnhealthy)->toBeFalse();

    $secretsWithResolve = Mockery::mock(SecretResolver::class);
    $secretsWithResolve->shouldReceive('resolve')
        ->once()
        ->andReturn(new ResolvedSecret($cred, 'proxyuser', 'proxypass'));

    $adapterForConfig = new ProxymaRouteAdapter(
        catalog: $catalog,
        diagnostics: $diagnostics,
        secrets: $secretsWithResolve,
        auth: new ReentrantCatalogAuthRunner,
        logger: new NullLogger,
        tenant: $tenant,
    );

    $resolved = $adapterForConfig->resolveUpstream($routeId->value);
    expect($resolved->status)->toBe('ok')
        ->and($resolved->proxy?->username)->toBe('proxyuser')
        ->and($resolved->proxy?->revealPassword())->toBe('proxypass')
        ->and($resolved->proxy?->credentialVersion)->toBe(4);
});

it('uses batch CatalogQueries::routesForEndpoints in BrowseHubCatalogExtension without N+1', function (): void {
    $ep1 = new Uuid('11111111-1111-4111-8111-111111111111');
    $ep2 = new Uuid('11111111-1111-4111-8111-111111111112');
    $r1 = new Uuid('22222222-2222-4222-8222-222222222221');
    $r2 = new Uuid('22222222-2222-4222-8222-222222222222');
    $tenant = TenantKey::system();

    $route1 = new Route($r1, $tenant, 'route-1', RouteKind::Proxy, $ep1, true, new EgressIdentity('eg1'));
    $route2 = new Route($r2, $tenant, 'route-2', RouteKind::Proxy, $ep2, true, new EgressIdentity('eg2'));

    $catalog = Mockery::mock(CatalogQueries::class);
    $catalog->shouldReceive('routesForEndpoints')
        ->once()
        ->andReturn([
            $ep1->value => [$route1],
            $ep2->value => [$route2],
        ]);
    $catalog->shouldNotReceive('routesForEndpoint');

    $builder = Mockery::mock(Builder::class);
    $builder->shouldReceive('whereIn')->andReturnSelf();
    $builder->shouldReceive('get')->andReturn(collect([
        (object) ['route_ref' => $r1->value, 'profile_name' => 'p01'],
    ]));

    $db = Mockery::mock(ConnectionInterface::class);
    $db->shouldReceive('table')->andReturn($builder);

    $sync = new WorkstationSyncService(
        db: $db,
        workstations: new WorkstationRepository($db),
        proxyProvider: Mockery::mock(ProxyProvider::class),
        challengeProfiles: new ConfigChallengeProfileProvider(new ChallengeProfilesOptions),
        outbox: new ControlOutbox($db, new CentrifugoOptions, Mockery::mock(ProxyProvider::class)),
        logger: new NullLogger,
    );

    $ext = new BrowseHubCatalogExtension(
        db: $db,
        auth: new ReentrantCatalogAuthRunner,
        catalog: $catalog,
        workstationSync: $sync,
        tenant: $tenant,
    );

    $rows = $ext->extraRowData('endpoint', [$ep1->value, $ep2->value]);
    expect($rows[$ep1->value]['bh_routes'])->toBe('route-1')
        ->and($rows[$ep1->value]['bh_browser_profiles'])->toBe('p01')
        ->and($rows[$ep2->value]['bh_routes'])->toBe('route-2')
        ->and($rows[$ep2->value]['bh_browser_profiles'])->toBeNull();
});

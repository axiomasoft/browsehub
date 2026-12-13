<?php

declare(strict_types=1);

use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Configuration\CentrifugoOptions;
use BrowseHub\Configuration\ChallengeProfilesOptions;
use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Infrastructure\Challenges\ConfigChallengeProfileProvider;
use BrowseHub\Infrastructure\Repositories\WorkstationRepository;
use BrowseHub\ProxymaBridge\ReentrantCatalogAuthRunner;
use BrowseHub\ProxymaBridge\SyncBrowserProfileOnCatalogMutation;
use Illuminate\Contracts\Events\ShouldHandleEventsAfterCommit;
use Illuminate\Database\ConnectionInterface;
use Illuminate\Database\Query\Builder;
use Proxyma\Contracts\Catalog\CatalogQueries;
use Proxyma\Domain\Catalog\ActorRef;
use Proxyma\Domain\Catalog\CatalogMutationActor;
use Proxyma\Domain\Catalog\CredentialRef;
use Proxyma\Domain\Catalog\EgressIdentity;
use Proxyma\Domain\Catalog\Endpoint;
use Proxyma\Domain\Catalog\Events\EndpointCredentialsRotated;
use Proxyma\Domain\Catalog\Events\EndpointRetired;
use Proxyma\Domain\Catalog\Events\EndpointUpserted;
use Proxyma\Domain\Catalog\Events\RouteEnabledChanged;
use Proxyma\Domain\Catalog\Events\RouteProfileUpserted;
use Proxyma\Domain\Catalog\Events\RouteUpserted;
use Proxyma\Domain\Catalog\ProxyProtocol;
use Proxyma\Domain\Catalog\Route;
use Proxyma\Domain\Catalog\RouteKind;
use Proxyma\Domain\Catalog\RouteProfile;
use Proxyma\Domain\Execution\Uuid;
use Proxyma\Domain\Policy\TenantKey;
use Psr\Log\LoggerInterface;
use Psr\Log\NullLogger;

it('implements ShouldHandleEventsAfterCommit and processes all 6 Proxyma catalog mutation events', function (): void {
    $tenant = TenantKey::system();
    $endpointId = new Uuid('11111111-1111-4111-8111-111111111111');
    $routeId = new Uuid('22222222-2222-4222-8222-222222222222');
    $wsId = '33333333-3333-4333-8333-333333333333';

    $endpoint = new Endpoint(
        id: $endpointId,
        tenantKey: $tenant,
        protocol: ProxyProtocol::Http,
        host: '198.51.100.40',
        port: 3128,
        credential: new CredentialRef('ref-1', 2),
        revision: 3,
    );
    $route = new Route($routeId, $tenant, 'route-alpha', RouteKind::Proxy, $endpointId, true, new EgressIdentity('eg1'));
    $actor = new CatalogMutationActor(new ActorRef('system', 'cli'), 'sync');

    $catalog = Mockery::mock(CatalogQueries::class);
    $catalog->shouldReceive('routesForEndpoint')
        ->times(3)
        ->with($tenant, $endpointId)
        ->andReturn([$route]);

    $wsPluckBuilder = Mockery::mock(Builder::class);
    $wsPluckBuilder->shouldReceive('where')->andReturnSelf();
    $wsPluckBuilder->shouldReceive('pluck')->with('id')->twice()->andReturn(collect([]), collect([$wsId]));

    $emptySyncBuilder = Mockery::mock(Builder::class);
    $emptySyncBuilder->shouldReceive('whereIn')->andReturnSelf();
    $emptySyncBuilder->shouldReceive('orderBy')->andReturnSelf();
    $emptySyncBuilder->shouldReceive('lockForUpdate')->andReturnSelf();
    $emptySyncBuilder->shouldReceive('get')->andReturn(collect());

    $db = Mockery::mock(ConnectionInterface::class);
    $db->shouldReceive('transaction')->times(6)->andReturnUsing(static fn (Closure $cb) => $cb());
    $db->shouldReceive('table')->with('bh_profile_bindings')->andReturn($emptySyncBuilder);
    $db->shouldReceive('table')->with('bh_workstations')->andReturn($wsPluckBuilder);

    $proxyProvider = Mockery::mock(ProxyProvider::class);

    $logger = Mockery::mock(LoggerInterface::class);
    $logger->shouldReceive('warning')
        ->once()
        ->withArgs(static fn (string $msg): bool => str_contains($msg, 'RouteProfileUpserted'));

    $outbox = new ControlOutbox($db, new CentrifugoOptions(pushEnabled: false), $proxyProvider);
    $sync = new WorkstationSyncService(
        db: $db,
        workstations: new WorkstationRepository($db),
        proxyProvider: $proxyProvider,
        challengeProfiles: new ConfigChallengeProfileProvider(new ChallengeProfilesOptions),
        outbox: $outbox,
        logger: new NullLogger,
    );

    $listener = new SyncBrowserProfileOnCatalogMutation(
        auth: new ReentrantCatalogAuthRunner,
        catalog: $catalog,
        workstationSync: $sync,
        workstations: new WorkstationRepository($db),
        logger: $logger,
        tenant: $tenant,
    );

    expect($listener)->toBeInstanceOf(ShouldHandleEventsAfterCommit::class);

    // 1) created=true should be a no-op; created=false queries routesForEndpoint
    $listener->handleEndpointUpserted(new EndpointUpserted($endpoint, wasCreated: true, actor: $actor));
    $listener->handleEndpointUpserted(new EndpointUpserted($endpoint, wasCreated: false, actor: $actor));

    // 2) credentials rotated
    $listener->handleEndpointCredentialsRotated(new EndpointCredentialsRotated($endpoint, previousVersion: 1, actor: $actor));

    // 3) endpoint retired
    $listener->handleEndpointRetired(new EndpointRetired($endpoint, actor: $actor));

    // 4) route upserted & 5) route enabled changed
    $listener->handleRouteUpserted(new RouteUpserted($route, wasCreated: false, actor: $actor));
    $listener->handleRouteEnabledChanged(new RouteEnabledChanged($route, previousEnabled: false, actor: $actor));

    // 6) route profile upserted: empty pool -> no-op; failing workstation reconcile logs warning without throwing
    $profile = new RouteProfile(new Uuid('44444444-4444-4444-8444-444444444444'), $tenant, 'pool-alpha', [$routeId]);
    $listener->handleRouteProfileUpserted(new RouteProfileUpserted($profile, wasCreated: true, actor: $actor));
    $listener->handleRouteProfileUpserted(new RouteProfileUpserted($profile, wasCreated: false, actor: $actor));

    expect(true)->toBeTrue();
});

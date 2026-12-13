<?php

declare(strict_types=1);

use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Application\Tasks\TaskQueueService;
use BrowseHub\Application\Tasks\UploadLockGuard;
use BrowseHub\Configuration\CentrifugoOptions;
use BrowseHub\Configuration\ChallengeProfilesOptions;
use BrowseHub\Configuration\LocksOptions;
use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Core\Tests\CoreTestCase;
use BrowseHub\Domain\Dto\RouteDescriptor;
use BrowseHub\Errors\BrowseHubErrorCode;
use BrowseHub\Infrastructure\Challenges\ConfigChallengeProfileProvider;
use BrowseHub\Infrastructure\Repositories\WorkstationRepository;
use Illuminate\Database\Connection;
use Illuminate\Database\ConnectionInterface;
use Illuminate\Database\Query\Builder;
use Illuminate\Support\Str;
use Psr\Log\NullLogger;

uses(CoreTestCase::class);

it('enforces X-BrowseHub-Protocol v1 across all control and task endpoints with Cache-Control no-store', function (): void {
    $taskId = (string) Str::uuid();

    foreach ([
        ['GET', '/api/browsehub/v1/config'],
        ['POST', '/api/browsehub/v1/ack'],
        ['POST', '/api/browsehub/v1/tasks/next'],
        ['POST', "/api/browsehub/v1/tasks/{$taskId}/heartbeat"],
        ['POST', "/api/browsehub/v1/tasks/{$taskId}/fail"],
        ['POST', "/api/browsehub/v1/tasks/{$taskId}/upload"],
        ['POST', "/api/browsehub/v1/tasks/{$taskId}/multipart/start"],
        ['POST', "/api/browsehub/v1/tasks/{$taskId}/multipart/complete"],
    ] as [$method, $uri]) {
        $response = $this->withHeaders([
            'Accept' => 'application/json',
            'X-BrowseHub-Protocol' => '2',
        ])->json($method, $uri, []);

        $response->assertStatus(426)
            ->assertJsonPath('code', BrowseHubErrorCode::ProtocolUnsupported->wireCode());
        expect((string) $response->headers->get('Cache-Control'))->toContain('no-store');
    }
});

it('rejects malformed bearer tokens before querying DB and blocks untrusted Centrifugo proxy callers', function (): void {
    $res = $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer not-a-64-hex-token',
    ])->getJson('/api/browsehub/v1/config')
        ->assertStatus(401);
    expect((string) $res->headers->get('Cache-Control'))->toContain('no-store');

    $this->app->instance(CentrifugoOptions::class, CentrifugoOptions::fromArray([
        'proxy_token' => 'expected-centrifugo-secret',
    ]));

    $this->withHeaders(['Accept' => 'application/json'])
        ->postJson('/api/browsehub/v1/centrifugo/connect', [])
        ->assertStatus(403);

    $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Control-Proxy' => 'expected-centrifugo-secret',
        'Authorization' => 'Bearer invalid',
    ])->postJson('/api/browsehub/v1/centrifugo/connect', [])
        ->assertStatus(200)
        ->assertJsonPath('error.code', 103);

    $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Control-Proxy' => 'expected-centrifugo-secret',
        'Authorization' => 'Bearer invalid',
    ])->postJson('/api/browsehub/v1/centrifugo/rpc', ['user' => 'u', 'method' => 'browsehub:config'])
        ->assertStatus(200)
        ->assertJsonPath('result.data.status', 401);
});

it('builds dual-namespace outbox channels and emits configurationChanged rows inside transactions', function (): void {
    $insertedRows = [];

    $builder = Mockery::mock(Builder::class);
    $builder->shouldReceive('insert')->once()->andReturnUsing(function (array $rows) use (&$insertedRows): bool {
        $insertedRows = $rows;

        return true;
    });

    $db = Mockery::mock(ConnectionInterface::class);
    $db->shouldReceive('transactionLevel')->andReturn(1);
    $db->shouldReceive('table')->with('bh_control_outbox')->once()->andReturn($builder);

    $options = CentrifugoOptions::fromArray([
        'push_enabled' => true,
        'channel_namespaces' => ['browsehub', 'legacy_ws'],
        'partitions' => 4,
    ]);

    $provider = Mockery::mock(ProxyProvider::class);
    $outbox = new ControlOutbox($db, $options, $provider);

    $wsA = '11111111-1111-4111-8111-111111111111';
    $wsB = '22222222-2222-4222-8222-222222222222';
    $outbox->configurationChanged([$wsA, $wsA, $wsB], 'pool_updated');

    expect($outbox->channelsForWorkstation($wsA))->toBe([
        "browsehub:#{$wsA}",
        "legacy_ws:#{$wsA}",
    ])->and($insertedRows)->toHaveCount(2);

    $firstPayload = json_decode((string) $insertedRows[0]['payload'], true, flags: JSON_THROW_ON_ERROR);
    expect($insertedRows[0]['method'])->toBe('broadcast')
        ->and($firstPayload['channels'])->toBe(["browsehub:#{$wsA}", "legacy_ws:#{$wsA}"])
        ->and($firstPayload['data'])->toBe(['type' => 'sync_required', 'reason' => 'pool_updated']);

    // Writing outbox outside an active transaction fails fast.
    $noTxDb = Mockery::mock(ConnectionInterface::class);
    $noTxDb->shouldReceive('transactionLevel')->once()->andReturn(0);
    $outboxNoTx = new ControlOutbox($noTxDb, $options, $provider);
    expect(fn () => $outboxNoTx->configurationChanged([$wsA]))->toThrow(LogicException::class);
});

it('routes workAvailable across assigned route_pool_key and route_ref bindings', function (): void {
    $capturedOutbox = [];
    $wsId = '33333333-3333-4333-8333-333333333333';

    $joinBuilder = Mockery::mock(Builder::class);
    $joinBuilder->shouldReceive('join')->once()->andReturnSelf();
    $joinBuilder->shouldReceive('where')->andReturnSelf();
    $joinBuilder->shouldReceive('distinct')->once()->andReturnSelf();
    $joinBuilder->shouldReceive('pluck')->with('station.id')->once()->andReturn(collect([$wsId]));

    $insertBuilder = Mockery::mock(Builder::class);
    $insertBuilder->shouldReceive('insert')->once()->andReturnUsing(function (array $rows) use (&$capturedOutbox): bool {
        $capturedOutbox = $rows;

        return true;
    });

    $db = Mockery::mock(ConnectionInterface::class);
    $db->shouldReceive('transactionLevel')->andReturn(1);
    $db->shouldReceive('table')->with('bh_workstations as station')->once()->andReturn($joinBuilder);
    $db->shouldReceive('table')->with('bh_control_outbox')->once()->andReturn($insertBuilder);

    $provider = Mockery::mock(ProxyProvider::class);
    $provider->shouldReceive('listActiveRoutesForPool')
        ->with('pool-alpha', false)
        ->once()
        ->andReturn([
            new RouteDescriptor('route-1', 'r1', 1, 1, 1, false, true, false, false, false),
        ]);

    $outbox = new ControlOutbox($db, new CentrifugoOptions(pushEnabled: true), $provider);
    $outbox->workAvailable('pool-alpha');

    expect($capturedOutbox)->toHaveCount(1);
});

it('enforces UploadLockGuard advisory locking on pgsql connections and no-op otherwise', function (): void {
    $nonPg = Mockery::mock(ConnectionInterface::class);
    $guardNonPg = new UploadLockGuard($nonPg, new LocksOptions(uploadPrefix: 'browsehub.test:'));
    expect($guardNonPg->tryAcquire('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa'))->toBeTrue();
    $guardNonPg->release('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa');

    $pgConn = Mockery::mock(Connection::class);
    $pgConn->shouldReceive('getDriverName')->andReturn('pgsql');
    $pgConn->shouldReceive('selectOne')
        ->with('SELECT pg_try_advisory_lock(hashtextextended(?, 0)) AS acquired', ['browsehub.test:task-1'], false)
        ->once()
        ->andReturn((object) ['acquired' => false]);
    $pgConn->shouldReceive('select')
        ->with('SELECT pg_advisory_unlock(hashtextextended(?, 0))', ['browsehub.test:task-1'], false)
        ->once()
        ->andReturn([]);

    $guardPg = new UploadLockGuard($pgConn, new LocksOptions(uploadPrefix: 'browsehub.test:'));
    expect($guardPg->tryAcquire('task-1'))->toBeFalse();
    $guardPg->release('task-1');
});

it('builds WorkstationSyncService generation descriptors and enforces monotonic ack validation', function (): void {
    $db = Mockery::mock(ConnectionInterface::class);
    $provider = Mockery::mock(ProxyProvider::class);
    $outbox = new ControlOutbox($db, new CentrifugoOptions(pushEnabled: false), $provider);

    $sync = new WorkstationSyncService(
        db: $db,
        workstations: new WorkstationRepository($db),
        proxyProvider: $provider,
        challengeProfiles: new ConfigChallengeProfileProvider(new ChallengeProfilesOptions),
        outbox: $outbox,
        logger: new NullLogger,
    );

    expect($sync->compareGenerations('b1:r2:e3:c4', 'b1:r2:e3:c3'))->toBe(1)
        ->and($sync->compareGenerations('b1:r2:e3:c4', 'b2:r1:e1:c1'))->toBe(-1)
        ->and($sync->compareGenerations('b1:r2:e3:c4:unhealthy', 'b1:r2:e3:c4'))->toBe(0)
        ->and(fn () => app(TaskQueueService::class)->assertSafeOutboundUrl('http://0.0.0.0/test'))->toThrow(InvalidArgumentException::class);
});

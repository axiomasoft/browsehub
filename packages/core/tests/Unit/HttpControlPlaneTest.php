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
use BrowseHub\Domain\Enums\TransferMode;
use BrowseHub\Errors\BrowseHubErrorCode;
use BrowseHub\Infrastructure\Challenges\ConfigChallengeProfileProvider;
use BrowseHub\Infrastructure\Repositories\WorkstationRepository;
use BrowseHub\Laravel\Http\Controllers\TaskController;
use Illuminate\Database\Connection;
use Illuminate\Database\ConnectionInterface;
use Illuminate\Database\Query\Builder;
use Illuminate\Database\SQLiteConnection;
use Illuminate\Http\Request;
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

it('keeps BrowseHubErrorCode, error-codes.json, and api-error-vectors.json completely synchronized', function (): void {
    $catalogPath = dirname(__DIR__, 2).'/resources/contracts/error-codes.json';
    $fixturePath = dirname(__DIR__, 4).'/worker/tests/fixtures/api-error-vectors.json';

    expect(is_file($catalogPath))->toBeTrue()
        ->and(is_file($fixturePath))->toBeTrue();

    /** @var array{codes: list<array{code: string, status: int, retryable: bool, category: string}>} $catalog */
    $catalog = json_decode((string) file_get_contents($catalogPath), true, 512, JSON_THROW_ON_ERROR);
    /** @var array{direction: string, standard_codes: list<array{code: string, status: int, retryable: bool, category: string}>, vectors: list<array{name: string, status: int, body: string, expected_code: string|null}>} $fixture */
    $fixture = json_decode((string) file_get_contents($fixturePath), true, 512, JSON_THROW_ON_ERROR);

    expect($fixture['direction'])->toBe('php_to_rust');

    $enumByWire = [];
    foreach (BrowseHubErrorCode::cases() as $case) {
        $enumByWire[$case->wireCode()] = [
            'status' => $case->defaultStatus(),
            'retryable' => $case->isRetryable(),
            'category' => $case->category()->value,
        ];
        expect(BrowseHubErrorCode::fromWireCode($case->wireCode()))->toBe($case);
    }
    expect(BrowseHubErrorCode::fromWireCode('custom_waf_block'))->toBeNull();

    $catalogByWire = [];
    foreach ($catalog['codes'] as $entry) {
        $wire = substr($entry['code'], strlen('browsehub.'));
        $catalogByWire[$wire] = [
            'status' => $entry['status'],
            'retryable' => $entry['retryable'],
            'category' => $entry['category'],
        ];
    }

    $fixtureByWire = [];
    foreach ($fixture['standard_codes'] as $entry) {
        $fixtureByWire[$entry['code']] = [
            'status' => $entry['status'],
            'retryable' => $entry['retryable'],
            'category' => $entry['category'],
        ];
    }

    ksort($enumByWire);
    ksort($catalogByWire);
    ksort($fixtureByWire);

    expect($catalogByWire)->toBe($enumByWire)
        ->and($fixtureByWire)->toBe($enumByWire);

    $vectorCodes = [];
    foreach ($fixture['vectors'] as $vector) {
        if ($vector['expected_code'] !== null) {
            $vectorCodes[$vector['expected_code']] = true;
        }
    }

    foreach (array_keys($enumByWire) as $wireCode) {
        expect($vectorCodes)->toHaveKey($wireCode, "Missing fixture vector for standard code '{$wireCode}'");
    }
});

it('emits structured BrowseHubErrorCode wire values for task API header and validation errors', function (): void {
    $wsId = (string) Str::uuid();
    $token = str_repeat('a', 64);
    $tokenHash = hash('sha256', $token);

    $pdo = new PDO('sqlite::memory:');
    $pdo->setAttribute(PDO::ATTR_ERRMODE, PDO::ERRMODE_EXCEPTION);
    $sqlite = new SQLiteConnection($pdo, ':memory:', '', ['name' => 'sqlite_hc']);
    $this->app['db']->extend('sqlite_hc_driver', static fn (): SQLiteConnection => $sqlite);
    config()->set('database.connections.sqlite_hc', [
        'driver' => 'sqlite_hc_driver',
        'database' => ':memory:',
    ]);
    $this->app['db']->purge('sqlite_hc');

    $sqlite->statement(<<<'SQL'
        CREATE TABLE bh_workstations (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            token_hash TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1,
            route_pool_key TEXT NULL
        )
    SQL);
    $sqlite->table('bh_workstations')->insert([
        'id' => $wsId,
        'name' => 'ws-unit',
        'token_hash' => $tokenHash,
        'enabled' => 1,
        'route_pool_key' => 'pool-alpha',
    ]);

    $provider = Mockery::mock(ProxyProvider::class);
    $outbox = new ControlOutbox($sqlite, new CentrifugoOptions(pushEnabled: false), $provider);
    $sync = new WorkstationSyncService(
        db: $sqlite,
        workstations: new WorkstationRepository($sqlite),
        proxyProvider: $provider,
        challengeProfiles: new ConfigChallengeProfileProvider(new ChallengeProfilesOptions),
        outbox: $outbox,
        logger: new NullLogger,
    );
    $this->app->instance(WorkstationSyncService::class, $sync);

    $taskId = (string) Str::uuid();
    $baseHeaders = [
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$token,
    ];

    $this->withHeaders($baseHeaders)
        ->postJson("/api/browsehub/v1/tasks/{$taskId}/heartbeat", ['profile_name' => 'p01'])
        ->assertStatus(422)
        ->assertJsonPath('code', BrowseHubErrorCode::InvalidLeaseAttempt->wireCode());

    $this->withHeaders($baseHeaders + ['Content-Type' => 'text/plain'])
        ->call('POST', "/api/browsehub/v1/tasks/{$taskId}/upload", [], [], [], [
            'HTTP_ACCEPT' => 'application/json',
            'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
            'HTTP_AUTHORIZATION' => 'Bearer '.str_repeat('a', 64),
            'CONTENT_TYPE' => 'text/plain',
        ], 'x')
        ->assertStatus(422)
        ->assertJsonPath('code', BrowseHubErrorCode::InvalidContentType->wireCode());

    $this->call('POST', "/api/browsehub/v1/tasks/{$taskId}/upload", [], [], [], [
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
        'HTTP_AUTHORIZATION' => 'Bearer '.str_repeat('a', 64),
        'CONTENT_TYPE' => 'application/octet-stream',
        'HTTP_X_CONTENT_SHA256' => 'BAD',
    ], 'x')
        ->assertStatus(422)
        ->assertJsonPath('code', BrowseHubErrorCode::InvalidSha256Header->wireCode());

    $this->call('POST', "/api/browsehub/v1/tasks/{$taskId}/upload", [], [], [], [
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
        'HTTP_AUTHORIZATION' => 'Bearer '.str_repeat('a', 64),
        'CONTENT_TYPE' => 'application/octet-stream',
        'HTTP_X_CONTENT_SHA256' => str_repeat('a', 64),
        'HTTP_X_TRANSFER_MODE' => 'invalid_mode',
    ], 'x')
        ->assertStatus(422)
        ->assertJsonPath('code', BrowseHubErrorCode::InvalidTransferMode->wireCode());

    $this->call('POST', "/api/browsehub/v1/tasks/{$taskId}/upload", [], [], [], [
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
        'HTTP_AUTHORIZATION' => 'Bearer '.str_repeat('a', 64),
        'CONTENT_TYPE' => 'application/octet-stream',
        'HTTP_X_CONTENT_SHA256' => str_repeat('a', 64),
        'HTTP_X_TRANSFER_MODE' => TransferMode::BrowserDownload->value,
        'HTTP_X_PROFILE_NAME' => 'INVALID PROFILE',
    ], 'x')
        ->assertStatus(422)
        ->assertJsonPath('code', BrowseHubErrorCode::InvalidProfileName->wireCode());

    $invalidLengthReq = Request::create("/api/browsehub/v1/tasks/{$taskId}/upload", 'POST', server: [
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
        'HTTP_AUTHORIZATION' => 'Bearer '.$token,
        'CONTENT_TYPE' => 'application/octet-stream',
        'HTTP_X_CONTENT_SHA256' => str_repeat('a', 64),
        'HTTP_X_TRANSFER_MODE' => TransferMode::BrowserDownload->value,
        'HTTP_X_PROFILE_NAME' => 'p01',
        'HTTP_X_BROWSEHUB_LEASE_ATTEMPT' => '1',
        'CONTENT_LENGTH' => 'abc',
    ], content: 'x');
    $invalidLengthRes = $this->app->make(TaskController::class)->upload($invalidLengthReq, $taskId);
    expect($invalidLengthRes->getStatusCode())->toBe(422)
        ->and($invalidLengthRes->getData(true))->toHaveKey('code', BrowseHubErrorCode::InvalidContentLength->wireCode());

    $this->call('POST', "/api/browsehub/v1/tasks/{$taskId}/upload", [], [], [], [
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
        'HTTP_AUTHORIZATION' => 'Bearer '.str_repeat('a', 64),
        'CONTENT_TYPE' => 'application/octet-stream',
        'HTTP_X_CONTENT_SHA256' => str_repeat('a', 64),
        'HTTP_X_TRANSFER_MODE' => TransferMode::BrowserDownload->value,
        'HTTP_X_PROFILE_NAME' => 'p01',
        'HTTP_X_BROWSEHUB_LEASE_ATTEMPT' => '1',
        'CONTENT_LENGTH' => '1',
        'HTTP_X_FILENAME_BASE64' => '%%%not-base64%%%',
    ], 'x')
        ->assertStatus(422)
        ->assertJsonPath('code', BrowseHubErrorCode::InvalidFilenameHeader->wireCode());

    $this->withHeaders($baseHeaders)
        ->postJson("/api/browsehub/v1/tasks/{$taskId}/multipart/start", [])
        ->assertStatus(404)
        ->assertJsonPath('code', BrowseHubErrorCode::MultipartDisabled->wireCode());
});

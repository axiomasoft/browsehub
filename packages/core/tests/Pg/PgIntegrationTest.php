<?php

declare(strict_types=1);

use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Application\Tasks\TaskQueueService;
use BrowseHub\Contracts\Tasks\TaskLeaseGate;
use BrowseHub\Core\Tests\Support\PgTestCase;
use BrowseHub\Domain\Dto\EnqueueTaskRequest;
use BrowseHub\Domain\Enums\OperationKind;
use BrowseHub\Domain\Enums\TaskStatus;
use BrowseHub\Errors\BrowseHubErrorCode;
use BrowseHub\Infrastructure\Eloquent\Task;
use BrowseHub\Infrastructure\Repositories\TaskRepository;
use Illuminate\Database\Query\Builder;
use Illuminate\Support\Facades\Storage;
use Illuminate\Support\Str;

require_once __DIR__.'/../Support/PgTestCase.php';

uses(PgTestCase::class)->group('pg');

it('keeps migration anchor guards idempotent when re-executed on already migrated tables', function (): void {
    $migrationFiles = glob(dirname(__DIR__, 2).'/database/migrations/*.php');
    expect($migrationFiles)->toBeArray()->and(count($migrationFiles))->toBe(3);

    sort($migrationFiles);
    foreach ($migrationFiles as $file) {
        $migration = require $file;
        $migration->up();
    }

    expect($this->db->getSchemaBuilder()->hasTable('bh_workstations'))->toBeTrue()
        ->and($this->db->getSchemaBuilder()->hasTable('bh_profile_bindings'))->toBeTrue()
        ->and($this->db->getSchemaBuilder()->hasTable('bh_tasks'))->toBeTrue()
        ->and($this->db->getSchemaBuilder()->hasTable('bh_control_outbox'))->toBeTrue();
});

it('enforces idempotent TaskQueueService enqueue while active and creates fresh task after completion', function (): void {
    $queue = app(TaskQueueService::class);

    $req = new EnqueueTaskRequest(
        consumerKey: 'consumer-alpha',
        consumerRef: 'job-101',
        idempotencyKey: 'doc-key-1',
        operationKind: OperationKind::Fetch,
        namespace: 'default',
        targetUrl: 'https://cdn.example.test/files/report.pdf',
        refererUrl: 'https://cdn.example.test/portal',
        allowedRedirectHosts: ['cdn.example.test'],
        expectedFilename: 'report.pdf',
        routePoolKey: 'pool-alpha',
        challengeProfileKey: null,
        allowHtml: false,
        maxBytes: 1024 * 1024,
        contextPayload: ['source' => 'unit-test'],
    );

    $first = $queue->enqueue($req);
    $second = $queue->enqueue($req);

    expect($first->created)->toBeTrue()
        ->and($second->created)->toBeFalse()
        ->and($second->task->id)->toBe($first->task->id);

    $this->db->table('bh_tasks')->where('id', $first->task->id)->update(['status' => TaskStatus::Failed->value]);

    $third = $queue->enqueue($req);
    expect($third->created)->toBeTrue()
        ->and($third->task->id)->not->toBe($first->task->id);
});

it('scans past TaskLeaseGate-filtered rows inside the CTE without FIFO head-of-line starvation', function (): void {
    $gate = new class implements TaskLeaseGate
    {
        public function applyClaimFilter(Builder $query, string $workstationId, string $profileName, ?string $bindingNamespace): void
        {
            $query->where('t.consumer_ref', '!=', 'blocked-top');
        }
    };
    $this->app->instance(TaskLeaseGate::class, $gate);

    $queue = app(TaskQueueService::class);
    $sync = app(WorkstationSyncService::class);
    $ws = $sync->registerWorkstation('ws-gate', 'pool-alpha');

    $blockedId = $queue->enqueue(new EnqueueTaskRequest('c1', 'blocked-top', 'k1', OperationKind::Fetch, 'default', 'https://cdn.example.test/1.pdf', null, null, null, 'pool-alpha'))->task->id;
    $eligibleId = $queue->enqueue(new EnqueueTaskRequest('c1', 'eligible-next', 'k2', OperationKind::Fetch, 'default', 'https://cdn.example.test/2.pdf', null, null, null, 'pool-alpha'))->task->id;

    $claimed = app(TaskRepository::class)->claimNext(
        workstationId: $ws['workstation_id'],
        profileName: 'p01',
        poolKeys: ['pool-alpha'],
        allowedOperations: [OperationKind::Fetch->value],
        bindingNamespace: 'default',
        leaseSeconds: 120,
    );

    expect($claimed)->toBeInstanceOf(Task::class)
        ->and($claimed?->id)->toBe($eligibleId);

    $blockedRow = Task::on('pgsql')->find($blockedId);
    expect($blockedRow?->status)->toBe(TaskStatus::Pending);
});

it('executes full HTTP v1 control-plane, task upload guards, Centrifugo connect dual subs, and RPC against PG17', function (): void {
    $sync = app(WorkstationSyncService::class);
    $ws = $sync->registerWorkstation('ws-http', 'pool-alpha');
    $sync->bindProfile($ws['workstation_id'], 'p01', 'route-a');
    $token = $ws['token'];

    // Centrifugo connect exposes dual channel namespaces
    $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Control-Proxy' => 'pg-centrifugo-proxy-secret',
        'Authorization' => 'Bearer '.$token,
    ])->postJson('/api/browsehub/v1/centrifugo/connect', [])
        ->assertStatus(200)
        ->assertJsonPath('result.user', $ws['workstation_id'])
        ->assertJsonStructure([
            'result' => [
                'subs' => [
                    'browsehub:#'.$ws['workstation_id'],
                    'control_alt:#'.$ws['workstation_id'],
                ],
            ],
        ]);

    // GET /config + POST /ack
    $cfgRes = $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$token,
    ])->getJson('/api/browsehub/v1/config')->assertStatus(200);

    $desiredGen = (string) $cfgRes->json('profiles.0.desired_generation');
    expect($desiredGen)->toStartWith('b1:r2:e3:c4');

    $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$token,
    ])->postJson('/api/browsehub/v1/ack', [
        'profiles' => [[
            'profile_name' => 'p01',
            'route_ref' => 'route-a',
            'desired_generation' => $desiredGen,
            'applied_generation' => $desiredGen,
            'apply_status' => 'applied',
        ]],
    ])->assertStatus(200)->assertJsonPath('updated', 1);

    // Enqueue task -> lease via Centrifugo RPC browsehub:next
    $task = app(TaskQueueService::class)->enqueue(new EnqueueTaskRequest(
        consumerKey: 'consumer-http',
        consumerRef: 'doc-77',
        idempotencyKey: 'k-77',
        operationKind: OperationKind::Fetch,
        namespace: 'default',
        targetUrl: 'https://cdn.example.test/doc.pdf',
        refererUrl: null,
        allowedRedirectHosts: null,
        expectedFilename: 'doc.pdf',
        routePoolKey: 'pool-alpha',
        challengeProfileKey: null,
        allowHtml: false,
        maxBytes: 100,
    ))->task;

    $rpcNext = $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Control-Proxy' => 'pg-centrifugo-proxy-secret',
        'Authorization' => 'Bearer '.$token,
    ])->postJson('/api/browsehub/v1/centrifugo/rpc', [
        'user' => $ws['workstation_id'],
        'method' => 'browsehub:next',
        'data' => [
            'profile_name' => 'p01',
            'route_pool_key' => 'pool-alpha',
            'applied_generation' => $desiredGen,
        ],
    ])->assertStatus(200)
        ->assertJsonPath('result.data.status', 200)
        ->assertJsonPath('result.data.body.task_id', $task->id)
        ->assertJsonPath('result.data.body.lease_attempt', 1);

    expect($rpcNext->json('result.data.body.allowed_redirect_hosts'))->toContain('cdn.example.test');

    // Heartbeat attempt=1
    $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$token,
        'X-BrowseHub-Lease-Attempt' => '1',
    ])->postJson("/api/browsehub/v1/tasks/{$task->id}/heartbeat", [
        'profile_name' => 'p01',
        'bytes_transferred' => 12,
    ])->assertStatus(200);

    // Upload 411 missing Content-Length, 413 > max_bytes, 422 sha256_mismatch, then 200 valid PDF
    $this->call('POST', "/api/browsehub/v1/tasks/{$task->id}/upload", [], [], [], [
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
        'HTTP_AUTHORIZATION' => 'Bearer '.$token,
        'CONTENT_TYPE' => 'application/octet-stream',
        'HTTP_X_CONTENT_SHA256' => hash('sha256', '%PDF-1.4 ok'),
        'HTTP_X_TRANSFER_MODE' => 'extension',
        'HTTP_X_PROFILE_NAME' => 'p01',
        'HTTP_X_BROWSEHUB_LEASE_ATTEMPT' => '1',
    ], '%PDF-1.4 ok')->assertStatus(411);

    $over = str_repeat('A', 120);
    $this->call('POST', "/api/browsehub/v1/tasks/{$task->id}/upload", [], [], [], [
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
        'HTTP_AUTHORIZATION' => 'Bearer '.$token,
        'CONTENT_TYPE' => 'application/octet-stream',
        'CONTENT_LENGTH' => (string) strlen($over),
        'HTTP_X_CONTENT_SHA256' => hash('sha256', $over),
        'HTTP_X_TRANSFER_MODE' => 'extension',
        'HTTP_X_PROFILE_NAME' => 'p01',
        'HTTP_X_BROWSEHUB_LEASE_ATTEMPT' => '1',
    ], $over)->assertStatus(413)->assertJsonPath('code', BrowseHubErrorCode::PayloadTooLarge->wireCode());

    $pdf = '%PDF-1.4 binary payload';
    $this->call('POST', "/api/browsehub/v1/tasks/{$task->id}/upload", [], [], [], [
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
        'HTTP_AUTHORIZATION' => 'Bearer '.$token,
        'CONTENT_TYPE' => 'application/octet-stream',
        'CONTENT_LENGTH' => (string) strlen($pdf),
        'HTTP_X_CONTENT_SHA256' => str_repeat('0', 64),
        'HTTP_X_TRANSFER_MODE' => 'extension',
        'HTTP_X_PROFILE_NAME' => 'p01',
        'HTTP_X_BROWSEHUB_LEASE_ATTEMPT' => '1',
    ], $pdf)->assertStatus(422)->assertJsonPath('code', BrowseHubErrorCode::Sha256Mismatch->wireCode());

    $okUpload = $this->call('POST', "/api/browsehub/v1/tasks/{$task->id}/upload", [], [], [], [
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
        'HTTP_AUTHORIZATION' => 'Bearer '.$token,
        'CONTENT_TYPE' => 'application/octet-stream',
        'CONTENT_LENGTH' => (string) strlen($pdf),
        'HTTP_X_CONTENT_SHA256' => hash('sha256', $pdf),
        'HTTP_X_TRANSFER_MODE' => 'extension',
        'HTTP_X_PROFILE_NAME' => 'p01',
        'HTTP_X_BROWSEHUB_LEASE_ATTEMPT' => '1',
        'HTTP_X_ARTIFACT_FILENAME' => 'doc.pdf',
    ], $pdf)->assertStatus(200);

    $artifactRef = (string) $okUpload->json('artifact_ref');
    expect(Storage::disk('local')->exists($artifactRef))->toBeTrue();

    // Disabled workstation gets 403 workstation_disabled
    $sync->disableWorkstation($ws['workstation_id']);
    $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$token,
    ])->getJson('/api/browsehub/v1/config')
        ->assertStatus(403)
        ->assertJsonPath('code', BrowseHubErrorCode::WorkstationDisabled->wireCode());

    // ControlOutbox emits transactional rows + crc32 partitions on disableWorkstation
    $outbox = app(ControlOutbox::class);
    $rows = $this->db->table('bh_control_outbox')->get();
    expect($rows)->not->toBeEmpty()
        ->and($outbox->partitionFor($ws['workstation_id']))->toBeGreaterThanOrEqual(0)->toBeLessThan(4);

    // Keep neutral UUID check clean
    expect(Str::isUuid((string) $okUpload->json('task_id')))->toBeTrue();
});

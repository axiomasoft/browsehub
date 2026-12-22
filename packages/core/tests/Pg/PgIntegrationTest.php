<?php

declare(strict_types=1);

use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Application\Tasks\TaskQueueService;
use BrowseHub\Configuration\LocksOptions;
use BrowseHub\Configuration\TasksOptions;
use BrowseHub\Contracts\Tasks\TaskLeaseGate;
use BrowseHub\Contracts\Tasks\TaskLifecycleObserver;
use BrowseHub\Core\Tests\Support\PgTestCase;
use BrowseHub\Domain\Dto\EnqueueTaskRequest;
use BrowseHub\Domain\Dto\StagedArtifact;
use BrowseHub\Domain\Dto\StoredArtifact;
use BrowseHub\Domain\Enums\OperationKind;
use BrowseHub\Domain\Enums\TaskStatus;
use BrowseHub\Domain\Enums\TransferMode;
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
    expect($migrationFiles)->toBeArray()->and(count($migrationFiles))->toBe(4);

    sort($migrationFiles);
    foreach ($migrationFiles as $file) {
        $migration = require $file;
        $migration->up();
    }

    expect($this->db->getSchemaBuilder()->hasTable('bh_workstations'))->toBeTrue()
        ->and($this->db->getSchemaBuilder()->hasTable('bh_profile_bindings'))->toBeTrue()
        ->and($this->db->getSchemaBuilder()->hasTable('bh_tasks'))->toBeTrue()
        ->and($this->db->getSchemaBuilder()->hasTable('bh_task_upload_locks'))->toBeTrue()
        ->and($this->db->getSchemaBuilder()->hasTable('bh_control_outbox'))->toBeTrue();
});

it('enforces idempotent TaskQueueService enqueue while active and creates fresh task after completion', function (): void {
    $queue = app(TaskQueueService::class);

    $req = new EnqueueTaskRequest(
        consumerKey: 'consumer-alpha',
        consumerRef: 'job-101',
        idempotencyKey: 'doc-key-1',
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/files/report.pdf',
        routePoolKey: 'pool-alpha',
        namespace: 'default',
        refererUrl: 'https://cdn.example.test/portal',
        allowedRedirectHosts: ['cdn.example.test'],
        expectedFilename: 'report.pdf',
        allowHtml: false,
        maxBytes: 1024 * 1024,
        contextPayload: ['source' => 'unit-test'],
    );

    $first = $this->db->transaction(static fn () => $queue->enqueue($req));
    $second = $this->db->transaction(static fn () => $queue->enqueue($req));

    expect($first->created)->toBeTrue()
        ->and($second->created)->toBeFalse()
        ->and($second->task->id)->toBe($first->task->id);

    $this->db->table('bh_tasks')->where('id', $first->task->id)->update(['status' => TaskStatus::Failed->value]);

    $third = $this->db->transaction(static fn () => $queue->enqueue($req));
    expect($third->created)->toBeTrue()
        ->and($third->task->id)->not->toBe($first->task->id);
});

it('scans past TaskLeaseGate-filtered rows inside the CTE without FIFO head-of-line starvation', function (): void {
    $gate = new class implements TaskLeaseGate
    {
        public function applyClaimFilter(Builder $query, string $tasksAlias): void
        {
            $query->where($tasksAlias.'.consumer_ref', '!=', 'blocked-top');
        }

        public function isClaimableLocked(Task $task): bool
        {
            return true;
        }
    };
    $this->app->instance(TaskLeaseGate::class, $gate);

    $queue = app(TaskQueueService::class);
    $sync = app(WorkstationSyncService::class);
    $ws = $sync->registerWorkstation('ws-gate', 'pool-alpha');

    [$blockedId, $eligibleId] = $this->db->transaction(static fn (): array => [
        $queue->enqueue(new EnqueueTaskRequest(
            consumerKey: 'c1',
            consumerRef: 'blocked-top',
            idempotencyKey: 'k1',
            operationKind: OperationKind::FetchBinary,
            targetUrl: 'https://cdn.example.test/1.pdf',
            routePoolKey: 'pool-alpha',
            namespace: 'default',
        ))->task->id,
        $queue->enqueue(new EnqueueTaskRequest(
            consumerKey: 'c1',
            consumerRef: 'eligible-next',
            idempotencyKey: 'k2',
            operationKind: OperationKind::FetchBinary,
            targetUrl: 'https://cdn.example.test/2.pdf',
            routePoolKey: 'pool-alpha',
            namespace: 'default',
        ))->task->id,
    ]);

    $claimed = app(TaskRepository::class)->claimNext(
        workstationId: $ws['workstation_id'],
        profileName: 'p01',
        poolKeys: ['pool-alpha'],
        allowedOperations: [OperationKind::FetchBinary->value],
        bindingNamespace: 'default',
        leaseSeconds: 120,
    );

    expect($claimed)->toBeInstanceOf(Task::class)
        ->and($claimed?->id)->toBe($eligibleId);

    $blockedRow = Task::on('pgsql')->find($blockedId);
    expect($blockedRow?->status)->toBe(TaskStatus::Pending);
});

it('rejects uploads if the owner became ineligible after claim or while staging', function (): void {
    $gate = new class implements TaskLeaseGate
    {
        public bool $ownerActive = true;

        public function applyClaimFilter(Builder $query, string $tasksAlias): void
        {
            if (! $this->ownerActive) {
                $query->whereRaw('1 = 0');
            }
        }

        public function isClaimableLocked(Task $task): bool
        {
            return $this->ownerActive;
        }
    };
    $this->app->instance(TaskLeaseGate::class, $gate);
    $repo = app(TaskRepository::class);
    $queue = app(TaskQueueService::class);
    $ws = app(WorkstationSyncService::class)->registerWorkstation('ws-upload-owner', 'pool-alpha');
    $task = $this->db->transaction(static fn () => $queue->enqueue(new EnqueueTaskRequest(
        consumerKey: 'owner-test',
        consumerRef: 'work-1',
        idempotencyKey: 'upload-1',
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/files/report.pdf',
        routePoolKey: 'pool-alpha',
    ))->task);
    $claimed = $repo->claimNext($ws['workstation_id'], 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
    expect($claimed?->id)->toBe($task->id)
        ->and($repo->checkUploadOwnership($task->id, $ws['workstation_id'], 'p01', 1)['outcome'])->toBe('ok');

    $gate->ownerActive = false;
    $staged = new StagedArtifact('bh-pg-tests/tmp/upload-1', hash('sha256', 'x'), 1, 'report.pdf', 'application/pdf');
    expect($repo->checkUploadOwnership($task->id, $ws['workstation_id'], 'p01', 1)['outcome'])->toBe('lease_superseded')
        ->and($repo->markUploaded($task->id, $ws['workstation_id'], 'p01', 1, $staged, TransferMode::BrowserDownload->value)['outcome'])->toBe('lease_superseded')
        ->and($repo->findById($task->id)?->status)->toBe(TaskStatus::Leased)
        ->and($repo->findById($task->id)?->artifact_ref)->toBeNull();
});

it('attributes lifecycle events to the last lease without retaining an assignment', function (bool $upload): void {
    $observer = new class implements TaskLifecycleObserver
    {
        public ?Task $event = null;

        public function lockBeforeTask(Task $task, ?StagedArtifact $staged): void {}

        public function onUploaded(Task $task, StoredArtifact $artifact): void
        {
            $this->event = $task;
        }

        public function onFailed(Task $task, string $errorCode, ?string $detail): void
        {
            $this->event = $task;
        }

        public function onConsumed(Task $task): void {}
    };
    $repo = new TaskRepository($this->db, app(TasksOptions::class), new LocksOptions, app(ControlOutbox::class), observer: $observer);
    $queue = app(TaskQueueService::class);
    $id = app(WorkstationSyncService::class)->registerWorkstation('ws-attribution', 'pool-alpha')['workstation_id'];
    $task = $this->db->transaction(static fn () => $queue->enqueue(new EnqueueTaskRequest(
        consumerKey: 'observer-test',
        consumerRef: 'work-1',
        idempotencyKey: 'event-1',
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/files/report.pdf',
        routePoolKey: 'pool-alpha',
    ))->task);
    expect($repo->claimNext($id, 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120)?->id)->toBe($task->id);
    if ($upload) {
        $staged = new StagedArtifact('bh-pg-tests/tmp/upload-1', hash('sha256', 'x'), 1, 'report.pdf', 'application/pdf');
        $result = $repo->markUploaded($task->id, $id, 'p01', 1, $staged, TransferMode::BrowserDownload->value);
        expect($result['outcome'])->toBe('uploaded')->and($result['task']->assigned_workstation_id)->toBeNull();
    } else {
        expect($repo->markFailed($task->id, $id, 'p01', 1, 'timeout', null, false)['outcome'])->toBe('failed');
    }
    expect($observer->event?->assigned_workstation_id)->toBe($id)
        ->and($observer->event?->assigned_profile_name)->toBe('p01')
        ->and($observer->event?->status)->toBe($upload ? TaskStatus::Uploaded : TaskStatus::Failed)
        ->and($repo->findById($task->id)?->assigned_workstation_id)->toBeNull()
        ->and($repo->findById($task->id)?->assigned_profile_name)->toBeNull();
})->with([false, true]);

it('fences expired attempts after grace and still accepts late arrivals within grace', function (): void {
    $repo = app(TaskRepository::class);
    $queue = app(TaskQueueService::class);
    $id = app(WorkstationSyncService::class)->registerWorkstation('ws-expiry', 'pool-alpha')['workstation_id'];
    $enqueue = fn (string $ref): Task => $this->db->transaction(static fn () => $queue->enqueue(new EnqueueTaskRequest(
        consumerKey: 'expiry-test',
        consumerRef: $ref,
        idempotencyKey: $ref,
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/files/report.pdf',
        routePoolKey: 'pool-alpha',
    ))->task);
    $task = $enqueue('one');
    $claim = static fn (): ?Task => $repo->claimNext($id, 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
    expect($claim()?->id)->toBe($task->id);
    $age = fn (int $seconds): int => $this->db->update(
        'UPDATE bh_tasks SET lease_until = clock_timestamp() - make_interval(secs => ?) WHERE id = ?',
        [$seconds, $task->id],
    );

    $age(5);
    expect($repo->checkUploadOwnership($task->id, $id, 'p01', 1)['outcome'])->toBe('ok')
        ->and($repo->saveMultipartSession($task->id, $id, 'p01', 1, ['step' => 1]))->toBeTrue()
        ->and($repo->renewLease($task->id, $id, 'p01', 1, 120, 10)['outcome'])->toBe('renewed');

    $age(app(TasksOptions::class)->leaseGraceSeconds + 5);
    $staged = new StagedArtifact('bh-pg-tests/tmp/upload-1', hash('sha256', 'x'), 1, 'report.pdf', 'application/pdf');
    expect($repo->renewLease($task->id, $id, 'p01', 1, 120, 20)['outcome'])->toBe('lease_superseded')
        ->and($repo->checkUploadOwnership($task->id, $id, 'p01', 1)['outcome'])->toBe('lease_superseded')
        ->and($repo->saveMultipartSession($task->id, $id, 'p01', 1, ['step' => 2]))->toBeFalse()
        ->and($repo->markUploaded($task->id, $id, 'p01', 1, $staged, TransferMode::BrowserDownload->value)['outcome'])->toBe('lease_superseded')
        ->and($repo->markFailed($task->id, $id, 'p01', 1, 'timeout', null, false)['outcome'])->toBe('lease_superseded');

    $stillLeased = $repo->findById($task->id);
    expect($stillLeased?->status)->toBe(TaskStatus::Leased)
        ->and($stillLeased?->bytes_transferred)->toBe(10)
        ->and($stillLeased?->multipart_upload)->toBe(['step' => 1])
        ->and($stillLeased?->artifact_ref)->toBeNull();

    $newAttempt = $claim();
    expect($newAttempt?->id)->toBe($task->id)
        ->and($newAttempt?->attempts)->toBe(2)
        ->and($repo->renewLease($task->id, $id, 'p01', 1, 120, 30)['outcome'])->toBe('lease_superseded');

    $other = $enqueue('two');
    $age(5);
    expect($claim())->toBeNull()
        ->and($repo->findById($other->id)?->status)->toBe(TaskStatus::Pending)
        ->and($repo->markFailed($task->id, $id, 'p01', 2, 'timeout', null, false)['outcome'])->toBe('failed');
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

    $p01Profile = collect($cfgRes->json('profiles'))->firstWhere('profile_name', 'p01');
    expect($p01Profile)->toBeArray();
    $desiredGen = (string) ($p01Profile['desired_generation'] ?? '');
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

    foreach (['b0:r2:e3:c4', 'b2:r2:e3:c4', $desiredGen.':unhealthy'] as $otherGeneration) {
        $ack = $sync->recordAckBatch($ws['workstation_id'], [[
            'profile_name' => 'p01',
            'desired_generation' => $desiredGen,
            'applied_generation' => $otherGeneration,
            'apply_status' => 'applied',
        ]]);
        expect($ack['updated'])->toBe(0)
            ->and($sync->checkClaimEligibility($ws['workstation_id'], 'p01', 'pool-alpha', $otherGeneration)['eligible'])->toBeFalse()
            ->and($sync->checkClaimEligibility($ws['workstation_id'], 'p01', 'pool-alpha', $desiredGen)['eligible'])->toBeTrue();
    }

    // Enqueue task -> lease via Centrifugo RPC browsehub:next
    $task = $this->db->transaction(static fn () => app(TaskQueueService::class)->enqueue(new EnqueueTaskRequest(
        consumerKey: 'consumer-http',
        consumerRef: 'doc-77',
        idempotencyKey: 'k-77',
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/doc.pdf',
        routePoolKey: 'pool-alpha',
        namespace: 'default',
        allowedRedirectHosts: [],
        expectedFilename: 'doc.pdf',
        allowHtml: false,
        maxBytes: 100,
    ))->task);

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
        ->assertJsonPath('result.data.body.task.id', $task->id)
        ->assertJsonPath('result.data.body.task.lease_attempt', 1);

    expect($rpcNext->json('result.data.body.task.allowed_redirect_hosts'))->toContain('cdn.example.test');

    // A heartbeat must not revive the attempt after its grace period.
    $this->db->update(
        'UPDATE bh_tasks SET lease_until = clock_timestamp() - make_interval(secs => ?) WHERE id = ?',
        [app(TasksOptions::class)->leaseGraceSeconds + 5, $task->id],
    );
    $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$token,
        'X-BrowseHub-Lease-Attempt' => '1',
    ])->postJson("/api/browsehub/v1/tasks/{$task->id}/heartbeat", [
        'profile_name' => 'p01',
    ])->assertStatus(409);

    // Heartbeat attempt=1 within grace
    $this->db->update("UPDATE bh_tasks SET lease_until = clock_timestamp() - interval '5 seconds' WHERE id = ?", [$task->id]);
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
        'HTTP_X_TRANSFER_MODE' => TransferMode::BrowserDownload->value,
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
        'HTTP_X_TRANSFER_MODE' => TransferMode::BrowserDownload->value,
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
        'HTTP_X_TRANSFER_MODE' => TransferMode::BrowserDownload->value,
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
        'HTTP_X_TRANSFER_MODE' => TransferMode::BrowserDownload->value,
        'HTTP_X_PROFILE_NAME' => 'p01',
        'HTTP_X_BROWSEHUB_LEASE_ATTEMPT' => '1',
        'HTTP_X_FILENAME_BASE64' => base64_encode('doc.pdf'),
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

it('returns identical v1 HTTP responses for all five recordFailure outcomes without leaking foreign task state', function (): void {
    $sync = app(WorkstationSyncService::class);
    $queue = app(TaskQueueService::class);
    $repo = app(TaskRepository::class);

    $wsA = $sync->registerWorkstation('ws-fail-a', 'pool-alpha');
    $wsB = $sync->registerWorkstation('ws-fail-b', 'pool-alpha');

    $task = $this->db->transaction(static fn () => $queue->enqueue(new EnqueueTaskRequest(
        consumerKey: 'fail-http',
        consumerRef: 'five-outcomes',
        idempotencyKey: 'five-outcomes-1',
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/files/fail.pdf',
        routePoolKey: 'pool-alpha',
        contextPayload: ['max_attempts' => 2],
    ))->task);

    $claim1 = $repo->claimNext($wsA['workstation_id'], 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
    expect($claim1?->attempts)->toBe(1);

    // 1. not_found: HTTP 404 without state fields
    $missingId = (string) Str::uuid();
    $notFound = $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$wsA['token'],
        'X-BrowseHub-Lease-Attempt' => '1',
    ])->postJson("/api/browsehub/v1/tasks/{$missingId}/fail", [
        'profile_name' => 'p01',
        'error_code' => 'http_503',
        'retryable' => true,
    ])->assertStatus(404);
    expect($notFound->json())->toBe(['error' => 'Task not found.']);

    // 2. forbidden: HTTP 403 without leaking owner or changing task
    $forbidden = $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$wsB['token'],
        'X-BrowseHub-Lease-Attempt' => '1',
    ])->postJson("/api/browsehub/v1/tasks/{$task->id}/fail", [
        'profile_name' => 'p02',
        'error_code' => 'http_503',
        'retryable' => true,
    ])->assertStatus(403);
    expect($forbidden->json())->toBe(['error' => 'Task belongs to another workstation or profile.']);

    // 3. requeued: HTTP 200, pending, attempts=1
    $requeued = $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$wsA['token'],
        'X-BrowseHub-Lease-Attempt' => '1',
    ])->postJson("/api/browsehub/v1/tasks/{$task->id}/fail", [
        'profile_name' => 'p01',
        'error_code' => 'http_503',
        'retryable' => true,
    ])->assertStatus(200);
    expect($requeued->json())->toBe([
        'task_id' => $task->id,
        'status' => 'pending',
        'attempts' => 1,
    ]);

    // 4. lease_superseded: HTTP 409, active attempt 2 untouched
    $claim2 = $repo->claimNext($wsA['workstation_id'], 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
    expect($claim2?->attempts)->toBe(2);

    $superseded = $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$wsA['token'],
        'X-BrowseHub-Lease-Attempt' => '1',
    ])->postJson("/api/browsehub/v1/tasks/{$task->id}/fail", [
        'profile_name' => 'p01',
        'error_code' => 'http_503',
        'retryable' => true,
    ])->assertStatus(409);
    expect($superseded->json())->toBe([
        'error' => 'Task lease superseded or inactive.',
        'code' => BrowseHubErrorCode::LeaseSuperseded->wireCode(),
    ]);

    // 5. failed: HTTP 200, failed, attempts=2
    $failed = $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$wsA['token'],
        'X-BrowseHub-Lease-Attempt' => '2',
    ])->postJson("/api/browsehub/v1/tasks/{$task->id}/fail", [
        'profile_name' => 'p01',
        'error_code' => 'http_503',
        'retryable' => true,
    ])->assertStatus(200);
    expect($failed->json())->toBe([
        'task_id' => $task->id,
        'status' => 'failed',
        'attempts' => 2,
    ]);
});

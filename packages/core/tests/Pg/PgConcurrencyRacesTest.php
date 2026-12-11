<?php

declare(strict_types=1);

use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Application\Tasks\TaskQueueService;
use BrowseHub\Application\Tasks\UploadLockGuard;
use BrowseHub\Contracts\Tasks\TaskLifecycleObserver;
use BrowseHub\Core\Tests\Support\PgTestCase;
use BrowseHub\Domain\Dto\EnqueueTaskRequest;
use BrowseHub\Domain\Dto\StagedArtifact;
use BrowseHub\Domain\Dto\StoredArtifact;
use BrowseHub\Domain\Enums\OperationKind;
use BrowseHub\Domain\Enums\TaskStatus;
use BrowseHub\Domain\Enums\TransferMode;
use BrowseHub\Infrastructure\Eloquent\Task;
use BrowseHub\Infrastructure\Repositories\TaskRepository;
use Illuminate\Database\ConnectionInterface;
use Illuminate\Support\Str;
use Symfony\Component\Process\Process;

require_once __DIR__.'/../Support/PgTestCase.php';

uses(PgTestCase::class)->group('pg');

function runPgRaceWorker(PgTestCase $test, array $payload): Process
{
    $fullPayload = $payload + [
        'dsn' => (new ReflectionProperty($test, 'pgsqlDsn'))->getValue($test),
        'user' => (new ReflectionProperty($test, 'pgsqlUser'))->getValue($test),
        'password' => (new ReflectionProperty($test, 'pgsqlPassword'))->getValue($test),
        'schema' => (new ReflectionProperty($test, 'fixtureSchema'))->getValue($test),
    ];

    $process = new Process([
        PHP_BINARY,
        dirname(__DIR__).'/Support/PgRaceWorker.php',
        json_encode($fullPayload, JSON_THROW_ON_ERROR),
    ]);
    $process->setTimeout(15);
    $process->start();

    return $process;
}

it('race (a): serializes conflicting route_ref claims on the same workstation via lockForUpdate', function (): void {
    $sync = app(WorkstationSyncService::class);
    $ws = $sync->registerWorkstation('ws-race-a', 'pool-alpha');

    $sync->bindProfile($ws['workstation_id'], 'p01', 'route-a');

    expect(fn () => $sync->bindProfile($ws['workstation_id'], 'p02', 'route-a'))
        ->toThrow(DomainException::class, "Route route-a is already bound to profile 'p01'");
});

it('race (b): fences stale lease attempt on upload vs expired lease reclaim', function (): void {
    $sync = app(WorkstationSyncService::class);
    $queue = app(TaskQueueService::class);
    $repo = app(TaskRepository::class);

    $ws1 = $sync->registerWorkstation('ws-1', 'pool-alpha');
    $ws2 = $sync->registerWorkstation('ws-2', 'pool-alpha');

    $taskId = $this->db->transaction(static fn (): string => $queue->enqueue(new EnqueueTaskRequest(
        consumerKey: 'c1',
        consumerRef: 'race-b',
        idempotencyKey: 'kb',
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/b.pdf',
        routePoolKey: 'pool-alpha',
        namespace: 'default',
    ))->task->id);

    $claim1 = $repo->claimNext($ws1['workstation_id'], 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
    expect($claim1?->attempts)->toBe(1);

    // Expire attempt 1 past lease_grace_seconds so ws2 can reclaim -> attempt 2
    $this->db->table('bh_tasks')->where('id', $taskId)->update([
        'lease_until' => $this->db->raw("clock_timestamp() - interval '60 seconds'"),
    ]);

    $claim2 = $repo->claimNext($ws2['workstation_id'], 'p02', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
    expect($claim2?->attempts)->toBe(2);

    // Worker 1 late upload with attempt=1 must be rejected as lease_superseded (I2)
    $staged = new StagedArtifact('bh-pg-tests/tmp/race-b.bin', hash('sha256', '%PDF'), 4, 'b.pdf', 'application/pdf');
    $ownership = $repo->checkUploadOwnership($taskId, $ws1['workstation_id'], 'p01', 1);
    $uploaded = $repo->markUploaded($taskId, $ws1['workstation_id'], 'p01', 1, $staged, TransferMode::BrowserDownload->value, false);

    expect($ownership['outcome'])->toBe('forbidden')
        ->and($uploaded['outcome'])->toBe('forbidden');

    // Attempt 2 on ws2 with attempt=1 fails cleanly with lease_superseded
    $staleWs2 = $repo->markUploaded($taskId, $ws2['workstation_id'], 'p02', 1, $staged, TransferMode::BrowserDownload->value, false);
    expect($staleWs2['outcome'])->toBe('lease_superseded');

    $fresh = Task::on('pgsql')->find($taskId);
    expect($fresh?->status)->toBe(TaskStatus::Leased)
        ->and($fresh?->attempts)->toBe(2);
});

it('race (c): prevents AB-BA deadlock using I1 lockBeforeTask owner -> task ordering', function (): void {
    $this->db->statement('CREATE TABLE bh_test_owners (id uuid PRIMARY KEY, touch_count int NOT NULL DEFAULT 0)');
    $ownerId = (string) Str::uuid();
    $this->db->table('bh_test_owners')->insert(['id' => $ownerId, 'touch_count' => 0]);

    $observer = new class($this->db, $ownerId) implements TaskLifecycleObserver
    {
        public function __construct(
            private ConnectionInterface $db,
            private string $ownerId,
        ) {}

        public function lockBeforeTask(Task $task, ?StagedArtifact $staged): void
        {
            $this->db->selectOne('SELECT id FROM bh_test_owners WHERE id = ? FOR UPDATE', [$this->ownerId]);
        }

        public function onUploaded(Task $task, StoredArtifact $artifact): void
        {
            $this->db->table('bh_test_owners')->where('id', $this->ownerId)->increment('touch_count');
        }

        public function onFailed(Task $task, string $errorCode, ?string $detail): void {}

        public function onConsumed(Task $task): void {}
    };
    $this->app->instance(TaskLifecycleObserver::class, $observer);

    $sync = app(WorkstationSyncService::class);
    $queue = app(TaskQueueService::class);
    $repo = app(TaskRepository::class);
    $ws = $sync->registerWorkstation('ws-race-c', 'pool-alpha');

    $taskId = $this->db->transaction(static fn (): string => $queue->enqueue(new EnqueueTaskRequest(
        consumerKey: 'c1',
        consumerRef: 'race-c',
        idempotencyKey: 'kc',
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/c.pdf',
        routePoolKey: 'pool-alpha',
        namespace: 'default',
    ))->task->id);
    $repo->claimNext($ws['workstation_id'], 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);

    // Competing session locks owner first then task, matching I1 order
    $barrier = $this->connectionPdo('race-c-barrier');
    $barrier->beginTransaction();
    $barrier->prepare('SELECT id FROM bh_test_owners WHERE id = ? FOR UPDATE')->execute([$ownerId]);

    $worker = runPgRaceWorker($this, [
        'mode' => 'lock_owner_then_task',
        'app' => 'race-c-worker',
        'owner_id' => $ownerId,
        'task_id' => $taskId,
    ]);

    usleep(80_000);
    $barrier->commit();
    $worker->wait();

    $out = json_decode($worker->getOutput(), true, flags: JSON_THROW_ON_ERROR);
    expect($worker->getExitCode())->toBe(0)
        ->and($out['status'])->toBe('ok');

    $observerResult = $repo->markFailed($taskId, $ws['workstation_id'], 'p01', 1, 'upstream_error_page', '502', false);
    expect($observerResult['outcome'])->toBe('failed');
});

it('race (d): claims distinct tasks across two concurrent FOR UPDATE OF t SKIP LOCKED connections', function (): void {
    $sync = app(WorkstationSyncService::class);
    $queue = app(TaskQueueService::class);

    $ws1 = $sync->registerWorkstation('ws-d1', 'pool-alpha');
    $ws2 = $sync->registerWorkstation('ws-d2', 'pool-alpha');

    [$t1, $t2] = $this->db->transaction(static fn (): array => [
        $queue->enqueue(new EnqueueTaskRequest(
            consumerKey: 'c1',
            consumerRef: 'd1',
            idempotencyKey: 'kd1',
            operationKind: OperationKind::FetchBinary,
            targetUrl: 'https://cdn.example.test/d1.pdf',
            routePoolKey: 'pool-alpha',
            namespace: 'default',
        ))->task->id,
        $queue->enqueue(new EnqueueTaskRequest(
            consumerKey: 'c1',
            consumerRef: 'd2',
            idempotencyKey: 'kd2',
            operationKind: OperationKind::FetchBinary,
            targetUrl: 'https://cdn.example.test/d2.pdf',
            routePoolKey: 'pool-alpha',
            namespace: 'default',
        ))->task->id,
    ]);

    $w1 = runPgRaceWorker($this, ['mode' => 'claim_next', 'app' => 'race-d1', 'pool' => 'pool-alpha', 'ws' => $ws1['workstation_id'], 'profile' => 'p01']);
    $w2 = runPgRaceWorker($this, ['mode' => 'claim_next', 'app' => 'race-d2', 'pool' => 'pool-alpha', 'ws' => $ws2['workstation_id'], 'profile' => 'p02']);

    $w1->wait();
    $w2->wait();

    $r1 = json_decode($w1->getOutput(), true, flags: JSON_THROW_ON_ERROR);
    $r2 = json_decode($w2->getOutput(), true, flags: JSON_THROW_ON_ERROR);

    expect($r1['claimed']['id'])->toBeIn([$t1, $t2])
        ->and($r2['claimed']['id'])->toBeIn([$t1, $t2])
        ->and($r1['claimed']['id'])->not->toBe($r2['claimed']['id']);
});

it('race (e): blocks concurrent upload on the same task_id with non-blocking advisory lock', function (): void {
    $taskId = (string) Str::uuid();
    $guard = app(UploadLockGuard::class);
    expect($guard->tryAcquire($taskId))->toBeTrue();

    try {
        $worker = runPgRaceWorker($this, [
            'mode' => 'upload_advisory',
            'app' => 'race-e',
            'lock_key' => 'browsehub.task_upload:'.$taskId,
        ]);
        $worker->wait();
        $out = json_decode($worker->getOutput(), true, flags: JSON_THROW_ON_ERROR);
        expect($out['acquired'])->toBeFalse();
    } finally {
        $guard->release($taskId);
    }

    // Once released, another session can acquire immediately.
    $worker2 = runPgRaceWorker($this, [
        'mode' => 'upload_advisory',
        'app' => 'race-e2',
        'lock_key' => 'browsehub.task_upload:'.$taskId,
    ]);
    $worker2->wait();
    $out2 = json_decode($worker2->getOutput(), true, flags: JSON_THROW_ON_ERROR);
    expect($out2['acquired'])->toBeTrue();
});

it('race (f): transitions exhausted leases atomically without corrupting renewLease', function (): void {
    $sync = app(WorkstationSyncService::class);
    $queue = app(TaskQueueService::class);
    $repo = app(TaskRepository::class);

    $ws = $sync->registerWorkstation('ws-race-f', 'pool-alpha');
    $task = $this->db->transaction(static fn () => $queue->enqueue(new EnqueueTaskRequest(
        consumerKey: 'c1',
        consumerRef: 'race-f',
        idempotencyKey: 'kf',
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/f.pdf',
        routePoolKey: 'pool-alpha',
        namespace: 'default',
        contextPayload: ['max_attempts' => 1],
    ))->task);

    $repo->claimNext($ws['workstation_id'], 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
    $this->db->table('bh_tasks')->where('id', $task->id)->update([
        'lease_until' => $this->db->raw("clock_timestamp() - interval '60 seconds'"),
    ]);

    $expired = $repo->expireExhaustedLeases(['pool-alpha']);
    expect($expired)->toBe(1);

    $renew = $repo->renewLease($task->id, $ws['workstation_id'], 'p01', 1, 120, null);
    expect($renew['outcome'])->toBe('lease_superseded');

    $final = Task::on('pgsql')->find($task->id);
    expect($final?->status)->toBe(TaskStatus::Failed)
        ->and($final?->error_code)->toBe('lease_attempts_exhausted');
});

it('race (g): preserves monotonic b:r:e:c tuples when /ack races with desired_generation bump', function (): void {
    $sync = app(WorkstationSyncService::class);
    $ws = $sync->registerWorkstation('ws-race-g', 'pool-alpha');
    $sync->bindProfile($ws['workstation_id'], 'p01', 'route-a'); // b1:r2:e3:c4

    $initialAck = $sync->recordAckBatch($ws['workstation_id'], [[
        'profile_name' => 'p01',
        'route_ref' => 'route-a',
        'desired_generation' => 'b1:r2:e3:c4',
        'applied_generation' => 'b1:r2:e3:c4',
        'apply_status' => 'applied',
    ]]);
    expect($initialAck['updated'])->toBe(1);

    // Simulate binding revision bump while worker still acks older b1:r2:e3:c4
    $sync->setProfileDriverKind($ws['workstation_id'], 'chromium_cdp', 'p01'); // bumps to b2:r2:e3:c4
    $staleAck = $sync->recordAckBatch($ws['workstation_id'], [[
        'profile_name' => 'p01',
        'route_ref' => 'route-a',
        'desired_generation' => 'b1:r2:e3:c4',
        'applied_generation' => 'b1:r2:e3:c4',
        'apply_status' => 'applied',
    ]]);
    expect($staleAck['updated'])->toBe(0);

    $row = $this->db->table('bh_profile_bindings')
        ->where('workstation_id', $ws['workstation_id'])
        ->where('profile_name', 'p01')
        ->first();

    expect($row?->desired_generation)->toBe('b2:r2:e3:c4')
        ->and($row?->apply_status)->toBe('pending_sync')
        ->and($row?->applied_generation)->toBe('b1:r2:e3:c4');

    // Once b2 is applied, a lower applied_generation cannot regress applied_generation.
    $appliedB2 = $sync->recordAckBatch($ws['workstation_id'], [[
        'profile_name' => 'p01',
        'route_ref' => 'route-a',
        'desired_generation' => 'b2:r2:e3:c4',
        'applied_generation' => 'b2:r2:e3:c4',
        'apply_status' => 'applied',
    ]]);
    expect($appliedB2['updated'])->toBe(1);

    $regressingAck = $sync->recordAckBatch($ws['workstation_id'], [[
        'profile_name' => 'p01',
        'route_ref' => 'route-a',
        'desired_generation' => 'b2:r2:e3:c4',
        'applied_generation' => 'b1:r2:e3:c4',
        'apply_status' => 'applied',
    ]]);
    expect($regressingAck['updated'])->toBe(0);

    $after = $this->db->table('bh_profile_bindings')
        ->where('workstation_id', $ws['workstation_id'])
        ->where('profile_name', 'p01')
        ->first();

    expect($after?->applied_generation)->toBe('b2:r2:e3:c4')
        ->and($after?->apply_status)->toBe('applied');
});

it('race (h): keeps ControlOutbox dual-namespace writes inside transaction and invisible before commit', function (): void {
    $sync = app(WorkstationSyncService::class);
    $ws = $sync->registerWorkstation('ws-race-h', 'pool-alpha');
    $outbox = app(ControlOutbox::class);

    $observerPdo = $this->connectionPdo('race-h-observer');

    $this->db->beginTransaction();
    try {
        $outbox->configurationChanged([$ws['workstation_id']], 'race_check');
        $uncommitted = (int) $observerPdo->query('SELECT count(*) FROM bh_control_outbox')->fetchColumn();
        expect($uncommitted)->toBe(0);
    } finally {
        $this->db->commit();
    }

    $committed = (int) $observerPdo->query('SELECT count(*) FROM bh_control_outbox')->fetchColumn();
    expect($committed)->toBe(1);
});

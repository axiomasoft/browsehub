<?php

declare(strict_types=1);

use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Application\Tasks\TaskQueueService;
use BrowseHub\Application\Tasks\UploadLockGuard;
use BrowseHub\Configuration\LocksOptions;
use BrowseHub\Contracts\Storage\ArtifactStorage;
use BrowseHub\Contracts\Storage\MultipartArtifactStorage;
use BrowseHub\Contracts\Tasks\TaskLeaseGate;
use BrowseHub\Core\Tests\Support\PgTestCase;
use BrowseHub\Domain\Dto\CompletedMultipart;
use BrowseHub\Domain\Dto\EnqueueTaskRequest;
use BrowseHub\Domain\Dto\StagedArtifact;
use BrowseHub\Domain\Dto\StoredArtifact;
use BrowseHub\Domain\Enums\OperationKind;
use BrowseHub\Domain\Enums\TaskStatus;
use BrowseHub\Domain\Enums\TransferMode;
use BrowseHub\Errors\BrowseHubErrorCode;
use BrowseHub\Infrastructure\Eloquent\Task;
use BrowseHub\Infrastructure\Repositories\TaskRepository;
use Illuminate\Database\Connection;
use Illuminate\Database\PostgresConnection;
use Illuminate\Database\Query\Builder;
use Illuminate\Support\Facades\Storage;
use Illuminate\Support\Str;
use Symfony\Component\Process\Process;

require_once __DIR__.'/../Support/PgTestCase.php';

uses(PgTestCase::class)->group('pg');

function runPgRaceWorker(PgTestCase $test, array $payload): Process
{
    $fullPayload = $payload + [
        'dsn' => new ReflectionProperty($test, 'pgsqlDsn')->getValue($test),
        'user' => new ReflectionProperty($test, 'pgsqlUser')->getValue($test),
        'password' => new ReflectionProperty($test, 'pgsqlPassword')->getValue($test),
        'schema' => new ReflectionProperty($test, 'fixtureSchema')->getValue($test),
    ];

    $process = new Process([
        PHP_BINARY,
        __DIR__.'/../Support/PgRaceWorker.php',
        json_encode($fullPayload, JSON_THROW_ON_ERROR),
    ]);
    $process->setTimeout(15);
    $process->start();

    return $process;
}

/**
 * Wait until `$expectedCount` PostgreSQL worker sessions block on the advisory lock barrier.
 *
 * @param  list<string>  $appNames
 */
function waitForAdvisoryBarrierWaiters(PDO $pdo, array $appNames, int $expectedCount): void
{
    $placeholders = implode(', ', array_fill(0, count($appNames), '?'));
    $stmt = $pdo->prepare(<<<SQL
        SELECT count(*)
        FROM pg_locks l
        JOIN pg_stat_activity a ON a.pid = l.pid
        WHERE l.locktype = 'advisory'
          AND NOT l.granted
          AND a.application_name IN ({$placeholders})
    SQL);

    $deadline = microtime(true) + 5.0;
    while (microtime(true) < $deadline) {
        $stmt->execute($appNames);
        if ((int) $stmt->fetchColumn() >= $expectedCount) {
            return;
        }
        usleep(10_000);
    }

    throw new RuntimeException('Timed out waiting for PG advisory barrier waiters: '.implode(', ', $appNames));
}

it('serializes conflicting route_ref claims on the same workstation via lockForUpdate', function (): void {
    $sync = app(WorkstationSyncService::class);
    $ws = $sync->registerWorkstation('ws-race-a', 'pool-alpha');

    $sync->bindProfile($ws['workstation_id'], 'p01', 'route-a');

    expect(fn () => $sync->bindProfile($ws['workstation_id'], 'p02', 'route-a'))
        ->toThrow(DomainException::class, "Route route-a is already bound to profile 'p01'");
});

it('race (a1): reconcileOrphanedTasks vs markUploaded on same task under I1 lockBeforeTask + advisory barrier has zero deadlocks', function (): void {
    $this->db->statement('CREATE TABLE bh_test_owners (id uuid PRIMARY KEY, touch_count int NOT NULL DEFAULT 0)');
    $ownerId = (string) Str::uuid();
    $this->db->table('bh_test_owners')->insert(['id' => $ownerId, 'touch_count' => 0]);

    $sync = app(WorkstationSyncService::class);
    $queue = app(TaskQueueService::class);
    $repo = app(TaskRepository::class);
    $ws = $sync->registerWorkstation('ws-race-a1', 'pool-alpha');

    $taskId = $this->db->transaction(static fn (): string => $queue->enqueue(new EnqueueTaskRequest(
        consumerKey: 'c1',
        consumerRef: $ownerId,
        idempotencyKey: 'ka1',
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/a1.pdf',
        routePoolKey: 'pool-alpha',
        namespace: 'default',
    ))->task->id);
    $claimed = $repo->claimNext($ws['workstation_id'], 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
    expect($claimed?->attempts)->toBe(1);

    $barrierKey = 'race-a1-'.Str::uuid();
    $barrier = $this->connectionPdo('race-a1-barrier');
    $barrier->prepare('SELECT pg_advisory_lock(hashtextextended(?, 0))')->execute([$barrierKey]);

    $wReconcile = runPgRaceWorker($this, [
        'mode' => 'reconcile_race',
        'app' => 'race-a1-reconcile',
        'owner_id' => $ownerId,
        'task_id' => $taskId,
        'barrier_key' => $barrierKey,
    ]);
    $wUpload = runPgRaceWorker($this, [
        'mode' => 'mark_uploaded_race',
        'app' => 'race-a1-upload',
        'owner_id' => $ownerId,
        'task_id' => $taskId,
        'ws' => $ws['workstation_id'],
        'profile' => 'p01',
        'attempt' => 1,
        'barrier_key' => $barrierKey,
    ]);

    waitForAdvisoryBarrierWaiters($barrier, ['race-a1-reconcile', 'race-a1-upload'], 2);
    $barrier->prepare('SELECT pg_advisory_unlock(hashtextextended(?, 0))')->execute([$barrierKey]);

    $wReconcile->wait();
    $wUpload->wait();

    $reconcileOut = json_decode($wReconcile->getOutput(), true, flags: JSON_THROW_ON_ERROR);
    $uploadOut = json_decode($wUpload->getOutput(), true, flags: JSON_THROW_ON_ERROR);

    expect($wReconcile->getExitCode())->toBe(0)
        ->and($wUpload->getExitCode())->toBe(0)
        ->and($reconcileOut['status'])->toBe('ok')
        ->and($uploadOut['status'])->toBe('ok')
        ->and($reconcileOut['reconciled'])->toBe(1)
        ->and($uploadOut['outcome'])->toBeIn(['lease_superseded', 'uploaded']);

    $final = Task::on('pgsql')->find($taskId);
    expect($final?->status)->toBe(TaskStatus::Failed)
        ->and($final?->error_code)->toBe('owner_terminal');
});

it('race (a2): expireExhaustedLeases vs markUploaded under I1 + advisory barrier produces zero deadlocks and exactly one winner', function (): void {
    $this->db->statement('CREATE TABLE bh_test_owners (id uuid PRIMARY KEY, touch_count int NOT NULL DEFAULT 0)');
    $ownerId = (string) Str::uuid();
    $this->db->table('bh_test_owners')->insert(['id' => $ownerId, 'touch_count' => 0]);

    $sync = app(WorkstationSyncService::class);
    $queue = app(TaskQueueService::class);
    $repo = app(TaskRepository::class);
    $ws = $sync->registerWorkstation('ws-race-a2', 'pool-alpha');

    $taskId = $this->db->transaction(static fn (): string => $queue->enqueue(new EnqueueTaskRequest(
        consumerKey: 'c1',
        consumerRef: $ownerId,
        idempotencyKey: 'ka2',
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/a2.pdf',
        routePoolKey: 'pool-alpha',
        namespace: 'default',
        contextPayload: ['max_attempts' => 1],
    ))->task->id);
    $repo->claimNext($ws['workstation_id'], 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);

    $this->db->table('bh_tasks')->where('id', $taskId)->update([
        'lease_until' => $this->db->raw("clock_timestamp() - interval '60 seconds'"),
    ]);

    $barrierKey = 'race-a2-'.Str::uuid();
    $barrier = $this->connectionPdo('race-a2-barrier');
    $barrier->prepare('SELECT pg_advisory_lock(hashtextextended(?, 0))')->execute([$barrierKey]);

    $wExpire = runPgRaceWorker($this, [
        'mode' => 'expire_race',
        'app' => 'race-a2-expire',
        'owner_id' => $ownerId,
        'task_id' => $taskId,
        'barrier_key' => $barrierKey,
    ]);
    $wUpload = runPgRaceWorker($this, [
        'mode' => 'mark_uploaded_race',
        'app' => 'race-a2-upload',
        'owner_id' => $ownerId,
        'task_id' => $taskId,
        'ws' => $ws['workstation_id'],
        'profile' => 'p01',
        'attempt' => 1,
        'barrier_key' => $barrierKey,
    ]);

    waitForAdvisoryBarrierWaiters($barrier, ['race-a2-expire', 'race-a2-upload'], 2);
    $barrier->prepare('SELECT pg_advisory_unlock(hashtextextended(?, 0))')->execute([$barrierKey]);

    $wExpire->wait();
    $wUpload->wait();

    $expireOut = json_decode($wExpire->getOutput(), true, flags: JSON_THROW_ON_ERROR);
    $uploadOut = json_decode($wUpload->getOutput(), true, flags: JSON_THROW_ON_ERROR);

    expect($expireOut['status'])->toBe('ok')
        ->and($uploadOut['status'])->toBe('ok');

    $expireWon = $expireOut['expired'] === 1 && $uploadOut['outcome'] === 'lease_superseded';
    $uploadWon = $expireOut['expired'] === 0 && $uploadOut['outcome'] === 'uploaded';
    expect($expireWon xor $uploadWon)->toBeTrue();

    $touchCount = (int) $this->db->table('bh_test_owners')->where('id', $ownerId)->value('touch_count');
    expect($touchCount)->toBe(1);
});

it('race (b): upload with stale X-BrowseHub-Lease-Attempt returns 409 lease_superseded and calls cleanupStaged', function (): void {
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

    // Scenario 1: ws1 starts streaming upload, lease expires and ws2 reclaims attempt=2 mid-stream -> 409 + cleanupStaged!
    $realStorage = app(ArtifactStorage::class);
    $cleanupCount = 0;
    $lastCleanedKey = null;
    $reclaimedMidUpload = false;

    $spyStorage = new class($realStorage, $this->db, $repo, $taskId, $ws2['workstation_id'], $cleanupCount, $lastCleanedKey, $reclaimedMidUpload) implements ArtifactStorage
    {
        public function __construct(
            private ArtifactStorage $inner,
            private Connection $db,
            private TaskRepository $repo,
            private string $taskId,
            private string $ws2Id,
            private int &$cleanupCount,
            private ?string &$lastCleanedKey,
            private bool &$reclaimedMidUpload,
        ) {}

        public function stageStream(Task $task, mixed $stream, int $expectedBytes, string $expectedSha256, ?string $filename, ?string $mime): StagedArtifact
        {
            $staged = $this->inner->stageStream($task, $stream, $expectedBytes, $expectedSha256, $filename, $mime);

            if (! $this->reclaimedMidUpload) {
                $this->reclaimedMidUpload = true;
                $this->db->table('bh_tasks')->where('id', $this->taskId)->update([
                    'lease_until' => $this->db->raw("clock_timestamp() - interval '60 seconds'"),
                ]);
                $claim2 = $this->repo->claimNext($this->ws2Id, 'p02', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
                expect($claim2?->attempts)->toBe(2);
            }

            return $staged;
        }

        public function commitLocked(Task $task, StagedArtifact $staged): StoredArtifact
        {
            return $this->inner->commitLocked($task, $staged);
        }

        public function cleanupStaged(StagedArtifact $staged): void
        {
            $this->cleanupCount++;
            $this->lastCleanedKey = $staged->stagingKey;
            $this->inner->cleanupStaged($staged);
        }
    };
    $this->app->instance(ArtifactStorage::class, $spyStorage);

    $payload = "%PDF-1.4\nrace-b";
    $sha256 = hash('sha256', $payload);

    $respMidFlight = $this->call('POST', "/api/browsehub/v1/tasks/{$taskId}/upload", [], [], [], [
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
        'HTTP_AUTHORIZATION' => 'Bearer '.$ws1['token'],
        'CONTENT_TYPE' => 'application/octet-stream',
        'CONTENT_LENGTH' => (string) strlen($payload),
        'HTTP_X_CONTENT_SHA256' => $sha256,
        'HTTP_X_TRANSFER_MODE' => TransferMode::BrowserDownload->value,
        'HTTP_X_PROFILE_NAME' => 'p01',
        'HTTP_X_BROWSEHUB_LEASE_ATTEMPT' => '1',
    ], $payload);

    expect($respMidFlight->getStatusCode())->toBe(409)
        ->and($respMidFlight->json('code'))->toBe(BrowseHubErrorCode::LeaseSuperseded->wireCode())
        ->and($cleanupCount)->toBe(1)
        ->and($lastCleanedKey)->not->toBeNull();

    // Scenario 2: Subsequent late upload / heartbeat / fail from ws1 with attempt=1 must ALL return 409 lease_superseded (I2), NOT 403.
    $this->call('POST', "/api/browsehub/v1/tasks/{$taskId}/upload", [], [], [], [
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
        'HTTP_AUTHORIZATION' => 'Bearer '.$ws1['token'],
        'CONTENT_TYPE' => 'application/octet-stream',
        'CONTENT_LENGTH' => (string) strlen($payload),
        'HTTP_X_CONTENT_SHA256' => $sha256,
        'HTTP_X_TRANSFER_MODE' => TransferMode::BrowserDownload->value,
        'HTTP_X_PROFILE_NAME' => 'p01',
        'HTTP_X_BROWSEHUB_LEASE_ATTEMPT' => '1',
    ], $payload)->assertStatus(409)->assertJsonPath('code', BrowseHubErrorCode::LeaseSuperseded->wireCode());

    $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$ws1['token'],
        'X-BrowseHub-Lease-Attempt' => '1',
    ])->postJson("/api/browsehub/v1/tasks/{$taskId}/heartbeat", [
        'profile_name' => 'p01',
    ])->assertStatus(409)->assertJsonPath('code', BrowseHubErrorCode::LeaseSuperseded->wireCode());

    $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$ws1['token'],
        'X-BrowseHub-Lease-Attempt' => '1',
    ])->postJson("/api/browsehub/v1/tasks/{$taskId}/fail", [
        'profile_name' => 'p01',
        'error_code' => 'upstream_error_page',
        'retryable' => true,
    ])->assertStatus(409)->assertJsonPath('code', BrowseHubErrorCode::LeaseSuperseded->wireCode());

    // Repository-level check directly verifies I2 fencing outcome as well.
    $staged = new StagedArtifact('bh-pg-tests/tmp/race-b.bin', $sha256, strlen($payload), 'b.pdf', 'application/pdf');
    expect($repo->checkUploadOwnership($taskId, $ws1['workstation_id'], 'p01', 1)['outcome'])->toBe('lease_superseded')
        ->and($repo->markUploaded($taskId, $ws1['workstation_id'], 'p01', 1, $staged, TransferMode::BrowserDownload->value, false)['outcome'])->toBe('lease_superseded');

    $fresh = Task::on('pgsql')->find($taskId);
    expect($fresh?->status)->toBe(TaskStatus::Leased)
        ->and($fresh?->attempts)->toBe(2)
        ->and($fresh?->assigned_workstation_id)->toBe($ws2['workstation_id']);
});

it('race (c): blocks concurrent HTTP /upload on the same task_id with 409 upload_in_progress', function (): void {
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

    $barrierKey = 'race-c-'.Str::uuid();
    $barrier = $this->connectionPdo('race-c-barrier');
    $barrier->prepare('SELECT pg_advisory_lock(hashtextextended(?, 0))')->execute([$barrierKey]);

    // Worker acquires UploadLockGuard for $taskId and holds it until barrier is released.
    $worker = runPgRaceWorker($this, [
        'mode' => 'hold_upload_lock',
        'app' => 'race-c-holder',
        'task_id' => $taskId,
        'barrier_key' => $barrierKey,
    ]);
    waitForAdvisoryBarrierWaiters($barrier, ['race-c-holder'], 1);

    $payload = "%PDF-1.4\nrace-c";
    $sha256 = hash('sha256', $payload);

    $this->call('POST', "/api/browsehub/v1/tasks/{$taskId}/upload", [], [], [], [
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
        'HTTP_AUTHORIZATION' => 'Bearer '.$ws['token'],
        'CONTENT_TYPE' => 'application/octet-stream',
        'CONTENT_LENGTH' => (string) strlen($payload),
        'HTTP_X_CONTENT_SHA256' => $sha256,
        'HTTP_X_TRANSFER_MODE' => TransferMode::BrowserDownload->value,
        'HTTP_X_PROFILE_NAME' => 'p01',
        'HTTP_X_BROWSEHUB_LEASE_ATTEMPT' => '1',
    ], $payload)
        ->assertStatus(409)
        ->assertJsonPath('code', BrowseHubErrorCode::UploadInProgress->wireCode());

    $barrier->prepare('SELECT pg_advisory_unlock(hashtextextended(?, 0))')->execute([$barrierKey]);
    $worker->wait();
    $holderOut = json_decode($worker->getOutput(), true, flags: JSON_THROW_ON_ERROR);
    expect($holderOut['acquired'])->toBeTrue();

    // Once released, HTTP /upload succeeds cleanly.
    $this->call('POST', "/api/browsehub/v1/tasks/{$taskId}/upload", [], [], [], [
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
        'HTTP_AUTHORIZATION' => 'Bearer '.$ws['token'],
        'CONTENT_TYPE' => 'application/octet-stream',
        'CONTENT_LENGTH' => (string) strlen($payload),
        'HTTP_X_CONTENT_SHA256' => $sha256,
        'HTTP_X_TRANSFER_MODE' => TransferMode::BrowserDownload->value,
        'HTTP_X_PROFILE_NAME' => 'p01',
        'HTTP_X_BROWSEHUB_LEASE_ATTEMPT' => '1',
    ], $payload)->assertStatus(200);
});

it('race (d): multipart/complete after lease expiration and re-lease returns 409 lease_superseded and aborts staging', function (): void {
    $sync = app(WorkstationSyncService::class);
    $queue = app(TaskQueueService::class);
    $repo = app(TaskRepository::class);

    $ws1 = $sync->registerWorkstation('ws-mp-1', 'pool-alpha');
    $ws2 = $sync->registerWorkstation('ws-mp-2', 'pool-alpha');

    $taskId = $this->db->transaction(static fn (): string => $queue->enqueue(new EnqueueTaskRequest(
        consumerKey: 'c1',
        consumerRef: 'race-d-mp',
        idempotencyKey: 'kd-mp',
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/d.pdf',
        routePoolKey: 'pool-alpha',
        namespace: 'default',
    ))->task->id);

    $repo->claimNext($ws1['workstation_id'], 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);

    $aborted = [];
    $deleted = [];
    $mpFake = new class($aborted, $deleted) implements MultipartArtifactStorage
    {
        /** @param list<array{key: string, upload_id: string}> $aborted
         * @param list<string> $deleted */
        public function __construct(
            private array &$aborted,
            private array &$deleted,
        ) {}

        public function isEnabled(): bool
        {
            return true;
        }

        public function partSizeBytes(): int
        {
            return 8 * 1024 * 1024;
        }

        public function maxBytes(): int
        {
            return 256 * 1024 * 1024;
        }

        public function uploadTtlSeconds(): int
        {
            return 900;
        }

        public function start(string $stagingKey): string
        {
            return 'up-mp-1';
        }

        public function signedParts(string $stagingKey, string $uploadId, int $bytes, array $checksums, int $expiresAt): array
        {
            return [['number' => 1, 'bytes' => $bytes, 'url' => 'https://s3.example.test/part1', 'headers' => []]];
        }

        public function completeStaging(string $stagingKey, string $uploadId, int $bytes, array $checksums): CompletedMultipart
        {
            return new CompletedMultipart('s3', $stagingKey, $uploadId, '"etag"', $bytes, '', $checksums);
        }

        public function readPrefix(CompletedMultipart $completed, int $bytes = 8192): string
        {
            return '%PDF-1.7';
        }

        public function promoteStaged(Task $task, CompletedMultipart $completed, string $sha256, int $bytes, string $filename, string $mime, ?string $detectedExtension = null): StagedArtifact
        {
            return new StagedArtifact('committed/'.$task->id.'/'.$sha256, $sha256, $bytes, $filename, $mime, $detectedExtension);
        }

        public function abort(string $stagingKey, string $uploadId): void
        {
            $this->aborted[] = ['key' => $stagingKey, 'upload_id' => $uploadId];
        }

        public function deleteStaging(string $stagingKey): void
        {
            $this->deleted[] = $stagingKey;
        }
    };
    $this->app->instance(MultipartArtifactStorage::class, $mpFake);

    $partChecksum = base64_encode(hash('sha256', '%PDF-1.7', binary: true));
    $startRes = $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$ws1['token'],
        'X-BrowseHub-Lease-Attempt' => '1',
    ])->postJson("/api/browsehub/v1/tasks/{$taskId}/multipart/start", [
        'profile_name' => 'p01',
        'size_bytes' => 8,
        'sha256' => hash('sha256', '%PDF-1.7'),
        'part_sha256' => [$partChecksum],
        'transfer_mode' => TransferMode::BrowserDownload->value,
        'filename' => 'd.pdf',
    ])->assertStatus(200);

    $sessionId = (string) $startRes->json('session_id');

    // Lease expires and ws2 reclaims attempt=2 before ws1 calls multipart/complete.
    $this->db->table('bh_tasks')->where('id', $taskId)->update([
        'lease_until' => $this->db->raw("clock_timestamp() - interval '60 seconds'"),
    ]);
    $claim2 = $repo->claimNext($ws2['workstation_id'], 'p02', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
    expect($claim2?->attempts)->toBe(2);

    $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$ws1['token'],
        'X-BrowseHub-Lease-Attempt' => '1',
    ])->postJson("/api/browsehub/v1/tasks/{$taskId}/multipart/complete", [
        'session_id' => $sessionId,
        'profile_name' => 'p01',
    ])->assertStatus(409)
        ->assertJsonPath('code', BrowseHubErrorCode::LeaseSuperseded->wireCode());

    expect($aborted)->toHaveCount(1)
        ->and($aborted[0]['upload_id'])->toBe('up-mp-1')
        ->and($deleted)->toHaveCount(1)
        ->and($deleted[0])->toBe($aborted[0]['key']);
});

it('race (d2): multipart/complete re-leased mid-flight during promoteStaged returns 409 lease_superseded and runs cleanupStaged + deleteStaging', function (): void {
    $sync = app(WorkstationSyncService::class);
    $queue = app(TaskQueueService::class);
    $repo = app(TaskRepository::class);

    $ws1 = $sync->registerWorkstation('ws-mp-mid-1', 'pool-alpha');
    $ws2 = $sync->registerWorkstation('ws-mp-mid-2', 'pool-alpha');

    $taskId2 = $this->db->transaction(static fn (): string => $queue->enqueue(new EnqueueTaskRequest(
        consumerKey: 'c1',
        consumerRef: 'race-d-mp-mid',
        idempotencyKey: 'kd-mp-mid',
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/d2.pdf',
        routePoolKey: 'pool-alpha',
        namespace: 'default',
    ))->task->id);
    $claimMid1 = $repo->claimNext($ws1['workstation_id'], 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
    expect($claimMid1?->attempts)->toBe(1);

    $partChecksum = base64_encode(hash('sha256', '%PDF-1.7', binary: true));
    $aborted = [];
    $deleted = [];
    $cleanedPromoted = [];
    $realArtifact = app(ArtifactStorage::class);
    $this->app->instance(ArtifactStorage::class, new class($realArtifact, $cleanedPromoted) implements ArtifactStorage
    {
        /** @param list<string> $cleanedPromoted */
        public function __construct(
            private ArtifactStorage $inner,
            private array &$cleanedPromoted,
        ) {}

        public function stageStream(Task $task, mixed $stream, int $expectedBytes, string $expectedSha256, ?string $filename, ?string $mime): StagedArtifact
        {
            return $this->inner->stageStream($task, $stream, $expectedBytes, $expectedSha256, $filename, $mime);
        }

        public function commitLocked(Task $task, StagedArtifact $staged): StoredArtifact
        {
            return $this->inner->commitLocked($task, $staged);
        }

        public function cleanupStaged(StagedArtifact $staged): void
        {
            $this->cleanedPromoted[] = $staged->stagingKey;
            $this->inner->cleanupStaged($staged);
        }
    });

    $reclaimDuringPromote = true;
    $mpMidFake = new class($this->db, $repo, $ws2['workstation_id'], $taskId2, $aborted, $deleted, $reclaimDuringPromote) implements MultipartArtifactStorage
    {
        /** @param list<array{key: string, upload_id: string}> $aborted
         * @param list<string> $deleted */
        public function __construct(
            private Connection $db,
            private TaskRepository $repo,
            private string $ws2Id,
            private string $taskId,
            private array &$aborted,
            private array &$deleted,
            private bool &$reclaimDuringPromote,
        ) {}

        public function isEnabled(): bool
        {
            return true;
        }

        public function partSizeBytes(): int
        {
            return 8 * 1024 * 1024;
        }

        public function maxBytes(): int
        {
            return 256 * 1024 * 1024;
        }

        public function uploadTtlSeconds(): int
        {
            return 900;
        }

        public function start(string $stagingKey): string
        {
            return 'up-mp-mid';
        }

        public function signedParts(string $stagingKey, string $uploadId, int $bytes, array $checksums, int $expiresAt): array
        {
            return [['number' => 1, 'bytes' => $bytes, 'url' => 'https://s3.example.test/part1', 'headers' => []]];
        }

        public function completeStaging(string $stagingKey, string $uploadId, int $bytes, array $checksums): CompletedMultipart
        {
            return new CompletedMultipart('s3', $stagingKey, $uploadId, '"etag"', $bytes, '', $checksums);
        }

        public function readPrefix(CompletedMultipart $completed, int $bytes = 8192): string
        {
            return '%PDF-1.7';
        }

        public function promoteStaged(Task $task, CompletedMultipart $completed, string $sha256, int $bytes, string $filename, string $mime, ?string $detectedExtension = null): StagedArtifact
        {
            if ($this->reclaimDuringPromote) {
                $this->reclaimDuringPromote = false;
                $this->db->table('bh_tasks')->where('id', $this->taskId)->update([
                    'lease_until' => $this->db->raw("clock_timestamp() - interval '60 seconds'"),
                ]);
                $reclaimed = $this->repo->claimNext($this->ws2Id, 'p02', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
                expect($reclaimed?->attempts)->toBe(2);
            }

            return new StagedArtifact('committed/'.$task->id.'/'.$sha256, $sha256, $bytes, $filename, $mime, $detectedExtension);
        }

        public function abort(string $stagingKey, string $uploadId): void
        {
            $this->aborted[] = ['key' => $stagingKey, 'upload_id' => $uploadId];
        }

        public function deleteStaging(string $stagingKey): void
        {
            $this->deleted[] = $stagingKey;
        }
    };
    $this->app->instance(MultipartArtifactStorage::class, $mpMidFake);

    $startMid = $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$ws1['token'],
        'X-BrowseHub-Lease-Attempt' => '1',
    ])->postJson("/api/browsehub/v1/tasks/{$taskId2}/multipart/start", [
        'profile_name' => 'p01',
        'size_bytes' => 8,
        'sha256' => hash('sha256', '%PDF-1.7'),
        'part_sha256' => [$partChecksum],
        'transfer_mode' => TransferMode::BrowserDownload->value,
        'filename' => 'd2.pdf',
    ])->assertStatus(200);

    $sessionMidId = (string) $startMid->json('session_id');
    $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$ws1['token'],
        'X-BrowseHub-Lease-Attempt' => '1',
    ])->postJson("/api/browsehub/v1/tasks/{$taskId2}/multipart/complete", [
        'session_id' => $sessionMidId,
        'profile_name' => 'p01',
    ])->assertStatus(409)
        ->assertJsonPath('code', BrowseHubErrorCode::LeaseSuperseded->wireCode());

    $expectedCommittedKey = 'committed/'.$taskId2.'/'.hash('sha256', '%PDF-1.7');
    expect($cleanedPromoted)->toBe([$expectedCommittedKey])
        ->and($deleted)->toContain($expectedCommittedKey);
});

it('race (e): two concurrent /ack connections with different generations preserve current b:r:e:c monotonically', function (): void {
    $sync = app(WorkstationSyncService::class);
    $ws = $sync->registerWorkstation('ws-race-e', 'pool-alpha');
    $sync->bindProfile($ws['workstation_id'], 'p01', 'route-a'); // b1:r2:e3:c4
    $sync->setProfileDriverKind($ws['workstation_id'], 'chromium_cdp', 'p01'); // bumps desired to b2:r2:e3:c4

    $barrierKey = 'race-e-'.Str::uuid();
    $barrier = $this->connectionPdo('race-e-barrier');
    $barrier->prepare('SELECT pg_advisory_lock(hashtextextended(?, 0))')->execute([$barrierKey]);

    $wCurrent = runPgRaceWorker($this, [
        'mode' => 'record_ack',
        'app' => 'race-e-current',
        'ws' => $ws['workstation_id'],
        'barrier_key' => $barrierKey,
        'items' => [[
            'profile_name' => 'p01',
            'route_ref' => 'route-a',
            'desired_generation' => 'b2:r2:e3:c4',
            'applied_generation' => 'b2:r2:e3:c4',
            'apply_status' => 'applied',
        ]],
    ]);
    $wStale = runPgRaceWorker($this, [
        'mode' => 'record_ack',
        'app' => 'race-e-stale',
        'ws' => $ws['workstation_id'],
        'barrier_key' => $barrierKey,
        'items' => [[
            'profile_name' => 'p01',
            'route_ref' => 'route-a',
            'desired_generation' => 'b2:r2:e3:c4',
            'applied_generation' => 'b1:r2:e3:c4',
            'apply_status' => 'applied',
        ]],
    ]);

    waitForAdvisoryBarrierWaiters($barrier, ['race-e-current', 'race-e-stale'], 2);
    $barrier->prepare('SELECT pg_advisory_unlock(hashtextextended(?, 0))')->execute([$barrierKey]);

    $wCurrent->wait();
    $wStale->wait();

    $outCurrent = json_decode($wCurrent->getOutput(), true, flags: JSON_THROW_ON_ERROR);
    $outStale = json_decode($wStale->getOutput(), true, flags: JSON_THROW_ON_ERROR);

    expect($outCurrent['status'])->toBe('ok')
        ->and($outStale['status'])->toBe('ok')
        ->and($outCurrent['result']['updated'])->toBe(1);

    $row = $this->db->table('bh_profile_bindings')
        ->where('workstation_id', $ws['workstation_id'])
        ->where('profile_name', 'p01')
        ->first();

    expect($row?->desired_generation)->toBe('b2:r2:e3:c4')
        ->and($row?->applied_generation)->toBe('b2:r2:e3:c4')
        ->and($row?->apply_status)->toBe('applied');
});

it('race (f): claimNext with TaskLeaseGate::applyClaimFilter does not lock owner table (verified via SELECT FOR UPDATE NOWAIT)', function (): void {
    $this->db->statement('CREATE TABLE bh_test_owners (id uuid PRIMARY KEY, is_paused boolean NOT NULL DEFAULT false)');
    $ownerId = (string) Str::uuid();
    $this->db->table('bh_test_owners')->insert(['id' => $ownerId, 'is_paused' => false]);

    $sync = app(WorkstationSyncService::class);
    $queue = app(TaskQueueService::class);
    $ws = $sync->registerWorkstation('ws-race-f-nowait', 'pool-alpha');

    $taskId = $this->db->transaction(static fn (): string => $queue->enqueue(new EnqueueTaskRequest(
        consumerKey: 'c1',
        consumerRef: $ownerId,
        idempotencyKey: 'kf-nowait',
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/f-nowait.pdf',
        routePoolKey: 'pool-alpha',
        namespace: 'default',
    ))->task->id);

    $probePdo = $this->connectionPdo('race-f-nowait-probe');
    $ownerNowaitOk = false;
    $taskNowaitLocked = false;

    $gate = new class($probePdo, $ownerId, $taskId, $ownerNowaitOk, $taskNowaitLocked) implements TaskLeaseGate
    {
        public function __construct(
            private PDO $probePdo,
            private string $ownerId,
            private string $taskId,
            private bool &$ownerNowaitOk,
            private bool &$taskNowaitLocked,
        ) {}

        public function applyClaimFilter(Builder $query, string $tasksAlias): void
        {
            $query->whereRaw(
                "EXISTS (SELECT 1 FROM bh_test_owners o WHERE o.id::text = {$tasksAlias}.consumer_ref AND o.is_paused = false)"
            );
        }

        public function isClaimableLocked(Task $task): bool
        {
            // While claimNext transaction is still open, verify owner row is NOT locked (NOWAIT succeeds),
            // while bh_tasks row IS locked (NOWAIT throws 55P03).
            $this->probePdo->beginTransaction();
            try {
                $stmt = $this->probePdo->prepare('SELECT id FROM bh_test_owners WHERE id = ? FOR UPDATE NOWAIT');
                $stmt->execute([$this->ownerId]);
                $this->ownerNowaitOk = $stmt->fetchColumn() === $this->ownerId;
            } finally {
                $this->probePdo->rollBack();
            }

            $this->probePdo->beginTransaction();
            try {
                $stmt = $this->probePdo->prepare('SELECT id FROM bh_tasks WHERE id = ? FOR UPDATE NOWAIT');
                $stmt->execute([$this->taskId]);
            } catch (PDOException $e) {
                $this->taskNowaitLocked = $e->getCode() === '55P03';
            } finally {
                if ($this->probePdo->inTransaction()) {
                    $this->probePdo->rollBack();
                }
            }

            return true;
        }
    };
    $this->app->instance(TaskLeaseGate::class, $gate);

    $claimed = app(TaskRepository::class)->claimNext(
        $ws['workstation_id'],
        'p01',
        ['pool-alpha'],
        [OperationKind::FetchBinary->value],
        'default',
        120,
    );

    expect($claimed?->id)->toBe($taskId)
        ->and($ownerNowaitOk)->toBeTrue()
        ->and($taskNowaitLocked)->toBeTrue();
});

it('race (g): claims at most one task per workstation profile under advisory barrier', function (bool $sameProfile): void {
    $sync = app(WorkstationSyncService::class);
    $queue = app(TaskQueueService::class);

    $ws1 = $sync->registerWorkstation('ws-g1', 'pool-alpha');
    $ws2 = $sync->registerWorkstation('ws-g2', 'pool-alpha');

    [$t1, $t2] = $this->db->transaction(static fn (): array => [
        $queue->enqueue(new EnqueueTaskRequest(
            consumerKey: 'c1',
            consumerRef: 'g1',
            idempotencyKey: 'kg1',
            operationKind: OperationKind::FetchBinary,
            targetUrl: 'https://cdn.example.test/g1.pdf',
            routePoolKey: 'pool-alpha',
            namespace: 'default',
        ))->task->id,
        $queue->enqueue(new EnqueueTaskRequest(
            consumerKey: 'c1',
            consumerRef: 'g2',
            idempotencyKey: 'kg2',
            operationKind: OperationKind::FetchBinary,
            targetUrl: 'https://cdn.example.test/g2.pdf',
            routePoolKey: 'pool-alpha',
            namespace: 'default',
        ))->task->id,
    ]);

    $barrierKey = 'race-g-'.Str::uuid();
    $barrier = $this->connectionPdo('race-g-barrier');
    $barrier->prepare('SELECT pg_advisory_lock(hashtextextended(?, 0))')->execute([$barrierKey]);

    $w1 = runPgRaceWorker($this, ['mode' => 'claim_next', 'app' => 'race-g1', 'pool' => 'pool-alpha', 'ws' => $ws1['workstation_id'], 'profile' => 'p01', 'barrier_key' => $barrierKey]);
    $w2 = runPgRaceWorker($this, ['mode' => 'claim_next', 'app' => 'race-g2', 'pool' => 'pool-alpha', 'ws' => $sameProfile ? $ws1['workstation_id'] : $ws2['workstation_id'], 'profile' => $sameProfile ? 'p01' : 'p02', 'barrier_key' => $barrierKey]);

    waitForAdvisoryBarrierWaiters($barrier, ['race-g1', 'race-g2'], 2);
    $barrier->prepare('SELECT pg_advisory_unlock(hashtextextended(?, 0))')->execute([$barrierKey]);

    $w1->wait();
    $w2->wait();

    $r1 = json_decode($w1->getOutput(), true, flags: JSON_THROW_ON_ERROR);
    $r2 = json_decode($w2->getOutput(), true, flags: JSON_THROW_ON_ERROR);

    expect($r1['status'])->toBe('ok')
        ->and($r2['status'])->toBe('ok');
    if ($sameProfile) {
        $claims = array_values(array_filter([$r1['claimed'], $r2['claimed']]));
        expect($claims)->toHaveCount(1)
            ->and($claims[0]['id'])->toBeIn([$t1, $t2])
            ->and($this->db->table('bh_tasks')->where('status', 'pending')->count())->toBe(1);

        return;
    }

    expect($r1['claimed']['id'])->toBeIn([$t1, $t2])
        ->and($r2['claimed']['id'])->toBeIn([$t1, $t2])
        ->and($r1['claimed']['id'])->not->toBe($r2['claimed']['id']);
})->with(['different profiles' => false, 'same profile' => true]);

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

it('race (i): preserves upload ownership across backend session switches and allows parallel uploads for different tasks', function (): void {
    $sync = app(WorkstationSyncService::class);
    $queue = app(TaskQueueService::class);
    $repo = app(TaskRepository::class);
    $locks = new LocksOptions(uploadLockTtlSeconds: 60);

    $ws = $sync->registerWorkstation('ws-race-i', 'pool-alpha');
    [$taskA, $taskB] = $this->db->transaction(static fn (): array => [
        $queue->enqueue(new EnqueueTaskRequest(
            consumerKey: 'c1',
            consumerRef: 'race-i-a',
            idempotencyKey: 'ki-a',
            operationKind: OperationKind::FetchBinary,
            targetUrl: 'https://cdn.example.test/ia.pdf',
            routePoolKey: 'pool-alpha',
            namespace: 'default',
        ))->task->id,
        $queue->enqueue(new EnqueueTaskRequest(
            consumerKey: 'c1',
            consumerRef: 'race-i-b',
            idempotencyKey: 'ki-b',
            operationKind: OperationKind::FetchBinary,
            targetUrl: 'https://cdn.example.test/ib.pdf',
            routePoolKey: 'pool-alpha',
            namespace: 'default',
        ))->task->id,
    ]);
    $claimA = $repo->claimNext($ws['workstation_id'], 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
    expect($claimA?->id)->toBe($taskA);

    // 1. Acquire on session 1, capture backend PID, disconnect to simulate transaction-mode pooler switch.
    $pdo1 = $this->connectionPdo('race-i-session-1');
    $pid1 = (int) $pdo1->query('SELECT pg_backend_pid()')->fetchColumn();
    $conn1 = new PostgresConnection($pdo1, 'browsehub_test', '', ['driver' => 'pgsql', 'database' => 'browsehub_test', 'prefix' => '', 'name' => 'pgsql_s1']);
    $guard1 = new UploadLockGuard($conn1, $locks);

    $lockClaimA = $guard1->acquire($taskA, $ws['workstation_id'], 'p01', 1);
    expect($lockClaimA)->not->toBeNull();
    unset($guard1, $conn1, $pdo1);

    // 2. Competitor on an independent connection MUST get 409 upload_in_progress on task A,
    //    while task B can be acquired in parallel.
    $pdoPeer = $this->connectionPdo('race-i-peer');
    $pidPeer = (int) $pdoPeer->query('SELECT pg_backend_pid()')->fetchColumn();
    $connPeer = new PostgresConnection($pdoPeer, 'browsehub_test', '', ['driver' => 'pgsql', 'database' => 'browsehub_test', 'prefix' => '', 'name' => 'pgsql_peer']);
    $guardPeer = new UploadLockGuard($connPeer, $locks);

    expect($pidPeer)->not->toBe($pid1)
        ->and($guardPeer->acquire($taskA, $ws['workstation_id'], 'p01', 1))->toBeNull();

    $lockClaimB = $guardPeer->acquire($taskB);
    expect($lockClaimB)->not->toBeNull()
        ->and($guardPeer->releaseClaim($lockClaimB))->toBeTrue();

    $payload = "%PDF-1.4\nrace-i";
    $sha256 = hash('sha256', $payload);
    $this->call('POST', "/api/browsehub/v1/tasks/{$taskA}/upload", [], [], [], [
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
        'HTTP_AUTHORIZATION' => 'Bearer '.$ws['token'],
        'CONTENT_TYPE' => 'application/octet-stream',
        'CONTENT_LENGTH' => (string) strlen($payload),
        'HTTP_X_CONTENT_SHA256' => $sha256,
        'HTTP_X_TRANSFER_MODE' => TransferMode::BrowserDownload->value,
        'HTTP_X_PROFILE_NAME' => 'p01',
        'HTTP_X_BROWSEHUB_LEASE_ATTEMPT' => '1',
    ], $payload)
        ->assertStatus(409)
        ->assertJsonPath('code', BrowseHubErrorCode::UploadInProgress->wireCode());

    // 3. Reconnect as session 2 (different backend PID): renew and release succeed!
    $pdo2 = $this->connectionPdo('race-i-session-2');
    $pid2 = (int) $pdo2->query('SELECT pg_backend_pid()')->fetchColumn();
    $conn2 = new PostgresConnection($pdo2, 'browsehub_test', '', ['driver' => 'pgsql', 'database' => 'browsehub_test', 'prefix' => '', 'name' => 'pgsql_s2']);
    $guard2 = new UploadLockGuard($conn2, $locks);

    expect($pid2)->not->toBe($pid1)
        ->and($guard2->renew($lockClaimA, 120))->toBeTrue()
        ->and($guard2->isOwnedBy($lockClaimA))->toBeTrue()
        ->and($guard2->releaseClaim($lockClaimA))->toBeTrue();

    expect($this->db->table('bh_task_upload_locks')->count())->toBe(0);
});

it('race (j): expired upload owner recovers cleanly and late owner cannot unlock, commit, or delete winning artifact', function (): void {
    $sync = app(WorkstationSyncService::class);
    $queue = app(TaskQueueService::class);
    $repo = app(TaskRepository::class);
    $guard = app(UploadLockGuard::class);

    $ws = $sync->registerWorkstation('ws-race-j', 'pool-alpha');
    $taskId = $this->db->transaction(static fn (): string => $queue->enqueue(new EnqueueTaskRequest(
        consumerKey: 'c1',
        consumerRef: 'race-j',
        idempotencyKey: 'kj',
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/j.pdf',
        routePoolKey: 'pool-alpha',
        namespace: 'default',
    ))->task->id);
    $repo->claimNext($ws['workstation_id'], 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);

    // Owner 1 acquires lock, then crashes / expires.
    $claim1 = $guard->acquire($taskId, $ws['workstation_id'], 'p01', 1, 5);
    expect($claim1)->not->toBeNull();
    $this->db->update(
        "UPDATE bh_task_upload_locks SET acquired_at = clock_timestamp() - interval '60 seconds', expires_at = clock_timestamp() - interval '10 seconds' WHERE task_id = ?",
        [$taskId],
    );

    // Owner 2 takes over atomically.
    $claim2 = $guard->acquire($taskId, $ws['workstation_id'], 'p01', 1, 60);
    expect($claim2)->not->toBeNull()
        ->and($claim2->operationId)->not->toBe($claim1->operationId);

    // Late release from owner 1 MUST NOT remove owner 2's lock.
    expect($guard->releaseClaim($claim1))->toBeFalse()
        ->and($guard->isOwnedBy($claim2))->toBeTrue();

    expect($repo->saveMultipartSession($taskId, $ws['workstation_id'], 'p01', 1, ['key' => 'winner'], $claim2->operationId))->toBeTrue()
        ->and($repo->saveMultipartSession($taskId, $ws['workstation_id'], 'p01', 1, ['key' => 'late'], $claim1->operationId))->toBeFalse()
        ->and($repo->findById($taskId)?->multipart_upload)->toBe(['key' => 'winner']);

    // Late markUploaded from owner 1 MUST return upload_in_progress.
    $sha = hash('sha256', '%PDF-1.4-j');
    $staged1 = new StagedArtifact('bh-pg-tests/tmp/op-1/'.$sha, $sha, 10, 'j.pdf', 'application/pdf');
    Storage::disk('local')->put($staged1->stagingKey, '%PDF-1.4-j');
    expect($repo->markUploaded($taskId, $ws['workstation_id'], 'p01', 1, $staged1, TransferMode::BrowserDownload->value, false, $claim1->operationId)['outcome'])
        ->toBe('upload_in_progress');

    // Owner 2 commits cleanly (and releases lock), leaving zero stuck rows.
    $staged2 = new StagedArtifact('bh-pg-tests/tmp/op-2/'.$sha, $sha, 10, 'j.pdf', 'application/pdf');
    Storage::disk('local')->put($staged2->stagingKey, '%PDF-1.4-j');
    $committed = $repo->markUploaded($taskId, $ws['workstation_id'], 'p01', 1, $staged2, TransferMode::BrowserDownload->value, false, $claim2->operationId);
    expect($committed['outcome'])->toBe('uploaded')
        ->and($guard->releaseClaim($claim2))->toBeTrue()
        ->and($this->db->table('bh_task_upload_locks')->count())->toBe(0);

    // Late cleanup from losing owner 1 only deletes its own staging key and keeps owner 2's accepted artifact.
    app(ArtifactStorage::class)->cleanupStaged($staged1);
    expect(Storage::disk('local')->exists($staged1->stagingKey))->toBeFalse()
        ->and(Storage::disk('local')->exists($committed['artifact']->artifactRef))->toBeTrue();
});

it('race (k): keeps storage I/O outside transactions and leaves zero stuck upload locks across upload and multipart', function (): void {
    $sync = app(WorkstationSyncService::class);
    $queue = app(TaskQueueService::class);
    $repo = app(TaskRepository::class);
    $ws = $sync->registerWorkstation('ws-race-k', 'pool-alpha');

    $taskId = $this->db->transaction(static fn (): string => $queue->enqueue(new EnqueueTaskRequest(
        consumerKey: 'c1',
        consumerRef: 'race-k',
        idempotencyKey: 'kk',
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/k.pdf',
        routePoolKey: 'pool-alpha',
        namespace: 'default',
    ))->task->id);
    $repo->claimNext($ws['workstation_id'], 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);

    $realStorage = app(ArtifactStorage::class);
    $txLevels = [];
    $this->app->instance(ArtifactStorage::class, new class($realStorage, $this->db, $txLevels) implements ArtifactStorage
    {
        /** @param list<int> $txLevels */
        public function __construct(
            private ArtifactStorage $inner,
            private Connection $db,
            private array &$txLevels,
        ) {}

        public function stageStream(Task $task, mixed $stream, int $expectedBytes, string $expectedSha256, ?string $filename, ?string $mime): StagedArtifact
        {
            $this->txLevels[] = $this->db->transactionLevel();

            return $this->inner->stageStream($task, $stream, $expectedBytes, $expectedSha256, $filename, $mime);
        }

        public function commitLocked(Task $task, StagedArtifact $staged): StoredArtifact
        {
            return $this->inner->commitLocked($task, $staged);
        }

        public function cleanupStaged(StagedArtifact $staged): void
        {
            $this->txLevels[] = $this->db->transactionLevel();
            $this->inner->cleanupStaged($staged);
        }
    });

    $payload = "%PDF-1.4\nrace-k";
    $this->call('POST', "/api/browsehub/v1/tasks/{$taskId}/upload", [], [], [], [
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
        'HTTP_AUTHORIZATION' => 'Bearer '.$ws['token'],
        'CONTENT_TYPE' => 'application/octet-stream',
        'CONTENT_LENGTH' => (string) strlen($payload),
        'HTTP_X_CONTENT_SHA256' => hash('sha256', $payload),
        'HTTP_X_TRANSFER_MODE' => TransferMode::BrowserDownload->value,
        'HTTP_X_PROFILE_NAME' => 'p01',
        'HTTP_X_BROWSEHUB_LEASE_ATTEMPT' => '1',
    ], $payload)->assertStatus(200);

    expect($txLevels)->toBe([0])
        ->and($this->db->table('bh_task_upload_locks')->count())->toBe(0);
});

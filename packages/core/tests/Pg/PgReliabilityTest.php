<?php

declare(strict_types=1);

use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Application\Tasks\TaskQueueService;
use BrowseHub\Application\Tasks\UploadLockGuard;
use BrowseHub\Configuration\LocksOptions;
use BrowseHub\Configuration\TasksOptions;
use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Contracts\Storage\MultipartArtifactStorage;
use BrowseHub\Contracts\Tasks\TaskLifecycleObserver;
use BrowseHub\Core\Tests\Support\PgTestCase;
use BrowseHub\Domain\Dto\CompletedMultipart;
use BrowseHub\Domain\Dto\EnqueueTaskRequest;
use BrowseHub\Domain\Dto\RouteDescriptor;
use BrowseHub\Domain\Dto\StagedArtifact;
use BrowseHub\Domain\Dto\StoredArtifact;
use BrowseHub\Domain\Dto\UpstreamResolutionResult;
use BrowseHub\Domain\Enums\OperationKind;
use BrowseHub\Domain\Enums\TaskStatus;
use BrowseHub\Errors\BrowseHubErrorCode;
use BrowseHub\Infrastructure\Eloquent\Task;
use BrowseHub\Infrastructure\Repositories\TaskRepository;
use Illuminate\Database\Connection;
use Illuminate\Support\Str;

require_once __DIR__.'/../Support/PgTestCase.php';

uses(PgTestCase::class)->group('pg');

/**
 * Wraps the suite's pool provider: optionally forces resolveUpstream() to a generic block and
 * runs a hook between the sync service's binding read and its desired_generation write.
 */
function bhDecoratedProvider(ProxyProvider $inner): ProxyProvider
{
    return new class($inner) implements ProxyProvider
    {
        public ?UpstreamResolutionResult $forcedUpstream = null;

        /** @var (Closure(): void)|null */
        public ?Closure $onDescribeRoutes = null;

        public function __construct(private readonly ProxyProvider $inner) {}

        public function listActiveRoutesForPool(string $routePoolKey, bool $includeDirect = false): array
        {
            return $this->inner->listActiveRoutesForPool($routePoolKey, $includeDirect);
        }

        public function listPoolKeysForRoute(string $routeRef): array
        {
            return $this->inner->listPoolKeysForRoute($routeRef);
        }

        public function describeRoute(string $routeRef): ?RouteDescriptor
        {
            return $this->inner->describeRoute($routeRef);
        }

        public function describeRoutes(array $routeRefs): array
        {
            $hook = $this->onDescribeRoutes;
            $this->onDescribeRoutes = null;
            if ($hook !== null) {
                $hook();
            }

            return $this->inner->describeRoutes($routeRefs);
        }

        public function resolveUpstream(string $routeRef): UpstreamResolutionResult
        {
            return $this->forcedUpstream ?? $this->inner->resolveUpstream($routeRef);
        }

        public function enforceUniqueRoutePerWorkstation(): bool
        {
            return $this->inner->enforceUniqueRoutePerWorkstation();
        }
    };
}

/** @param array<string, mixed> $context */
function bhRequest(string $key, array $context = []): EnqueueTaskRequest
{
    return new EnqueueTaskRequest(
        consumerKey: 'reliability',
        consumerRef: $key,
        idempotencyKey: $key,
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/files/'.$key.'.pdf',
        routePoolKey: 'pool-alpha',
        contextPayload: $context,
    );
}

it('rejects context_payload retry hints the claim query cannot evaluate', function (array $context, string $message): void {
    $queue = app(TaskQueueService::class);

    expect(fn () => $this->db->transaction(static fn () => $queue->enqueue(bhRequest('poison', $context))))
        ->toThrow(InvalidArgumentException::class, $message);
    expect($this->db->table('bh_tasks')->count())->toBe(0);
})->with([
    'string max_attempts' => [['max_attempts' => 'three'], 'context_payload.max_attempts'],
    'float max_attempts' => [['max_attempts' => 2.5], 'context_payload.max_attempts'],
    'zero max_attempts' => [['max_attempts' => 0], 'context_payload.max_attempts'],
    'above ceiling' => [['max_attempts' => TasksOptions::MAX_ATTEMPTS_CEILING + 1], 'context_payload.max_attempts'],
    'string allow_direct' => [['allow_direct' => 'maybe'], 'context_payload.allow_direct'],
]);

it('keeps claiming other tasks of the pool once a valid retry hint is stored', function (): void {
    $queue = app(TaskQueueService::class);
    $repo = app(TaskRepository::class);
    $ws = app(WorkstationSyncService::class)->registerWorkstation('ws-hints', 'pool-alpha')['workstation_id'];

    $this->db->transaction(static function () use ($queue): void {
        $queue->enqueue(bhRequest('hinted', ['max_attempts' => 1, 'allow_direct' => false]));
        $queue->enqueue(bhRequest('plain'));
    });

    $first = $repo->claimNext($ws, 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
    expect($first?->consumer_ref)->toBe('hinted')
        ->and($repo->markFailed($first->id, $ws, 'p01', 1, 'timeout', null, true)['outcome'])->toBe('failed');

    $second = $repo->claimNext($ws, 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
    expect($second?->consumer_ref)->toBe('plain');
});

it('stores redirect hosts in the normalised form it validated', function (): void {
    $queue = app(TaskQueueService::class);
    $request = new EnqueueTaskRequest(
        consumerKey: 'reliability',
        consumerRef: 'hosts',
        idempotencyKey: 'hosts',
        operationKind: OperationKind::FetchBinary,
        targetUrl: 'https://cdn.example.test/files/hosts.pdf',
        routePoolKey: 'pool-alpha',
        allowedRedirectHosts: [' CDN.example.test ', 'cdn.example.test', 'files.example.test'],
    );

    $task = $this->db->transaction(static fn () => $queue->enqueue($request))->task;

    expect($task->allowed_redirect_hosts)->toBe(['cdn.example.test', 'files.example.test']);
});

it('reports the reconciled lease identity to observers without persisting it', function (): void {
    $observer = new class implements TaskLifecycleObserver
    {
        public ?Task $failed = null;

        public function lockBeforeTask(Task $task, ?StagedArtifact $staged): void {}

        public function onUploaded(Task $task, StoredArtifact $artifact): void {}

        public function onFailed(Task $task, string $errorCode, ?string $detail): void
        {
            $this->failed = $task;
        }

        public function onConsumed(Task $task): void {}
    };
    $repo = new TaskRepository($this->db, app(TasksOptions::class), new LocksOptions, app(ControlOutbox::class), observer: $observer);
    $ws = app(WorkstationSyncService::class)->registerWorkstation('ws-reconcile', 'pool-alpha')['workstation_id'];
    $task = $this->db->transaction(static fn () => app(TaskQueueService::class)->enqueue(bhRequest('orphan')))->task;
    expect($repo->claimNext($ws, 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120)?->id)->toBe($task->id);

    expect($repo->reconcileOrphanedTasks(10, static fn (Task $t): bool => $t->id === $task->id))->toBe(1)
        ->and($observer->failed?->status)->toBe(TaskStatus::Failed)
        ->and($observer->failed?->assigned_workstation_id)->toBe($ws)
        ->and($observer->failed?->assigned_profile_name)->toBe('p01')
        ->and($repo->findById($task->id)?->assigned_workstation_id)->toBeNull();
});

it('takes the upload lock on the write connection of a read/write split', function (): void {
    $base = config('database.connections.pgsql');
    expect($base)->toBeArray();
    // The read host refuses connections: any statement routed to the read PDO fails loudly.
    config()->set('database.connections.pgsql_split', [
        ...$base,
        'read' => ['host' => '127.0.0.1', 'port' => 1],
        'write' => ['host' => $base['host'], 'port' => $base['port']],
        'sticky' => false,
    ]);
    $split = $this->app['db']->connection('pgsql_split');
    expect($split)->toBeInstanceOf(Connection::class);
    $split->statement('SET search_path TO '.$this->fixtureSchema);

    $guard = new UploadLockGuard($split, new LocksOptions(uploadLockTtlSeconds: 60));
    $taskId = (string) Str::uuid();
    $other = $this->connectionPdo('browsehub-upload-lock-peer');
    $peerAcquire = static function () use ($other, $taskId): bool {
        $opId = (string) Str::uuid();
        $stmt = $other->prepare(<<<'SQL'
            INSERT INTO bh_task_upload_locks (task_id, operation_id, acquired_at, expires_at, updated_at)
            VALUES (?, ?, clock_timestamp(), clock_timestamp() + interval '60 seconds', clock_timestamp())
            ON CONFLICT (task_id) DO UPDATE SET
                operation_id = EXCLUDED.operation_id,
                acquired_at = clock_timestamp(),
                expires_at = EXCLUDED.expires_at,
                updated_at = clock_timestamp()
            WHERE bh_task_upload_locks.expires_at <= clock_timestamp()
            RETURNING operation_id
        SQL);
        $stmt->execute([$taskId, $opId]);
        $acquired = $stmt->fetchColumn() === $opId;
        if ($acquired) {
            $other->prepare('DELETE FROM bh_task_upload_locks WHERE task_id = ? AND operation_id = ?')->execute([$taskId, $opId]);
        }

        return $acquired;
    };

    try {
        $claim = $guard->acquire($taskId);
        expect($claim)->not->toBeNull()
            ->and($guard->isOwnedBy($claim))->toBeTrue()
            ->and($peerAcquire())->toBeFalse()
            ->and($guard->releaseClaim($claim))->toBeTrue()
            ->and($peerAcquire())->toBeTrue();
    } finally {
        $split->disconnect();
    }
});

it('never regresses desired_generation when a binding changes during GET /config', function (): void {
    $provider = bhDecoratedProvider(app(ProxyProvider::class));
    $this->app->instance(ProxyProvider::class, $provider);
    $sync = app(WorkstationSyncService::class);
    $ws = $sync->registerWorkstation('ws-cas')['workstation_id'];
    $sync->bindProfile($ws, 'p01', 'route-a');

    // A route revision bump makes /config recompute (and want to persist) a new generation.
    $this->db->table('bh_profile_bindings')->where('workstation_id', $ws)->update(['desired_generation' => 'b1:r1:e3:c4']);
    $peer = $this->connectionPdo('browsehub-concurrent-bind');
    $provider->onDescribeRoutes = static function () use ($peer, $ws): void {
        // A concurrent bindProfile() commits revision 2 after /config has read revision 1.
        $peer->prepare("UPDATE bh_profile_bindings SET binding_revision = 2, desired_generation = 'b2:r2:e3:c4' WHERE workstation_id = ?")
            ->execute([$ws]);
    };

    $sync->desiredConfigForWorkstation($ws);

    $row = $this->db->table('bh_profile_bindings')->where('workstation_id', $ws)->first(['binding_revision', 'desired_generation']);
    expect($row?->binding_revision)->toBe(2)
        ->and($row?->desired_generation)->toBe('b2:r2:e3:c4');
});

it('gives a generic upstream block its own generation so recovery is re-applied', function (): void {
    $provider = bhDecoratedProvider(app(ProxyProvider::class));
    $this->app->instance(ProxyProvider::class, $provider);
    $sync = app(WorkstationSyncService::class);
    $ws = $sync->registerWorkstation('ws-upstream')['workstation_id'];
    $sync->bindProfile($ws, 'p01', 'route-a');
    $plain = $sync->computeDesiredDescriptor(1, 'route-a', $provider->describeRoute('route-a'))['generation'];

    $provider->forcedUpstream = UpstreamResolutionResult::blocked('provider_maintenance');
    $blocked = $sync->desiredConfigForWorkstation($ws)['profiles'][0];
    expect($blocked['mode'])->toBe('blocked')
        ->and($blocked['block_reason'])->toBe('provider_maintenance')
        ->and($blocked['desired_generation'])->toBe($plain.':route_blocked')
        ->and($sync->isBlockedGeneration($blocked['desired_generation']))->toBeTrue();

    $ack = $sync->recordAckBatch($ws, [[
        'profile_name' => 'p01',
        'desired_generation' => $blocked['desired_generation'],
        'applied_generation' => $blocked['desired_generation'],
        'apply_status' => 'blocked',
    ]]);
    expect($ack['updated'])->toBe(1);

    $provider->forcedUpstream = null;
    $recovered = $sync->desiredConfigForWorkstation($ws)['profiles'][0];
    expect($recovered['mode'])->toBe('proxy')
        ->and($recovered['desired_generation'])->toBe($plain)
        ->and($recovered['desired_generation'])->not->toBe($blocked['desired_generation'])
        ->and($this->db->table('bh_profile_bindings')->where('workstation_id', $ws)->value('desired_generation'))->toBe($plain);
});

/**
 * Records the lifecycle callbacks a repository makes, for the transition tests below.
 */
function bhRecordingObserver(): TaskLifecycleObserver
{
    return new class implements TaskLifecycleObserver
    {
        /** @var list<string> */
        public array $events = [];

        public function lockBeforeTask(Task $task, ?StagedArtifact $staged): void
        {
            $this->events[] = 'lock:'.$task->consumer_ref;
        }

        public function onUploaded(Task $task, StoredArtifact $artifact): void
        {
            $this->events[] = 'uploaded:'.$task->consumer_ref;
        }

        public function onFailed(Task $task, string $errorCode, ?string $detail): void
        {
            $this->events[] = 'failed:'.$task->consumer_ref.':'.$errorCode;
        }

        public function onConsumed(Task $task): void
        {
            $this->events[] = 'consumed:'.$task->consumer_ref;
        }
    };
}

/** Moves a task straight to `uploaded` with the artifact columns the table constraint requires. */
function bhForceUploaded(Connection $db, string $taskId): void
{
    $db->update(
        "UPDATE bh_tasks
         SET status = 'uploaded', lease_until = NULL, assigned_workstation_id = NULL, assigned_profile_name = NULL,
             artifact_ref = 'artifacts/forced.pdf', artifact_size_bytes = 10, artifact_sha256 = decode(repeat('ab', 32), 'hex')
         WHERE id = ?",
        [$taskId],
    );
}

it('requeues a retryable failure while attempts remain and fences the stale lease', function (): void {
    $repo = app(TaskRepository::class);
    $ws = app(WorkstationSyncService::class)->registerWorkstation('ws-requeue', 'pool-alpha')['workstation_id'];
    $task = $this->db->transaction(static fn () => app(TaskQueueService::class)->enqueue(bhRequest('requeue', ['max_attempts' => 2])))->task;
    $claim = static fn (): ?Task => $repo->claimNext($ws, 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);

    expect($claim()?->id)->toBe($task->id)
        ->and($repo->markFailed($task->id, $ws, 'p01', 1, 'timeout', 'slow', true))
        ->toBe(['outcome' => 'requeued', 'status' => 'pending', 'attempts' => 1]);

    $row = $this->db->table('bh_tasks')->where('id', $task->id)->first(['status', 'lease_until', 'assigned_workstation_id', 'error_code']);
    expect($row?->status)->toBe('pending')
        ->and($row?->lease_until)->toBeNull()
        ->and($row?->assigned_workstation_id)->toBeNull()
        ->and($row?->error_code)->toBe('timeout');

    expect($claim()?->attempts)->toBe(2)
        // The first lease (attempt 1) is gone: its late failure report must not touch attempt 2.
        ->and($repo->markFailed($task->id, $ws, 'p01', 1, 'timeout', null, true)['outcome'])->toBe('lease_superseded')
        // max_attempts = 2 is spent, so a retryable failure of attempt 2 is terminal.
        ->and($repo->markFailed($task->id, $ws, 'p01', 2, 'timeout', null, true)['outcome'])->toBe('failed')
        ->and($repo->markFailed(Str::uuid()->toString(), $ws, 'p01', 1, 'timeout', null, true)['outcome'])->toBe('not_found');
});

it('consumes only uploaded tasks and only inside the caller transaction', function (): void {
    $observer = bhRecordingObserver();
    $repo = new TaskRepository($this->db, app(TasksOptions::class), new LocksOptions, app(ControlOutbox::class), observer: $observer);
    $task = $this->db->transaction(static fn () => app(TaskQueueService::class)->enqueue(bhRequest('consume')))->task;

    expect(fn () => $repo->markConsumedLocked($task->id))
        ->toThrow(LogicException::class, 'requires an active transaction');
    expect(fn () => $this->db->transaction(static fn () => $repo->markConsumedLocked($task->id)))
        ->toThrow(LogicException::class, 'Expected uploaded BrowseHub task');
    expect($this->db->table('bh_tasks')->where('id', $task->id)->value('status'))->toBe('pending');

    bhForceUploaded($this->db, $task->id);
    $this->db->transaction(static fn () => $repo->markConsumedLocked($task->id));

    expect($this->db->table('bh_tasks')->where('id', $task->id)->value('status'))->toBe('consumed')
        ->and($observer->events)->toBe(['consumed:consume']);
});

it('retires pending and uploaded tasks but never a leased one', function (): void {
    $observer = bhRecordingObserver();
    $repo = new TaskRepository($this->db, app(TasksOptions::class), new LocksOptions, app(ControlOutbox::class), observer: $observer);
    $ws = app(WorkstationSyncService::class)->registerWorkstation('ws-retire', 'pool-alpha')['workstation_id'];
    $queue = app(TaskQueueService::class);
    [$leased, $pending, $uploaded] = $this->db->transaction(static fn (): array => [
        $queue->enqueue(bhRequest('retire-leased'))->task,
        $queue->enqueue(bhRequest('retire-pending'))->task,
        $queue->enqueue(bhRequest('retire-uploaded'))->task,
    ]);
    expect($repo->claimNext($ws, 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120)?->id)->toBe($leased->id);
    bhForceUploaded($this->db, $uploaded->id);
    $observer->events = [];

    expect($repo->retireMismatchedActiveTask($leased->id, 'consumer_mismatch', 'leased'))->toBeFalse()
        ->and($repo->retireMismatchedActiveTask(Str::uuid()->toString(), 'consumer_mismatch', 'missing'))->toBeFalse()
        ->and($repo->retireMismatchedActiveTask($pending->id, 'consumer_mismatch', 'pending'))->toBeTrue()
        ->and($repo->retireMismatchedActiveTask($uploaded->id, 'consumer_mismatch', 'uploaded'))->toBeTrue()
        ->and($repo->retireMismatchedActiveTask($uploaded->id, 'consumer_mismatch', 'again'))->toBeFalse();

    $rows = $this->db->table('bh_tasks')->orderBy('consumer_ref')->get(['consumer_ref', 'status', 'error_code', 'artifact_ref'])
        ->map(static fn (object $row): array => (array) $row)->all();
    expect($rows)->toBe([
        ['consumer_ref' => 'retire-leased', 'status' => 'leased', 'error_code' => null, 'artifact_ref' => null],
        ['consumer_ref' => 'retire-pending', 'status' => 'failed', 'error_code' => 'consumer_mismatch', 'artifact_ref' => null],
        ['consumer_ref' => 'retire-uploaded', 'status' => 'failed', 'error_code' => 'consumer_mismatch', 'artifact_ref' => null],
    ])->and($observer->events)->toContain('failed:retire-pending:consumer_mismatch', 'failed:retire-uploaded:consumer_mismatch')
        ->and($observer->events)->not->toContain('failed:retire-leased:consumer_mismatch');
});

it('enforces every worker-failure-codes.json vector and mixed-version compatibility rules on PG17', function (): void {
    $fixturePath = dirname(__DIR__, 4).'/worker/tests/fixtures/worker-failure-codes.json';
    expect(is_file($fixturePath))->toBeTrue();

    /** @var array{direction: string, vectors: list<array{name: string, error_code: string, retryable: bool, attempt: int, max_attempts: int, expected_outcome: string, expected_status: string}>} $fixture */
    $fixture = json_decode((string) file_get_contents($fixturePath), true, 512, JSON_THROW_ON_ERROR);
    expect($fixture['direction'])->toBe('rust_to_php');

    $repo = app(TaskRepository::class);
    $queue = app(TaskQueueService::class);
    $wsData = app(WorkstationSyncService::class)->registerWorkstation('ws-failure-codes', 'pool-alpha');
    $ws = $wsData['workstation_id'];
    $token = $wsData['token'];

    foreach ($fixture['vectors'] as $idx => $vec) {
        $key = sprintf('vec-%02d-%s', $idx, substr($vec['name'], 0, 24));
        $task = $this->db->transaction(static fn () => $queue->enqueue(bhRequest($key, ['max_attempts' => $vec['max_attempts']]))->task);
        $claimed = $repo->claimNext($ws, 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
        expect($claimed?->id)->toBe($task->id);

        if ($vec['attempt'] > 1) {
            $this->db->table('bh_tasks')->where('id', $task->id)->update(['attempts' => $vec['attempt']]);
        }

        $result = $repo->markFailed(
            taskId: $task->id,
            workstationId: $ws,
            profileName: 'p01',
            leaseAttempt: $vec['attempt'],
            errorCode: $vec['error_code'],
            detail: 'fixture vector '.$vec['name'],
            retryable: $vec['retryable'],
        );

        expect($result['outcome'])->toBe($vec['expected_outcome'], 'Vector outcome mismatch: '.$vec['name']);
        $row = $this->db->table('bh_tasks')->where('id', $task->id)->first(['status', 'attempts', 'error_code', 'assigned_workstation_id']);
        expect($row?->status)->toBe($vec['expected_status'], 'Vector status mismatch: '.$vec['name'])
            ->and($row?->attempts)->toBe($vec['attempt'])
            ->and($row?->error_code)->toBe($vec['error_code'])
            ->and($row?->assigned_workstation_id)->toBeNull();

        // Keep each vector isolated so a requeued task is not reclaimed by the next vector.
        $this->db->table('bh_tasks')->where('id', $task->id)->update(['status' => TaskStatus::Failed->value]);
    }

    // Invalid format rejected with HTTP 422 without changing task state or owner.
    $invalidTask = $this->db->transaction(static fn () => $queue->enqueue(bhRequest('invalid-format', ['max_attempts' => 2]))->task);
    $claimedInvalid = $repo->claimNext($ws, 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120);
    expect($claimedInvalid?->id)->toBe($invalidTask->id);

    $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$token,
        'X-BrowseHub-Lease-Attempt' => '1',
    ])->postJson("/api/browsehub/v1/tasks/{$invalidTask->id}/fail", [
        'profile_name' => 'p01',
        'error_code' => 'INVALID CODE!',
        'retryable' => true,
    ])->assertStatus(422);

    $untouched = $repo->findById($invalidTask->id);
    expect($untouched?->status)->toBe(TaskStatus::Leased)
        ->and($untouched?->assigned_workstation_id)->toBe($ws)
        ->and($untouched?->attempts)->toBe(1);

    // Late report from superseded attempt returns 409 lease_superseded and does not touch active attempt.
    $this->db->table('bh_tasks')->where('id', $invalidTask->id)->update(['attempts' => 2]);
    $this->withHeaders([
        'Accept' => 'application/json',
        'X-BrowseHub-Protocol' => '1',
        'Authorization' => 'Bearer '.$token,
        'X-BrowseHub-Lease-Attempt' => '1',
    ])->postJson("/api/browsehub/v1/tasks/{$invalidTask->id}/fail", [
        'profile_name' => 'p01',
        'error_code' => 'http_503',
        'retryable' => true,
    ])->assertStatus(409)
        ->assertJsonPath('code', BrowseHubErrorCode::LeaseSuperseded->wireCode());

    $stillAttempt2 = $repo->findById($invalidTask->id);
    expect($stillAttempt2?->status)->toBe(TaskStatus::Leased)
        ->and($stillAttempt2?->attempts)->toBe(2)
        ->and($stillAttempt2?->assigned_workstation_id)->toBe($ws);
});

it('notifies observer and aborts multipart staging at most once across retries, terminal failure, and late reports', function (): void {
    $observer = bhRecordingObserver();
    $aborted = [];
    $deleted = [];
    $mp = new class($aborted, $deleted) implements MultipartArtifactStorage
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
            return 600;
        }

        public function start(string $stagingKey): string
        {
            return 'up-1';
        }

        public function signedParts(string $stagingKey, string $uploadId, int $bytes, array $checksums, int $expiresAt): array
        {
            return [];
        }

        public function completeStaging(string $stagingKey, string $uploadId, int $bytes, array $checksums): CompletedMultipart
        {
            throw new LogicException('Not used');
        }

        public function readPrefix(CompletedMultipart $completed, int $bytes = 8192): string
        {
            return '';
        }

        public function promoteStaged(Task $task, CompletedMultipart $completed, string $sha256, int $bytes, string $filename, string $mime, ?string $detectedExtension = null): StagedArtifact
        {
            throw new LogicException('Not used');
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

    $repo = new TaskRepository(
        db: $this->db,
        tasksOptions: app(TasksOptions::class),
        locksOptions: new LocksOptions,
        outbox: app(ControlOutbox::class),
        multipartStorage: $mp,
        observer: $observer,
    );
    $ws = app(WorkstationSyncService::class)->registerWorkstation('ws-once', 'pool-alpha')['workstation_id'];
    $task = $this->db->transaction(static fn () => app(TaskQueueService::class)->enqueue(bhRequest('once-task', ['max_attempts' => 2]))->task);

    expect($repo->claimNext($ws, 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120)?->attempts)->toBe(1);
    expect($repo->saveMultipartSession($task->id, $ws, 'p01', 1, ['key' => 'staging/mp-1', 'upload_id' => 'up-1']))->toBeTrue();

    // Retryable failure on attempt 1 aborts staging once and does NOT emit onFailed.
    $r1 = $repo->recordFailure($task->id, $ws, 'p01', 1, 'http_503', 'temp', true);
    expect($r1->toArray())->toBe(['outcome' => 'requeued', 'status' => 'pending', 'attempts' => 1])
        ->and($aborted)->toBe([['key' => 'staging/mp-1', 'upload_id' => 'up-1']])
        ->and($observer->events)->not->toContain('failed:once-task:http_503');

    // Attempt 2 starts a new multipart session; late attempt 1 report is ignored (no abort, no notify).
    expect($repo->claimNext($ws, 'p01', ['pool-alpha'], [OperationKind::FetchBinary->value], null, 120)?->attempts)->toBe(2);
    expect($repo->saveMultipartSession($task->id, $ws, 'p01', 2, ['key' => 'staging/mp-2', 'upload_id' => 'up-2']))->toBeTrue();

    $late = $repo->recordFailure($task->id, $ws, 'p01', 1, 'http_404', 'late', false);
    expect($late->toArray())->toBe(['outcome' => 'lease_superseded'])
        ->and($aborted)->toHaveCount(1);

    // Final failure on attempt 2 aborts mp-2 once and emits onFailed exactly once.
    $r2 = $repo->recordFailure($task->id, $ws, 'p01', 2, 'http_503', 'exhausted', true);
    expect($r2->toArray())->toBe(['outcome' => 'failed', 'status' => 'failed', 'attempts' => 2])
        ->and($aborted)->toBe([
            ['key' => 'staging/mp-1', 'upload_id' => 'up-1'],
            ['key' => 'staging/mp-2', 'upload_id' => 'up-2'],
        ])
        ->and($observer->events)->toContain('failed:once-task:http_503');

    // Duplicate terminal report does not notify or abort again.
    $dup = $repo->recordFailure($task->id, $ws, 'p01', 2, 'http_503', 'dup', true);
    expect($dup->toArray())->toBe(['outcome' => 'lease_superseded'])
        ->and($aborted)->toHaveCount(2)
        ->and(count(array_filter($observer->events, static fn (string $e): bool => str_starts_with($e, 'failed:'))))->toBe(1);
});

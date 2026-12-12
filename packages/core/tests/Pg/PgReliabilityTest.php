<?php

declare(strict_types=1);

use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Application\Tasks\TaskQueueService;
use BrowseHub\Application\Tasks\UploadLockGuard;
use BrowseHub\Configuration\LocksOptions;
use BrowseHub\Configuration\TasksOptions;
use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Contracts\Tasks\TaskLifecycleObserver;
use BrowseHub\Core\Tests\Support\PgTestCase;
use BrowseHub\Domain\Dto\EnqueueTaskRequest;
use BrowseHub\Domain\Dto\RouteDescriptor;
use BrowseHub\Domain\Dto\StagedArtifact;
use BrowseHub\Domain\Dto\StoredArtifact;
use BrowseHub\Domain\Dto\UpstreamResolutionResult;
use BrowseHub\Domain\Enums\OperationKind;
use BrowseHub\Domain\Enums\TaskStatus;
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

    $guard = new UploadLockGuard($split, new LocksOptions);
    $taskId = (string) Str::uuid();
    $other = $this->connectionPdo('browsehub-upload-lock-peer');
    $key = (new LocksOptions)->uploadPrefix.$taskId;
    $peerTry = static function () use ($other, $key): bool {
        $stmt = $other->prepare('SELECT pg_try_advisory_lock(hashtextextended(?, 0)) AS acquired');
        $stmt->execute([$key]);
        $acquired = (bool) $stmt->fetchColumn();
        if ($acquired) {
            $other->prepare('SELECT pg_advisory_unlock(hashtextextended(?, 0))')->execute([$key]);
        }

        return $acquired;
    };

    try {
        expect($guard->tryAcquire($taskId))->toBeTrue()
            ->and($peerTry())->toBeFalse();
        $guard->release($taskId);
        expect($peerTry())->toBeTrue();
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
        ->and($blocked['desired_generation'])->toBe($plain.':upstream_blocked')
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

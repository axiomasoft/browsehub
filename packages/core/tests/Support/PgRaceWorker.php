<?php

declare(strict_types=1);

use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Application\Tasks\UploadLockGuard;
use BrowseHub\Configuration\CentrifugoOptions;
use BrowseHub\Configuration\ChallengeProfilesOptions;
use BrowseHub\Configuration\LocksOptions;
use BrowseHub\Configuration\TasksOptions;
use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Contracts\Storage\ArtifactStorage;
use BrowseHub\Contracts\Tasks\TaskLifecycleObserver;
use BrowseHub\Domain\Dto\ResolvedUpstreamProxy;
use BrowseHub\Domain\Dto\RouteDescriptor;
use BrowseHub\Domain\Dto\StagedArtifact;
use BrowseHub\Domain\Dto\StoredArtifact;
use BrowseHub\Domain\Dto\UpstreamResolutionResult;
use BrowseHub\Infrastructure\Challenges\ConfigChallengeProfileProvider;
use BrowseHub\Infrastructure\Eloquent\Task;
use BrowseHub\Infrastructure\Repositories\TaskRepository;
use BrowseHub\Infrastructure\Repositories\WorkstationRepository;
use Illuminate\Database\ConnectionResolver;
use Illuminate\Database\Eloquent\Model;
use Illuminate\Database\PostgresConnection;
use Psr\Log\NullLogger;

require dirname(__DIR__, 4).'/vendor/autoload.php';

/**
 * Isolated PostgreSQL connection worker for BrowseHub multi-session concurrency race tests.
 * Executes real production classes (`TaskRepository`, `WorkstationSyncService`, `UploadLockGuard`).
 */
$payload = json_decode((string) ($argv[1] ?? '{}'), true, flags: JSON_THROW_ON_ERROR);

$pdo = new PDO(
    (string) $payload['dsn'],
    (string) $payload['user'],
    (string) $payload['password'],
    [
        PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION,
        PDO::ATTR_DEFAULT_FETCH_MODE => PDO::FETCH_ASSOC,
    ],
);
$pdo->exec('SET search_path TO '.$payload['schema']);
$pdo->exec("SET application_name TO '".str_replace("'", "''", (string) $payload['app'])."'");
$pdo->exec("SET lock_timeout TO '4s'");

$dbName = (string) ($pdo->query('SELECT current_database()')->fetchColumn() ?: 'postgres');
$connection = new PostgresConnection($pdo, $dbName, '', [
    'driver' => 'pgsql',
    'database' => $dbName,
    'prefix' => '',
    'name' => 'pgsql',
]);

$resolver = new ConnectionResolver(['pgsql' => $connection]);
$resolver->setDefaultConnection('pgsql');
Model::setConnectionResolver($resolver);

$proxyProvider = new class implements ProxyProvider
{
    public function listActiveRoutesForPool(string $routePoolKey, bool $includeDirect = false): array
    {
        return [];
    }

    public function listPoolKeysForRoute(string $routeRef): array
    {
        return ['pool-alpha'];
    }

    public function describeRoute(string $routeRef): RouteDescriptor
    {
        return new RouteDescriptor($routeRef, 'route-alpha', 2, 3, 4, false, true, false, false, false);
    }

    public function describeRoutes(array $routeRefs): array
    {
        $out = [];
        foreach ($routeRefs as $ref) {
            $out[$ref] = $this->describeRoute($ref);
        }

        return $out;
    }

    public function resolveUpstream(string $routeRef): UpstreamResolutionResult
    {
        return UpstreamResolutionResult::ok(new ResolvedUpstreamProxy('http', '198.51.100.25', 3128, 'w', 's', 4));
    }

    public function enforceUniqueRoutePerWorkstation(): bool
    {
        return true;
    }
};

$outbox = new ControlOutbox($connection, new CentrifugoOptions(pushEnabled: true, channelNamespaces: ['browsehub']), $proxyProvider);
$locksOptions = new LocksOptions;
$tasksOptions = new TasksOptions(leaseGraceSeconds: 30);

$waitBarrier = static function (PDO $pdo, ?string $barrierKey): void {
    if ($barrierKey === null || $barrierKey === '') {
        return;
    }
    $stmt = $pdo->prepare('SELECT pg_advisory_lock_shared(hashtextextended(:k, 0)), pg_advisory_unlock_shared(hashtextextended(:k, 0))');
    $stmt->execute([':k' => $barrierKey]);
};

$mode = (string) $payload['mode'];

try {
    if ($mode === 'claim_next') {
        $waitBarrier($pdo, is_string($payload['barrier_key'] ?? null) ? $payload['barrier_key'] : null);

        $repo = new TaskRepository($connection, $tasksOptions, $locksOptions, $outbox);
        /** @var list<string> $pools */
        $pools = $payload['pools'] ?? [(string) $payload['pool']];
        /** @var list<string> $ops */
        $ops = $payload['ops'] ?? ['fetch_binary'];
        $claimed = $repo->claimNext(
            workstationId: (string) $payload['ws'],
            profileName: (string) $payload['profile'],
            poolKeys: $pools,
            allowedOperations: $ops,
            bindingNamespace: is_string($payload['namespace'] ?? null) ? $payload['namespace'] : 'default',
            leaseSeconds: 120,
        );

        echo json_encode([
            'status' => 'ok',
            'claimed' => $claimed instanceof Task ? ['id' => $claimed->id, 'attempts' => $claimed->attempts] : null,
        ], JSON_THROW_ON_ERROR);
        exit(0);
    }

    if (in_array($mode, ['reconcile_race', 'expire_race', 'mark_uploaded_race'], true)) {
        $ownerId = (string) $payload['owner_id'];
        $barrierKey = is_string($payload['barrier_key'] ?? null) ? $payload['barrier_key'] : null;

        $observer = new class($connection, $pdo, $ownerId, $barrierKey, $waitBarrier) implements TaskLifecycleObserver
        {
            /** @param Closure(PDO, ?string): void $waitBarrier */
            public function __construct(
                private PostgresConnection $db,
                private PDO $pdo,
                private string $ownerId,
                private ?string $barrierKey,
                private Closure $waitBarrier,
            ) {}

            public function lockBeforeTask(Task $task, ?StagedArtifact $staged): void
            {
                ($this->waitBarrier)($this->pdo, $this->barrierKey);
                $this->db->selectOne('SELECT id FROM bh_test_owners WHERE id = ? FOR UPDATE', [$this->ownerId]);
            }

            public function onUploaded(Task $task, StoredArtifact $artifact): void
            {
                $this->db->table('bh_test_owners')->where('id', $this->ownerId)->increment('touch_count');
            }

            public function onFailed(Task $task, string $errorCode, ?string $detail): void
            {
                $this->db->table('bh_test_owners')->where('id', $this->ownerId)->increment('touch_count');
            }

            public function onConsumed(Task $task): void {}
        };

        $storage = new class implements ArtifactStorage
        {
            public function stageStream(Task $task, mixed $stream, int $expectedBytes, string $expectedSha256, ?string $filename, ?string $mime): StagedArtifact
            {
                throw new LogicException('Not used in worker');
            }

            public function commitLocked(Task $task, StagedArtifact $staged): StoredArtifact
            {
                return new StoredArtifact(
                    artifactRef: 'committed/'.$task->id.'/'.$staged->sha256,
                    filename: $staged->filename,
                    mime: $staged->mime,
                    sizeBytes: $staged->sizeBytes,
                    sha256: $staged->sha256,
                    detectedExtension: $staged->detectedExtension,
                );
            }

            public function cleanupStaged(StagedArtifact $staged): void {}
        };

        $repo = new TaskRepository(
            db: $connection,
            tasksOptions: $tasksOptions,
            locksOptions: $locksOptions,
            outbox: $outbox,
            storage: $storage,
            observer: $observer,
        );

        if ($mode === 'reconcile_race') {
            $reconciled = $repo->reconcileOrphanedTasks(limit: 10, isOrphaned: static fn (Task $t): bool => $t->id === (string) $payload['task_id']);
            echo json_encode(['status' => 'ok', 'reconciled' => $reconciled], JSON_THROW_ON_ERROR);
            exit(0);
        }

        if ($mode === 'expire_race') {
            $expired = $repo->expireExhaustedLeases(['pool-alpha']);
            echo json_encode(['status' => 'ok', 'expired' => $expired], JSON_THROW_ON_ERROR);
            exit(0);
        }

        $sha = hash('sha256', '%PDF-1.4');
        $staged = new StagedArtifact('tmp/'.$payload['task_id'], $sha, 8, 'doc.pdf', 'application/pdf', 'pdf');
        $res = $repo->markUploaded(
            taskId: (string) $payload['task_id'],
            workstationId: (string) $payload['ws'],
            profileName: (string) $payload['profile'],
            leaseAttempt: (int) $payload['attempt'],
            staged: $staged,
            transportTier: 'browser_download',
            multipart: false,
        );
        echo json_encode(['status' => 'ok', 'outcome' => $res['outcome']], JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($mode === 'hold_upload_lock') {
        $guard = new UploadLockGuard($connection, $locksOptions);
        $taskId = (string) $payload['task_id'];
        $pid = (int) $pdo->query('SELECT pg_backend_pid()')->fetchColumn();
        $claim = $guard->acquire($taskId);
        if ($claim === null) {
            echo json_encode(['status' => 'ok', 'acquired' => false, 'backend_pid' => $pid], JSON_THROW_ON_ERROR);
            exit(0);
        }

        try {
            // Signal readiness and block on barrier until parent finishes testing 409 upload_in_progress.
            $waitBarrier($pdo, is_string($payload['barrier_key'] ?? null) ? $payload['barrier_key'] : null);
        } finally {
            $guard->releaseClaim($claim);
        }
        echo json_encode(['status' => 'ok', 'acquired' => true, 'backend_pid' => $pid, 'operation_id' => $claim->operationId], JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($mode === 'upload_advisory') {
        $guard = new UploadLockGuard($connection, $locksOptions);
        $pid = (int) $pdo->query('SELECT pg_backend_pid()')->fetchColumn();
        $claim = $guard->acquire((string) $payload['task_id']);
        if ($claim !== null) {
            $guard->releaseClaim($claim);
        }
        echo json_encode(['status' => 'ok', 'acquired' => $claim !== null, 'backend_pid' => $pid], JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($mode === 'record_ack') {
        $waitBarrier($pdo, is_string($payload['barrier_key'] ?? null) ? $payload['barrier_key'] : null);

        $sync = new WorkstationSyncService(
            db: $connection,
            workstations: new WorkstationRepository($connection),
            proxyProvider: $proxyProvider,
            challengeProfiles: new ConfigChallengeProfileProvider(new ChallengeProfilesOptions),
            outbox: $outbox,
            logger: new NullLogger,
        );

        /** @var list<array<string, mixed>> $items */
        $items = $payload['items'];
        $res = $sync->recordAckBatch((string) $payload['ws'], $items);
        echo json_encode(['status' => 'ok', 'result' => $res], JSON_THROW_ON_ERROR);
        exit(0);
    }

    echo json_encode(['status' => 'error', 'message' => 'Unknown mode: '.$mode], JSON_THROW_ON_ERROR);
    exit(2);
} catch (Throwable $e) {
    if ($pdo->inTransaction()) {
        $pdo->rollBack();
    }
    echo json_encode([
        'status' => 'exception',
        'code' => $e->getCode(),
        'message' => $e->getMessage(),
    ], JSON_THROW_ON_ERROR);
    exit(0);
}

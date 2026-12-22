<?php

declare(strict_types=1);

use Aws\Command;
use Aws\MockHandler;
use Aws\Result;
use Aws\S3\Exception\S3Exception;
use Aws\S3\S3Client;
use Aws\Signature\S3SignatureV4;
use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Application\Tasks\MultipartUploadService;
use BrowseHub\Configuration\CentrifugoOptions;
use BrowseHub\Configuration\ChallengeProfilesOptions;
use BrowseHub\Configuration\LocksOptions;
use BrowseHub\Configuration\MultipartOptions;
use BrowseHub\Configuration\StorageOptions;
use BrowseHub\Configuration\TasksOptions;
use BrowseHub\Contracts\Challenges\PayloadValidator;
use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Contracts\Storage\ArtifactStorage;
use BrowseHub\Contracts\Storage\MultipartArtifactStorage;
use BrowseHub\Contracts\Tasks\TaskLeaseGate;
use BrowseHub\Contracts\Tasks\TaskLifecycleObserver;
use BrowseHub\Core\Tests\CoreTestCase;
use BrowseHub\Domain\Dto\CompletedMultipart;
use BrowseHub\Domain\Dto\PayloadValidationResult;
use BrowseHub\Domain\Dto\StagedArtifact;
use BrowseHub\Domain\Dto\StoredArtifact;
use BrowseHub\Infrastructure\Challenges\ConfigChallengeProfileProvider;
use BrowseHub\Infrastructure\Challenges\DefaultHtmlGuardValidator;
use BrowseHub\Infrastructure\Eloquent\Task;
use BrowseHub\Infrastructure\Repositories\TaskRepository;
use BrowseHub\Infrastructure\Storage\FlysystemArtifactStorage;
use BrowseHub\Infrastructure\Storage\S3MultipartArtifactStorage;
use GuzzleHttp\Psr7\Response as Psr7Response;
use Illuminate\Contracts\Filesystem\Factory as FilesystemFactory;
use Illuminate\Database\ConnectionInterface;
use Illuminate\Database\SQLiteConnection;
use Illuminate\Filesystem\AwsS3V3Adapter;
use Illuminate\Support\Facades\Storage;
use Illuminate\Support\Str;
use League\Flysystem\AwsS3V3\AwsS3V3Adapter as FlysystemS3Adapter;
use League\Flysystem\Filesystem;
use Pdo\Sqlite;

uses(CoreTestCase::class);

function makeTaskRepoForMultipart(ConnectionInterface $db, ?ArtifactStorage $storage = null, ?TaskLifecycleObserver $observer = null, ?TaskLeaseGate $gate = null): TaskRepository
{
    $outbox = new ControlOutbox($db, new CentrifugoOptions(pushEnabled: false), Mockery::mock(ProxyProvider::class));

    return new TaskRepository(
        db: $db,
        tasksOptions: new TasksOptions,
        locksOptions: new LocksOptions,
        outbox: $outbox,
        storage: $storage,
        leaseGate: $gate,
        observer: $observer,
    );
}

function makeSqliteTaskDb(): SQLiteConnection
{
    $pdo = new Sqlite('sqlite::memory:');
    $pdo->setAttribute(PDO::ATTR_ERRMODE, PDO::ERRMODE_EXCEPTION);
    $pdo->createFunction('clock_timestamp', static fn (): string => now()->toIso8601String(), 0);
    $pdo->createFunction('decode', static fn (string $hex, string $_fmt): string => (string) hex2bin($hex), 2);
    $pdo->createFunction('jsonb_set', static function (string $doc, string $path, string $val): string {
        $data = json_decode($doc, true, flags: JSON_THROW_ON_ERROR);
        $key = trim($path, '{}');
        $data[$key] = json_decode($val, true, flags: JSON_THROW_ON_ERROR);

        return json_encode($data, JSON_THROW_ON_ERROR);
    }, 3);

    $connection = new class($pdo, ':memory:', '', ['name' => 'sqlite_mp']) extends SQLiteConnection
    {
        public function select($query, $bindings = [], $useReadPdo = true, array $fetchUsing = [])
        {
            $sql = str_replace(
                [' FOR UPDATE', 't.lease_until >= clock_timestamp() - make_interval(secs => ?)'],
                ['', "unixepoch(t.lease_until) >= unixepoch('now') - ?"],
                (string) $query,
            );

            return parent::select($sql, $bindings, $useReadPdo, $fetchUsing);
        }

        public function affectingStatement($query, $bindings = [])
        {
            $sql = str_replace(
                ["COALESCE(multipart_upload, '{}'::jsonb)", '?::jsonb'],
                ["COALESCE(multipart_upload, '{}')", '?'],
                (string) $query,
            );

            return parent::affectingStatement($sql, $bindings);
        }
    };

    app('db')->extend('sqlite_mp_driver', static fn (): SQLiteConnection => $connection);
    config()->set('database.connections.sqlite_mp', [
        'driver' => 'sqlite_mp_driver',
        'database' => ':memory:',
    ]);
    app('db')->purge('sqlite_mp');

    $connection->statement(<<<'SQL'
        CREATE TABLE bh_tasks (
            id TEXT PRIMARY KEY,
            consumer_key TEXT NOT NULL,
            consumer_ref TEXT NOT NULL,
            idempotency_key TEXT NOT NULL,
            operation_kind TEXT NOT NULL,
            namespace TEXT NULL,
            target_url TEXT NOT NULL,
            referer_url TEXT NULL,
            allowed_redirect_hosts TEXT NULL,
            expected_filename TEXT NULL,
            route_pool_key TEXT NOT NULL,
            challenge_profile_key TEXT NULL,
            allow_html INTEGER NOT NULL DEFAULT 0,
            max_bytes INTEGER NOT NULL,
            context_payload TEXT NOT NULL DEFAULT '{}',
            assigned_workstation_id TEXT NULL,
            assigned_profile_name TEXT NULL,
            status TEXT NOT NULL,
            transport_tier TEXT NULL,
            attempts INTEGER NOT NULL DEFAULT 0,
            lease_until TEXT NULL,
            last_heartbeat_at TEXT NULL,
            bytes_transferred INTEGER NULL,
            artifact_ref TEXT NULL,
            artifact_filename TEXT NULL,
            artifact_mime TEXT NULL,
            artifact_size_bytes INTEGER NULL,
            artifact_sha256 BLOB NULL,
            error_code TEXT NULL,
            error_detail TEXT NULL,
            multipart_upload TEXT NULL,
            created_at TEXT NULL,
            updated_at TEXT NULL
        )
    SQL);

    return $connection;
}

/** @return array{task_id: string, session_id: string, workstation_id: string} */
function seedSqliteMultipartTask(SQLiteConnection $db): array
{
    $taskId = (string) Str::uuid();
    $sessionId = (string) Str::uuid();
    $wsId = (string) Str::uuid();
    $checksum = base64_encode(hash('sha256', 'x', binary: true));

    $db->table('bh_tasks')->insert([
        'id' => $taskId,
        'consumer_key' => 'c1',
        'consumer_ref' => 'ref-1',
        'idempotency_key' => 'idem-1',
        'operation_kind' => 'fetch_binary',
        'namespace' => 'default',
        'target_url' => 'https://cdn.example.test/doc.pdf',
        'expected_filename' => 'doc.pdf',
        'route_pool_key' => 'pool-alpha',
        'allow_html' => 0,
        'max_bytes' => 1024 * 1024,
        'context_payload' => '{}',
        'assigned_workstation_id' => $wsId,
        'assigned_profile_name' => 'p01',
        'status' => 'leased',
        'attempts' => 1,
        'lease_until' => now()->addMinute()->toIso8601String(),
        'multipart_upload' => json_encode([
            'session_id' => $sessionId,
            'workstation' => $wsId,
            'profile' => 'p01',
            'attempt' => 1,
            'bytes' => 128,
            'sha256' => str_repeat('a', 64),
            'checksums' => [$checksum],
            'transfer_mode' => 'extension',
            'filename' => 'doc.pdf',
            'content_type' => 'application/pdf',
            'key' => 'staging/key-1',
            'upload_id' => 'up-1',
            'expires_at' => time() + 300,
        ], JSON_THROW_ON_ERROR),
    ]);

    return [
        'task_id' => $taskId,
        'session_id' => $sessionId,
        'workstation_id' => $wsId,
    ];
}

it('rejects insecure HTTP S3 multipart endpoints unless explicitly opted in for tests', function (): void {
    $options = MultipartOptions::fromArray([
        'enabled' => true,
        'upload_endpoint' => 'http://127.0.0.1:9000',
        'disk' => 's3',
    ]);

    $strict = new S3MultipartArtifactStorage(app(FilesystemFactory::class), $options, allowHttpEndpoint: false);
    $localTest = new S3MultipartArtifactStorage(app(FilesystemFactory::class), $options, allowHttpEndpoint: true);

    expect($strict->isEnabled())->toBeFalse()
        ->and($localTest->isEnabled())->toBeTrue();
});

it('binds Content-Length, ChecksumSHA256, and UNSIGNED-PAYLOAD into S3 presigned parts and validates part ETags', function (): void {
    $checksum = base64_encode(hash('sha256', 'hello', binary: true));
    $head404 = static fn (): S3Exception => new S3Exception('Not Found', new Command('HeadObject'), [
        'response' => new Psr7Response(404),
    ]);

    $mockHandler = new MockHandler([
        new Result(['UploadId' => 'up-123']),
        $head404(),
        new Result(['Parts' => [['PartNumber' => 1, 'Size' => 5, 'ETag' => '"etag-1"', 'ChecksumSHA256' => $checksum]]]),
        new Result(['ETag' => '"final-etag"']),
        new Result(['ETag' => '"final-etag"', 'ContentLength' => 5]),
        $head404(),
        new Result(['Parts' => [['PartNumber' => 1, 'Size' => 5, 'ETag' => '"etag-1"', 'ChecksumSHA256' => $checksum]]]),
    ]);

    $defaultClient = new S3Client([
        'version' => 'latest',
        'region' => 'us-east-1',
        'endpoint' => 'https://s3.example.test',
        'use_path_style_endpoint' => true,
        'credentials' => ['key' => 'test-key', 'secret' => 'test-secret'],
    ]);
    $defaultFlysystem = new FlysystemS3Adapter($defaultClient, 'artifacts');
    $defaultS3Adapter = new AwsS3V3Adapter(new Filesystem($defaultFlysystem), $defaultFlysystem, ['bucket' => 'artifacts', 'key' => 'k'], $defaultClient);
    $defaultFactory = Mockery::mock(FilesystemFactory::class);
    $defaultFactory->shouldReceive('disk')->with('s3')->andReturn($defaultS3Adapter);

    $strictStorage = new S3MultipartArtifactStorage(
        filesystems: $defaultFactory,
        options: new MultipartOptions(enabled: true, uploadEndpoint: 'https://s3.example.test', disk: 's3', partSizeBytes: 5 * 1024 * 1024, maxBytes: 100 * 1024 * 1024),
    );
    $checksum = base64_encode(hash('sha256', 'hello', binary: true));
    expect(fn (): array => $strictStorage->signedParts('staging/task-1/1/sess-1', 'up-123', 5, [$checksum], time() + 600))
        ->toThrow(RuntimeException::class, 'S3 did not bind the size and SHA-256 to the signed part.');

    $client = new S3Client([
        'version' => 'latest',
        'region' => 'us-east-1',
        'endpoint' => 'https://s3.example.test',
        'use_path_style_endpoint' => true,
        'credentials' => ['key' => 'test-key', 'secret' => 'test-secret'],
        'signature_version' => 's3v4',
        'signature_provider' => static fn (string $_v, string $service, string $region): S3SignatureV4 => new class($service, $region) extends S3SignatureV4
        {
            protected function getHeaderBlacklist(): array
            {
                $headers = parent::getHeaderBlacklist();
                unset($headers['content-length']);

                return $headers;
            }
        },
        'handler' => $mockHandler,
    ]);

    $flysystemAdapter = new FlysystemS3Adapter($client, 'artifacts');
    $s3Adapter = new AwsS3V3Adapter(new Filesystem($flysystemAdapter), $flysystemAdapter, ['bucket' => 'artifacts', 'key' => 'k'], $client);

    $factory = Mockery::mock(FilesystemFactory::class);
    $factory->shouldReceive('disk')->with('s3')->andReturn($s3Adapter);

    $storage = new S3MultipartArtifactStorage(
        filesystems: $factory,
        options: new MultipartOptions(
            enabled: true,
            uploadEndpoint: 'https://s3.example.test',
            disk: 's3',
            partSizeBytes: 5 * 1024 * 1024,
            maxBytes: 100 * 1024 * 1024,
        ),
    );

    $uploadId = $storage->start('staging/task-1/1/sess-1');
    expect($uploadId)->toBe('up-123');

    $parts = $storage->signedParts('staging/task-1/1/sess-1', $uploadId, 5, [$checksum], time() + 600);

    expect($parts)->toHaveCount(1)
        ->and($parts[0]['headers']['content-length'])->toBe('5')
        ->and($parts[0]['headers']['x-amz-checksum-sha256'])->toBe($checksum)
        ->and($parts[0]['headers']['x-amz-content-sha256'])->toBe('UNSIGNED-PAYLOAD');

    $completed = $storage->completeStaging('staging/task-1/1/sess-1', $uploadId, 5, [$checksum]);
    expect($completed)->toBeInstanceOf(CompletedMultipart::class)
        ->and($completed->etag)->toBe('"final-etag"');

    $completedFake = new CompletedMultipart('s3', 'staging/task-1/1/sess-1', $uploadId, '"final-etag"', 5, '', [$checksum]);
    expect(fn (): CompletedMultipart => $storage->completeStaging($completedFake->key, $uploadId, 5, [base64_encode(str_repeat('a', 32))]))
        ->toThrow(DomainException::class);
});

it('requests ListParts with MaxParts >= 64 to support up to 64 parts', function (): void {
    $partData = str_repeat('B', 5);
    $checksum = base64_encode(hash('sha256', $partData, binary: true));
    $checksums = array_fill(0, 40, $checksum);
    $parts = [];
    foreach ($checksums as $index => $sum) {
        $parts[] = [
            'PartNumber' => $index + 1,
            'Size' => 5,
            'ETag' => '"etag-'.($index + 1).'"',
            'ChecksumSHA256' => $sum,
        ];
    }

    $seenMaxParts = null;
    $commands = [
        new S3Exception('Not Found', new Command('HeadObject'), ['response' => new Psr7Response(404)]),
        new Result(['Parts' => $parts, 'IsTruncated' => false]),
        new Result(['ETag' => '"final-40"']),
        new Result(['ETag' => '"final-40"', 'ContentLength' => 40 * 5]),
    ];

    $handler = static function (Command $command) use (&$commands, &$seenMaxParts): Result {
        if ($command->getName() === 'ListParts') {
            $seenMaxParts = $command['MaxParts'] ?? null;
        }
        $next = array_shift($commands);
        if ($next instanceof Throwable) {
            throw $next;
        }

        return $next;
    };

    $client = new S3Client([
        'version' => 'latest',
        'region' => 'us-east-1',
        'endpoint' => 'https://s3.example.test',
        'use_path_style_endpoint' => true,
        'credentials' => ['key' => 'test-key', 'secret' => 'test-secret'],
        'handler' => $handler,
    ]);

    $flysystemAdapter = new FlysystemS3Adapter($client, 'artifacts');
    $s3Adapter = new AwsS3V3Adapter(new Filesystem($flysystemAdapter), $flysystemAdapter, ['bucket' => 'artifacts', 'key' => 'k'], $client);
    $factory = Mockery::mock(FilesystemFactory::class);
    $factory->shouldReceive('disk')->with('s3')->andReturn($s3Adapter);

    $storage = new S3MultipartArtifactStorage(
        filesystems: $factory,
        options: new MultipartOptions(enabled: true, uploadEndpoint: 'https://s3.example.test', disk: 's3', partSizeBytes: 5, maxBytes: 1024 * 1024),
    );

    $completed = $storage->completeStaging('staging/task-40/1/sess-40', 'up-40', 40 * 5, $checksums);

    expect($seenMaxParts)->toBeGreaterThanOrEqual(64)
        ->and($completed->etag)->toBe('"final-40"')
        ->and($completed->sizeBytes)->toBe(200);
});

it('rejects HTML challenge staging payloads in MultipartUploadService::complete() and deletes staging cleanly', function (): void {
    Storage::fake('local');
    $db = makeSqliteTaskDb();
    $ids = seedSqliteMultipartTask($db);

    $repo = makeTaskRepoForMultipart($db);
    $mpStorage = Mockery::mock(MultipartArtifactStorage::class);
    $artifactStorage = Mockery::mock(ArtifactStorage::class);
    $validator = new DefaultHtmlGuardValidator(new ConfigChallengeProfileProvider(new ChallengeProfilesOptions));

    $completed = new CompletedMultipart('s3', 'staging/key-1', 'up-1', '"etag"', 128, '', [base64_encode(hash('sha256', 'x', binary: true))]);

    $mpStorage->shouldReceive('maxBytes')->andReturn(1024 * 1024);
    $mpStorage->shouldReceive('completeStaging')
        ->once()
        ->with('staging/key-1', 'up-1', 128, [base64_encode(hash('sha256', 'x', binary: true))])
        ->andReturn($completed);
    $mpStorage->shouldReceive('readPrefix')->once()->with($completed, 8192)->andReturn('<!DOCTYPE html><html><title>Just a moment...</title><body>Verify that you are human</body></html>');
    $mpStorage->shouldReceive('deleteStaging')->once()->with('staging/key-1');
    $mpStorage->shouldNotReceive('promoteStaged');
    $artifactStorage->shouldNotReceive('cleanupStaged');

    $service = new MultipartUploadService($repo, $mpStorage, $validator, $artifactStorage);
    $result = $service->complete($ids['task_id'], $ids['session_id'], $ids['workstation_id'], 'p01', 1, 1024 * 1024);

    expect($result['outcome'])->toBe('validation_failed')
        ->and($result['validation']?->valid)->toBeFalse()
        ->and($result['validation']?->errorCode)->toBe('challenge_or_html_payload');
});

it('runs try/finally cleanupStaged and deletes staging when markUploaded throws or is superseded', function (): void {
    Storage::fake('local');
    $db = makeSqliteTaskDb();
    $ids = seedSqliteMultipartTask($db);

    $staged = new StagedArtifact('committed/key-1', str_repeat('a', 64), 128, 'doc.pdf', 'application/pdf');
    $completed = new CompletedMultipart('s3', 'staging/key-1', 'up-1', '"etag"', 128, '', [base64_encode(hash('sha256', 'x', binary: true))]);

    // Case 1: markUploaded throws inside lockBeforeTask -> finally MUST cleanupStaged($staged) and deleteStaging($completed->key)
    $throwingObserver = new class implements TaskLifecycleObserver
    {
        public function lockBeforeTask(Task $task, ?StagedArtifact $staged): void
        {
            throw new RuntimeException('Simulated DB lock timeout');
        }

        public function onUploaded(Task $task, StoredArtifact $artifact): void {}

        public function onFailed(Task $task, string $errorCode, ?string $detail): void {}

        public function onConsumed(Task $task): void {}
    };

    $mpThrow = Mockery::mock(MultipartArtifactStorage::class);
    $mpThrow->shouldReceive('maxBytes')->andReturn(1024 * 1024);
    $mpThrow->shouldReceive('completeStaging')->once()->andReturn($completed);
    $mpThrow->shouldReceive('readPrefix')->once()->andReturn('%PDF-1.7 body');
    $mpThrow->shouldReceive('promoteStaged')->once()->andReturn($staged);
    $mpThrow->shouldReceive('deleteStaging')->once()->with('committed/key-1');
    $mpThrow->shouldReceive('deleteStaging')->once()->with('staging/key-1');

    $artifactThrow = Mockery::mock(ArtifactStorage::class);
    $artifactThrow->shouldReceive('cleanupStaged')->once()->with($staged);

    $validator = Mockery::mock(PayloadValidator::class);
    $validator->shouldReceive('validate')->andReturn(PayloadValidationResult::ok());

    $serviceThrow = new MultipartUploadService(
        makeTaskRepoForMultipart($db, $artifactThrow, $throwingObserver),
        $mpThrow,
        $validator,
        $artifactThrow,
    );

    expect(fn (): array => $serviceThrow->complete($ids['task_id'], $ids['session_id'], $ids['workstation_id'], 'p01', 1, 1024 * 1024))
        ->toThrow(RuntimeException::class, 'Simulated DB lock timeout');

    // Case 2: lease is superseded while promoting -> markUploaded returns lease_superseded -> cleanupStaged($staged) + deleteStaging($completed->key)
    $supersedingObserver = new class($db, $ids['task_id']) implements TaskLifecycleObserver
    {
        public function __construct(
            private SQLiteConnection $db,
            private string $taskId,
        ) {}

        public function lockBeforeTask(Task $task, ?StagedArtifact $staged): void
        {
            $this->db->table('bh_tasks')->where('id', $this->taskId)->update(['attempts' => 2]);
        }

        public function onUploaded(Task $task, StoredArtifact $artifact): void {}

        public function onFailed(Task $task, string $errorCode, ?string $detail): void {}

        public function onConsumed(Task $task): void {}
    };

    $mpSuperseded = Mockery::mock(MultipartArtifactStorage::class);
    $mpSuperseded->shouldReceive('maxBytes')->andReturn(1024 * 1024);
    $mpSuperseded->shouldReceive('completeStaging')->once()->andReturn($completed);
    $mpSuperseded->shouldReceive('readPrefix')->once()->andReturn('%PDF-1.7 body');
    $mpSuperseded->shouldReceive('promoteStaged')->once()->andReturn($staged);
    $mpSuperseded->shouldReceive('deleteStaging')->once()->with('committed/key-1');
    $mpSuperseded->shouldReceive('deleteStaging')->once()->with('staging/key-1');

    $artifactSuperseded = Mockery::mock(ArtifactStorage::class);
    $artifactSuperseded->shouldReceive('cleanupStaged')->once()->with($staged);

    $serviceSuperseded = new MultipartUploadService(
        makeTaskRepoForMultipart($db, $artifactSuperseded, $supersedingObserver),
        $mpSuperseded,
        $validator,
        $artifactSuperseded,
    );

    $supersededResult = $serviceSuperseded->complete($ids['task_id'], $ids['session_id'], $ids['workstation_id'], 'p01', 1, 1024 * 1024);
    expect($supersededResult['outcome'])->toBe('lease_superseded');
});

it('rejects a multipart completion when the lease expires or the owner cancels during promotion', function (bool $cancel): void {
    $db = makeSqliteTaskDb();
    $ids = seedSqliteMultipartTask($db);
    $gate = Mockery::mock(TaskLeaseGate::class);
    $gate->shouldReceive('applyClaimFilter')->once();
    if ($cancel) {
        $gate->shouldReceive('isClaimableLocked')->once()->andReturnFalse();
    } else {
        $gate->shouldNotReceive('isClaimableLocked');
    }

    $staged = new StagedArtifact('committed/key-1', str_repeat('a', 64), 128, 'doc.pdf', 'application/pdf');
    $mp = Mockery::mock(MultipartArtifactStorage::class);
    $mp->shouldReceive('maxBytes')->andReturn(1024 * 1024);
    $mp->shouldReceive('completeStaging')->once()->andReturn(new CompletedMultipart('s3', 'staging/key-1', 'up-1', '"etag"', 128, '', []));
    $mp->shouldReceive('readPrefix')->once()->andReturn('%PDF-1.7 body');
    $mp->shouldReceive('promoteStaged')->once()->andReturnUsing(static function () use ($db, $ids, $cancel, $staged): StagedArtifact {
        if (! $cancel) {
            $db->table('bh_tasks')->where('id', $ids['task_id'])->update(['lease_until' => now()->subMinute()->toIso8601String()]);
        }

        return $staged;
    });
    $mp->shouldReceive('deleteStaging')->once()->with('committed/key-1');
    $mp->shouldNotReceive('deleteStaging')->with('staging/key-1');
    $storage = Mockery::mock(ArtifactStorage::class);
    $storage->shouldNotReceive('commitLocked');
    $storage->shouldReceive('cleanupStaged')->once()->with($staged);
    $validator = Mockery::mock(PayloadValidator::class);
    $validator->shouldReceive('validate')->once()->andReturn(PayloadValidationResult::ok());

    $repo = makeTaskRepoForMultipart($db, $storage, gate: $gate);
    $service = new MultipartUploadService($repo, $mp, $validator, $storage);
    $result = $service->complete($ids['task_id'], $ids['session_id'], $ids['workstation_id'], 'p01', 1, 1024 * 1024, 'op-1');
    $task = $repo->findById($ids['task_id']);
    expect($result['outcome'])->toBe('lease_superseded')
        ->and($task?->artifact_ref)->toBeNull()
        ->and($task?->multipart_upload)->not->toHaveKey('receipt');
})->with(['expired' => false, 'cancelled' => true]);

it('returns the stored receipt idempotently on retry and cleans only losing staging keys on storage error', function (): void {
    Storage::fake('local');
    $db = makeSqliteTaskDb();
    $ids = seedSqliteMultipartTask($db);
    $repo = makeTaskRepoForMultipart($db);
    $validator = Mockery::mock(PayloadValidator::class);
    $validator->shouldReceive('validate')->andReturn(PayloadValidationResult::ok());

    // Case 1: completeStaging throws transient storage error -> no commit, no receipt, retry still works.
    $mpErr = Mockery::mock(MultipartArtifactStorage::class);
    $mpErr->shouldReceive('maxBytes')->andReturn(1024 * 1024);
    $mpErr->shouldReceive('completeStaging')->once()->andThrow(new RuntimeException('S3 temporarily unavailable'));
    $mpErr->shouldNotReceive('promoteStaged');
    $mpErr->shouldNotReceive('deleteStaging');

    $serviceErr = new MultipartUploadService($repo, $mpErr, $validator);
    expect(fn (): array => $serviceErr->complete($ids['task_id'], $ids['session_id'], $ids['workstation_id'], 'p01', 1, 1024 * 1024))
        ->toThrow(RuntimeException::class, 'S3 temporarily unavailable');

    // Case 2: complete succeeds and stores receipt; retry after lost response returns cached receipt without touching S3.
    $completed = new CompletedMultipart('s3', 'staging/key-1', 'up-1', '"etag"', 128, '', [base64_encode(hash('sha256', 'x', binary: true))]);
    $staged = new StagedArtifact('committed/'.$ids['task_id'].'/op-1/'.str_repeat('a', 64), str_repeat('a', 64), 128, 'doc.pdf', 'application/pdf');
    $mpOk = Mockery::mock(MultipartArtifactStorage::class);
    $mpOk->shouldReceive('maxBytes')->andReturn(1024 * 1024);
    $mpOk->shouldReceive('completeStaging')->once()->andReturn($completed);
    $mpOk->shouldReceive('readPrefix')->once()->andReturn('%PDF-1.7 body');
    $mpOk->shouldReceive('promoteStaged')->once()->andReturn($staged);
    $mpOk->shouldReceive('deleteStaging')->once()->with('staging/key-1');

    $serviceOk = new MultipartUploadService($repo, $mpOk, $validator);
    $first = $serviceOk->complete($ids['task_id'], $ids['session_id'], $ids['workstation_id'], 'p01', 1, 1024 * 1024);
    expect($first['outcome'])->toBe('uploaded')
        ->and($first['receipt']['task_id'])->toBe($ids['task_id']);

    $retry = $serviceOk->complete($ids['task_id'], $ids['session_id'], $ids['workstation_id'], 'p01', 1, 1024 * 1024);
    expect($retry['outcome'])->toBe('cached')
        ->and($retry['receipt'])->toBe($first['receipt']);
});

it('uses unique per-operation staging keys in FlysystemArtifactStorage so losing uploads never collide', function (): void {
    Storage::fake('local');
    $db = makeSqliteTaskDb();
    $ids = seedSqliteMultipartTask($db);
    $task = makeTaskRepoForMultipart($db)->findById($ids['task_id']);
    expect($task)->toBeInstanceOf(Task::class);

    $storage = new FlysystemArtifactStorage(
        app(FilesystemFactory::class),
        new StorageOptions(disk: 'local', prefix: 'bh-unique'),
        new DefaultHtmlGuardValidator(new ConfigChallengeProfileProvider(new ChallengeProfilesOptions)),
    );

    $body = '%PDF-1.4 unique-op';
    $sha = hash('sha256', $body);
    $s1 = fopen('php://temp', 'r+');
    $s2 = fopen('php://temp', 'r+');
    assert(is_resource($s1) && is_resource($s2));
    fwrite($s1, $body);
    rewind($s1);
    fwrite($s2, $body);
    rewind($s2);

    $staged1 = $storage->stageStream($task, $s1, strlen($body), $sha, 'doc.pdf', 'application/pdf');
    $staged2 = $storage->stageStream($task, $s2, strlen($body), $sha, 'doc.pdf', 'application/pdf');
    fclose($s1);
    fclose($s2);

    expect($staged1->stagingKey)->not->toBe($staged2->stagingKey);

    $storage->cleanupStaged($staged2);
    expect(Storage::disk('local')->exists($staged1->stagingKey))->toBeTrue()
        ->and(Storage::disk('local')->exists($staged2->stagingKey))->toBeFalse();
});

<?php

declare(strict_types=1);

use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Application\Tasks\TaskQueueService;
use BrowseHub\Configuration\BrowseHubOptions;
use BrowseHub\Configuration\ChallengeProfilesOptions;
use BrowseHub\Configuration\StaticProxyOptions;
use BrowseHub\Configuration\StorageOptions;
use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Contracts\Storage\ArtifactStorage;
use BrowseHub\Core\Tests\CoreTestCase;
use BrowseHub\Database\BrowseHubSchemaSets;
use BrowseHub\Diagnostics\BrowseHubDoctorCheck;
use BrowseHub\Domain\Dto\StagedArtifact;
use BrowseHub\Infrastructure\Challenges\ConfigChallengeProfileProvider;
use BrowseHub\Infrastructure\Challenges\DefaultHtmlGuardValidator;
use BrowseHub\Infrastructure\Eloquent\Task;
use BrowseHub\Infrastructure\Proxy\DirectProxyProvider;
use BrowseHub\Infrastructure\Proxy\StaticConfigProxyProvider;
use BrowseHub\Infrastructure\Storage\FlysystemArtifactStorage;
use BrowseHub\Panels\BrowseHubPanelProvider;
use BrowseHub\Plugins\BrowseHubCorePlugin;
use Illuminate\Filesystem\FilesystemManager;
use Packman\Context\Data\ScopeRef;
use Packman\Doctor\Data\DoctorContext;
use Packman\Doctor\Data\DoctorFinding;
use Packman\Doctor\Enums\Severity;
use Packman\Panels\Data\Panel\PanelContext;
use Packman\Panels\Data\Panel\PanelReference;

uses(CoreTestCase::class);

it('boots browsehub-core cleanly without proxyma-core or filament peers', function (): void {
    $manifest = json_decode(file_get_contents(dirname(__DIR__, 2).'/composer.json'), true, flags: JSON_THROW_ON_ERROR);
    expect(array_keys($manifest['require']))->not->toContain('axiomasoft/proxyma-core', 'axiomasoft/browsehub-proxyma-bridge', 'axiomasoft/browsehub-filament', 'filament/filament')
        ->and(app(ProxyProvider::class))->toBeInstanceOf(DirectProxyProvider::class)
        ->and(app(ArtifactStorage::class))->toBeInstanceOf(FlysystemArtifactStorage::class)
        ->and(app(BrowseHubCorePlugin::class)->manifest()->id)->toBe('axiomasoft.browsehub')
        ->and(is_dir(BrowseHubSchemaSets::migrationsPath()))->toBeTrue();
});

it('has zero imports of Proxyma, Filament, or App namespaces in browsehub-core', function (): void {
    $srcDir = dirname(__DIR__, 2).'/src';
    $iterator = new RecursiveIteratorIterator(new RecursiveDirectoryIterator($srcDir));
    $violations = [];

    foreach ($iterator as $file) {
        if (! $file instanceof SplFileInfo || ! $file->isFile() || $file->getExtension() !== 'php') {
            continue;
        }
        $contents = (string) file_get_contents($file->getPathname());
        if (preg_match('/^\s*use\s+(?:Proxyma|Filament|App)\\\\/m', $contents) === 1) {
            $violations[] = $file->getPathname();
        }
    }

    expect($violations)->toBe([]);
});

it('keeps BrowseHubServiceProvider within 80 lines', function (): void {
    $lines = file(dirname(__DIR__, 2).'/src/Laravel/BrowseHubServiceProvider.php');
    expect($lines)->toBeArray()
        ->and(count($lines))->toBeLessThanOrEqual(80);
});

it('resolves static proxy routes with monotonic revisions without Proxyma', function (): void {
    $options = StaticProxyOptions::fromArray([
        'enforce_unique_route_per_workstation' => true,
        'pools' => [
            'default-pool' => ['route-a', 'route-direct'],
        ],
        'routes' => [
            'route-a' => [
                'route_key' => 'egress-a',
                'scheme' => 'http',
                'host' => '198.51.100.10',
                'port' => 3128,
                'username' => 'user1',
                'password' => 'pass1',
                'revision' => 3,
                'endpoint_revision' => 2,
                'credential_version' => 4,
            ],
            'route-direct' => [
                'route_key' => 'direct-1',
                'is_direct' => true,
                'revision' => 1,
                'endpoint_revision' => 1,
                'credential_version' => 1,
            ],
        ],
    ]);

    $provider = new StaticConfigProxyProvider($options);

    expect($provider->listActiveRoutesForPool('default-pool', includeDirect: false))->toHaveCount(1)
        ->and($provider->listActiveRoutesForPool('default-pool', includeDirect: true))->toHaveCount(2)
        ->and($provider->listPoolKeysForRoute('route-a'))->toBe(['default-pool'])
        ->and($provider->describeRoute('route-a')?->credentialVersion)->toBe(4)
        ->and($provider->resolveUpstream('route-a')->proxy?->revealPassword())->toBe('pass1')
        ->and($provider->resolveUpstream('route-direct')->status)->toBe('direct');
});

it('stages, commits, and cleans up artifacts via 2-phase FlysystemArtifactStorage', function (): void {
    $tempRoot = sys_get_temp_dir().'/browsehub-flysystem-'.bin2hex(random_bytes(6));
    mkdir($tempRoot, 0775, true);

    config()->set('filesystems.disks.bh_test', [
        'driver' => 'local',
        'root' => $tempRoot,
    ]);

    $storage = new FlysystemArtifactStorage(
        filesystems: app(FilesystemManager::class),
        options: new StorageOptions(disk: 'bh_test', prefix: 'artifacts'),
        validator: new DefaultHtmlGuardValidator(new ConfigChallengeProfileProvider(new ChallengeProfilesOptions)),
    );

    $task = new Task;
    $task->id = '00000000-0000-0000-0000-000000000010';
    $task->max_bytes = 1024;
    $task->allow_html = false;

    $payload = "%PDF-1.7\nhello world";
    $sha256 = hash('sha256', $payload);
    $stream = fopen('php://memory', 'r+b');
    assert(is_resource($stream));
    fwrite($stream, $payload);
    rewind($stream);

    $staged = $storage->stageStream($task, $stream, strlen($payload), $sha256, 'doc.pdf', 'application/pdf');
    fclose($stream);

    expect($staged->sha256)->toBe($sha256)
        ->and($staged->sizeBytes)->toBe(strlen($payload));

    $committed = $storage->commitLocked($task, $staged);
    expect($committed->artifactRef)->toBe("artifacts/committed/{$task->id}/{$sha256}")
        ->and(file_exists($tempRoot.'/'.$committed->artifactRef))->toBeTrue();

    // Reject SHA-256 mismatch before touching committed store.
    $badStream = fopen('php://memory', 'r+b');
    assert(is_resource($badStream));
    fwrite($badStream, $payload);
    rewind($badStream);

    expect(fn (): StagedArtifact => $storage->stageStream($task, $badStream, strlen($payload), str_repeat('0', 64), 'doc.pdf', 'application/pdf'))
        ->toThrow(InvalidArgumentException::class, 'sha256_mismatch');
    fclose($badStream);

    // Reject HTML prefix for non-HTML task.
    $html = '<!DOCTYPE html><html><body>Access denied</body></html>';
    $htmlStream = fopen('php://memory', 'r+b');
    assert(is_resource($htmlStream));
    fwrite($htmlStream, $html);
    rewind($htmlStream);

    expect(fn (): StagedArtifact => $storage->stageStream($task, $htmlStream, strlen($html), hash('sha256', $html), 'doc.pdf', 'text/html'))
        ->toThrow(InvalidArgumentException::class, 'challenge_or_html_payload');
    fclose($htmlStream);
});

it('enforces SSRF protection on outbound target and referer URLs', function (): void {
    $queue = app(TaskQueueService::class);

    foreach ([
        'http://localhost/secret',
        'http://sub.localhost:8080/a',
        'http://127.0.0.1/a',
        'http://10.0.0.1/a',
        'http://172.16.0.5/a',
        'http://192.168.1.1/a',
        'http://169.254.169.254/latest/meta-data',
        'http://[::1]/a',
        'http://[fc00::1]/a',
        'http://[fe80::1]/a',
        'http://[::ffff:127.0.0.1]/a',
        'ftp://example.test/file.bin',
    ] as $badUrl) {
        expect(fn () => $queue->assertSafeOutboundUrl($badUrl))->toThrow(InvalidArgumentException::class);
    }

    $queue->assertSafeOutboundUrl('https://cdn.example.test/document.pdf');
    expect(true)->toBeTrue();
});

it('reports non-fatal doctor findings for missing provider bridge, mismatched partitions, and mismatched connection', function (): void {
    $options = BrowseHubOptions::fromArray([
        'connection' => 'other_pg',
        'proxy_mode' => 'provider',
        'centrifugo' => [
            'partitions' => 2,
            'expected_partitions' => 4,
        ],
    ]);

    $check = new BrowseHubDoctorCheck(
        config: app('config'),
        options: $options,
        externalProxyProviderBound: false,
    );

    $findings = $check->run(new DoctorContext);
    $codes = array_map(static fn (DoctorFinding $f): string => $f->code, $findings);

    expect($codes)->toContain('browsehub.same_connection')
        ->and($codes)->toContain('browsehub.centrifugo_partitions_match')
        ->and($codes)->toContain('browsehub.proxy_provider_bound');

    $partitionFinding = array_values(array_filter($findings, static fn (DoctorFinding $f): bool => $f->code === 'browsehub.centrifugo_partitions_match'))[0];
    expect($partitionFinding->severity)->toBe(Severity::Error);
});

it('compares b:r:e:c generation tuples numerically and detects blocked generations', function (): void {
    $sync = app(WorkstationSyncService::class);

    expect($sync->compareGenerations('b10:r1:e1:c1', 'b2:r99:e99:c99'))->toBe(1)
        ->and($sync->compareGenerations('b2:r3:e4:c5', 'b2:r3:e4:c6'))->toBe(-1)
        ->and($sync->compareGenerations('b2:r3:e4:c5', 'b2:r3:e4:c5'))->toBe(0)
        ->and($sync->isBlockedGeneration('b2:r3:e4:c5:unhealthy'))->toBeTrue()
        ->and($sync->isBlockedGeneration('b2:r3:e4:c5'))->toBeFalse();
});

it('fails closed in BrowseHubPanelProvider when Authorizer is unbound', function (): void {
    $provider = new BrowseHubPanelProvider;
    $access = $provider->access(
        new PanelContext(tenant: new ScopeRef('tenant-1'), actorKind: 'user', actorId: '42'),
        new PanelReference(providerKey: 'browsehub', panelId: 'admin', parent: null),
    );

    expect($access->view)->toBeFalse()
        ->and($access->actions)->toBe([])
        ->and($access->reason)->toBe('authorizer_unbound');
});

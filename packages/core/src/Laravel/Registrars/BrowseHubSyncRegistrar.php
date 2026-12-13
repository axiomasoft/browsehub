<?php

declare(strict_types=1);

namespace BrowseHub\Laravel\Registrars;

use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Application\Tasks\MultipartUploadService;
use BrowseHub\Application\Tasks\TaskQueueService;
use BrowseHub\Application\Tasks\UploadLockGuard;
use BrowseHub\Configuration\BrowseHubOptions;
use BrowseHub\Configuration\CentrifugoOptions;
use BrowseHub\Configuration\ChallengeProfilesOptions;
use BrowseHub\Configuration\LocksOptions;
use BrowseHub\Configuration\MultipartOptions;
use BrowseHub\Configuration\StaticProxyOptions;
use BrowseHub\Configuration\StorageOptions;
use BrowseHub\Configuration\TasksOptions;
use BrowseHub\Contracts\Challenges\ChallengeProfileProvider;
use BrowseHub\Contracts\Challenges\PayloadValidator;
use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Contracts\Proxy\RouteCatalogUiProvider;
use BrowseHub\Contracts\Routing\AllowedHostsResolver;
use BrowseHub\Contracts\Storage\ArtifactStorage;
use BrowseHub\Contracts\Storage\MultipartArtifactStorage;
use BrowseHub\Contracts\Tasks\TaskLeaseGate;
use BrowseHub\Contracts\Tasks\TaskLifecycleObserver;
use BrowseHub\Domain\Dto\CompletedMultipart;
use BrowseHub\Domain\Dto\StagedArtifact;
use BrowseHub\Infrastructure\Challenges\ConfigChallengeProfileProvider;
use BrowseHub\Infrastructure\Challenges\DefaultHtmlGuardValidator;
use BrowseHub\Infrastructure\Eloquent\Task;
use BrowseHub\Infrastructure\Proxy\DirectProxyProvider;
use BrowseHub\Infrastructure\Proxy\NullRouteCatalogUiProvider;
use BrowseHub\Infrastructure\Proxy\StaticConfigProxyProvider;
use BrowseHub\Infrastructure\Repositories\TaskRepository;
use BrowseHub\Infrastructure\Repositories\WorkstationRepository;
use BrowseHub\Infrastructure\Routing\SameOriginAllowedHostsResolver;
use BrowseHub\Infrastructure\Storage\FlysystemArtifactStorage;
use BrowseHub\Infrastructure\Storage\S3MultipartArtifactStorage;
use Illuminate\Contracts\Filesystem\Factory as FilesystemFactory;
use Illuminate\Contracts\Foundation\Application;
use Override;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;
use Packman\Foundation\Contracts\PackageRegistrar;
use Psr\Log\LoggerInterface;

/**
 * Registers repositories, standalone proxy/storage/challenge providers, sync service, and outbox.
 */
#[Spi(kind: SpiKind::Call, since: '1.0')]
final class BrowseHubSyncRegistrar implements PackageRegistrar
{
    #[Override]
    public function register(Application $app): void
    {
        $app->bindIf(ChallengeProfileProvider::class, static fn (Application $app): ChallengeProfileProvider => new ConfigChallengeProfileProvider(
            $app->make(ChallengeProfilesOptions::class),
        ));

        $app->bindIf(PayloadValidator::class, static fn (Application $app): PayloadValidator => new DefaultHtmlGuardValidator(
            $app->make(ChallengeProfileProvider::class),
        ));

        $app->bindIf(AllowedHostsResolver::class, static fn (Application $app): AllowedHostsResolver => new SameOriginAllowedHostsResolver(
            $app->make(TasksOptions::class),
        ));

        $app->bindIf(ProxyProvider::class, static function (Application $app): ProxyProvider {
            $options = $app->make(BrowseHubOptions::class);

            return match ($options->proxyMode) {
                'static' => new StaticConfigProxyProvider($app->make(StaticProxyOptions::class)),
                default => new DirectProxyProvider,
            };
        });

        $app->bindIf(RouteCatalogUiProvider::class, static function (Application $app): RouteCatalogUiProvider {
            $options = $app->make(BrowseHubOptions::class);

            return match ($options->proxyMode) {
                'static' => new StaticConfigProxyProvider($app->make(StaticProxyOptions::class)),
                default => new NullRouteCatalogUiProvider,
            };
        });

        $app->bindIf(ArtifactStorage::class, static fn (Application $app): ArtifactStorage => new FlysystemArtifactStorage(
            $app->make(FilesystemFactory::class),
            $app->make(StorageOptions::class),
            $app->make(PayloadValidator::class),
            $app->make(ChallengeProfileProvider::class),
        ));

        $app->bindIf(MultipartArtifactStorage::class, static fn (Application $app): MultipartArtifactStorage => new S3MultipartArtifactStorage(
            $app->make(FilesystemFactory::class),
            $app->make(MultipartOptions::class),
            allowHttpEndpoint: $app->environment('testing'),
        ));

        $app->bind(WorkstationRepository::class, static fn (Application $app): WorkstationRepository => new WorkstationRepository(
            BrowseHubCoreRegistrar::connection($app),
        ));

        $app->bind(ControlOutbox::class, static fn (Application $app): ControlOutbox => new ControlOutbox(
            BrowseHubCoreRegistrar::connection($app),
            $app->make(CentrifugoOptions::class),
            $app->make(ProxyProvider::class),
        ));

        $app->bind(UploadLockGuard::class, static fn (Application $app): UploadLockGuard => new UploadLockGuard(
            BrowseHubCoreRegistrar::connection($app),
            $app->make(LocksOptions::class),
        ));

        $app->bind(TaskRepository::class, static fn (Application $app): TaskRepository => new TaskRepository(
            db: BrowseHubCoreRegistrar::connection($app),
            tasksOptions: $app->make(TasksOptions::class),
            locksOptions: $app->make(LocksOptions::class),
            outbox: $app->make(ControlOutbox::class),
            storage: $app->make(ArtifactStorage::class),
            multipartStorage: self::lazyMultipartStorage($app),
            leaseGate: $app->bound(TaskLeaseGate::class) ? $app->make(TaskLeaseGate::class) : null,
            observer: $app->bound(TaskLifecycleObserver::class) ? $app->make(TaskLifecycleObserver::class) : null,
        ));

        $app->bind(TaskQueueService::class, static fn (Application $app): TaskQueueService => new TaskQueueService(
            BrowseHubCoreRegistrar::connection($app),
            $app->make(TasksOptions::class),
            $app->make(ControlOutbox::class),
        ));

        $app->bind(MultipartUploadService::class, static fn (Application $app): MultipartUploadService => new MultipartUploadService(
            $app->make(TaskRepository::class),
            $app->make(MultipartArtifactStorage::class),
            $app->make(PayloadValidator::class),
            $app->make(ArtifactStorage::class),
            $app->make(ChallengeProfileProvider::class),
        ));

        $app->bind(WorkstationSyncService::class, static fn (Application $app): WorkstationSyncService => new WorkstationSyncService(
            db: BrowseHubCoreRegistrar::connection($app),
            workstations: $app->make(WorkstationRepository::class),
            proxyProvider: $app->make(ProxyProvider::class),
            challengeProfiles: $app->make(ChallengeProfileProvider::class),
            outbox: $app->make(ControlOutbox::class),
            logger: $app->make(LoggerInterface::class),
        ));
    }

    #[Override]
    public function boot(Application $app): void {}

    /**
     * Resolves {@see MultipartArtifactStorage} lazily per call so late container overrides
     * (such as fakes bound after resolving {@see TaskRepository}) receive cleanup calls.
     */
    private static function lazyMultipartStorage(Application $app): MultipartArtifactStorage
    {
        return new readonly class($app) implements MultipartArtifactStorage
        {
            public function __construct(private Application $app) {}

            #[Override]
            public function isEnabled(): bool
            {
                return $this->storage()->isEnabled();
            }

            #[Override]
            public function partSizeBytes(): int
            {
                return $this->storage()->partSizeBytes();
            }

            #[Override]
            public function maxBytes(): int
            {
                return $this->storage()->maxBytes();
            }

            #[Override]
            public function uploadTtlSeconds(): int
            {
                return $this->storage()->uploadTtlSeconds();
            }

            #[Override]
            public function start(string $stagingKey): string
            {
                return $this->storage()->start($stagingKey);
            }

            /**
             * @param  list<string>  $checksums
             * @return list<array{number: int, bytes: int, url: string, headers: array<string, string>}>
             */
            #[Override]
            public function signedParts(string $stagingKey, string $uploadId, int $bytes, array $checksums, int $expiresAt): array
            {
                return $this->storage()->signedParts($stagingKey, $uploadId, $bytes, $checksums, $expiresAt);
            }

            /**
             * @param  list<string>  $checksums
             */
            #[Override]
            public function completeStaging(string $stagingKey, string $uploadId, int $bytes, array $checksums): CompletedMultipart
            {
                return $this->storage()->completeStaging($stagingKey, $uploadId, $bytes, $checksums);
            }

            #[Override]
            public function readPrefix(CompletedMultipart $completed, int $bytes = 8192): string
            {
                return $this->storage()->readPrefix($completed, $bytes);
            }

            #[Override]
            public function promoteStaged(
                Task $task,
                CompletedMultipart $completed,
                string $sha256,
                int $bytes,
                string $filename,
                string $mime,
                ?string $detectedExtension = null,
            ): StagedArtifact {
                return $this->storage()->promoteStaged($task, $completed, $sha256, $bytes, $filename, $mime, $detectedExtension);
            }

            #[Override]
            public function abort(string $stagingKey, string $uploadId): void
            {
                $this->storage()->abort($stagingKey, $uploadId);
            }

            #[Override]
            public function deleteStaging(string $stagingKey): void
            {
                $this->storage()->deleteStaging($stagingKey);
            }

            private function storage(): MultipartArtifactStorage
            {
                return $this->app->make(MultipartArtifactStorage::class);
            }
        };
    }
}

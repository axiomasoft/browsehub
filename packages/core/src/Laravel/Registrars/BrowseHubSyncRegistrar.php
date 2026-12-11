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
use BrowseHub\Infrastructure\Challenges\ConfigChallengeProfileProvider;
use BrowseHub\Infrastructure\Challenges\DefaultHtmlGuardValidator;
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
            multipartStorage: $app->make(MultipartArtifactStorage::class),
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
}

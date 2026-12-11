<?php

declare(strict_types=1);

namespace BrowseHub\Laravel\Registrars;

use BrowseHub\Application\Diagnostics\QueueInspector;
use BrowseHub\Configuration\BrowseHubOptions;
use BrowseHub\Configuration\CentrifugoOptions;
use BrowseHub\Configuration\ChallengeProfilesOptions;
use BrowseHub\Configuration\LocksOptions;
use BrowseHub\Configuration\MultipartOptions;
use BrowseHub\Configuration\RoutesOptions;
use BrowseHub\Configuration\StaticProxyOptions;
use BrowseHub\Configuration\StorageOptions;
use BrowseHub\Configuration\TasksOptions;
use BrowseHub\Contracts\Authorization\Authorizer;
use BrowseHub\Contracts\Authorization\TenantContextResolver;
use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Diagnostics\BrowseHubDoctorCheck;
use BrowseHub\Infrastructure\Proxy\DirectProxyProvider;
use BrowseHub\Infrastructure\Proxy\StaticConfigProxyProvider;
use BrowseHub\Infrastructure\Security\DefaultTenantContextResolver;
use BrowseHub\Infrastructure\Security\DenyAuthorizer;
use BrowseHub\Laravel\Console\BrowseHubWorkstationCommand;
use BrowseHub\Laravel\TablePrefixResolver;
use Illuminate\Console\Events\ArtisanStarting;
use Illuminate\Contracts\Config\Repository;
use Illuminate\Contracts\Events\Dispatcher;
use Illuminate\Contracts\Foundation\Application;
use Illuminate\Database\Connection;
use Illuminate\Database\DatabaseManager;
use Override;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;
use Packman\Config\Laravel\ConfigSectionRegistration;
use Packman\Foundation\Contracts\PackageRegistrar;

/**
 * Registers compiled BrowseHub options, configuration validation, connection resolution, diagnostics, and Artisan CLI.
 */
#[Spi(kind: SpiKind::Call, since: '1.0')]
final class BrowseHubCoreRegistrar implements PackageRegistrar
{
    #[Override]
    public function register(Application $app): void
    {
        TablePrefixResolver::register($app);

        ConfigSectionRegistration::own($app, 'browsehub', static function (array $section): void {
            BrowseHubOptions::fromArray($section, 'browsehub');
        });

        $app->singleton(BrowseHubOptions::class, static function (Application $app): BrowseHubOptions {
            $raw = $app->make(Repository::class)->get('browsehub', []);

            return BrowseHubOptions::fromArray(is_array($raw) ? $raw : [], 'browsehub');
        });

        $app->bind(RoutesOptions::class, static fn (Application $app): RoutesOptions => $app->make(BrowseHubOptions::class)->routes);
        $app->bind(TasksOptions::class, static fn (Application $app): TasksOptions => $app->make(BrowseHubOptions::class)->tasks);
        $app->bind(StorageOptions::class, static fn (Application $app): StorageOptions => $app->make(BrowseHubOptions::class)->storage);
        $app->bind(MultipartOptions::class, static fn (Application $app): MultipartOptions => $app->make(BrowseHubOptions::class)->s3Multipart);
        $app->bind(CentrifugoOptions::class, static fn (Application $app): CentrifugoOptions => $app->make(BrowseHubOptions::class)->centrifugo);
        $app->bind(StaticProxyOptions::class, static fn (Application $app): StaticProxyOptions => $app->make(BrowseHubOptions::class)->staticProxy);
        $app->bind(ChallengeProfilesOptions::class, static fn (Application $app): ChallengeProfilesOptions => $app->make(BrowseHubOptions::class)->challengeProfiles);
        $app->bind(LocksOptions::class, static fn (Application $app): LocksOptions => $app->make(BrowseHubOptions::class)->locks);

        $app->bindIf(Authorizer::class, DenyAuthorizer::class);
        $app->bindIf(TenantContextResolver::class, DefaultTenantContextResolver::class);

        $app->bind(QueueInspector::class, static fn (Application $app): QueueInspector => new QueueInspector(
            self::connection($app),
        ));

        $app->singleton(BrowseHubDoctorCheck::class, static fn (Application $app): BrowseHubDoctorCheck => new BrowseHubDoctorCheck(
            config: $app->make(Repository::class),
            database: $app->make(DatabaseManager::class),
            optionsResolver: static fn (): BrowseHubOptions => $app->make(BrowseHubOptions::class),
            proxyProviderBoundResolver: static function () use ($app): bool {
                if (! $app->bound(ProxyProvider::class)) {
                    return false;
                }

                return self::isNonStubProxyProvider($app->make(ProxyProvider::class));
            },
        ));
    }

    #[Override]
    public function boot(Application $app): void
    {
        if (! $app->runningInConsole()) {
            return;
        }

        $app->make(Dispatcher::class)->listen(ArtisanStarting::class, static function (ArtisanStarting $event): void {
            $event->artisan->resolveCommands([
                BrowseHubWorkstationCommand::class,
            ]);
        });
    }

    public static function connection(Application $app): Connection
    {
        $name = $app->make(BrowseHubOptions::class)->connection;

        return $app->make('db')->connection($name !== null && $name !== '' ? $name : null);
    }

    private static function isNonStubProxyProvider(ProxyProvider $provider): bool
    {
        return ! $provider instanceof DirectProxyProvider && ! $provider instanceof StaticConfigProxyProvider;
    }
}

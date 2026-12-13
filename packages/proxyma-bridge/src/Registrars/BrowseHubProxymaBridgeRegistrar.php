<?php

declare(strict_types=1);

namespace BrowseHub\ProxymaBridge\Registrars;

use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Configuration\BrowseHubOptions;
use BrowseHub\Configuration\StaticProxyOptions;
use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Contracts\Proxy\RouteCatalogUiProvider;
use BrowseHub\Infrastructure\Proxy\DirectProxyProvider;
use BrowseHub\Infrastructure\Proxy\NullRouteCatalogUiProvider;
use BrowseHub\Infrastructure\Proxy\StaticConfigProxyProvider;
use BrowseHub\Infrastructure\Repositories\WorkstationRepository;
use BrowseHub\ProxymaBridge\Contracts\CatalogAuthRunner;
use BrowseHub\ProxymaBridge\Filament\BrowseHubCatalogExtension;
use BrowseHub\ProxymaBridge\ProxymaRouteAdapter;
use BrowseHub\ProxymaBridge\ReentrantCatalogAuthRunner;
use BrowseHub\ProxymaBridge\SyncBrowserProfileOnCatalogMutation;
use Illuminate\Contracts\Events\Dispatcher;
use Illuminate\Contracts\Foundation\Application;
use Override;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;
use Packman\Foundation\Contracts\PackageRegistrar;
use Proxyma\Contracts\Catalog\CatalogQueries;
use Proxyma\Contracts\Health\DiagnosticsQueries;
use Proxyma\Contracts\Security\SecretResolver;
use Proxyma\Domain\Catalog\Events\EndpointCredentialsRotated;
use Proxyma\Domain\Catalog\Events\EndpointRetired;
use Proxyma\Domain\Catalog\Events\EndpointUpserted;
use Proxyma\Domain\Catalog\Events\RouteEnabledChanged;
use Proxyma\Domain\Catalog\Events\RouteProfileUpserted;
use Proxyma\Domain\Catalog\Events\RouteUpserted;
use Proxyma\Filament\Contracts\CatalogExtension;
use Psr\Log\LoggerInterface;

/**
 * Registers ProxymaRouteAdapter, CatalogAuthRunner fallback, 6 after-commit catalog listeners,
 * and optional Proxyma Filament CatalogExtension.
 */
#[Spi(kind: SpiKind::Call, since: '1.0')]
final class BrowseHubProxymaBridgeRegistrar implements PackageRegistrar
{
    #[Override]
    public function register(Application $app): void
    {
        $app->scopedIf(CatalogAuthRunner::class, static fn (): CatalogAuthRunner => new ReentrantCatalogAuthRunner);

        $app->bind(ProxymaRouteAdapter::class, static fn (Application $app): ProxymaRouteAdapter => new ProxymaRouteAdapter(
            catalog: $app->make(CatalogQueries::class),
            diagnostics: $app->make(DiagnosticsQueries::class),
            secrets: $app->make(SecretResolver::class),
            auth: $app->make(CatalogAuthRunner::class),
            logger: $app->make(LoggerInterface::class),
        ));

        $app->bind(SyncBrowserProfileOnCatalogMutation::class, static fn (Application $app): SyncBrowserProfileOnCatalogMutation => new SyncBrowserProfileOnCatalogMutation(
            auth: $app->make(CatalogAuthRunner::class),
            catalog: $app->make(CatalogQueries::class),
            workstationSync: $app->make(WorkstationSyncService::class),
            workstations: $app->make(WorkstationRepository::class),
            logger: $app->make(LoggerInterface::class),
        ));

        $app->bindIf(ProxyProvider::class, static function (Application $app): ProxyProvider {
            $options = $app->bound(BrowseHubOptions::class) ? $app->make(BrowseHubOptions::class) : null;

            return match ($options !== null ? $options->proxyMode : 'provider') {
                'static' => new StaticConfigProxyProvider($app->make(StaticProxyOptions::class)),
                'direct' => new DirectProxyProvider,
                default => $app->make(ProxymaRouteAdapter::class),
            };
        });

        $app->extend(ProxyProvider::class, static function (mixed $service, Application $app): ProxyProvider {
            if ($service instanceof DirectProxyProvider) {
                $options = $app->bound(BrowseHubOptions::class) ? $app->make(BrowseHubOptions::class) : null;
                if ($options === null || $options->proxyMode === 'provider') {
                    return $app->make(ProxymaRouteAdapter::class);
                }
            }

            return $service instanceof ProxyProvider ? $service : $app->make(ProxymaRouteAdapter::class);
        });

        $app->bindIf(RouteCatalogUiProvider::class, static function (Application $app): RouteCatalogUiProvider {
            $options = $app->bound(BrowseHubOptions::class) ? $app->make(BrowseHubOptions::class) : null;

            return match ($options !== null ? $options->proxyMode : 'provider') {
                'static' => new StaticConfigProxyProvider($app->make(StaticProxyOptions::class)),
                'direct' => new NullRouteCatalogUiProvider,
                default => $app->make(ProxymaRouteAdapter::class),
            };
        });

        $app->extend(RouteCatalogUiProvider::class, static function (mixed $service, Application $app): RouteCatalogUiProvider {
            if ($service instanceof NullRouteCatalogUiProvider) {
                $options = $app->bound(BrowseHubOptions::class) ? $app->make(BrowseHubOptions::class) : null;
                if ($options === null || $options->proxyMode === 'provider') {
                    return $app->make(ProxymaRouteAdapter::class);
                }
            }

            return $service instanceof RouteCatalogUiProvider ? $service : $app->make(ProxymaRouteAdapter::class);
        });

        if (interface_exists(CatalogExtension::class)) {
            $app->bind(BrowseHubCatalogExtension::class, static fn (Application $app): BrowseHubCatalogExtension => new BrowseHubCatalogExtension(
                db: $app->make('db')->connection($app->make(BrowseHubOptions::class)->connection),
                auth: $app->make(CatalogAuthRunner::class),
                catalog: $app->make(CatalogQueries::class),
                workstationSync: $app->make(WorkstationSyncService::class),
            ));
            $app->bind(CatalogExtension::class, BrowseHubCatalogExtension::class);
        }
    }

    #[Override]
    public function boot(Application $app): void
    {
        $events = $app->make(Dispatcher::class);
        $events->listen(EndpointUpserted::class, [SyncBrowserProfileOnCatalogMutation::class, 'handleEndpointUpserted']);
        $events->listen(EndpointCredentialsRotated::class, [SyncBrowserProfileOnCatalogMutation::class, 'handleEndpointCredentialsRotated']);
        $events->listen(EndpointRetired::class, [SyncBrowserProfileOnCatalogMutation::class, 'handleEndpointRetired']);
        $events->listen(RouteUpserted::class, [SyncBrowserProfileOnCatalogMutation::class, 'handleRouteUpserted']);
        $events->listen(RouteEnabledChanged::class, [SyncBrowserProfileOnCatalogMutation::class, 'handleRouteEnabledChanged']);
        $events->listen(RouteProfileUpserted::class, [SyncBrowserProfileOnCatalogMutation::class, 'handleRouteProfileUpserted']);
    }
}

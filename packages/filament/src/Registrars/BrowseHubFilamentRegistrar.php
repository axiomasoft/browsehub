<?php

declare(strict_types=1);

namespace BrowseHub\Filament\Registrars;

use BrowseHub\Filament\BrowseHubPlugin;
use BrowseHub\Filament\Internal\BrowseHubSurfaceGate;
use Illuminate\Contracts\Auth\Access\Gate;
use Illuminate\Contracts\Foundation\Application;
use Override;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;
use Packman\Filament\Contracts\FilamentSurfaceGate;
use Packman\Foundation\Contracts\PackageRegistrar;

/**
 * Registers BrowseHub Filament plugin instance, translation namespace, and surface gate decorator.
 */
#[Spi(kind: SpiKind::Call, since: '1.0')]
final class BrowseHubFilamentRegistrar implements PackageRegistrar
{
    #[Override]
    public function register(Application $app): void
    {
        $app->bindIf(BrowseHubPlugin::class, static fn (): BrowseHubPlugin => new BrowseHubPlugin);
    }

    #[Override]
    public function boot(Application $app): void
    {
        if ($app->bound('translator')) {
            $app->make('translator')->addNamespace('browsehub-filament', dirname(__DIR__, 2).'/resources/lang');
        }

        if ($app->bound(FilamentSurfaceGate::class)) {
            $app->extend(FilamentSurfaceGate::class, static fn (FilamentSurfaceGate $inner, Application $app): FilamentSurfaceGate => new BrowseHubSurfaceGate(
                inner: $inner,
                gate: $app->make(Gate::class),
                container: $app,
            ));
        }
    }
}

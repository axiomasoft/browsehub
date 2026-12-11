<?php

declare(strict_types=1);

namespace BrowseHub\Laravel;

use BrowseHub\Laravel\Registrars\BrowseHubCoreRegistrar;
use BrowseHub\Laravel\Registrars\BrowseHubRoutesRegistrar;
use BrowseHub\Laravel\Registrars\BrowseHubSyncRegistrar;
use BrowseHub\Plugins\BrowseHubCorePlugin;
use Illuminate\Contracts\Foundation\Application;
use Illuminate\Support\ServiceProvider;
use Override;
use Packman\Attributes\Api;
use Packman\Foundation\Concerns\RegistersPackageRegistrars;
use Packman\Foundation\Contracts\PackageRegistrar;
use Packman\Plugins\Contracts\Registry\PluginInspector;
use Packman\Plugins\Laravel\ExtensionRegistrar;
use Packman\Plugins\Laravel\PluginsServiceProvider;

/**
 * Registers BrowseHub's core runtime, synchronization, and control-plane route registrars.
 */
#[Api(since: '1.0')]
final class BrowseHubServiceProvider extends ServiceProvider
{
    use RegistersPackageRegistrars {
        register as protected registerRegistrars;
        boot as protected bootRegistrars;
    }

    /** @var list<class-string<PackageRegistrar>> */
    protected const array REGISTRARS = [
        BrowseHubCoreRegistrar::class,
        BrowseHubSyncRegistrar::class,
        BrowseHubRoutesRegistrar::class,
    ];

    #[Override]
    public function register(): void
    {
        if (! $this->app->bound(PluginInspector::class)) {
            $this->app->register(PluginsServiceProvider::class);
        }

        ExtensionRegistrar::builtInFor($this->app, BrowseHubCorePlugin::class);
        $this->app->bindIf(BrowseHubCorePlugin::class, static fn (Application $app): BrowseHubCorePlugin => new BrowseHubCorePlugin(
            TablePrefixResolver::forApplication($app),
        ));
    }

    public function boot(): void
    {
        if ($this->app->make(PluginInspector::class)->facetsOf('axiomasoft.browsehub') === null
            || $this->app->bound(self::class.'.activated')) {
            return;
        }

        $this->app->instance(self::class.'.activated', true);
        $this->registerRegistrars();
        $this->bootRegistrars();

        if ($this->app->runningInConsole()) {
            $this->publishes([
                __DIR__.'/../../config/browsehub.php' => $this->app->configPath('browsehub.php'),
            ], 'browsehub-config');
        }
    }
}

<?php

declare(strict_types=1);

namespace BrowseHub\ProxymaBridge;

use BrowseHub\ProxymaBridge\Plugins\BrowseHubProxymaPlugin;
use BrowseHub\ProxymaBridge\Registrars\BrowseHubProxymaBridgeRegistrar;
use Illuminate\Support\ServiceProvider;
use Override;
use Packman\Attributes\Api;
use Packman\Foundation\Concerns\RegistersPackageRegistrars;
use Packman\Foundation\Contracts\PackageRegistrar;
use Packman\Plugins\Contracts\Registry\PluginInspector;
use Packman\Plugins\Laravel\ExtensionRegistrar;
use Packman\Plugins\Laravel\PluginsServiceProvider;

/**
 * Registers the BrowseHub-Proxyma bridge plugin, route adapter, catalog listeners, and Filament extension.
 */
#[Api(since: '1.0')]
final class BrowseHubProxymaBridgeServiceProvider extends ServiceProvider
{
    use RegistersPackageRegistrars {
        register as protected registerRegistrars;
        boot as protected bootRegistrars;
    }

    /** @var list<class-string<PackageRegistrar>> */
    protected const array REGISTRARS = [
        BrowseHubProxymaBridgeRegistrar::class,
    ];

    #[Override]
    public function register(): void
    {
        if (! $this->app->bound(PluginInspector::class)) {
            $this->app->register(PluginsServiceProvider::class);
        }

        ExtensionRegistrar::builtInFor($this->app, BrowseHubProxymaPlugin::class);
        $this->app->bindIf(BrowseHubProxymaPlugin::class, static fn (): BrowseHubProxymaPlugin => new BrowseHubProxymaPlugin);
    }

    public function boot(): void
    {
        if ($this->app->make(PluginInspector::class)->facetsOf('axiomasoft.browsehub-proxyma') === null
            || $this->app->bound(self::class.'.activated')) {
            return;
        }

        $this->app->instance(self::class.'.activated', true);
        $this->registerRegistrars();
        $this->bootRegistrars();
    }
}

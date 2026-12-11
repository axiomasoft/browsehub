<?php

declare(strict_types=1);

namespace BrowseHub\Core\Tests;

use BrowseHub\Laravel\BrowseHubServiceProvider;
use Illuminate\Foundation\Application;
use Orchestra\Testbench\TestCase as OrchestraTestCase;
use Packman\PackmanServiceProvider;
use Packman\Panels\Laravel\PanelsServiceProvider;
use Packman\Plugins\Laravel\PluginsServiceProvider;

abstract class CoreTestCase extends OrchestraTestCase
{
    /** @param Application $app */
    protected function getPackageProviders($app): array
    {
        return [
            PackmanServiceProvider::class,
            PluginsServiceProvider::class,
            PanelsServiceProvider::class,
            BrowseHubServiceProvider::class,
        ];
    }

    /** @param Application $app */
    protected function defineEnvironment($app): void
    {
        $app['config']->set('app.key', 'base64:'.base64_encode(str_repeat('b', 32)));
        $app['config']->set('browsehub.connection', 'pgsql');
        $app['config']->set('browsehub.proxy_mode', 'direct');
    }
}

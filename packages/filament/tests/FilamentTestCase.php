<?php

declare(strict_types=1);

namespace BrowseHub\Filament\Tests;

use BladeUI\Heroicons\BladeHeroiconsServiceProvider;
use BladeUI\Icons\BladeIconsServiceProvider;
use BrowseHub\Filament\BrowseHubFilamentServiceProvider;
use BrowseHub\Filament\BrowseHubPlugin;
use BrowseHub\Laravel\BrowseHubServiceProvider;
use Filament\Actions\ActionsServiceProvider;
use Filament\FilamentServiceProvider;
use Filament\Forms\FormsServiceProvider;
use Filament\Infolists\InfolistsServiceProvider;
use Filament\Notifications\NotificationsServiceProvider;
use Filament\Panel;
use Filament\PanelProvider;
use Filament\Schemas\SchemasServiceProvider;
use Filament\Support\SupportServiceProvider;
use Filament\Tables\TablesServiceProvider;
use Filament\Widgets\WidgetsServiceProvider;
use Illuminate\Foundation\Application;
use Livewire\LivewireServiceProvider;
use Orchestra\Testbench\TestCase as OrchestraTestCase;
use Packman\Filament\PackmanFilamentServiceProvider;
use Packman\PackmanServiceProvider;
use Packman\Panels\Laravel\PanelsServiceProvider;
use Packman\Plugins\Laravel\PluginsServiceProvider;

class TestBrowseHubPanelProvider extends PanelProvider
{
    public function panel(Panel $panel): Panel
    {
        return $panel->default()->id('browsehub-test')->path('browsehub-test')->plugin(BrowseHubPlugin::make());
    }
}

abstract class FilamentTestCase extends OrchestraTestCase
{
    /** @param Application $app */
    protected function getEnvironmentSetUp($app): void
    {
        $app['config']->set('app.key', 'base64:'.base64_encode(str_repeat('f', 32)));
        $app['config']->set('view.compiled', sys_get_temp_dir().'/browsehub-filament-views-'.getmypid());
        $app['config']->set('browsehub.connection', 'pgsql');
    }

    /** @param Application $app */
    protected function getPackageProviders($app): array
    {
        return [
            PackmanServiceProvider::class,
            PluginsServiceProvider::class,
            PanelsServiceProvider::class,
            BladeIconsServiceProvider::class,
            BladeHeroiconsServiceProvider::class,
            LivewireServiceProvider::class,
            SupportServiceProvider::class,
            ActionsServiceProvider::class,
            FormsServiceProvider::class,
            InfolistsServiceProvider::class,
            NotificationsServiceProvider::class,
            SchemasServiceProvider::class,
            TablesServiceProvider::class,
            WidgetsServiceProvider::class,
            FilamentServiceProvider::class,
            PackmanFilamentServiceProvider::class,
            BrowseHubServiceProvider::class,
            BrowseHubFilamentServiceProvider::class,
            TestBrowseHubPanelProvider::class,
        ];
    }
}

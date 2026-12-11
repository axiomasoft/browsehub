<?php

declare(strict_types=1);

namespace BrowseHub\Filament;

use BrowseHub\Filament\Registrars\BrowseHubFilamentRegistrar;
use Illuminate\Support\ServiceProvider;
use Override;
use Packman\Attributes\Api;
use Packman\Foundation\Concerns\RegistersPackageRegistrars;
use Packman\Foundation\Contracts\PackageRegistrar;

/**
 * Registers BrowseHub Filament integration services, translations, and Packman surface gate.
 */
#[Api(since: '1.0')]
final class BrowseHubFilamentServiceProvider extends ServiceProvider
{
    use RegistersPackageRegistrars {
        register as protected registerRegistrars;
        boot as protected bootRegistrars;
    }

    /** @var list<class-string<PackageRegistrar>> */
    protected const array REGISTRARS = [
        BrowseHubFilamentRegistrar::class,
    ];

    #[Override]
    public function register(): void
    {
        $this->registerRegistrars();
    }

    public function boot(): void
    {
        $this->bootRegistrars();
    }
}

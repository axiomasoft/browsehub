<?php

declare(strict_types=1);

namespace BrowseHub\Filament\Resources\Workstations;

use BackedEnum;
use BrowseHub\Contracts\Proxy\RouteCatalogUiProvider;
use BrowseHub\Domain\Enums\DriverKind;
use BrowseHub\Filament\BrowseHubPlugin;
use BrowseHub\Filament\Resources\Workstations\Pages\ListWorkstations;
use BrowseHub\Filament\Resources\Workstations\Pages\ViewWorkstation;
use BrowseHub\Filament\Resources\Workstations\RelationManagers\ProfileBindingsRelationManager;
use BrowseHub\Filament\Resources\Workstations\Tables\WorkstationsTable;
use BrowseHub\Filament\Support\BrowseHubAccess;
use BrowseHub\Infrastructure\Eloquent\Workstation;
use Filament\Resources\Resource;
use Filament\Support\Icons\Heroicon;
use Filament\Tables\Table;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Database\Eloquent\Model;
use Override;
use Packman\Attributes\Api;
use UnitEnum;

/**
 * Filament resource for managing BrowseHub workstations and profile bindings.
 */
#[Api(since: '1.0')]
final class WorkstationResource extends Resource
{
    #[Override]
    protected static ?string $model = Workstation::class;

    #[Override]
    protected static string|BackedEnum|null $navigationIcon = Heroicon::OutlinedComputerDesktop;

    #[Override]
    public static function getNavigationGroup(): string|UnitEnum|null
    {
        return BrowseHubPlugin::get()->getNavigationGroup();
    }

    #[Override]
    public static function getNavigationSort(): int
    {
        return BrowseHubPlugin::get()->getNavigationSort();
    }

    #[Override]
    public static function getNavigationLabel(): string
    {
        return __('browsehub-filament::browsehub.navigation.workstations');
    }

    #[Override]
    public static function getModelLabel(): string
    {
        return __('browsehub-filament::browsehub.navigation.workstation_singular');
    }

    #[Override]
    public static function getPluralModelLabel(): string
    {
        return __('browsehub-filament::browsehub.navigation.workstation_plural');
    }

    #[Override]
    public static function table(Table $table): Table
    {
        return WorkstationsTable::configure($table);
    }

    /**
     * @return Builder<Model>
     */
    #[Override]
    public static function getEloquentQuery(): Builder
    {
        return parent::getEloquentQuery()->withCount('bindings');
    }

    #[Override]
    public static function getRelations(): array
    {
        return [
            ProfileBindingsRelationManager::class,
        ];
    }

    #[Override]
    public static function getPages(): array
    {
        return [
            'index' => ListWorkstations::route('/'),
            'view' => ViewWorkstation::route('/{record}'),
        ];
    }

    #[Override]
    public static function canViewAny(): bool
    {
        return BrowseHubAccess::canPerform('viewAny');
    }

    #[Override]
    public static function canView(Model $record): bool
    {
        return BrowseHubAccess::canPerform('view', $record);
    }

    #[Override]
    public static function canCreate(): bool
    {
        return false;
    }

    #[Override]
    public static function canEdit(Model $record): bool
    {
        return false;
    }

    #[Override]
    public static function canDelete(Model $record): bool
    {
        return false;
    }

    #[Override]
    public static function canDeleteAny(): bool
    {
        return false;
    }

    /** @return array<string, string> */
    public static function driverKindOptions(): array
    {
        return [
            DriverKind::YandexMv3->value => __('browsehub-filament::browsehub.drivers.yandex_mv3'),
            DriverKind::ChromiumCdp->value => __('browsehub-filament::browsehub.drivers.chromium_cdp'),
        ];
    }

    public static function driverKindLabel(string $driverKind): string
    {
        return self::driverKindOptions()[$driverKind] ?? $driverKind;
    }

    public static function driverKindColor(string $driverKind): string
    {
        return match ($driverKind) {
            DriverKind::ChromiumCdp->value => 'info',
            default => 'gray',
        };
    }

    /** @return array<string, string> */
    public static function activeRoutePoolOptions(): array
    {
        return app(RouteCatalogUiProvider::class)->listActivePools();
    }
}

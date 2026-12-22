<?php

declare(strict_types=1);

namespace BrowseHub\Filament\Resources\Workstations\Pages;

use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Filament\Resources\Workstations\WorkstationResource;
use BrowseHub\Filament\Support\BrowseHubAccess;
use DomainException;
use Filament\Actions\Action;
use Filament\Forms\Components\Select;
use Filament\Forms\Components\TextInput;
use Filament\Notifications\Notification;
use Filament\Resources\Pages\ListRecords;
use Filament\Support\Icons\Heroicon;
use Illuminate\Database\UniqueConstraintViolationException;
use InvalidArgumentException;
use Override;
use Packman\Attributes\Api;

/**
 * List page for BrowseHub workstations with registration action.
 */
#[Api(since: '1.0')]
final class ListWorkstations extends ListRecords
{
    #[Override]
    protected static string $resource = WorkstationResource::class;

    #[Override]
    protected function getHeaderActions(): array
    {
        return [
            Action::make('registerWorkstation')
                ->label(__('browsehub-filament::browsehub.actions.register_workstation'))
                ->icon(Heroicon::OutlinedPlus)
                ->color('primary')
                ->authorize(static fn (): bool => BrowseHubAccess::canPerform('create'))
                ->schema([
                    TextInput::make('name')
                        ->label(__('browsehub-filament::browsehub.fields.workstation_name'))
                        ->required()
                        ->maxLength(128)
                        ->placeholder(__('browsehub-filament::browsehub.fields.workstation_name_placeholder')),
                    Select::make('route_pool_key')
                        ->label(__('browsehub-filament::browsehub.fields.route_pool'))
                        ->options(static fn (): array => WorkstationResource::activeRoutePoolOptions())
                        ->searchable()
                        ->nullable()
                        ->placeholder(__('browsehub-filament::browsehub.columns.manual_binding'))
                        ->helperText(__('browsehub-filament::browsehub.fields.route_pool_helper')),
                ])
                ->action(static function (array $data): void {
                    BrowseHubAccess::authorize('create');

                    $name = is_string($data['name'] ?? null) ? $data['name'] : '';
                    $routePoolKey = is_string($data['route_pool_key'] ?? null) && trim($data['route_pool_key']) !== ''
                        ? trim($data['route_pool_key'])
                        : null;

                    try {
                        $created = app(WorkstationSyncService::class)->registerWorkstation($name, $routePoolKey);
                        Notification::make()
                            ->title(__('browsehub-filament::browsehub.notifications.workstation_registered', ['name' => $created['name']]))
                            ->body(__('browsehub-filament::browsehub.notifications.token_once_body', [
                                'id' => $created['workstation_id'],
                                'token' => $created['token'],
                            ]))
                            ->success()
                            ->persistent()
                            ->send();
                    } catch (UniqueConstraintViolationException) {
                        Notification::make()
                            ->title(__('browsehub-filament::browsehub.notifications.workstation_register_duplicate'))
                            ->danger()
                            ->send();
                    } catch (DomainException|InvalidArgumentException $e) {
                        Notification::make()
                            ->title(__('browsehub-filament::browsehub.notifications.workstation_register_failed'))
                            ->body($e->getMessage())
                            ->danger()
                            ->send();
                    }
                }),
        ];
    }
}

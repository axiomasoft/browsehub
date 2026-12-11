<?php

declare(strict_types=1);

namespace BrowseHub\Filament\Resources\Workstations\Tables;

use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Filament\Resources\Workstations\WorkstationResource;
use BrowseHub\Filament\Support\BrowseHubAccess;
use BrowseHub\Infrastructure\Eloquent\Workstation;
use DomainException;
use Filament\Actions\Action;
use Filament\Actions\ViewAction;
use Filament\Forms\Components\Select;
use Filament\Notifications\Notification;
use Filament\Support\Icons\Heroicon;
use Filament\Tables\Columns\TextColumn;
use Filament\Tables\Filters\TernaryFilter;
use Filament\Tables\Table;
use InvalidArgumentException;
use Packman\Attributes\Api;

/**
 * Filament table configuration for {@see WorkstationResource}.
 */
#[Api(since: '1.0')]
final class WorkstationsTable
{
    public static function configure(Table $table): Table
    {
        return $table
            ->columns([
                TextColumn::make('name')
                    ->label(__('browsehub-filament::browsehub.columns.name'))
                    ->searchable()
                    ->sortable(),
                TextColumn::make('route_pool_key')
                    ->label(__('browsehub-filament::browsehub.columns.route_pool_key'))
                    ->badge()
                    ->color('info')
                    ->placeholder(__('browsehub-filament::browsehub.columns.manual_binding'))
                    ->sortable(),
                TextColumn::make('enabled')
                    ->label(__('browsehub-filament::browsehub.columns.status'))
                    ->badge()
                    ->formatStateUsing(static fn (mixed $state): string => (bool) $state
                        ? __('browsehub-filament::browsehub.columns.active')
                        : __('browsehub-filament::browsehub.columns.disabled'))
                    ->color(static fn (mixed $state): string => (bool) $state ? 'success' : 'danger')
                    ->sortable(),
                TextColumn::make('bindings_count')
                    ->label(__('browsehub-filament::browsehub.columns.profiles_count'))
                    ->counts('bindings')
                    ->numeric()
                    ->sortable(),
                TextColumn::make('last_seen_at')
                    ->label(__('browsehub-filament::browsehub.columns.last_seen_at'))
                    ->dateTime()
                    ->placeholder(__('browsehub-filament::browsehub.columns.never_connected'))
                    ->sortable()
                    ->visibleFrom('md'),
            ])
            ->filters([
                TernaryFilter::make('enabled')
                    ->label(__('browsehub-filament::browsehub.columns.status'))
                    ->trueLabel(__('browsehub-filament::browsehub.columns.active'))
                    ->falseLabel(__('browsehub-filament::browsehub.columns.disabled')),
            ])
            ->recordActions([
                ViewAction::make(),
                Action::make('enable')
                    ->label(__('browsehub-filament::browsehub.actions.enable'))
                    ->icon(Heroicon::OutlinedCheckCircle)
                    ->color('success')
                    ->authorize(static fn (Workstation $record): bool => BrowseHubAccess::canPerform('update', $record))
                    ->visible(static fn (Workstation $record): bool => ! $record->enabled)
                    ->action(static function (Workstation $record): void {
                        BrowseHubAccess::authorize('update', $record);
                        try {
                            app(WorkstationSyncService::class)->enableWorkstation($record->id);
                            Notification::make()
                                ->title(__('browsehub-filament::browsehub.notifications.workstation_enabled', ['name' => $record->name]))
                                ->success()
                                ->send();
                        } catch (DomainException|InvalidArgumentException $e) {
                            Notification::make()
                                ->title(__('browsehub-filament::browsehub.notifications.workstation_enable_failed'))
                                ->body($e->getMessage())
                                ->danger()
                                ->send();
                        }
                    }),
                Action::make('disable')
                    ->label(__('browsehub-filament::browsehub.actions.disable'))
                    ->icon(Heroicon::OutlinedNoSymbol)
                    ->color('danger')
                    ->authorize(static fn (Workstation $record): bool => BrowseHubAccess::canPerform('update', $record))
                    ->visible(static fn (Workstation $record): bool => $record->enabled)
                    ->requiresConfirmation()
                    ->modalDescription(__('browsehub-filament::browsehub.modals.disable_description'))
                    ->action(static function (Workstation $record): void {
                        BrowseHubAccess::authorize('update', $record);
                        try {
                            app(WorkstationSyncService::class)->disableWorkstation($record->id);
                            Notification::make()
                                ->title(__('browsehub-filament::browsehub.notifications.workstation_disabled', ['name' => $record->name]))
                                ->warning()
                                ->send();
                        } catch (DomainException|InvalidArgumentException $e) {
                            Notification::make()
                                ->title(__('browsehub-filament::browsehub.notifications.workstation_disable_failed'))
                                ->body($e->getMessage())
                                ->danger()
                                ->send();
                        }
                    }),
                Action::make('rotateToken')
                    ->label(__('browsehub-filament::browsehub.actions.rotate_token'))
                    ->icon(Heroicon::OutlinedKey)
                    ->color('warning')
                    ->authorize(static fn (Workstation $record): bool => BrowseHubAccess::canPerform('update', $record))
                    ->requiresConfirmation()
                    ->modalDescription(__('browsehub-filament::browsehub.modals.rotate_token_description'))
                    ->action(static function (Workstation $record): void {
                        BrowseHubAccess::authorize('update', $record);
                        try {
                            $rotated = app(WorkstationSyncService::class)->rotateWorkstationToken($record->id);
                            Notification::make()
                                ->title(__('browsehub-filament::browsehub.notifications.token_rotated', ['name' => $record->name]))
                                ->body(__('browsehub-filament::browsehub.notifications.token_once_body', [
                                    'id' => $rotated['workstation_id'],
                                    'token' => $rotated['token'],
                                ]))
                                ->warning()
                                ->persistent()
                                ->send();
                        } catch (DomainException|InvalidArgumentException $e) {
                            Notification::make()
                                ->title(__('browsehub-filament::browsehub.notifications.token_rotate_failed'))
                                ->body($e->getMessage())
                                ->danger()
                                ->send();
                        }
                    }),
                Action::make('setDriver')
                    ->label(__('browsehub-filament::browsehub.actions.set_all_drivers'))
                    ->icon(Heroicon::OutlinedCpuChip)
                    ->color('info')
                    ->authorize(static fn (Workstation $record): bool => BrowseHubAccess::canPerform('update', $record))
                    ->schema([
                        Select::make('driver_kind')
                            ->label(__('browsehub-filament::browsehub.fields.driver_kind'))
                            ->options(WorkstationResource::driverKindOptions())
                            ->default(WorkstationSyncService::DEFAULT_DRIVER_KIND)
                            ->required(),
                    ])
                    ->action(static function (Workstation $record, array $data): void {
                        BrowseHubAccess::authorize('update', $record);
                        $driverKind = is_string($data['driver_kind'] ?? null) ? $data['driver_kind'] : '';
                        try {
                            $result = app(WorkstationSyncService::class)->setProfileDriverKind($record->id, $driverKind);
                            $count = count($result['updated_profiles']);
                            $label = WorkstationResource::driverKindLabel($result['driver_kind']);
                            Notification::make()
                                ->title(__('browsehub-filament::browsehub.notifications.driver_updated', ['name' => $record->name]))
                                ->body("{$label} ({$count})")
                                ->success()
                                ->send();
                        } catch (DomainException|InvalidArgumentException $e) {
                            Notification::make()
                                ->title(__('browsehub-filament::browsehub.notifications.driver_update_failed'))
                                ->body($e->getMessage())
                                ->danger()
                                ->send();
                        }
                    }),
            ])
            ->defaultSort('name');
    }
}

<?php

declare(strict_types=1);

namespace BrowseHub\Filament\Resources\Workstations\Pages;

use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Filament\Resources\Workstations\WorkstationResource;
use BrowseHub\Filament\Support\BrowseHubAccess;
use BrowseHub\Infrastructure\Eloquent\Workstation;
use DomainException;
use Filament\Actions\Action;
use Filament\Forms\Components\Select;
use Filament\Infolists\Components\TextEntry;
use Filament\Notifications\Notification;
use Filament\Resources\Pages\ViewRecord;
use Filament\Schemas\Components\Section;
use Filament\Schemas\Schema;
use Filament\Support\Icons\Heroicon;
use InvalidArgumentException;
use Override;
use Packman\Attributes\Api;

/**
 * Detail view for a BrowseHub workstation and its profile bindings.
 */
#[Api(since: '1.0')]
final class ViewWorkstation extends ViewRecord
{
    #[Override]
    protected static string $resource = WorkstationResource::class;

    #[Override]
    public function infolist(Schema $schema): Schema
    {
        return $schema->components([
            Section::make(__('browsehub-filament::browsehub.sections.workstation_details'))
                ->columns(3)
                ->schema([
                    TextEntry::make('id')
                        ->label(__('browsehub-filament::browsehub.fields.workstation_id'))
                        ->copyable(),
                    TextEntry::make('name')
                        ->label(__('browsehub-filament::browsehub.columns.name')),
                    TextEntry::make('route_pool_key')
                        ->label(__('browsehub-filament::browsehub.columns.route_pool_key'))
                        ->badge()
                        ->color('info')
                        ->placeholder(__('browsehub-filament::browsehub.columns.manual_binding')),
                    TextEntry::make('enabled')
                        ->label(__('browsehub-filament::browsehub.columns.status'))
                        ->badge()
                        ->formatStateUsing(static fn (mixed $state): string => (bool) $state
                            ? __('browsehub-filament::browsehub.columns.active')
                            : __('browsehub-filament::browsehub.columns.disabled'))
                        ->color(static fn (mixed $state): string => (bool) $state ? 'success' : 'danger'),
                    TextEntry::make('last_seen_at')
                        ->label(__('browsehub-filament::browsehub.columns.last_seen_at'))
                        ->dateTime()
                        ->placeholder(__('browsehub-filament::browsehub.columns.never_connected')),
                    TextEntry::make('bindings_count')
                        ->label(__('browsehub-filament::browsehub.columns.profiles_count'))
                        ->state(static fn (Workstation $record): int => $record->bindings_count ?? $record->bindings()->toBase()->count())
                        ->numeric(),
                ]),
        ]);
    }

    #[Override]
    protected function getHeaderActions(): array
    {
        return [
            Action::make('startAllProfiles')
                ->label(__('browsehub-filament::browsehub.actions.start_all'))
                ->icon(Heroicon::OutlinedPlay)
                ->color('success')
                ->authorize(fn (): bool => BrowseHubAccess::canPerform('update', $this->workstationRecord()))
                ->action(function (): void {
                    $this->updateAllProfilesDesiredRunning(true, __('browsehub-filament::browsehub.actions.start_all'));
                }),
            Action::make('stopAllProfiles')
                ->label(__('browsehub-filament::browsehub.actions.stop_all'))
                ->icon(Heroicon::OutlinedStop)
                ->color('warning')
                ->authorize(fn (): bool => BrowseHubAccess::canPerform('update', $this->workstationRecord()))
                ->requiresConfirmation()
                ->action(function (): void {
                    $this->updateAllProfilesDesiredRunning(false, __('browsehub-filament::browsehub.actions.stop_all'));
                }),
            Action::make('releaseAllProfiles')
                ->label(__('browsehub-filament::browsehub.actions.release_all'))
                ->icon(Heroicon::OutlinedHandRaised)
                ->color('gray')
                ->authorize(fn (): bool => BrowseHubAccess::canPerform('update', $this->workstationRecord()))
                ->action(function (): void {
                    $this->updateAllProfilesDesiredRunning(null, __('browsehub-filament::browsehub.actions.release_all'));
                }),
            Action::make('setAllProfilesDriver')
                ->label(__('browsehub-filament::browsehub.actions.set_all_drivers'))
                ->icon(Heroicon::OutlinedCpuChip)
                ->color('info')
                ->authorize(fn (): bool => BrowseHubAccess::canPerform('update', $this->workstationRecord()))
                ->schema([
                    Select::make('driver_kind')
                        ->label(__('browsehub-filament::browsehub.fields.driver_kind'))
                        ->options(WorkstationResource::driverKindOptions())
                        ->default(WorkstationSyncService::DEFAULT_DRIVER_KIND)
                        ->required(),
                ])
                ->action(function (array $data): void {
                    $workstation = $this->workstationRecord();
                    BrowseHubAccess::authorize('update', $workstation);
                    $driverKind = is_string($data['driver_kind'] ?? null) ? $data['driver_kind'] : '';
                    try {
                        $result = app(WorkstationSyncService::class)->setProfileDriverKind($workstation->id, $driverKind);
                        $count = count($result['updated_profiles']);
                        $label = WorkstationResource::driverKindLabel($result['driver_kind']);
                        Notification::make()
                            ->title(__('browsehub-filament::browsehub.notifications.driver_updated', ['name' => $workstation->name]))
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
            Action::make('enable')
                ->label(__('browsehub-filament::browsehub.actions.enable'))
                ->icon(Heroicon::OutlinedCheckCircle)
                ->color('success')
                ->authorize(fn (): bool => BrowseHubAccess::canPerform('update', $this->workstationRecord()))
                ->visible(fn (): bool => ! $this->workstationRecord()->enabled)
                ->action(function (): void {
                    $workstation = $this->workstationRecord();
                    BrowseHubAccess::authorize('update', $workstation);
                    try {
                        app(WorkstationSyncService::class)->enableWorkstation($workstation->id);
                        $workstation->refresh();
                        Notification::make()
                            ->title(__('browsehub-filament::browsehub.notifications.workstation_enabled', ['name' => $workstation->name]))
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
                ->authorize(fn (): bool => BrowseHubAccess::canPerform('update', $this->workstationRecord()))
                ->visible(fn (): bool => $this->workstationRecord()->enabled)
                ->requiresConfirmation()
                ->modalDescription(__('browsehub-filament::browsehub.modals.disable_description'))
                ->action(function (): void {
                    $workstation = $this->workstationRecord();
                    BrowseHubAccess::authorize('update', $workstation);
                    try {
                        app(WorkstationSyncService::class)->disableWorkstation($workstation->id);
                        $workstation->refresh();
                        Notification::make()
                            ->title(__('browsehub-filament::browsehub.notifications.workstation_disabled', ['name' => $workstation->name]))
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
                ->authorize(fn (): bool => BrowseHubAccess::canPerform('update', $this->workstationRecord()))
                ->requiresConfirmation()
                ->modalDescription(__('browsehub-filament::browsehub.modals.rotate_token_description'))
                ->action(function (): void {
                    $workstation = $this->workstationRecord();
                    BrowseHubAccess::authorize('update', $workstation);
                    try {
                        $rotated = app(WorkstationSyncService::class)->rotateWorkstationToken($workstation->id);
                        Notification::make()
                            ->title(__('browsehub-filament::browsehub.notifications.token_rotated', ['name' => $workstation->name]))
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
        ];
    }

    private function updateAllProfilesDesiredRunning(?bool $desiredRunning, string $successTitle): void
    {
        $workstation = $this->workstationRecord();
        BrowseHubAccess::authorize('update', $workstation);
        try {
            $result = app(WorkstationSyncService::class)->setProfilesDesiredRunning($workstation->id, $desiredRunning);
            Notification::make()
                ->title($successTitle)
                ->body(__('browsehub-filament::browsehub.notifications.desired_running_updated', [
                    'count' => count($result['updated_profiles']),
                ]))
                ->success()
                ->send();
        } catch (DomainException|InvalidArgumentException $e) {
            Notification::make()
                ->title(__('browsehub-filament::browsehub.notifications.desired_running_failed'))
                ->body($e->getMessage())
                ->danger()
                ->send();
        }
    }

    private function workstationRecord(): Workstation
    {
        $record = $this->getRecord();
        assert($record instanceof Workstation);

        return $record;
    }
}

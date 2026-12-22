<?php

declare(strict_types=1);

namespace BrowseHub\Filament\Resources\Workstations\RelationManagers;

use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Contracts\Proxy\RouteCatalogUiProvider;
use BrowseHub\Filament\Resources\Workstations\WorkstationResource;
use BrowseHub\Filament\Support\BrowseHubAccess;
use BrowseHub\Infrastructure\Eloquent\ProfileBinding;
use BrowseHub\Infrastructure\Eloquent\Workstation;
use DomainException;
use Filament\Actions\Action;
use Filament\Forms\Components\Select;
use Filament\Forms\Components\TextInput;
use Filament\Forms\Components\Toggle;
use Filament\Notifications\Notification;
use Filament\Resources\RelationManagers\RelationManager;
use Filament\Schemas\Components\Utilities\Get;
use Filament\Support\Icons\Heroicon;
use Filament\Tables\Columns\TextColumn;
use Filament\Tables\Table;
use Illuminate\Database\Eloquent\Model;
use InvalidArgumentException;
use Override;
use Packman\Attributes\Api;

/**
 * Relation manager for workstation browser profile bindings decoupled from Proxyma internals via {@see RouteCatalogUiProvider}.
 */
#[Api(since: '1.0')]
final class ProfileBindingsRelationManager extends RelationManager
{
    #[Override]
    protected static string $relationship = 'bindings';

    /** @var array<string, string>|null */
    private ?array $routeLabelsCache = null;

    #[Override]
    public static function getTitle(Model $ownerRecord, string $pageClass): string
    {
        return __('browsehub-filament::browsehub.sections.profile_bindings');
    }

    #[Override]
    public function table(Table $table): Table
    {
        return $table
            ->recordTitleAttribute('profile_name')
            ->defaultSort('profile_name')
            ->columns([
                TextColumn::make('profile_name')
                    ->label(__('browsehub-filament::browsehub.columns.profile_name'))
                    ->searchable()
                    ->sortable(),
                TextColumn::make('driver_kind')
                    ->label(__('browsehub-filament::browsehub.columns.driver_kind'))
                    ->state(static fn (ProfileBinding $record): string => $record->driverKind()->value)
                    ->badge()
                    ->formatStateUsing(static fn (string $state): string => WorkstationResource::driverKindLabel($state))
                    ->color(static fn (string $state): string => WorkstationResource::driverKindColor($state)),
                TextColumn::make('route_ref')
                    ->label(__('browsehub-filament::browsehub.columns.route_ref'))
                    ->formatStateUsing(function (?string $state, ProfileBinding $record): ?string {
                        if ($state === null) {
                            if (! $record->allowDirect()) {
                                return null;
                            }
                            $directLabel = __('browsehub-filament::browsehub.columns.direct_mode');

                            return is_string($directLabel) ? $directLabel : 'direct';
                        }

                        return $this->resolveRouteLabel($state);
                    })
                    ->placeholder(__('browsehub-filament::browsehub.columns.unbound_or_direct'))
                    ->tooltip(static fn (?string $state): ?string => $state),
                TextColumn::make('apply_status')
                    ->label(__('browsehub-filament::browsehub.columns.apply_status'))
                    ->badge()
                    ->formatStateUsing(static fn (?string $state): string => $state !== null
                        ? __('browsehub-filament::browsehub.statuses.'.$state)
                        : '—')
                    ->color(static fn (?string $state): string => match ($state) {
                        'applied' => 'success',
                        'pending_sync', 'pending_drain' => 'warning',
                        'blocked', 'revoked', 'error', 'browser_disconnected', 'proxy_auth_failed', 'proxy_conflict', 'apply_failed' => 'danger',
                        default => 'gray',
                    })
                    ->sortable(),
                TextColumn::make('desired_running')
                    ->label(__('browsehub-filament::browsehub.columns.desired_running'))
                    ->state(static fn (ProfileBinding $record): string => match ($record->desiredRunning()) {
                        true => 'start',
                        false => 'stop',
                        null => 'auto',
                    })
                    ->badge()
                    ->formatStateUsing(static fn (string $state): string => __('browsehub-filament::browsehub.desired_running.'.$state))
                    ->color(static fn (string $state): string => match ($state) {
                        'start' => 'success',
                        'stop' => 'danger',
                        default => 'gray',
                    }),
                TextColumn::make('desired_generation')
                    ->label(__('browsehub-filament::browsehub.columns.desired_generation'))
                    ->placeholder('—')
                    ->toggleable(isToggledHiddenByDefault: true),
                TextColumn::make('applied_generation')
                    ->label(__('browsehub-filament::browsehub.columns.applied_generation'))
                    ->placeholder('—')
                    ->toggleable(isToggledHiddenByDefault: true),
                TextColumn::make('apply_error')
                    ->label(__('browsehub-filament::browsehub.columns.apply_error'))
                    ->placeholder('—')
                    ->wrap()
                    ->lineClamp(2)
                    ->tooltip(static fn (?string $state): ?string => $state)
                    ->visibleFrom('md'),
            ])
            ->headerActions([
                Action::make('bindProfile')
                    ->label(__('browsehub-filament::browsehub.actions.bind_profile'))
                    ->icon(Heroicon::OutlinedLink)
                    ->color('primary')
                    ->authorize(fn (): bool => BrowseHubAccess::canPerform('update', $this->ownerWorkstation()))
                    ->schema([
                        TextInput::make('profile_name')
                            ->label(__('browsehub-filament::browsehub.fields.profile_name'))
                            ->required()
                            ->maxLength(48)
                            ->regex('/^[a-z0-9-]{1,48}$/')
                            ->placeholder(__('browsehub-filament::browsehub.fields.profile_name_placeholder')),
                        Select::make('driver_kind')
                            ->label(__('browsehub-filament::browsehub.fields.driver_kind'))
                            ->options(WorkstationResource::driverKindOptions())
                            ->default(WorkstationSyncService::DEFAULT_DRIVER_KIND)
                            ->required(),
                        Toggle::make('allow_direct')
                            ->label(__('browsehub-filament::browsehub.fields.allow_direct'))
                            ->default(false)
                            ->live(),
                        Select::make('route_ref')
                            ->label(__('browsehub-filament::browsehub.fields.available_route'))
                            ->options(fn (): array => $this->availableRouteOptions())
                            ->searchable()
                            ->nullable()
                            ->required(static fn (Get $get): bool => ! (bool) $get('allow_direct'))
                            ->disabled(static fn (Get $get): bool => (bool) $get('allow_direct'))
                            ->helperText(__('browsehub-filament::browsehub.fields.available_route_helper')),
                    ])
                    ->action(function (array $data): void {
                        $owner = $this->ownerWorkstation();
                        BrowseHubAccess::authorize('update', $owner);

                        $profileName = is_string($data['profile_name'] ?? null) ? trim($data['profile_name']) : '';
                        $driverKind = is_string($data['driver_kind'] ?? null)
                            ? $data['driver_kind']
                            : WorkstationSyncService::DEFAULT_DRIVER_KIND;
                        $allowDirect = (bool) ($data['allow_direct'] ?? false);
                        $routeRef = ! $allowDirect && is_string($data['route_ref'] ?? null) && $data['route_ref'] !== ''
                            ? $data['route_ref']
                            : null;

                        $metadata = [
                            'driver_kind' => $driverKind,
                            'allow_direct' => $allowDirect,
                        ];

                        try {
                            app(WorkstationSyncService::class)->bindProfile(
                                workstationId: $owner->id,
                                profileName: $profileName,
                                routeRef: $routeRef,
                                namespace: WorkstationSyncService::DEFAULT_NAMESPACE,
                                metadata: $metadata,
                            );
                            $this->routeLabelsCache = null;

                            Notification::make()
                                ->title(__('browsehub-filament::browsehub.notifications.profile_bound', ['name' => $profileName]))
                                ->success()
                                ->send();
                        } catch (DomainException|InvalidArgumentException $e) {
                            Notification::make()
                                ->title(__('browsehub-filament::browsehub.notifications.profile_bind_failed'))
                                ->body($e->getMessage())
                                ->danger()
                                ->send();
                        }
                    }),
            ])
            ->recordActions([
                Action::make('setDriver')
                    ->label(__('browsehub-filament::browsehub.actions.set_driver'))
                    ->icon(Heroicon::OutlinedCpuChip)
                    ->color('info')
                    ->authorize(fn (): bool => BrowseHubAccess::canPerform('update', $this->ownerWorkstation()))
                    ->fillForm(static fn (ProfileBinding $record): array => [
                        'driver_kind' => $record->driverKind()->value,
                    ])
                    ->schema([
                        Select::make('driver_kind')
                            ->label(__('browsehub-filament::browsehub.fields.driver_kind'))
                            ->options(WorkstationResource::driverKindOptions())
                            ->required(),
                    ])
                    ->action(function (ProfileBinding $record, array $data): void {
                        $owner = $this->ownerWorkstation();
                        BrowseHubAccess::authorize('update', $owner);
                        $driverKind = is_string($data['driver_kind'] ?? null) ? $data['driver_kind'] : '';
                        try {
                            $result = app(WorkstationSyncService::class)->setProfileDriverKind(
                                $owner->id,
                                $driverKind,
                                $record->profile_name,
                            );
                            $label = WorkstationResource::driverKindLabel($result['driver_kind']);
                            Notification::make()
                                ->title(__('browsehub-filament::browsehub.notifications.driver_updated', ['name' => $record->profile_name]))
                                ->body($label)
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
                Action::make('startProfile')
                    ->label(__('browsehub-filament::browsehub.actions.start_profile'))
                    ->icon(Heroicon::OutlinedPlay)
                    ->color('success')
                    ->authorize(fn (): bool => BrowseHubAccess::canPerform('update', $this->ownerWorkstation()))
                    ->visible(static fn (ProfileBinding $record): bool => $record->desiredRunning() !== true)
                    ->action(function (ProfileBinding $record): void {
                        $this->setBindingDesiredRunning($record, true, __('browsehub-filament::browsehub.actions.start_profile'));
                    }),
                Action::make('stopProfile')
                    ->label(__('browsehub-filament::browsehub.actions.stop_profile'))
                    ->icon(Heroicon::OutlinedStop)
                    ->color('warning')
                    ->authorize(fn (): bool => BrowseHubAccess::canPerform('update', $this->ownerWorkstation()))
                    ->visible(static fn (ProfileBinding $record): bool => $record->desiredRunning() !== false)
                    ->action(function (ProfileBinding $record): void {
                        $this->setBindingDesiredRunning($record, false, __('browsehub-filament::browsehub.actions.stop_profile'));
                    }),
                Action::make('releaseProfile')
                    ->label(__('browsehub-filament::browsehub.actions.release_profile'))
                    ->icon(Heroicon::OutlinedHandRaised)
                    ->color('gray')
                    ->authorize(fn (): bool => BrowseHubAccess::canPerform('update', $this->ownerWorkstation()))
                    ->visible(static fn (ProfileBinding $record): bool => $record->desiredRunning() !== null)
                    ->action(function (ProfileBinding $record): void {
                        $this->setBindingDesiredRunning($record, null, __('browsehub-filament::browsehub.actions.release_profile'));
                    }),
                Action::make('unbindProfile')
                    ->label(__('browsehub-filament::browsehub.actions.unbind_profile'))
                    ->icon(Heroicon::OutlinedLinkSlash)
                    ->color('danger')
                    ->authorize(fn (): bool => BrowseHubAccess::canPerform('update', $this->ownerWorkstation()))
                    ->visible(static fn (ProfileBinding $record): bool => $record->route_ref !== null || $record->allowDirect())
                    ->requiresConfirmation()
                    ->modalDescription(__('browsehub-filament::browsehub.modals.unbind_description'))
                    ->action(function (ProfileBinding $record): void {
                        $owner = $this->ownerWorkstation();
                        BrowseHubAccess::authorize('update', $owner);
                        try {
                            app(WorkstationSyncService::class)->bindProfile(
                                workstationId: $owner->id,
                                profileName: $record->profile_name,
                                routeRef: null,
                                namespace: $record->namespace,
                            );
                            $this->routeLabelsCache = null;

                            Notification::make()
                                ->title(__('browsehub-filament::browsehub.notifications.profile_unbound', ['name' => $record->profile_name]))
                                ->warning()
                                ->send();
                        } catch (DomainException|InvalidArgumentException $e) {
                            Notification::make()
                                ->title(__('browsehub-filament::browsehub.notifications.profile_unbind_failed'))
                                ->body($e->getMessage())
                                ->danger()
                                ->send();
                        }
                    }),
            ]);
    }

    private function setBindingDesiredRunning(ProfileBinding $record, ?bool $desiredRunning, string $successTitle): void
    {
        $owner = $this->ownerWorkstation();
        BrowseHubAccess::authorize('update', $owner);
        try {
            $result = app(WorkstationSyncService::class)->setProfilesDesiredRunning($owner->id, $desiredRunning, $record->profile_name);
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

    private function resolveRouteLabel(string $routeRef): string
    {
        if ($this->routeLabelsCache === null) {
            $owner = $this->getOwnerRecord();
            if (! $owner instanceof Workstation) {
                return $routeRef;
            }
            $routeRefs = array_values($owner->bindings()
                ->toBase()
                ->whereNotNull('route_ref')
                ->pluck('route_ref')
                ->filter(static fn (mixed $r): bool => is_string($r) && $r !== '')
                ->all());

            $this->routeLabelsCache = $routeRefs !== []
                ? app(RouteCatalogUiProvider::class)->formatRouteLabels($routeRefs)
                : [];
        }

        return $this->routeLabelsCache[$routeRef] ?? $routeRef;
    }

    /** @return array<string, string> */
    private function availableRouteOptions(): array
    {
        $owner = $this->getOwnerRecord();
        if (! $owner instanceof Workstation) {
            return [];
        }

        $usedRefs = array_values($owner->bindings()
            ->toBase()
            ->whereNotNull('route_ref')
            ->pluck('route_ref')
            ->filter(static fn (mixed $r): bool => is_string($r) && $r !== '')
            ->all());

        return app(RouteCatalogUiProvider::class)->listAvailableRoutes($usedRefs);
    }

    private function ownerWorkstation(): Workstation
    {
        $owner = $this->getOwnerRecord();
        assert($owner instanceof Workstation);

        return $owner;
    }
}

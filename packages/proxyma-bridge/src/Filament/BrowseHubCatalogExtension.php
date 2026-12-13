<?php

declare(strict_types=1);

namespace BrowseHub\ProxymaBridge\Filament;

use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Database\SchemaTables;
use BrowseHub\ProxymaBridge\Contracts\CatalogAuthRunner;
use Filament\Forms\Components\KeyValue;
use Filament\Forms\Components\Select;
use Filament\Forms\Components\TextInput;
use Filament\Schemas\Components\Component;
use Filament\Schemas\Components\Grid;
use Filament\Schemas\Components\Section;
use Filament\Schemas\Components\Utilities\Get;
use Filament\Tables\Columns\Column;
use Filament\Tables\Columns\TextColumn;
use Illuminate\Database\Connection;
use Illuminate\Database\ConnectionInterface;
use InvalidArgumentException;
use Override;
use Packman\Attributes\Api;
use Proxyma\Contracts\Catalog\CatalogQueries;
use Proxyma\Domain\Catalog\Endpoint;
use Proxyma\Domain\Catalog\Route;
use Proxyma\Domain\Catalog\RouteProfile;
use Proxyma\Domain\Execution\Uuid;
use Proxyma\Domain\Policy\TenantKey;
use Proxyma\Filament\Contracts\CatalogExtension;

/**
 * Optional Proxyma Filament catalog extension showing BrowseHub profile bindings
 * using batch {@see CatalogQueries::routesForEndpoints()} and {@see SchemaTables}.
 */
#[Api(since: '1.0')]
final readonly class BrowseHubCatalogExtension implements CatalogExtension
{
    /** @var list<string> */
    private const array SYSTEM_METADATA_KEYS = [
        'driver_kind',
        'desired_running',
        'allow_direct',
        'cookie_sync_domains',
        'default_challenge_profile',
    ];

    public function __construct(
        private ConnectionInterface $db,
        private CatalogAuthRunner $auth,
        private CatalogQueries $catalog,
        private WorkstationSyncService $workstationSync,
        private TenantKey $tenant = new TenantKey(TenantKey::SYSTEM),
    ) {}

    /** @return list<Column> */
    #[Override]
    public function extraTableColumns(string $kind): array
    {
        if ($kind === 'endpoint') {
            return [
                TextColumn::make('bh_routes')
                    ->label('Routes')
                    ->placeholder('Unbound')
                    ->badge()
                    ->color('gray'),
                TextColumn::make('bh_browser_profiles')
                    ->label('Browser profiles')
                    ->placeholder('—')
                    ->badge()
                    ->color('info'),
            ];
        }

        if ($kind === 'route') {
            return [
                TextColumn::make('bh_browser_profile')
                    ->label('Browser profile')
                    ->placeholder('Unbound')
                    ->description(static fn (array $record): ?string => is_string($record['bh_workstation_name'] ?? null)
                        ? 'Workstation: '.$record['bh_workstation_name']
                        : null),
                TextColumn::make('bh_sync_status')
                    ->label('Sync status')
                    ->badge()
                    ->placeholder('—')
                    ->color(static fn (?string $state): string => match ($state) {
                        'applied' => 'success',
                        'pending_sync', 'pending_drain' => 'warning',
                        'blocked', 'revoked', 'error', 'apply_failed', 'proxy_auth_failed', 'proxy_conflict' => 'danger',
                        default => 'gray',
                    }),
            ];
        }

        return [];
    }

    /** @return list<Component> */
    #[Override]
    public function extraFormComponents(string $kind): array
    {
        if ($kind !== 'route') {
            return [];
        }

        $wsTable = SchemaTables::table('workstations', $this->db instanceof Connection ? $this->db : null);

        return [
            Section::make('Browser profile binding')
                ->description('Optionally bind this proxy route to a BrowseHub workstation profile.')
                ->collapsible()
                ->collapsed(fn (Get $get): bool => blank($get('browser_profile_name')))
                ->schema([
                    Grid::make(['default' => 1, 'md' => 3])->schema([
                        Select::make('browser_workstation_id')
                            ->label('Workstation')
                            ->searchable()
                            ->options(fn (): array => $this->db->table($wsTable)
                                ->orderBy('name')
                                ->pluck('name', 'id')
                                ->all()),
                        TextInput::make('browser_profile_name')
                            ->label('Profile name')
                            ->placeholder('e.g. bh-main-01')
                            ->maxLength(48)
                            ->regex('/^[a-z0-9-]{1,48}$/'),
                        TextInput::make('browser_namespace')
                            ->label('Namespace')
                            ->default(WorkstationSyncService::DEFAULT_NAMESPACE)
                            ->maxLength(32)
                            ->regex('/^[a-z0-9_-]{1,32}$/'),
                    ]),
                    KeyValue::make('browser_metadata')
                        ->label('Profile metadata (JSON)')
                        ->keyLabel('Key')
                        ->valueLabel('Value'),
                ]),
        ];
    }

    /**
     * @param  list<string>  $recordIds
     * @return array<string, array<string, mixed>>
     */
    #[Override]
    public function extraRowData(string $kind, array $recordIds): array
    {
        if ($recordIds === []) {
            return [];
        }

        $conn = $this->db instanceof Connection ? $this->db : null;
        $bindingsTable = SchemaTables::table('profile_bindings', $conn);
        $wsTable = SchemaTables::table('workstations', $conn);

        if ($kind === 'endpoint') {
            $endpointUuids = [];
            foreach ($recordIds as $recordId) {
                try {
                    $endpointUuids[] = new Uuid($recordId);
                } catch (InvalidArgumentException) {
                    continue;
                }
            }

            if ($endpointUuids === []) {
                return [];
            }

            /** @var array<string, list<Route>> $routesByEndpoint */
            $routesByEndpoint = $this->auth->runWithCatalogReadAccess(
                fn (): array => $this->catalog->routesForEndpoints($this->tenant, $endpointUuids),
            );

            $routeIds = [];
            foreach ($routesByEndpoint as $routes) {
                foreach ($routes as $route) {
                    $routeIds[] = $route->id->value;
                }
            }

            $profilesByRoute = [];
            if ($routeIds !== []) {
                $bindings = $this->db->table($bindingsTable)
                    ->whereIn('route_ref', array_values(array_unique($routeIds)))
                    ->get(['route_ref', 'profile_name']);
                foreach ($bindings as $binding) {
                    if (is_string($binding->route_ref ?? null) && is_string($binding->profile_name ?? null)) {
                        $profilesByRoute[$binding->route_ref][] = $binding->profile_name;
                    }
                }
            }

            $result = [];
            foreach ($routesByEndpoint as $endpointId => $routes) {
                $routeKeys = [];
                $profiles = [];
                foreach ($routes as $route) {
                    $routeKeys[] = $route->routeKey;
                    array_push($profiles, ...($profilesByRoute[$route->id->value] ?? []));
                }
                $result[$endpointId] = [
                    'bh_routes' => implode(', ', $routeKeys),
                    'bh_browser_profiles' => $profiles !== [] ? implode(', ', array_unique($profiles)) : null,
                ];
            }

            return $result;
        }

        if ($kind === 'route') {
            $rows = $this->db->table($bindingsTable.' as b')
                ->join($wsTable.' as w', 'w.id', '=', 'b.workstation_id')
                ->whereIn('b.route_ref', $recordIds)
                ->get(['b.route_ref', 'b.profile_name', 'b.apply_status', 'w.name as workstation_name']);

            $result = [];
            foreach ($rows as $row) {
                if (! is_string($row->route_ref ?? null)) {
                    continue;
                }
                $result[$row->route_ref] = [
                    'bh_browser_profile' => is_string($row->profile_name ?? null) ? $row->profile_name : '',
                    'bh_workstation_name' => is_string($row->workstation_name ?? null) ? $row->workstation_name : '',
                    'bh_sync_status' => is_string($row->apply_status ?? null) ? $row->apply_status : '',
                ];
            }

            return $result;
        }

        return [];
    }

    /** @return array<string, mixed> */
    #[Override]
    public function defaultFormData(string $kind): array
    {
        if ($kind !== 'route') {
            return [];
        }

        return [
            'browser_workstation_id' => null,
            'browser_profile_name' => null,
            'browser_namespace' => WorkstationSyncService::DEFAULT_NAMESPACE,
            'browser_metadata' => [],
        ];
    }

    /** @return array<string, mixed> */
    #[Override]
    public function hydrateFormData(string $kind, string $recordId): array
    {
        if ($kind !== 'route') {
            return $this->defaultFormData($kind);
        }

        $bindingsTable = SchemaTables::table('profile_bindings', $this->db instanceof Connection ? $this->db : null);
        $binding = $this->db->table($bindingsTable)
            ->where('route_ref', $recordId)
            ->first(['workstation_id', 'profile_name', 'namespace', 'metadata']);

        if ($binding === null) {
            return $this->defaultFormData('route');
        }

        $metadata = [];
        if (is_string($binding->metadata ?? null) && $binding->metadata !== '') {
            $decoded = json_decode($binding->metadata, true);
            if (is_array($decoded)) {
                foreach ($decoded as $k => $v) {
                    $key = (string) $k;
                    if (in_array($key, self::SYSTEM_METADATA_KEYS, true)) {
                        continue;
                    }
                    $metadata[$key] = is_scalar($v) ? (string) $v : (string) json_encode($v, JSON_UNESCAPED_UNICODE);
                }
            }
        }

        return [
            'browser_workstation_id' => is_string($binding->workstation_id ?? null) ? $binding->workstation_id : null,
            'browser_profile_name' => is_string($binding->profile_name ?? null) ? $binding->profile_name : null,
            'browser_namespace' => is_string($binding->namespace ?? null) ? $binding->namespace : WorkstationSyncService::DEFAULT_NAMESPACE,
            'browser_metadata' => $metadata,
        ];
    }

    /** @param array<string, mixed> $formData */
    #[Override]
    public function afterSave(string $kind, Endpoint|Route|RouteProfile $entity, array $formData): void
    {
        if ($kind !== 'route' || ! $entity instanceof Route) {
            return;
        }

        $workstationId = is_string($formData['browser_workstation_id'] ?? null) ? trim($formData['browser_workstation_id']) : '';
        $profileName = is_string($formData['browser_profile_name'] ?? null) ? trim($formData['browser_profile_name']) : '';
        if ($workstationId === '' || $profileName === '') {
            return;
        }

        $namespace = is_string($formData['browser_namespace'] ?? null) && trim($formData['browser_namespace']) !== ''
            ? trim($formData['browser_namespace'])
            : WorkstationSyncService::DEFAULT_NAMESPACE;

        $metadata = null;
        if (array_key_exists('browser_metadata', $formData) && is_array($formData['browser_metadata'])) {
            $metadata = [];
            foreach ($formData['browser_metadata'] as $key => $value) {
                $stringKey = (string) $key;
                if ($stringKey === '' || in_array($stringKey, self::SYSTEM_METADATA_KEYS, true)) {
                    continue;
                }
                $metadata[$stringKey] = $value;
            }
        }

        $this->workstationSync->bindProfile(
            workstationId: $workstationId,
            profileName: $profileName,
            routeRef: $entity->id->value,
            namespace: $namespace,
            metadata: $metadata,
        );
    }

    #[Override]
    public function afterRetire(string $kind, Endpoint $entity): void {}
}

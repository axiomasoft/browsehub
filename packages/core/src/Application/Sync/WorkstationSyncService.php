<?php

declare(strict_types=1);

namespace BrowseHub\Application\Sync;

use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Contracts\Challenges\ChallengeProfileProvider;
use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Domain\Dto\ChallengeProfile;
use BrowseHub\Domain\Dto\RouteDescriptor;
use BrowseHub\Domain\Dto\UpstreamResolutionResult;
use BrowseHub\Domain\Enums\DriverKind;
use BrowseHub\Infrastructure\Eloquent\ProfileBinding;
use BrowseHub\Infrastructure\Eloquent\Workstation;
use BrowseHub\Infrastructure\Repositories\WorkstationRepository;
use DomainException;
use Illuminate\Database\Connection;
use Illuminate\Database\ConnectionInterface;
use Illuminate\Support\Str;
use InvalidArgumentException;
use Packman\Attributes\Api;
use Psr\Log\LoggerInterface;
use RuntimeException;
use SensitiveParameter;

/**
 * Control-plane owner of workstation authentication, profile-to-route bindings,
 * monotonic `b:r:e:c` generation tuples, and `/config` / `/ack` synchronization.
 *
 * @phpstan-type ProfileConfigEntry array{
 *     profile_name: string,
 *     namespace: string,
 *     driver_kind: string,
 *     desired_running: bool,
 *     auto_managed: bool,
 *     mode: 'proxy'|'direct'|'blocked',
 *     route_ref: ?string,
 *     route_key: ?string,
 *     desired_generation: string,
 *     binding_revision: int,
 *     force_revoke: bool,
 *     block_reason: ?string,
 *     cookie_sync_domains: list<string>,
 *     default_challenge_profile: ?string,
 *     proxy: array<string, mixed>|null
 * }
 */
#[Api(since: '1.0')]
final readonly class WorkstationSyncService
{
    public const string DEFAULT_NAMESPACE = 'default';

    public const string DEFAULT_DRIVER_KIND = DriverKind::YandexMv3->value;

    /** @var list<string> */
    public const array ALLOWED_APPLY_STATUSES = [
        'pending_sync',
        'pending_drain',
        'applied',
        'blocked',
        'revoked',
        'error',
        'browser_disconnected',
        'proxy_auth_failed',
        'proxy_conflict',
        'apply_failed',
        'unbound',
    ];

    /** @var list<string> */
    private const array SYSTEM_METADATA_KEYS = [
        'driver_kind',
        'desired_running',
        'allow_direct',
        'cookie_sync_domains',
        'default_challenge_profile',
    ];

    private const int CONFIG_CAS_MAX_ATTEMPTS = 3;

    public function __construct(
        private ConnectionInterface $db,
        private WorkstationRepository $workstations,
        private ProxyProvider $proxyProvider,
        private ChallengeProfileProvider $challengeProfiles,
        private ControlOutbox $outbox,
        private LoggerInterface $logger,
    ) {}

    /** @return array{workstation_id: string, name: string, route_pool_key: ?string, token: string} */
    public function registerWorkstation(string $name, ?string $routePoolKey = null): array
    {
        $trimmed = trim($name);
        if ($trimmed === '' || strlen($trimmed) > 128) {
            throw new InvalidArgumentException('Workstation name must be 1..128 characters.');
        }

        $poolKey = $routePoolKey !== null && trim($routePoolKey) !== ''
            ? trim($routePoolKey)
            : null;

        $id = (string) Str::uuid();
        $token = bin2hex(random_bytes(32));
        $now = gmdate('Y-m-d H:i:sP');

        $this->db->table($this->workstations->table('workstations'))->insert([
            'id' => $id,
            'name' => $trimmed,
            'route_pool_key' => $poolKey,
            'token_hash' => hash('sha256', $token),
            'enabled' => true,
            'capabilities' => '{}',
            'created_at' => $now,
            'updated_at' => $now,
        ]);

        return [
            'workstation_id' => $id,
            'name' => $trimmed,
            'route_pool_key' => $poolKey,
            'token' => $token,
        ];
    }

    public function authenticateWorkstation(#[SensitiveParameter] string $bearerToken): ?Workstation
    {
        return $this->workstations->authenticateByBearerToken($bearerToken);
    }

    public function disableWorkstation(string $workstationId): void
    {
        $this->db->transaction(function () use ($workstationId): void {
            $updated = $this->db->table($this->workstations->table('workstations'))
                ->where('id', $workstationId)
                ->update([
                    'enabled' => false,
                    'updated_at' => $this->nowExpr(),
                ]);

            if ($updated === 0) {
                throw new DomainException("Workstation not found: {$workstationId}");
            }

            $this->outbox->credentialsRevoked($workstationId);
        });
    }

    public function enableWorkstation(string $workstationId): void
    {
        $updated = $this->db->table($this->workstations->table('workstations'))
            ->where('id', $workstationId)
            ->update([
                'enabled' => true,
                'updated_at' => $this->nowExpr(),
            ]);

        if ($updated === 0) {
            throw new DomainException("Workstation not found: {$workstationId}");
        }
    }

    /** @return array{workstation_id: string, token: string} */
    public function rotateWorkstationToken(string $workstationId): array
    {
        $token = bin2hex(random_bytes(32));
        $this->db->transaction(function () use ($workstationId, $token): void {
            $updated = $this->db->table($this->workstations->table('workstations'))
                ->where('id', $workstationId)
                ->update([
                    'token_hash' => hash('sha256', $token),
                    'updated_at' => $this->nowExpr(),
                ]);

            if ($updated === 0) {
                throw new DomainException("Workstation not found: {$workstationId}");
            }

            $this->outbox->credentialsRevoked($workstationId);
        });

        return [
            'workstation_id' => $workstationId,
            'token' => $token,
        ];
    }

    /**
     * @param  array<string, mixed>|null  $metadata
     * @return array{binding_id: string, workstation_id: string, namespace: string, profile_name: string, route_ref: ?string, binding_revision: int, desired_generation: string}
     */
    public function bindProfile(
        string $workstationId,
        string $profileName,
        ?string $routeRef,
        string $namespace = self::DEFAULT_NAMESPACE,
        ?array $metadata = null,
    ): array {
        $this->assertValidProfileName($profileName);
        if (preg_match('/^[a-z0-9_-]{1,32}$/', $namespace) !== 1) {
            throw new InvalidArgumentException('Namespace must match ^[a-z0-9_-]{1,32}$.');
        }
        if ($metadata !== null && array_key_exists('driver_kind', $metadata)) {
            $driverKind = $metadata['driver_kind'];
            if (! is_string($driverKind) || DriverKind::tryFrom($driverKind) === null) {
                throw new InvalidArgumentException('Invalid driver_kind. Allowed: '.implode(', ', DriverKind::values()).'.');
            }
        }

        $routeDescriptor = null;
        if ($routeRef !== null) {
            $routeDescriptor = $this->proxyProvider->describeRoute($routeRef);
            if ($routeDescriptor === null) {
                throw new DomainException("Proxy route not found: {$routeRef}");
            }
        }

        return $this->db->transaction(function () use ($workstationId, $profileName, $routeRef, $routeDescriptor, $namespace, $metadata): array {
            $workstation = $this->workstations->lockById($workstationId);
            if ($workstation === null) {
                throw new DomainException("Workstation not found: {$workstationId}");
            }

            $bindingsTable = $this->workstations->table('profile_bindings');
            if ($routeRef !== null && $this->proxyProvider->enforceUniqueRoutePerWorkstation()) {
                $conflict = $this->db->table($bindingsTable)
                    ->where('workstation_id', $workstationId)
                    ->where('route_ref', $routeRef)
                    ->where('profile_name', '!=', $profileName)
                    ->lockForUpdate()
                    ->first(['profile_name']);

                if ($conflict !== null && is_string($conflict->profile_name ?? null)) {
                    throw new DomainException(
                        "Route {$routeRef} is already bound to profile '{$conflict->profile_name}'. One proxy route can only run in one browser profile.",
                    );
                }
            }

            $existing = $this->workstations->findBinding($workstationId, $profileName, lockForUpdate: true);
            $existingMeta = $existing !== null ? $existing->metadata : [];
            if ($metadata === null) {
                $effectiveMeta = $existingMeta;
                if ($routeRef === null) {
                    unset($effectiveMeta['allow_direct']);
                }
            } else {
                $preservedSystem = array_intersect_key($existingMeta, array_flip(self::SYSTEM_METADATA_KEYS));
                $effectiveMeta = array_replace($preservedSystem, $metadata);
                if ($routeRef === null && ($metadata['allow_direct'] ?? false) !== true) {
                    unset($effectiveMeta['allow_direct']);
                } elseif (array_key_exists('allow_direct', $metadata) && $metadata['allow_direct'] !== true) {
                    unset($effectiveMeta['allow_direct']);
                }
                if (array_key_exists('desired_running', $metadata) && $metadata['desired_running'] === null) {
                    unset($effectiveMeta['desired_running']);
                }
            }
            $allowDirect = ($effectiveMeta['allow_direct'] ?? false) === true;
            $encodedMeta = json_encode($effectiveMeta, JSON_UNESCAPED_UNICODE | JSON_THROW_ON_ERROR);
            $now = gmdate('Y-m-d H:i:sP');

            if ($existing === null) {
                $bindingId = (string) Str::uuid();
                $revision = 1;
                $descriptor = $this->computeDesiredDescriptor($revision, $routeRef, $routeDescriptor, false, $allowDirect);
                $this->db->table($bindingsTable)->insert([
                    'id' => $bindingId,
                    'workstation_id' => $workstationId,
                    'namespace' => $namespace,
                    'profile_name' => $profileName,
                    'route_ref' => $routeRef,
                    'metadata' => $encodedMeta,
                    'auto_managed' => false,
                    'binding_revision' => $revision,
                    'desired_generation' => $descriptor['generation'],
                    'apply_status' => ($routeRef === null && ! $allowDirect) ? 'unbound' : 'pending_sync',
                    'created_at' => $now,
                    'updated_at' => $now,
                ]);
            } else {
                $bindingId = $existing->id;
                $revision = $existing->binding_revision + 1;
                $descriptor = $this->computeDesiredDescriptor($revision, $routeRef, $routeDescriptor, false, $allowDirect);
                $this->db->table($bindingsTable)
                    ->where('id', $bindingId)
                    ->update([
                        'namespace' => $namespace,
                        'route_ref' => $routeRef,
                        'metadata' => $encodedMeta,
                        'binding_revision' => $revision,
                        'desired_generation' => $descriptor['generation'],
                        'apply_status' => ($routeRef === null && ! $allowDirect) ? 'unbound' : 'pending_sync',
                        'apply_error' => null,
                        'updated_at' => $now,
                    ]);
            }

            $this->outbox->configurationChanged([$workstationId], 'profile_bound');

            return [
                'binding_id' => $bindingId,
                'workstation_id' => $workstationId,
                'namespace' => $namespace,
                'profile_name' => $profileName,
                'route_ref' => $routeRef,
                'binding_revision' => $revision,
                'desired_generation' => $descriptor['generation'],
            ];
        });
    }

    /**
     * Phase A claim eligibility check (outside transaction, non-secret `describeRoutes` only).
     *
     * @return array{eligible: bool, reason: string, pool_keys: list<string>, namespace: ?string, direct_only: bool}
     */
    public function checkClaimEligibility(
        string $workstationId,
        string $profileName,
        ?string $requestedPoolKey = null,
        ?string $requestAppliedGeneration = null,
    ): array {
        $this->assertValidProfileName($profileName);

        $workstation = $this->workstations->findById($workstationId);
        if ($workstation === null || ! $workstation->enabled) {
            return ['eligible' => false, 'reason' => 'workstation_disabled', 'pool_keys' => [], 'namespace' => null, 'direct_only' => false];
        }

        $binding = $this->workstations->findBinding($workstationId, $profileName);
        if ($binding === null) {
            return ['eligible' => false, 'reason' => 'missing', 'pool_keys' => [], 'namespace' => null, 'direct_only' => false];
        }

        if ($binding->apply_status !== 'applied') {
            return ['eligible' => false, 'reason' => 'not_applied', 'pool_keys' => [], 'namespace' => $binding->namespace, 'direct_only' => false];
        }

        $routeRef = $binding->route_ref;
        $allowDirect = $binding->allowDirect();
        $wsPoolKey = $workstation->route_pool_key;
        /** @var array<string, RouteDescriptor>|null $requestedPoolByRef */
        $requestedPoolByRef = null;
        $routeDescriptor = null;

        if ($requestedPoolKey !== null && $requestedPoolKey !== '') {
            if (! in_array($wsPoolKey, [null, '', $requestedPoolKey], true)) {
                return ['eligible' => false, 'reason' => 'wrong_route_pool', 'pool_keys' => [], 'namespace' => $binding->namespace, 'direct_only' => false];
            }
            if ($routeRef !== null) {
                $requestedPoolByRef = [];
                foreach ($this->proxyProvider->listActiveRoutesForPool($requestedPoolKey, includeDirect: $allowDirect) as $poolRoute) {
                    $requestedPoolByRef[$poolRoute->routeRef] = $poolRoute;
                }
                if (! isset($requestedPoolByRef[$routeRef])) {
                    return ['eligible' => false, 'reason' => 'wrong_route_pool', 'pool_keys' => [], 'namespace' => $binding->namespace, 'direct_only' => false];
                }
                $routeDescriptor = $requestedPoolByRef[$routeRef];
            } elseif (! $allowDirect || ($requestedPoolKey !== 'direct' && $wsPoolKey !== $requestedPoolKey)) {
                return ['eligible' => false, 'reason' => 'wrong_route_pool', 'pool_keys' => [], 'namespace' => $binding->namespace, 'direct_only' => false];
            }
        }

        $removedFromProfile = false;
        if ($binding->auto_managed && $wsPoolKey !== null && $wsPoolKey !== '' && $routeRef !== null) {
            if ($requestedPoolByRef !== null && $requestedPoolKey === $wsPoolKey && ! $allowDirect) {
                $removedFromProfile = ! isset($requestedPoolByRef[$routeRef]);
            } else {
                $wsPoolByRef = [];
                foreach ($this->proxyProvider->listActiveRoutesForPool($wsPoolKey, includeDirect: false) as $poolRoute) {
                    $wsPoolByRef[$poolRoute->routeRef] = $poolRoute;
                }
                $removedFromProfile = ! isset($wsPoolByRef[$routeRef]);
                if ($routeDescriptor === null && isset($wsPoolByRef[$routeRef])) {
                    $routeDescriptor = $wsPoolByRef[$routeRef];
                }
            }
        }

        if ($routeRef !== null && $routeDescriptor === null) {
            $routeDescriptor = $this->proxyProvider->describeRoute($routeRef);
        }
        $descriptor = $this->computeDesiredDescriptor(
            $binding->binding_revision,
            $routeRef,
            $routeDescriptor,
            $removedFromProfile,
            $allowDirect,
        );

        if (! in_array($descriptor['mode'], ['proxy', 'direct'], true)) {
            return ['eligible' => false, 'reason' => 'blocked', 'pool_keys' => [], 'namespace' => $binding->namespace, 'direct_only' => false];
        }

        if ($binding->desired_generation !== $descriptor['generation'] || $binding->applied_generation !== $descriptor['generation']) {
            return ['eligible' => false, 'reason' => 'not_applied', 'pool_keys' => [], 'namespace' => $binding->namespace, 'direct_only' => false];
        }

        if ($requestAppliedGeneration !== null && $requestAppliedGeneration !== $descriptor['generation']) {
            return ['eligible' => false, 'reason' => 'stale_applied_generation', 'pool_keys' => [], 'namespace' => $binding->namespace, 'direct_only' => false];
        }

        $poolKeys = [];
        if ($requestedPoolKey !== null && $requestedPoolKey !== '') {
            $poolKeys[] = $requestedPoolKey;
        } elseif ($wsPoolKey !== null && $wsPoolKey !== '') {
            $poolKeys[] = $wsPoolKey;
        }

        if ($routeRef !== null) {
            array_push($poolKeys, ...$this->proxyProvider->listPoolKeysForRoute($routeRef));
        } elseif ($allowDirect) {
            $poolKeys[] = 'direct';
        }

        return [
            'eligible' => true,
            'reason' => 'eligible',
            'pool_keys' => array_values(array_unique(array_filter($poolKeys, static fn (string $k): bool => $k !== ''))),
            'namespace' => $binding->namespace,
            'direct_only' => $descriptor['mode'] === 'direct',
        ];
    }

    /**
     * Build `/api/browsehub/v1/config` payload (`05-cross-package-contracts.md` §5.2).
     * Resolves upstream credentials ONLY here via {@see ProxyProvider::resolveUpstream()}.
     *
     * @return array<string, mixed>
     */
    public function desiredConfigForWorkstation(string $workstationId): array
    {
        $workstation = $this->workstations->findById($workstationId);
        if ($workstation === null) {
            throw new DomainException("Workstation not found: {$workstationId}");
        }

        $this->db->table($this->workstations->table('workstations'))
            ->where('id', $workstationId)
            ->update(['last_seen_at' => $this->nowExpr()]);

        $poolKey = $workstation->route_pool_key;
        $poolMemberRefs = null;
        if ($poolKey !== null && $poolKey !== '') {
            $poolMemberRefs = $this->reconcileRoutePoolBindings($workstationId, $poolKey);
        }

        $bindings = $this->workstations->bindingsForWorkstation($workstationId);
        $routeRefs = array_values(array_unique(array_filter(
            array_map(static fn (ProfileBinding $b): ?string => $b->route_ref, $bindings),
            static fn (?string $r): bool => $r !== null && $r !== '',
        )));
        $routeDescriptors = $routeRefs !== [] ? $this->proxyProvider->describeRoutes($routeRefs) : [];

        $challengeProfilesMap = [];
        foreach ($this->challengeProfiles->all() as $key => $profile) {
            $challengeProfilesMap[$key] = $profile->toArray();
        }

        $profiles = [];
        foreach ($bindings as $binding) {
            $entry = $this->syncProfileConfigEntry($binding, $poolMemberRefs, $routeDescriptors);
            if ($entry !== null) {
                $profiles[] = $entry;
            }
        }

        return [
            'workstation' => [
                'id' => $workstation->id,
                'name' => $workstation->name,
                'enabled' => $workstation->enabled,
                'route_pool_key' => $poolKey,
            ],
            'server_time' => gmdate('Y-m-d\TH:i:s\Z'),
            'challenge_profiles' => $challengeProfilesMap,
            'profiles' => $profiles,
        ];
    }

    /**
     * Pure DB synchronization of workstation bindings without touching `last_seen_at` or `resolveUpstream()`.
     */
    public function reconcileBindingsForWorkstation(string $workstationId): void
    {
        $this->db->transaction(function () use ($workstationId): void {
            $workstation = $this->workstations->lockById($workstationId);
            if ($workstation === null) {
                throw new DomainException("Workstation not found: {$workstationId}");
            }

            $poolKey = $workstation->route_pool_key;
            $poolMemberRefs = null;
            if ($poolKey !== null && $poolKey !== '') {
                $poolMemberRefs = $this->reconcileRoutePoolBindings($workstationId, $poolKey);
            }

            $bindingsQuery = ProfileBinding::on($this->workstations->connectionName())
                ->where('workstation_id', $workstationId);
            $bindingsQuery->getQuery()->orderBy('id')->lockForUpdate();
            /** @var list<ProfileBinding> $bindings */
            $bindings = $bindingsQuery->get()->all();

            $routeRefs = array_values(array_unique(array_filter(
                array_map(static fn (ProfileBinding $b): ?string => $b->route_ref, $bindings),
                static fn (?string $r): bool => $r !== null && $r !== '',
            )));
            $routeDescriptors = $routeRefs !== [] ? $this->proxyProvider->describeRoutes($routeRefs) : [];

            foreach ($bindings as $binding) {
                $routeRef = $binding->route_ref;
                $removedFromProfile = $binding->auto_managed
                    && $poolMemberRefs !== null
                    && $routeRef !== null
                    && ! in_array($routeRef, $poolMemberRefs, true);

                $routeDescriptor = $routeRef !== null ? ($routeDescriptors[$routeRef] ?? null) : null;
                $descriptor = $this->computeDesiredDescriptor(
                    $binding->binding_revision,
                    $routeRef,
                    $routeDescriptor,
                    $removedFromProfile,
                    $binding->allowDirect(),
                );

                if ($binding->desired_generation !== $descriptor['generation']) {
                    $this->compareAndSetDesiredGeneration($binding, $descriptor['generation']);
                }
            }

            $this->outbox->configurationChanged([$workstationId], 'bindings_reconciled');
        });
    }

    /**
     * Recompute `desired_generation` for all bindings referencing `$routeRefs` without bumping `binding_revision`,
     * and broadcast `configurationChanged` for affected workstations.
     *
     * @param  list<string>  $routeRefs
     */
    public function recomputeGenerationsForRouteRefs(array $routeRefs, string $applyStatus, string $reason): void
    {
        if ($routeRefs === []) {
            return;
        }

        $this->db->transaction(function () use ($routeRefs, $applyStatus, $reason): void {
            $bindingsTable = $this->workstations->table('profile_bindings');
            $wsTable = $this->workstations->table('workstations');
            $bindings = $this->db->table($bindingsTable)
                ->whereIn('route_ref', $routeRefs)
                ->orderBy('id')
                ->lockForUpdate()
                ->get(['id', 'workstation_id', 'route_ref', 'auto_managed', 'binding_revision', 'desired_generation', 'apply_status', 'metadata']);

            if ($bindings->isEmpty()) {
                return;
            }

            $workstationIds = array_values(array_unique(array_filter(
                $bindings->pluck('workstation_id')->all(),
                static fn (mixed $id): bool => is_string($id) && $id !== '',
            )));

            /** @var array<string, ?string> $workstationPools */
            $workstationPools = [];
            if ($workstationIds !== []) {
                $wsRows = $this->db->table($wsTable)
                    ->whereIn('id', $workstationIds)
                    ->get(['id', 'route_pool_key']);
                foreach ($wsRows as $wsRow) {
                    $wsId = self::rowString($wsRow->id);
                    $workstationPools[$wsId] = is_string($wsRow->route_pool_key ?? null) && $wsRow->route_pool_key !== ''
                        ? $wsRow->route_pool_key
                        : null;
                }
            }

            $descriptors = $this->proxyProvider->describeRoutes($routeRefs);
            /** @var array<string, list<string>> $poolMembersCache */
            $poolMembersCache = [];
            $affectedStations = [];

            foreach ($bindings as $binding) {
                $routeRef = is_string($binding->route_ref ?? null) ? $binding->route_ref : null;
                $wsId = self::rowString($binding->workstation_id);
                $poolKey = $workstationPools[$wsId] ?? null;

                $removedFromProfile = false;
                if ((bool) ($binding->auto_managed ?? false) && $poolKey !== null && $routeRef !== null) {
                    $poolMembersCache[$poolKey] ??= array_map(
                        static fn (RouteDescriptor $r): string => $r->routeRef,
                        $this->proxyProvider->listActiveRoutesForPool($poolKey, includeDirect: false),
                    );
                    $removedFromProfile = ! in_array($routeRef, $poolMembersCache[$poolKey], true);
                }

                $meta = is_string($binding->metadata ?? null) && $binding->metadata !== ''
                    ? json_decode($binding->metadata, true)
                    : [];
                $allowDirect = is_array($meta) && ($meta['allow_direct'] ?? false) === true;

                $descriptor = $this->computeDesiredDescriptor(
                    self::rowInt($binding->binding_revision),
                    $routeRef,
                    $routeRef !== null ? ($descriptors[$routeRef] ?? null) : null,
                    $removedFromProfile,
                    $allowDirect,
                );

                $currentDesired = is_string($binding->desired_generation ?? null) ? $binding->desired_generation : null;
                $currentStatus = is_string($binding->apply_status ?? null) ? $binding->apply_status : '';
                if ($removedFromProfile && $currentDesired === $descriptor['generation'] && in_array($currentStatus, ['blocked', 'revoked'], true)) {
                    continue;
                }

                $this->db->table($bindingsTable)
                    ->where('id', $binding->id)
                    ->update([
                        'desired_generation' => $descriptor['generation'],
                        'apply_status' => $applyStatus,
                        'updated_at' => $this->nowExpr(),
                    ]);

                $affectedStations[$wsId] = true;
            }

            if ($affectedStations !== []) {
                $this->outbox->configurationChanged(array_keys($affectedStations), $reason);
            }
        });
    }

    /**
     * Process batch `/api/browsehub/v1/ack` payload (`05` §5.2 & `03` §7.4).
     *
     * @param  list<array<string, mixed>>  $items
     * @return array{ok: true, updated: int}
     */
    public function recordAckBatch(string $workstationId, array $items): array
    {
        $updated = 0;

        foreach ($items as $item) {
            $profileName = is_string($item['profile_name'] ?? null) ? $item['profile_name'] : '';
            $desiredGen = is_string($item['desired_generation'] ?? null) ? $item['desired_generation'] : '';
            $appliedGen = is_string($item['applied_generation'] ?? null) ? $item['applied_generation'] : null;
            $status = is_string($item['apply_status'] ?? null) ? $item['apply_status'] : '';
            $error = is_string($item['apply_error'] ?? null) ? $item['apply_error'] : null;

            $this->assertValidProfileName($profileName);
            if (! in_array($status, self::ALLOWED_APPLY_STATUSES, true)) {
                throw new InvalidArgumentException("Invalid apply_status: {$status}");
            }
            if ($desiredGen === '' || preg_match('/^b\d+(?::[a-z0-9_-]+)*$/', $desiredGen) !== 1) {
                throw new InvalidArgumentException('Invalid desired_generation format.');
            }
            if ($appliedGen !== null && preg_match('/^b\d+(?::[a-z0-9_-]+)*$/', $appliedGen) !== 1) {
                throw new InvalidArgumentException('Invalid applied_generation format.');
            }

            $accepted = $this->db->transaction(function () use (
                $workstationId,
                $profileName,
                $desiredGen,
                $appliedGen,
                $status,
                $error,
            ): bool {
                $binding = $this->workstations->findBinding($workstationId, $profileName, lockForUpdate: true);
                if ($binding === null) {
                    return false;
                }

                $rowDesired = $binding->desired_generation;
                $currentApplied = $binding->applied_generation;

                if ($rowDesired !== $desiredGen) {
                    return false;
                }

                if ($appliedGen !== null && $this->compareGenerations($appliedGen, $rowDesired) > 0) {
                    $appliedTuple = $this->parseGenerationTuple($appliedGen);
                    $desiredTuple = $this->parseGenerationTuple($rowDesired);
                    $isPriorAppliedOnBlockedTruncated = $this->isBlockedGeneration($rowDesired)
                        && $appliedTuple !== null
                        && $desiredTuple !== null
                        && $appliedTuple[0] <= $desiredTuple[0]
                        && $appliedGen === $currentApplied;

                    if (! $isPriorAppliedOnBlockedTruncated) {
                        $this->logger->warning('generation_from_future', [
                            'workstation_id' => $workstationId,
                            'profile_name' => $profileName,
                            'incoming' => $appliedGen,
                            'desired' => $rowDesired,
                        ]);

                        return false;
                    }
                }

                // Numeric tuples order revisions but do not distinguish mode suffixes.
                if ($status === 'applied' && ($appliedGen !== $rowDesired || $this->isBlockedGeneration($rowDesired))) {
                    return false;
                }

                if (
                    $appliedGen === null
                    && $binding->apply_status === 'applied'
                    && $currentApplied === $rowDesired
                    && in_array($status, ['apply_failed', 'pending_sync'], true)
                ) {
                    return false;
                }

                $matchesBlocked = $appliedGen !== null
                    && $this->isBlockedGeneration($rowDesired)
                    && $appliedGen === $rowDesired;

                if (! $matchesBlocked) {
                    if ($appliedGen !== null && $currentApplied !== null && $this->compareGenerations($appliedGen, $currentApplied) < 0) {
                        return false;
                    }
                }

                $nextApplied = $appliedGen ?? $currentApplied;
                $sanitizedError = $error !== null ? Str::limit($this->redactCredentials(trim($error)), 255, '') : null;

                $this->db->table($this->workstations->table('profile_bindings'))
                    ->where('id', $binding->id)
                    ->update([
                        'applied_generation' => $nextApplied,
                        'apply_status' => $status,
                        'apply_error' => $sanitizedError,
                        'applied_at' => in_array($status, ['applied', 'blocked', 'revoked'], true) ? $this->nowExpr() : $binding->applied_at,
                        'last_seen_at' => $this->nowExpr(),
                        'updated_at' => $this->nowExpr(),
                    ]);

                return true;
            });

            if ($accepted) {
                $updated++;
            }
        }

        return ['ok' => true, 'updated' => $updated];
    }

    /**
     * @return array{workstation_id: string, desired_running: ?bool, updated_profiles: list<string>}
     */
    public function setProfilesDesiredRunning(string $workstationId, ?bool $desiredRunning, ?string $profileName = null): array
    {
        if (! Str::isUuid($workstationId)) {
            throw new InvalidArgumentException("Invalid workstation UUID: {$workstationId}");
        }

        return $this->db->transaction(function () use ($workstationId, $desiredRunning, $profileName): array {
            $workstation = $this->workstations->lockById($workstationId);
            if ($workstation === null) {
                throw new DomainException("Workstation not found: {$workstationId}");
            }

            $bindingsTable = $this->workstations->table('profile_bindings');
            $query = $this->db->table($bindingsTable)
                ->where('workstation_id', $workstationId)
                ->orderBy('id');

            if ($profileName !== null && trim($profileName) !== '') {
                $query->where('profile_name', trim($profileName));
            }

            $rows = $query->lockForUpdate()->get(['id', 'profile_name', 'metadata']);
            if ($profileName !== null && trim($profileName) !== '' && $rows->isEmpty()) {
                throw new DomainException("Profile '{$profileName}' not found on workstation {$workstationId}.");
            }

            $updated = [];
            foreach ($rows as $row) {
                $meta = is_string($row->metadata ?? null) && $row->metadata !== ''
                    ? json_decode($row->metadata, true, 16, JSON_THROW_ON_ERROR)
                    : [];
                if (! is_array($meta)) {
                    $meta = [];
                }

                if ($desiredRunning === null) {
                    unset($meta['desired_running']);
                } else {
                    $meta['desired_running'] = $desiredRunning;
                }

                $this->db->table($bindingsTable)
                    ->where('id', $row->id)
                    ->update([
                        'metadata' => json_encode($meta, JSON_UNESCAPED_UNICODE | JSON_THROW_ON_ERROR),
                        'updated_at' => $this->nowExpr(),
                    ]);

                $updated[] = self::rowString($row->profile_name);
            }

            sort($updated);

            if ($updated !== []) {
                $this->outbox->configurationChanged([$workstationId], 'desired_running_updated');
            }

            return [
                'workstation_id' => $workstationId,
                'desired_running' => $desiredRunning,
                'updated_profiles' => $updated,
            ];
        });
    }

    /**
     * @return array{workstation_id: string, driver_kind: string, updated_profiles: list<string>}
     */
    public function setProfileDriverKind(string $workstationId, string $driverKind, ?string $profileName = null): array
    {
        if (! Str::isUuid($workstationId)) {
            throw new InvalidArgumentException("Invalid workstation UUID: {$workstationId}");
        }
        if (DriverKind::tryFrom($driverKind) === null) {
            throw new InvalidArgumentException('Invalid driver_kind. Allowed: '.implode(', ', DriverKind::values()).'.');
        }

        $targetProfile = $profileName !== null && trim($profileName) !== '' ? trim($profileName) : null;
        if ($targetProfile !== null) {
            $this->assertValidProfileName($targetProfile);
        }

        return $this->db->transaction(function () use ($workstationId, $driverKind, $targetProfile): array {
            $workstation = $this->workstations->lockById($workstationId);
            if ($workstation === null) {
                throw new DomainException("Workstation not found: {$workstationId}");
            }

            $bindingsTable = $this->workstations->table('profile_bindings');
            $query = $this->db->table($bindingsTable)
                ->where('workstation_id', $workstationId)
                ->orderBy('id')
                ->lockForUpdate();

            if ($targetProfile !== null) {
                $query->where('profile_name', $targetProfile);
            }

            $bindings = $query->get();
            if ($targetProfile !== null && $bindings->isEmpty()) {
                throw new DomainException("Profile '{$targetProfile}' not found on workstation {$workstationId}.");
            }

            $wsPoolKey = $workstation->route_pool_key;
            $activePoolRoutes = ($wsPoolKey !== null && $wsPoolKey !== '')
                ? array_map(
                    static fn (RouteDescriptor $r): string => $r->routeRef,
                    $this->proxyProvider->listActiveRoutesForPool($wsPoolKey, includeDirect: false),
                )
                : null;

            $routeRefs = array_values(array_unique(array_filter(
                $bindings->pluck('route_ref')->all(),
                static fn (mixed $r): bool => is_string($r) && $r !== '',
            )));
            $descriptors = $routeRefs !== [] ? $this->proxyProvider->describeRoutes($routeRefs) : [];

            $updated = [];
            foreach ($bindings as $binding) {
                $meta = is_string($binding->metadata ?? null) && $binding->metadata !== ''
                    ? json_decode($binding->metadata, true, 16, JSON_THROW_ON_ERROR)
                    : [];
                if (! is_array($meta)) {
                    $meta = [];
                }
                $meta['driver_kind'] = $driverKind;

                $routeRef = is_string($binding->route_ref ?? null) ? $binding->route_ref : null;
                $nextRevision = self::rowInt($binding->binding_revision) + 1;
                $allowDirect = ($meta['allow_direct'] ?? false) === true;
                $removedFromProfile = (bool) $binding->auto_managed
                    && $activePoolRoutes !== null
                    && $routeRef !== null
                    && ! in_array($routeRef, $activePoolRoutes, true);

                $descriptor = $this->computeDesiredDescriptor(
                    $nextRevision,
                    $routeRef,
                    $routeRef !== null ? ($descriptors[$routeRef] ?? null) : null,
                    $removedFromProfile,
                    $allowDirect,
                );

                $this->db->table($bindingsTable)
                    ->where('id', $binding->id)
                    ->update([
                        'metadata' => json_encode($meta, JSON_UNESCAPED_UNICODE | JSON_THROW_ON_ERROR),
                        'binding_revision' => $nextRevision,
                        'desired_generation' => $descriptor['generation'],
                        'apply_status' => 'pending_sync',
                        'apply_error' => null,
                        'updated_at' => $this->nowExpr(),
                    ]);

                $updated[] = self::rowString($binding->profile_name);
            }

            sort($updated);

            if ($updated !== []) {
                $this->outbox->configurationChanged([$workstationId], 'driver_kind_updated');
            }

            return [
                'workstation_id' => $workstationId,
                'driver_kind' => $driverKind,
                'updated_profiles' => $updated,
            ];
        });
    }

    /** @return list<array<string, mixed>> */
    public function statusReport(?string $workstationId = null): array
    {
        $bindingsTable = $this->workstations->table('profile_bindings');
        $wsTable = $this->workstations->table('workstations');

        $query = $this->db->table($bindingsTable.' as b')
            ->join($wsTable.' as w', 'w.id', '=', 'b.workstation_id')
            ->orderBy('w.name')
            ->orderBy('b.profile_name');

        if ($workstationId !== null) {
            $query->where('b.workstation_id', $workstationId);
        }

        $rawRows = $query->get([
            'w.id as workstation_id',
            'w.name as workstation_name',
            'w.enabled as workstation_enabled',
            'w.route_pool_key as route_pool_key',
            'w.last_seen_at as workstation_last_seen_at',
            'b.id as binding_id',
            'b.namespace',
            'b.profile_name',
            'b.route_ref',
            'b.auto_managed',
            'b.binding_revision',
            'b.desired_generation',
            'b.applied_generation',
            'b.apply_status',
            'b.apply_error',
            'b.applied_at',
            'b.metadata',
        ]);

        $routeRefs = array_values(array_unique(array_filter(
            $rawRows->pluck('route_ref')->all(),
            static fn (mixed $r): bool => is_string($r) && $r !== '',
        )));
        $descriptors = $routeRefs !== [] ? $this->proxyProvider->describeRoutes($routeRefs) : [];

        $poolMembersCache = [];
        $report = [];

        foreach ($rawRows as $row) {
            $routeRef = is_string($row->route_ref ?? null) ? $row->route_ref : null;
            $poolKey = is_string($row->route_pool_key ?? null) && $row->route_pool_key !== '' ? $row->route_pool_key : null;
            $removedFromProfile = false;
            if ((bool) $row->auto_managed && $poolKey !== null && $routeRef !== null) {
                $poolMembersCache[$poolKey] ??= array_map(
                    static fn (RouteDescriptor $r): string => $r->routeRef,
                    $this->proxyProvider->listActiveRoutesForPool($poolKey, includeDirect: false),
                );
                $removedFromProfile = ! in_array($routeRef, $poolMembersCache[$poolKey], true);
            }

            $meta = is_string($row->metadata ?? null) && $row->metadata !== ''
                ? json_decode($row->metadata, true)
                : [];
            $allowDirect = is_array($meta) && ($meta['allow_direct'] ?? false) === true;
            $driverKind = is_array($meta) && is_string($meta['driver_kind'] ?? null)
                ? (DriverKind::tryFrom($meta['driver_kind'])->value ?? self::DEFAULT_DRIVER_KIND)
                : self::DEFAULT_DRIVER_KIND;

            $descriptor = $this->computeDesiredDescriptor(
                self::rowInt($row->binding_revision),
                $routeRef,
                $routeRef !== null ? ($descriptors[$routeRef] ?? null) : null,
                $removedFromProfile,
                $allowDirect,
            );

            $desired = $descriptor['generation'];
            $expectedStatus = $descriptor['expected_status'];

            $report[] = [
                'workstation_id' => self::rowString($row->workstation_id),
                'workstation_name' => self::rowString($row->workstation_name),
                'workstation_enabled' => (bool) $row->workstation_enabled,
                'route_pool_key' => $poolKey,
                'binding_id' => self::rowString($row->binding_id),
                'namespace' => self::rowString($row->namespace),
                'profile_name' => self::rowString($row->profile_name),
                'route_ref' => $routeRef,
                'driver_kind' => $driverKind,
                'desired_generation' => $desired,
                'expected_status' => $expectedStatus,
                'applied_generation' => $row->applied_generation,
                'in_sync' => (bool) $row->workstation_enabled
                    && $row->applied_generation === $desired
                    && $row->apply_status === $expectedStatus,
                'apply_status' => self::rowString($row->apply_status),
                'apply_error' => $row->apply_error,
                'applied_at' => $row->applied_at,
                'workstation_last_seen_at' => $row->workstation_last_seen_at,
            ];
        }

        return $report;
    }

    /**
     * Numeric comparison of monotonic `b{N}:r{N}:e{N}:c{N}` tuples.
     */
    public function compareGenerations(string $incoming, string $current): int
    {
        $a = $this->parseGenerationTuple($incoming);
        $b = $this->parseGenerationTuple($current);

        if ($a === null || $b === null) {
            return 0;
        }

        return $a <=> $b;
    }

    /** @return array{0: int, 1: int, 2: int, 3: int}|null */
    public function parseGenerationTuple(string $generation): ?array
    {
        if (preg_match('/^b(\d+)(?::r(\d+))?(?::e(\d+))?(?::c(\d+))?(?::|$)/', $generation, $m) !== 1) {
            return null;
        }

        return [
            (int) $m[1],
            isset($m[2]) ? (int) $m[2] : 0,
            isset($m[3]) ? (int) $m[3] : 0,
            isset($m[4]) ? (int) $m[4] : 0,
        ];
    }

    public function isBlockedGeneration(string $generation): bool
    {
        return preg_match(
            '/^b\d+(?::r\d+)?(?::e\d+)?(?::c\d+)?:(?:disabled|removed_from_profile|endpoint_retired|unbound|route_missing|direct_forbidden|unsupported_protocol|unhealthy|secret_unavailable|secret_missing|route_blocked)$/',
            $generation,
        ) === 1;
    }

    /**
     * @return array{generation: string, expected_status: 'applied'|'blocked', mode: 'proxy'|'direct'|'blocked', block_reason: ?string}
     */
    public function computeDesiredDescriptor(
        int $bindingRevision,
        ?string $routeRef,
        ?RouteDescriptor $route,
        bool $removedFromProfile = false,
        bool $allowDirect = false,
    ): array {
        if ($removedFromProfile) {
            return [
                'generation' => sprintf('b%d:removed_from_profile', $bindingRevision),
                'expected_status' => 'blocked',
                'mode' => 'blocked',
                'block_reason' => 'removed_from_profile',
            ];
        }

        if ($routeRef === null) {
            if ($allowDirect) {
                return [
                    'generation' => sprintf('b%d:direct', $bindingRevision),
                    'expected_status' => 'applied',
                    'mode' => 'direct',
                    'block_reason' => null,
                ];
            }

            return [
                'generation' => sprintf('b%d:unbound', $bindingRevision),
                'expected_status' => 'blocked',
                'mode' => 'blocked',
                'block_reason' => 'unbound',
            ];
        }

        if ($route === null) {
            return [
                'generation' => sprintf('b%d:route_missing', $bindingRevision),
                'expected_status' => 'blocked',
                'mode' => 'blocked',
                'block_reason' => 'route_missing',
            ];
        }

        if ($route->isRetired || ! $route->enabled) {
            return [
                'generation' => sprintf('b%d:r%d:disabled', $bindingRevision, $route->revision),
                'expected_status' => 'blocked',
                'mode' => 'blocked',
                'block_reason' => $route->isRetired ? 'route_retired' : 'route_disabled',
            ];
        }

        if ($route->isDirect) {
            if (! $allowDirect) {
                return [
                    'generation' => sprintf('b%d:r%d:direct_forbidden', $bindingRevision, $route->revision),
                    'expected_status' => 'blocked',
                    'mode' => 'blocked',
                    'block_reason' => 'direct_route_forbidden',
                ];
            }
            if ($route->isUnhealthy) {
                return [
                    'generation' => sprintf('b%d:r%d:unhealthy', $bindingRevision, $route->revision),
                    'expected_status' => 'blocked',
                    'mode' => 'blocked',
                    'block_reason' => 'route_unhealthy',
                ];
            }

            return [
                'generation' => sprintf('b%d:r%d:direct', $bindingRevision, $route->revision),
                'expected_status' => 'applied',
                'mode' => 'direct',
                'block_reason' => null,
            ];
        }

        if ($route->unsupportedProtocol) {
            return [
                'generation' => sprintf('b%d:r%d:e%d:unsupported_protocol', $bindingRevision, $route->revision, $route->endpointRevision),
                'expected_status' => 'blocked',
                'mode' => 'blocked',
                'block_reason' => 'unsupported_protocol',
            ];
        }

        if ($route->isUnhealthy) {
            return [
                'generation' => sprintf('b%d:r%d:e%d:c%d:unhealthy', $bindingRevision, $route->revision, $route->endpointRevision, $route->credentialVersion),
                'expected_status' => 'blocked',
                'mode' => 'blocked',
                'block_reason' => 'route_unhealthy',
            ];
        }

        return [
            'generation' => sprintf(
                'b%d:r%d:e%d:c%d',
                $bindingRevision,
                $route->revision,
                $route->endpointRevision,
                $route->credentialVersion,
            ),
            'expected_status' => 'applied',
            'mode' => 'proxy',
            'block_reason' => null,
        ];
    }

    /** @return list<string> */
    private function reconcileRoutePoolBindings(string $workstationId, string $poolKey): array
    {
        $activeRoutes = $this->proxyProvider->listActiveRoutesForPool($poolKey, includeDirect: false);
        $activeRouteRefs = array_map(static fn (RouteDescriptor $r): string => $r->routeRef, $activeRoutes);

        if ($activeRouteRefs === []) {
            return [];
        }

        $descriptors = [];
        foreach ($activeRoutes as $route) {
            $descriptors[$route->routeRef] = $route;
        }

        $this->db->transaction(function () use ($workstationId, $activeRouteRefs, $descriptors): void {
            if ($this->workstations->lockById($workstationId) === null) {
                return;
            }

            $bindingsTable = $this->workstations->table('profile_bindings');
            $existingRefs = $this->db->table($bindingsTable)
                ->where('workstation_id', $workstationId)
                ->whereNotNull('route_ref')
                ->orderBy('id')
                ->lockForUpdate()
                ->pluck('route_ref')
                ->filter(static fn (mixed $id): bool => is_string($id))
                ->all();

            $now = gmdate('Y-m-d H:i:sP');
            foreach ($activeRouteRefs as $routeRef) {
                if (in_array($routeRef, $existingRefs, true)) {
                    continue;
                }

                $profileName = 'bh-'.substr(hash('sha256', $routeRef), 0, 12);
                $descriptor = $this->computeDesiredDescriptor(1, $routeRef, $descriptors[$routeRef] ?? null, false, false);

                $this->db->table($bindingsTable)->insertOrIgnore([
                    'id' => (string) Str::uuid(),
                    'workstation_id' => $workstationId,
                    'namespace' => self::DEFAULT_NAMESPACE,
                    'profile_name' => $profileName,
                    'route_ref' => $routeRef,
                    'metadata' => '{}',
                    'auto_managed' => true,
                    'binding_revision' => 1,
                    'desired_generation' => $descriptor['generation'],
                    'apply_status' => 'pending_sync',
                    'created_at' => $now,
                    'updated_at' => $now,
                ]);
            }
        });

        return $activeRouteRefs;
    }

    /**
     * Builds and CAS-persists a profile config entry, re-reading from writer PDO if a concurrent
     * writer mutated the binding before the CAS update landed.
     *
     * @param  list<string>|null  $poolMemberRefs
     * @param  array<string, RouteDescriptor>  $routeDescriptors
     * @return ProfileConfigEntry|null
     */
    private function syncProfileConfigEntry(
        ProfileBinding $binding,
        ?array $poolMemberRefs,
        array $routeDescriptors,
    ): ?array {
        $current = $binding;

        for ($attempt = 0; $attempt < self::CONFIG_CAS_MAX_ATTEMPTS; $attempt++) {
            $routeRef = $current->route_ref;
            $removedFromProfile = $current->auto_managed
                && $poolMemberRefs !== null
                && $routeRef !== null
                && ! in_array($routeRef, $poolMemberRefs, true);

            $routeDescriptor = null;
            if ($routeRef !== null) {
                $routeDescriptor = $attempt === 0
                    ? ($routeDescriptors[$routeRef] ?? null)
                    : $this->proxyProvider->describeRoute($routeRef);
            }

            $entry = $this->buildProfileConfigEntry($current, $routeDescriptor, $removedFromProfile);

            if ($current->desired_generation === $entry['desired_generation']) {
                return $entry;
            }

            $updated = $this->compareAndSetDesiredGeneration($current, $entry['desired_generation']);

            if ($updated === 1) {
                return $entry;
            }

            $freshQuery = ProfileBinding::on($this->workstations->connectionName())
                ->where('id', $current->id);
            $freshQuery->getQuery()->useWritePdo();
            $fresh = $freshQuery->first();
            if (! $fresh instanceof ProfileBinding) {
                return null;
            }

            $current = $fresh;
        }

        throw new RuntimeException(
            "Concurrent profile binding modification while building config for '{$binding->profile_name}'.",
        );
    }

    /** @return ProfileConfigEntry */
    private function buildProfileConfigEntry(
        ProfileBinding $binding,
        ?RouteDescriptor $routeDescriptor,
        bool $removedFromProfile,
    ): array {
        $metadata = $binding->metadata;
        $desiredRunning = $binding->desiredRunning() ?? true;
        $defaultChallengeProfile = is_string($metadata['default_challenge_profile'] ?? null)
            ? $metadata['default_challenge_profile']
            : null;
        $cookieSyncDomains = [];
        if ($defaultChallengeProfile !== null) {
            $cp = $this->challengeProfiles->find($defaultChallengeProfile);
            if ($cp instanceof ChallengeProfile) {
                $cookieSyncDomains = $cp->cookieSyncDomains;
            }
        }
        if ($cookieSyncDomains === [] && is_array($metadata['cookie_sync_domains'] ?? null)) {
            foreach ($metadata['cookie_sync_domains'] as $domain) {
                if (is_string($domain) && $domain !== '') {
                    $cookieSyncDomains[] = strtolower(trim($domain));
                }
            }
        }

        $descriptor = $this->computeDesiredDescriptor(
            $binding->binding_revision,
            $binding->route_ref,
            $routeDescriptor,
            $removedFromProfile,
            $binding->allowDirect(),
        );

        $base = [
            'profile_name' => $binding->profile_name,
            'namespace' => $binding->namespace,
            'driver_kind' => $binding->driverKind()->value,
            'desired_running' => $desiredRunning,
            'auto_managed' => $binding->auto_managed,
            'mode' => $descriptor['mode'],
            'route_ref' => $binding->route_ref,
            'route_key' => $routeDescriptor?->routeKey,
            'desired_generation' => $descriptor['generation'],
            'binding_revision' => $binding->binding_revision,
            'force_revoke' => $descriptor['mode'] === 'blocked',
            'block_reason' => $descriptor['block_reason'],
            'cookie_sync_domains' => $cookieSyncDomains,
            'default_challenge_profile' => $defaultChallengeProfile,
            'proxy' => null,
        ];

        if ($descriptor['mode'] !== 'proxy' || $binding->route_ref === null) {
            return $base;
        }

        $upstream = $this->proxyProvider->resolveUpstream($binding->route_ref);
        if ($upstream->status === UpstreamResolutionResult::STATUS_OK && $upstream->proxy !== null) {
            $base['proxy'] = $upstream->proxy->toWireArray();

            return $base;
        }

        if ($upstream->status === UpstreamResolutionResult::STATUS_SECRET_UNAVAILABLE) {
            $base['mode'] = 'blocked';
            $base['desired_generation'] = $descriptor['generation'].':secret_unavailable';
            $base['block_reason'] = 'secret_unavailable';
            $base['force_revoke'] = true;

            return $base;
        }

        if ($upstream->status === UpstreamResolutionResult::STATUS_SECRET_MISSING) {
            $base['mode'] = 'blocked';
            $base['desired_generation'] = $descriptor['generation'].':secret_missing';
            $base['block_reason'] = 'secret_missing';
            $base['force_revoke'] = true;

            return $base;
        }

        // A distinct generation, like the secret_* cases: with the plain tuple the worker would keep
        // its acked "blocked" state for that generation and never re-apply once the block clears.
        $blockReason = $upstream->blockReason ?? 'route_blocked';
        $blockSuffix = match ($blockReason) {
            'route_disabled', 'route_retired', 'disabled' => 'disabled',
            'endpoint_retired' => 'endpoint_retired',
            'route_missing' => 'route_missing',
            'direct_route_forbidden', 'direct_forbidden' => 'direct_forbidden',
            'unsupported_protocol' => 'unsupported_protocol',
            'route_unhealthy', 'unhealthy' => 'unhealthy',
            default => 'route_blocked',
        };

        $base['mode'] = 'blocked';
        $base['desired_generation'] = $descriptor['generation'].':'.$blockSuffix;
        $base['block_reason'] = $blockReason;
        $base['force_revoke'] = true;

        return $base;
    }

    /**
     * Compare-and-set on the revision and generation that were read: a concurrent bindProfile(),
     * setProfileDriverKind() or recomputeGenerationsForRouteRefs() may have committed a newer
     * value meanwhile, and this stale computation must not overwrite (regress) it.
     */
    private function compareAndSetDesiredGeneration(ProfileBinding $binding, string $generation): int
    {
        $cas = $this->db->table($this->workstations->table('profile_bindings'))
            ->where('id', $binding->id)
            ->where('binding_revision', $binding->binding_revision);
        if ($binding->desired_generation === null) {
            $cas->whereNull('desired_generation');
        } else {
            $cas->where('desired_generation', $binding->desired_generation);
        }

        return $cas->update([
            'desired_generation' => $generation,
            'updated_at' => $this->nowExpr(),
        ]);
    }

    private function assertValidProfileName(string $profileName): void
    {
        if (preg_match('/^[a-z0-9-]{1,48}$/', $profileName) !== 1) {
            throw new InvalidArgumentException('Profile name must be 1..48 lowercase letters, digits or hyphens.');
        }
    }

    private function redactCredentials(string $text): string
    {
        return (string) preg_replace('#([a-z][a-z0-9+.-]*://)([^:@/\s]+):([^@/\s]+)@#i', '$1[redacted]:[redacted]@', $text);
    }

    private function nowExpr(): mixed
    {
        if ($this->db instanceof Connection && $this->db->getDriverName() === 'pgsql') {
            return $this->db->raw('clock_timestamp()');
        }

        return gmdate('Y-m-d H:i:sP');
    }

    private static function rowString(mixed $value): string
    {
        if (is_string($value)) {
            return $value;
        }

        return is_int($value) || is_float($value) ? (string) $value : '';
    }

    private static function rowInt(mixed $value): int
    {
        if (is_int($value)) {
            return $value;
        }

        return is_numeric($value) ? (int) $value : 0;
    }
}

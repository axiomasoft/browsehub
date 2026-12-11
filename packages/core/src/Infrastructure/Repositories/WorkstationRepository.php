<?php

declare(strict_types=1);

namespace BrowseHub\Infrastructure\Repositories;

use BrowseHub\Database\SchemaTables;
use BrowseHub\Infrastructure\Eloquent\ProfileBinding;
use BrowseHub\Infrastructure\Eloquent\Workstation;
use Illuminate\Database\Connection;
use Illuminate\Database\ConnectionInterface;
use Packman\Attributes\Api;
use SensitiveParameter;

/**
 * Persistence queries and locks for `bh_workstations` and `bh_profile_bindings`.
 */
#[Api(since: '1.0')]
final readonly class WorkstationRepository
{
    public function __construct(
        private ConnectionInterface $db,
    ) {}

    public function findById(string $workstationId): ?Workstation
    {
        $model = Workstation::on($this->connectionName())->find($workstationId);

        return $model instanceof Workstation ? $model : null;
    }

    public function lockById(string $workstationId): ?Workstation
    {
        $query = Workstation::on($this->connectionName())->where('id', $workstationId);
        $query->getQuery()->lockForUpdate();
        $model = $query->first();

        return $model instanceof Workstation ? $model : null;
    }

    /**
     * Authenticate bearer token using SHA-256 lookup + constant-time comparison.
     * Returns null when missing/invalid; returns the Workstation (including disabled) when matched.
     */
    public function authenticateByBearerToken(#[SensitiveParameter] string $bearerToken): ?Workstation
    {
        if (preg_match('/^[0-9a-f]{64}$/', $bearerToken) !== 1) {
            return null;
        }

        $hash = hash('sha256', $bearerToken);
        $workstation = Workstation::on($this->connectionName())
            ->where('token_hash', $hash)
            ->first();

        if (! $workstation instanceof Workstation || ! hash_equals($workstation->token_hash, $hash)) {
            return null;
        }

        return $workstation;
    }

    /** @return list<ProfileBinding> */
    public function bindingsForWorkstation(string $workstationId): array
    {
        $query = ProfileBinding::on($this->connectionName())->where('workstation_id', $workstationId);
        $query->getQuery()->orderBy('profile_name');

        /** @var list<ProfileBinding> $bindings */
        $bindings = $query->get()->all();

        return $bindings;
    }

    public function findBinding(string $workstationId, string $profileName, bool $lockForUpdate = false): ?ProfileBinding
    {
        $query = ProfileBinding::on($this->connectionName())
            ->where('workstation_id', $workstationId)
            ->where('profile_name', $profileName);

        if ($lockForUpdate) {
            $query->getQuery()->lockForUpdate();
        }

        $binding = $query->first();

        return $binding instanceof ProfileBinding ? $binding : null;
    }

    /** @return list<string> */
    public function enabledWorkstationIdsForPool(string $routePoolKey): array
    {
        return array_values($this->db->table($this->table('workstations'))
            ->where('route_pool_key', $routePoolKey)
            ->where('enabled', true)
            ->pluck('id')
            ->filter(static fn (mixed $id): bool => is_string($id) && $id !== '')
            ->all());
    }

    /**
     * @param  list<string>  $routeRefs
     * @return list<string>
     */
    public function workstationIdsForRouteRefs(array $routeRefs): array
    {
        if ($routeRefs === []) {
            return [];
        }

        return array_values($this->db->table($this->table('profile_bindings'))
            ->whereIn('route_ref', $routeRefs)
            ->distinct()
            ->pluck('workstation_id')
            ->filter(static fn (mixed $id): bool => is_string($id) && $id !== '')
            ->all());
    }

    /**
     * @param  list<string>  $routeRefs
     */
    public function markBindingsPendingByRouteRefs(array $routeRefs, string $applyStatus): int
    {
        if ($routeRefs === []) {
            return 0;
        }

        return $this->db->table($this->table('profile_bindings'))
            ->whereIn('route_ref', $routeRefs)
            ->update([
                'apply_status' => $applyStatus,
                'updated_at' => $this->nowExpr(),
            ]);
    }

    public function table(string $noun): string
    {
        return SchemaTables::table($noun, $this->db instanceof Connection ? $this->db : null);
    }

    public function connectionName(): ?string
    {
        return $this->db instanceof Connection ? $this->db->getName() : null;
    }

    private function nowExpr(): mixed
    {
        if ($this->db instanceof Connection && $this->db->getDriverName() === 'pgsql') {
            return $this->db->raw('clock_timestamp()');
        }

        return gmdate('Y-m-d H:i:sP');
    }
}

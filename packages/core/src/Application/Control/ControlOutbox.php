<?php

declare(strict_types=1);

namespace BrowseHub\Application\Control;

use BrowseHub\Configuration\CentrifugoOptions;
use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Database\SchemaTables;
use BrowseHub\Domain\Dto\RouteDescriptor;
use Illuminate\Database\Connection;
use Illuminate\Database\ConnectionInterface;
use Illuminate\Database\Query\Builder;
use LogicException;
use Packman\Attributes\Api;

/**
 * Transactional Centrifugo control-plane outbox supporting dual-namespace broadcasting.
 */
#[Api(since: '1.0')]
final readonly class ControlOutbox
{
    public function __construct(
        private ConnectionInterface $db,
        private CentrifugoOptions $options,
        private ProxyProvider $proxyProvider,
    ) {}

    public function isEnabled(): bool
    {
        return $this->options->pushEnabled;
    }

    public function channelFor(string $namespace, string $workstationId): string
    {
        return $namespace.':#'.$workstationId;
    }

    /** @return list<string> */
    public function channelsForWorkstation(string $workstationId): array
    {
        return array_map(
            fn (string $ns): string => $this->channelFor($ns, $workstationId),
            $this->options->channelNamespaces,
        );
    }

    /**
     * Enqueue one broadcast outbox row per workstation across all configured channel namespaces.
     *
     * @param  list<string>  $workstationIds
     */
    public function configurationChanged(array $workstationIds, string $reason = 'config_updated'): void
    {
        if (! $this->options->pushEnabled || $workstationIds === []) {
            return;
        }

        $rows = [];
        $partitions = [];
        foreach (array_values(array_unique($workstationIds)) as $workstationId) {
            $partition = $this->partitionFor($workstationId);
            $partitions[$partition] = true;
            $rows[] = [
                'method' => 'broadcast',
                'payload' => json_encode([
                    'channels' => $this->channelsForWorkstation($workstationId),
                    'data' => [
                        'type' => 'sync_required',
                        'reason' => $reason,
                    ],
                ], JSON_THROW_ON_ERROR),
                'partition' => $partition,
            ];
        }

        $this->writeRows($rows, array_keys($partitions));
    }

    public function credentialsRevoked(string $workstationId): void
    {
        if (! $this->options->pushEnabled) {
            return;
        }

        $partition = $this->partitionFor($workstationId);
        $this->writeRows([[
            'method' => 'disconnect',
            'payload' => json_encode(['user' => $workstationId], JSON_THROW_ON_ERROR),
            'partition' => $partition,
        ]], [$partition]);
    }

    public function workAvailable(string $routePoolKey): void
    {
        if (! $this->options->pushEnabled) {
            return;
        }

        $activeRoutes = $this->proxyProvider->listActiveRoutesForPool($routePoolKey, includeDirect: false);
        $routeRefs = array_map(
            static fn (RouteDescriptor $route): string => $route->routeRef,
            $activeRoutes,
        );

        $connection = $this->db instanceof Connection ? $this->db : null;
        $workstationsTable = SchemaTables::table('workstations', $connection);
        $bindingsTable = SchemaTables::table('profile_bindings', $connection);

        $stationIds = $this->db->table($workstationsTable.' as station')
            ->join($bindingsTable.' as binding', 'binding.workstation_id', '=', 'station.id')
            ->where('station.enabled', true)
            ->where(function (Builder $query) use ($routePoolKey, $routeRefs): void {
                $query->where('station.route_pool_key', $routePoolKey);

                if ($routeRefs !== []) {
                    $query->orWhereIn('binding.route_ref', $routeRefs);
                }

                if ($routePoolKey === 'direct') {
                    $query->orWhere(static function (Builder $direct): void {
                        $direct->whereNull('binding.route_ref')
                            ->whereRaw("binding.metadata->'allow_direct' = 'true'::jsonb");
                    });
                }
            })
            ->distinct()
            ->pluck('station.id')
            ->filter(static fn (mixed $id): bool => is_string($id) && $id !== '')
            ->values()
            ->all();

        if ($stationIds !== []) {
            $this->configurationChanged(array_values($stationIds), 'work_available');
        }
    }

    public function partitionFor(string $workstationId): int
    {
        $partitions = max(1, $this->options->partitions);
        $unsigned = (int) sprintf('%u', crc32($workstationId));

        return $unsigned % $partitions;
    }

    /**
     * @param  list<array{method: string, payload: string, partition: int}>  $rows
     * @param  list<int>  $partitions
     */
    private function writeRows(array $rows, array $partitions): void
    {
        if ($rows === []) {
            return;
        }

        if ($this->db->transactionLevel() === 0) {
            throw new LogicException('ControlOutbox writes must execute inside an active database transaction.');
        }

        $connection = $this->db instanceof Connection ? $this->db : null;
        $outboxTable = SchemaTables::table('control_outbox', $connection);

        $this->db->table($outboxTable)->insert($rows);

        if ($connection !== null && $connection->getDriverName() === 'pgsql') {
            foreach ($partitions as $partition) {
                $this->db->select('SELECT pg_notify(?, ?)', [$this->options->outboxChannel, (string) $partition]);
            }
        }
    }
}

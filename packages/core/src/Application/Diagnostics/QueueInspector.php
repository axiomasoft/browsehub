<?php

declare(strict_types=1);

namespace BrowseHub\Application\Diagnostics;

use BrowseHub\Database\SchemaTables;
use Illuminate\Database\Connection;
use Illuminate\Database\ConnectionInterface;
use Packman\Attributes\Api;

/**
 * Operational queue depth and workstation readiness telemetry for BrowseHub.
 */
#[Api(since: '1.0')]
final readonly class QueueInspector
{
    public function __construct(
        private ConnectionInterface $db,
    ) {}

    /**
     * @return array{
     *     workstations_total: int,
     *     workstations_enabled: int,
     *     bindings_applied: int,
     *     tasks_pending: int,
     *     tasks_leased: int,
     *     tasks_uploaded: int,
     *     tasks_failed: int,
     *     outbox_pending: int,
     * }
     */
    public function summary(): array
    {
        $conn = $this->db instanceof Connection ? $this->db : null;
        $wsTable = SchemaTables::table('workstations', $conn);
        $bindingsTable = SchemaTables::table('profile_bindings', $conn);
        $tasksTable = SchemaTables::table('tasks', $conn);
        $outboxTable = SchemaTables::table('control_outbox', $conn);

        $wsRow = $this->db->table($wsTable)
            ->selectRaw('COUNT(*) AS total, COALESCE(SUM(CASE WHEN enabled THEN 1 ELSE 0 END), 0) AS enabled_count')
            ->first();

        $taskRow = $this->db->table($tasksTable)
            ->selectRaw(
                "COALESCE(SUM(CASE WHEN status = 'pending' THEN 1 ELSE 0 END), 0) AS pending_count,
                 COALESCE(SUM(CASE WHEN status = 'leased' THEN 1 ELSE 0 END), 0) AS leased_count,
                 COALESCE(SUM(CASE WHEN status = 'uploaded' THEN 1 ELSE 0 END), 0) AS uploaded_count,
                 COALESCE(SUM(CASE WHEN status = 'failed' THEN 1 ELSE 0 END), 0) AS failed_count",
            )
            ->first();

        return [
            'workstations_total' => self::toInt(is_object($wsRow) ? ($wsRow->total ?? 0) : 0),
            'workstations_enabled' => self::toInt(is_object($wsRow) ? ($wsRow->enabled_count ?? 0) : 0),
            'bindings_applied' => $this->db->table($bindingsTable)->where('apply_status', 'applied')->count(),
            'tasks_pending' => self::toInt(is_object($taskRow) ? ($taskRow->pending_count ?? 0) : 0),
            'tasks_leased' => self::toInt(is_object($taskRow) ? ($taskRow->leased_count ?? 0) : 0),
            'tasks_uploaded' => self::toInt(is_object($taskRow) ? ($taskRow->uploaded_count ?? 0) : 0),
            'tasks_failed' => self::toInt(is_object($taskRow) ? ($taskRow->failed_count ?? 0) : 0),
            'outbox_pending' => $this->db->table($outboxTable)->count(),
        ];
    }

    private static function toInt(mixed $value): int
    {
        if (is_int($value)) {
            return $value;
        }

        return is_numeric($value) ? (int) $value : 0;
    }
}

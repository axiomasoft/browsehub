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

        return [
            'workstations_total' => $this->db->table($wsTable)->count(),
            'workstations_enabled' => $this->db->table($wsTable)->where('enabled', true)->count(),
            'bindings_applied' => $this->db->table($bindingsTable)->where('apply_status', 'applied')->count(),
            'tasks_pending' => $this->db->table($tasksTable)->where('status', 'pending')->count(),
            'tasks_leased' => $this->db->table($tasksTable)->where('status', 'leased')->count(),
            'tasks_uploaded' => $this->db->table($tasksTable)->where('status', 'uploaded')->count(),
            'tasks_failed' => $this->db->table($tasksTable)->where('status', 'failed')->count(),
            'outbox_pending' => $this->db->table($outboxTable)->count(),
        ];
    }
}

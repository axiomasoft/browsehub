<?php

declare(strict_types=1);

use BrowseHub\Database\BrowseHubMigration;

return new class extends BrowseHubMigration
{
    public function up(): void
    {
        if ($this->anchorExists('task_upload_locks')) {
            return;
        }

        $p = $this->tablePrefix();
        $uploadLocks = $p->table('task_upload_locks');
        $pv = $p->value();

        // Intentionally omits a foreign key to bh_tasks so locking this table never acquires
        // FOR KEY SHARE on bh_tasks, preserving lock order: host_owner < bh_tasks < bh_task_upload_locks.
        $this->db()->unprepared(<<<SQL
CREATE TABLE {$uploadLocks} (
    task_id         uuid PRIMARY KEY,
    operation_id    uuid NOT NULL,
    workstation_id  uuid NULL,
    profile_name    varchar(48) NULL,
    lease_attempt   integer NULL CHECK (lease_attempt IS NULL OR lease_attempt >= 1),
    acquired_at     timestamptz NOT NULL DEFAULT clock_timestamp(),
    expires_at      timestamptz NOT NULL,
    updated_at      timestamptz NOT NULL DEFAULT clock_timestamp(),
    CONSTRAINT {$pv}task_upload_locks_expiry_check CHECK (expires_at > acquired_at)
);

CREATE INDEX {$pv}task_upload_locks_expires_idx
    ON {$uploadLocks} (expires_at);
SQL);
    }

    public function down(): void
    {
        $p = $this->tablePrefix();

        $this->db()->unprepared("DROP TABLE IF EXISTS {$p->table('task_upload_locks')};");
    }
};

<?php

declare(strict_types=1);

use BrowseHub\Database\BrowseHubMigration;

return new class extends BrowseHubMigration
{
    public function up(): void
    {
        if ($this->anchorExists('control_outbox')) {
            return;
        }

        $p = $this->tablePrefix();
        $outbox = $p->table('control_outbox');
        $pv = $p->value();

        $this->db()->unprepared(<<<SQL
CREATE TABLE {$outbox} (
    id          bigserial PRIMARY KEY,
    method      text NOT NULL,
    payload     jsonb NOT NULL,
    partition   integer NOT NULL DEFAULT 0,
    created_at  timestamptz NOT NULL DEFAULT clock_timestamp()
);

CREATE INDEX {$pv}control_outbox_partition_id_idx
    ON {$outbox} (partition, id);
SQL);
    }

    public function down(): void
    {
        $p = $this->tablePrefix();

        $this->db()->unprepared("DROP TABLE IF EXISTS {$p->table('control_outbox')};");
    }
};

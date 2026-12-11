<?php

declare(strict_types=1);

use BrowseHub\Database\BrowseHubMigration;

return new class extends BrowseHubMigration
{
    public function up(): void
    {
        if ($this->anchorExists('workstations')) {
            return;
        }

        $p = $this->tablePrefix();
        $workstations = $p->table('workstations');
        $bindings = $p->table('profile_bindings');
        $pv = $p->value();

        $this->db()->unprepared(<<<SQL
CREATE TABLE {$workstations} (
    id              uuid PRIMARY KEY,
    name            varchar(128) NOT NULL UNIQUE,
    route_pool_key  varchar(128) NULL,
    token_hash      varchar(64) NOT NULL UNIQUE,
    enabled         boolean NOT NULL DEFAULT true,
    capabilities    jsonb NOT NULL DEFAULT '{}'::jsonb,
    last_seen_at    timestamptz NULL,
    created_at      timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_at      timestamptz NOT NULL DEFAULT clock_timestamp()
);

CREATE TABLE {$bindings} (
    id                  uuid PRIMARY KEY,
    workstation_id      uuid NOT NULL REFERENCES {$workstations}(id) ON DELETE CASCADE,
    namespace           varchar(32) NOT NULL DEFAULT 'default',
    profile_name        varchar(48) NOT NULL,
    route_ref           varchar(191) NULL,
    metadata            jsonb NOT NULL DEFAULT '{}'::jsonb,
    auto_managed        boolean NOT NULL DEFAULT false,
    binding_revision    bigint NOT NULL DEFAULT 1,
    desired_generation  varchar(128) NULL,
    applied_generation  varchar(128) NULL,
    apply_status        varchar(32) NOT NULL DEFAULT 'pending_sync',
    apply_error         varchar(255) NULL,
    applied_at          timestamptz NULL,
    last_seen_at        timestamptz NULL,
    created_at          timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_at          timestamptz NOT NULL DEFAULT clock_timestamp(),
    CONSTRAINT {$pv}profile_bindings_workstation_id_profile_name_unique UNIQUE (workstation_id, profile_name)
);

CREATE INDEX {$pv}profile_bindings_route_ref_index
    ON {$bindings} (route_ref);

CREATE UNIQUE INDEX {$pv}profile_bindings_ws_route_unique
    ON {$bindings} (workstation_id, route_ref)
    WHERE route_ref IS NOT NULL;
SQL);
    }

    public function down(): void
    {
        $p = $this->tablePrefix();

        $this->db()->unprepared(<<<SQL
DROP TABLE IF EXISTS {$p->table('profile_bindings')};
DROP TABLE IF EXISTS {$p->table('workstations')};
SQL);
    }
};

<?php

declare(strict_types=1);

use BrowseHub\Database\BrowseHubMigration;

return new class extends BrowseHubMigration
{
    public function up(): void
    {
        if ($this->anchorExists('tasks')) {
            return;
        }

        $p = $this->tablePrefix();
        $workstations = $p->table('workstations');
        $tasks = $p->table('tasks');
        $pv = $p->value();

        $this->db()->unprepared(<<<SQL
CREATE TABLE {$tasks} (
    id                      uuid PRIMARY KEY,
    consumer_key            varchar(64) NOT NULL,
    consumer_ref            varchar(191) NOT NULL,
    idempotency_key         varchar(191) NOT NULL,
    operation_kind          varchar(32) NOT NULL CHECK (operation_kind IN ('fetch_binary', 'fetch_text', 'browser_navigate')),
    namespace               varchar(32) NULL CHECK (namespace IS NULL OR namespace ~ '^[a-z0-9_-]{1,32}$'),
    target_url              text NOT NULL,
    referer_url             text NULL,
    allowed_redirect_hosts  jsonb NULL CHECK (allowed_redirect_hosts IS NULL OR jsonb_typeof(allowed_redirect_hosts) = 'array'),
    expected_filename       text NULL,
    route_pool_key          varchar(128) NOT NULL,
    challenge_profile_key   varchar(64) NULL,
    allow_html              boolean NOT NULL DEFAULT false,
    max_bytes               bigint NOT NULL DEFAULT 268435456 CHECK (max_bytes > 0),
    context_payload         jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (pg_column_size(context_payload) <= 65536),
    assigned_workstation_id uuid NULL REFERENCES {$workstations}(id) ON DELETE SET NULL,
    assigned_profile_name   varchar(48) NULL,
    status                  varchar(24) NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'leased', 'uploaded', 'consumed', 'failed')),
    transport_tier          varchar(32) NULL CHECK (transport_tier IS NULL OR transport_tier IN ('session_broker', 'browser_fetch', 'browser_download', 'mv3_loopback', 'chrome_downloads')),
    attempts                integer NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    lease_until             timestamptz NULL,
    last_heartbeat_at       timestamptz NULL,
    bytes_transferred       bigint NULL CHECK (bytes_transferred IS NULL OR bytes_transferred >= 0),
    artifact_ref            varchar(255) NULL,
    artifact_filename       text NULL,
    artifact_mime           text NULL,
    artifact_size_bytes     bigint NULL CHECK (artifact_size_bytes IS NULL OR artifact_size_bytes >= 0),
    artifact_sha256         bytea NULL CHECK (artifact_sha256 IS NULL OR octet_length(artifact_sha256) = 32),
    error_code              varchar(64) NULL,
    error_detail            text NULL,
    multipart_upload        jsonb NULL,
    created_at              timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_at              timestamptz NOT NULL DEFAULT clock_timestamp(),
    CONSTRAINT {$pv}tasks_leased_check CHECK (
        (status = 'leased') = (
            lease_until IS NOT NULL
            AND assigned_workstation_id IS NOT NULL
            AND assigned_profile_name IS NOT NULL
        )
    ),
    CONSTRAINT {$pv}tasks_uploaded_check CHECK (
        (status IN ('uploaded', 'consumed')) = (
            artifact_ref IS NOT NULL
            AND artifact_sha256 IS NOT NULL
            AND artifact_size_bytes IS NOT NULL
        )
    )
);

CREATE UNIQUE INDEX {$pv}tasks_active_idem_unique
    ON {$tasks} (consumer_key, idempotency_key)
    WHERE status IN ('pending', 'leased', 'uploaded');

CREATE INDEX {$pv}tasks_claim_idx
    ON {$tasks} (route_pool_key, created_at, id)
    WHERE status = 'pending';

CREATE INDEX {$pv}tasks_lease_expiry_idx
    ON {$tasks} (lease_until)
    WHERE status = 'leased';

CREATE INDEX {$pv}tasks_consumer_idx
    ON {$tasks} (consumer_key, consumer_ref);

CREATE INDEX {$pv}tasks_assigned_ws_idx
    ON {$tasks} (assigned_workstation_id)
    WHERE assigned_workstation_id IS NOT NULL;
SQL);
    }

    public function down(): void
    {
        $p = $this->tablePrefix();

        $this->db()->unprepared("DROP TABLE IF EXISTS {$p->table('tasks')};");
    }
};

<?php

declare(strict_types=1);

return [
    // Null keeps the host's default database connection so observer locks share one transaction.
    'connection' => env('BROWSEHUB_DB_CONNECTION'),
    'schema' => env('BROWSEHUB_DB_SCHEMA'),
    'table_prefix' => 'bh_',

    'routes' => [
        'prefix' => 'api/browsehub/v1',
        'middleware' => [],
        'rate_limit_per_minute' => 240,
        'upload_rate_limit_per_minute' => 120,
        'centrifugo_rate_limit_per_minute' => 2400,
    ],

    'tasks' => [
        'default_lease_seconds' => 180,
        'max_lease_seconds' => 600,
        'lease_grace_seconds' => 30,
        'max_attempts' => 3,
        'claim_retries' => 3,
        'default_max_bytes' => 268435456,
        'allow_private_targets' => false,
        'allowed_hosts' => [],
    ],

    'storage' => [
        'disk' => env('BROWSEHUB_STORAGE_DISK', 'local'),
        'prefix' => 'browsehub-artifacts',
    ],

    's3_multipart' => [
        'enabled' => false,
        'upload_endpoint' => env('BROWSEHUB_S3_UPLOAD_ENDPOINT'),
        'disk' => env('BROWSEHUB_S3_DISK'),
        'part_size_bytes' => 8388608,
        'max_bytes' => 268435456,
        'upload_ttl_seconds' => 600,
        'staging_prefix' => 'staging',
    ],

    'centrifugo' => [
        'push_enabled' => false,
        'proxy_token' => env('BROWSEHUB_CENTRIFUGO_PROXY_TOKEN', ''),
        'channel_namespaces' => ['browsehub'],
        'outbox_channel' => 'browsehub_control_outbox',
        'partitions' => 1,
        'expected_partitions' => env('BROWSEHUB_CENTRIFUGO_NUM_PARTITIONS'),
        'rpc_rate_limit_per_minute' => 240,
    ],

    'proxy_mode' => 'direct',

    'static_proxy' => [
        'enforce_unique_route_per_workstation' => true,
        'pools' => [],
        'routes' => [],
    ],

    'challenge_profiles' => [],

    'locks' => [
        'lock_timeout' => '2s',
        'statement_timeout' => '10s',
        'upload_prefix' => 'browsehub.task_upload:',
        'upload_lock_ttl_seconds' => 120,
    ],
];

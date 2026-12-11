<?php

declare(strict_types=1);

require dirname(__DIR__, 4).'/vendor/autoload.php';

/**
 * Isolated PostgreSQL connection worker for BrowseHub multi-session concurrency race tests.
 */
$payload = json_decode((string) ($argv[1] ?? '{}'), true, flags: JSON_THROW_ON_ERROR);
$pdo = new PDO(
    (string) $payload['dsn'],
    (string) $payload['user'],
    (string) $payload['password'],
    [
        PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION,
        PDO::ATTR_DEFAULT_FETCH_MODE => PDO::FETCH_ASSOC,
    ],
);
$pdo->exec('SET search_path TO '.(string) $payload['schema']);
$pdo->exec("SET application_name TO '".str_replace("'", "''", (string) $payload['app'])."'");
$pdo->exec("SET lock_timeout TO '4s'");

$mode = (string) $payload['mode'];

try {
    if ($mode === 'claim_next') {
        $pdo->beginTransaction();
        $stmt = $pdo->prepare(<<<'SQL'
            WITH candidates AS (
                SELECT t.id
                FROM bh_tasks t
                WHERE t.status = 'pending'
                  AND t.route_pool_key = :pool
                ORDER BY t.created_at ASC, t.id ASC
                LIMIT 10
            ),
            locked AS (
                SELECT t.id
                FROM bh_tasks t
                INNER JOIN candidates c ON c.id = t.id
                WHERE t.status = 'pending'
                ORDER BY t.created_at ASC, t.id ASC
                FOR UPDATE OF t SKIP LOCKED
                LIMIT 1
            )
            UPDATE bh_tasks t
            SET status = 'leased',
                assigned_workstation_id = :ws,
                assigned_profile_name = :profile,
                attempts = t.attempts + 1,
                lease_until = clock_timestamp() + interval '300 seconds',
                updated_at = clock_timestamp()
            FROM locked
            WHERE t.id = locked.id
            RETURNING t.id, t.attempts
            SQL);
        $stmt->execute([
            ':pool' => (string) $payload['pool'],
            ':ws' => (string) $payload['ws'],
            ':profile' => (string) $payload['profile'],
        ]);
        $row = $stmt->fetch() ?: null;
        $pdo->commit();
        echo json_encode(['status' => 'ok', 'claimed' => $row], JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($mode === 'lock_owner_then_task') {
        $pdo->beginTransaction();
        $ownerStmt = $pdo->prepare('SELECT id FROM bh_test_owners WHERE id = :oid FOR UPDATE');
        $ownerStmt->execute([':oid' => (string) $payload['owner_id']]);
        $ownerStmt->fetch();

        $taskStmt = $pdo->prepare('SELECT id, status FROM bh_tasks WHERE id = :tid FOR UPDATE');
        $taskStmt->execute([':tid' => (string) $payload['task_id']]);
        $task = $taskStmt->fetch();

        $upd = $pdo->prepare('UPDATE bh_test_owners SET touch_count = touch_count + 1 WHERE id = :oid');
        $upd->execute([':oid' => (string) $payload['owner_id']]);

        $pdo->commit();
        echo json_encode(['status' => 'ok', 'task' => $task], JSON_THROW_ON_ERROR);
        exit(0);
    }

    if ($mode === 'upload_advisory') {
        $stmt = $pdo->prepare('SELECT pg_try_advisory_lock(hashtextextended(:k, 0)) AS acquired');
        $stmt->execute([':k' => (string) $payload['lock_key']]);
        $row = $stmt->fetch();
        $acquired = isset($row['acquired']) && (bool) $row['acquired'];
        echo json_encode(['status' => 'ok', 'acquired' => $acquired], JSON_THROW_ON_ERROR);
        exit(0);
    }

    echo json_encode(['status' => 'error', 'message' => 'Unknown mode: '.$mode], JSON_THROW_ON_ERROR);
    exit(2);
} catch (Throwable $e) {
    if ($pdo->inTransaction()) {
        $pdo->rollBack();
    }
    echo json_encode([
        'status' => 'exception',
        'code' => $e->getCode(),
        'message' => $e->getMessage(),
    ], JSON_THROW_ON_ERROR);
    exit(0);
}

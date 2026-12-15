<?php

declare(strict_types=1);

namespace BrowseHub\Application\Tasks;

use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Configuration\TasksOptions;
use BrowseHub\Database\SchemaTables;
use BrowseHub\Domain\Dto\EnqueueResult;
use BrowseHub\Domain\Dto\EnqueueTaskRequest;
use BrowseHub\Infrastructure\Eloquent\Task;
use Illuminate\Database\Connection;
use Illuminate\Database\ConnectionInterface;
use Illuminate\Support\Str;
use InvalidArgumentException;
use LogicException;
use Packman\Attributes\Api;

/**
 * Idempotent task enqueueing service validating outbound URLs against SSRF and exact redirect allowlists.
 */
#[Api(since: '1.0')]
final readonly class TaskQueueService
{
    public function __construct(
        private ConnectionInterface $db,
        private TasksOptions $options,
        private ControlOutbox $outbox,
    ) {}

    public function enqueue(EnqueueTaskRequest $request): EnqueueResult
    {
        $normalizedContext = $this->validateRequest($request);

        if ($this->db->transactionLevel() === 0) {
            throw new LogicException('TaskQueueService::enqueue() must run inside the caller database transaction.');
        }

        $connection = $this->db instanceof Connection ? $this->db : null;
        $tasksTable = SchemaTables::table('tasks', $connection);
        $connectionName = $connection?->getName();

        $id = $request->taskId ?? (string) Str::uuid();
        $encodedAllowedHosts = $request->allowedRedirectHosts === []
            ? null
            : json_encode(
                array_values(array_unique(array_map(
                    static fn (string $host): string => strtolower(trim($host)),
                    $request->allowedRedirectHosts,
                ))),
                JSON_THROW_ON_ERROR,
            );
        $encodedContext = json_encode(
            $normalizedContext,
            JSON_UNESCAPED_UNICODE | JSON_UNESCAPED_SLASHES | JSON_THROW_ON_ERROR,
        );
        if (strlen($encodedContext) > 65536) {
            throw new InvalidArgumentException('context_payload exceeds 65536 bytes.');
        }

        $isPg = $connection !== null && $connection->getDriverName() === 'pgsql';
        $inserted = 0;

        if ($isPg) {
            $row = $this->db->selectOne(
                "INSERT INTO {$tasksTable} (
                    id, consumer_key, consumer_ref, idempotency_key, operation_kind, namespace,
                    target_url, referer_url, allowed_redirect_hosts, expected_filename,
                    route_pool_key, challenge_profile_key, allow_html, max_bytes, context_payload,
                    status, created_at, updated_at
                ) VALUES (
                    ?, ?, ?, ?, ?, ?,
                    ?, ?, ?::jsonb, ?,
                    ?, ?, ?, ?, ?::jsonb,
                    'pending', clock_timestamp(), clock_timestamp()
                )
                ON CONFLICT (consumer_key, idempotency_key)
                WHERE status IN ('pending', 'leased', 'uploaded')
                DO NOTHING
                RETURNING id",
                [
                    $id,
                    $request->consumerKey,
                    $request->consumerRef,
                    $request->idempotencyKey,
                    $request->operationKind->value,
                    $request->namespace,
                    $request->targetUrl,
                    $request->refererUrl,
                    $encodedAllowedHosts,
                    $request->expectedFilename,
                    $request->routePoolKey,
                    $request->challengeProfileKey,
                    $request->allowHtml,
                    $request->maxBytes,
                    $encodedContext,
                ],
            );

            if (is_object($row) && isset($row->id) && is_string($row->id)) {
                $inserted = 1;
                $id = $row->id;
            }
        } else {
            $existing = $this->findActiveIdempotentTask($tasksTable, $connectionName, $request);

            if ($existing instanceof Task) {
                return new EnqueueResult(task: $existing, created: false);
            }

            $now = gmdate('Y-m-d H:i:sP');
            $this->db->table($tasksTable)->insert([
                'id' => $id,
                'consumer_key' => $request->consumerKey,
                'consumer_ref' => $request->consumerRef,
                'idempotency_key' => $request->idempotencyKey,
                'operation_kind' => $request->operationKind->value,
                'namespace' => $request->namespace,
                'target_url' => $request->targetUrl,
                'referer_url' => $request->refererUrl,
                'allowed_redirect_hosts' => $encodedAllowedHosts,
                'expected_filename' => $request->expectedFilename,
                'route_pool_key' => $request->routePoolKey,
                'challenge_profile_key' => $request->challengeProfileKey,
                'allow_html' => $request->allowHtml,
                'max_bytes' => $request->maxBytes,
                'context_payload' => $encodedContext,
                'status' => 'pending',
                'created_at' => $now,
                'updated_at' => $now,
            ]);
            $inserted = 1;
        }

        if ($inserted === 1) {
            $task = Task::on($connectionName)->findOrFail($id);
            $this->outbox->workAvailable($request->routePoolKey);

            return new EnqueueResult(task: $task, created: true);
        }

        $existing = $this->findActiveIdempotentTask($tasksTable, $connectionName, $request);

        if (! $existing instanceof Task) {
            throw new LogicException("Expected active BrowseHub task for consumer '{$request->consumerKey}' and key '{$request->idempotencyKey}'.");
        }

        return new EnqueueResult(task: $existing, created: false);
    }

    private function findActiveIdempotentTask(string $tasksTable, ?string $connectionName, EnqueueTaskRequest $request): ?Task
    {
        $existingId = $this->db->table($tasksTable)
            ->where('consumer_key', $request->consumerKey)
            ->where('idempotency_key', $request->idempotencyKey)
            ->whereIn('status', ['pending', 'leased', 'uploaded'])
            ->value('id');

        if (! is_string($existingId) || $existingId === '') {
            return null;
        }

        $model = Task::on($connectionName)->find($existingId);

        return $model instanceof Task ? $model : null;
    }

    public function assertSafeOutboundUrl(string $rawUrl, string $field = 'target_url'): void
    {
        $parts = parse_url($rawUrl);
        if (! is_array($parts)) {
            throw new InvalidArgumentException("Invalid {$field}.");
        }

        $scheme = strtolower($parts['scheme'] ?? '');
        if (! in_array($scheme, ['http', 'https'], true)) {
            throw new InvalidArgumentException("{$field} must use http or https scheme.");
        }

        $host = strtolower(rtrim($parts['host'] ?? '', '.'));
        if ($host === '') {
            throw new InvalidArgumentException("{$field} must include a host.");
        }

        if ($this->options->allowPrivateTargets) {
            return;
        }

        if ($host === 'localhost' || str_ends_with($host, '.localhost')) {
            throw new InvalidArgumentException("{$field} cannot target localhost.");
        }

        $ipCandidate = trim($host, '[]');
        if (filter_var($ipCandidate, FILTER_VALIDATE_IP) !== false && $this->isPrivateOrLoopbackIp($ipCandidate)) {
            throw new InvalidArgumentException("{$field} cannot target private or loopback IP addresses.");
        }
    }

    /** @return array<string, mixed> */
    private function validateRequest(EnqueueTaskRequest $request): array
    {
        if (trim($request->consumerKey) === '' || strlen($request->consumerKey) > 64) {
            throw new InvalidArgumentException('consumer_key must be 1..64 characters.');
        }
        if (trim($request->consumerRef) === '' || strlen($request->consumerRef) > 191) {
            throw new InvalidArgumentException('consumer_ref must be 1..191 characters.');
        }
        if (trim($request->idempotencyKey) === '' || strlen($request->idempotencyKey) > 191) {
            throw new InvalidArgumentException('idempotency_key must be 1..191 characters.');
        }
        if (trim($request->routePoolKey) === '' || strlen($request->routePoolKey) > 128) {
            throw new InvalidArgumentException('route_pool_key must be 1..128 characters.');
        }
        if ($request->namespace !== null && preg_match('/^[a-z0-9_-]{1,32}$/', $request->namespace) !== 1) {
            throw new InvalidArgumentException('namespace must match ^[a-z0-9_-]{1,32}$.');
        }
        if ($request->maxBytes < 1) {
            throw new InvalidArgumentException('max_bytes must be positive.');
        }

        $this->assertSafeOutboundUrl($request->targetUrl, 'target_url');
        if ($request->refererUrl !== null && $request->refererUrl !== '') {
            $this->assertSafeOutboundUrl($request->refererUrl, 'referer_url');
        }

        $this->validateRetryHints($request->contextPayload);

        foreach ($request->allowedRedirectHosts as $host) {
            $trimmed = strtolower(trim($host));
            if ($trimmed === '' || str_contains($trimmed, '*') || str_contains($trimmed, '/')) {
                throw new InvalidArgumentException("allowed_redirect_hosts must contain exact lowercase hostnames (got '{$host}').");
            }
        }

        $contextPayload = $request->contextPayload;

        if (array_key_exists('max_attempts', $contextPayload)) {
            $maxAttempts = $contextPayload['max_attempts'];
            if (is_string($maxAttempts) && preg_match('/^[0-9]{1,2}$/', $maxAttempts) === 1) {
                $maxAttempts = (int) $maxAttempts;
            }
            if (! is_int($maxAttempts) || $maxAttempts < 1 || $maxAttempts > 10) {
                throw new InvalidArgumentException('context_payload.max_attempts must be an integer between 1 and 10.');
            }
            $contextPayload['max_attempts'] = $maxAttempts;
        }

        if (array_key_exists('allow_direct', $contextPayload)) {
            $raw = $contextPayload['allow_direct'];
            $normalized = match (true) {
                is_bool($raw) => $raw,
                $raw === 1, $raw === '1' => true,
                $raw === 0, $raw === '0' => false,
                is_string($raw) && strtolower(trim($raw)) === 'true' => true,
                is_string($raw) && strtolower(trim($raw)) === 'false' => false,
                default => null,
            };
            if ($normalized === null) {
                throw new InvalidArgumentException('context_payload.allow_direct must be a boolean.');
            }
            $contextPayload['allow_direct'] = $normalized;
        }

        return $contextPayload;
    }

    /**
     * TaskRepository::claimNext() casts these keys in SQL for every candidate row of a pool, so a
     * value PostgreSQL cannot cast would make every claim in that pool fail, not just this task.
     *
     * @param  array<string, mixed>  $context
     */
    private function validateRetryHints(array $context): void
    {
        if (array_key_exists('max_attempts', $context)) {
            $maxAttempts = $context['max_attempts'];
            if (! is_int($maxAttempts) || $maxAttempts < 1 || $maxAttempts > TasksOptions::MAX_ATTEMPTS_CEILING) {
                throw new InvalidArgumentException('context_payload.max_attempts must be an integer between 1 and '.TasksOptions::MAX_ATTEMPTS_CEILING.'.');
            }
        }

        if (array_key_exists('allow_direct', $context) && ! is_bool($context['allow_direct'])) {
            throw new InvalidArgumentException('context_payload.allow_direct must be a boolean.');
        }
    }

    private function isPrivateOrLoopbackIp(string $ip): bool
    {
        if (filter_var($ip, FILTER_VALIDATE_IP, FILTER_FLAG_NO_PRIV_RANGE | FILTER_FLAG_NO_RES_RANGE) === false) {
            return true;
        }

        // Check IPv4-mapped IPv6 addresses explicitly.
        $packed = @inet_pton($ip);
        if ($packed !== false && strlen($packed) === 16 && str_starts_with($packed, "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xff\xff")) {
            $v4 = inet_ntop(substr($packed, 12));
            if ($v4 !== false && filter_var($v4, FILTER_VALIDATE_IP, FILTER_FLAG_NO_PRIV_RANGE | FILTER_FLAG_NO_RES_RANGE) === false) {
                return true;
            }
        }

        return false;
    }
}

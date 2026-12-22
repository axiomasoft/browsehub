<?php

declare(strict_types=1);

namespace BrowseHub\Infrastructure\Eloquent;

use BrowseHub\Database\SchemaTables;
use BrowseHub\Domain\Enums\OperationKind;
use BrowseHub\Domain\Enums\TaskStatus;
use BrowseHub\Domain\Enums\TransferMode;
use Carbon\CarbonInterface;
use Illuminate\Database\Eloquent\Concerns\HasUuids;
use Illuminate\Database\Eloquent\Model;
use Override;
use Packman\Attributes\Api;

/**
 * Neutral BrowseHub browser fetch/navigation task persisted in `bh_tasks`.
 *
 * @property string $id
 * @property string $consumer_key
 * @property string $consumer_ref
 * @property string $idempotency_key
 * @property OperationKind $operation_kind
 * @property string|null $namespace
 * @property string $target_url
 * @property string|null $referer_url
 * @property list<string>|null $allowed_redirect_hosts
 * @property string|null $expected_filename
 * @property string $route_pool_key
 * @property string|null $challenge_profile_key
 * @property bool $allow_html
 * @property int $max_bytes
 * @property array<string, mixed> $context_payload
 * @property string|null $assigned_workstation_id
 * @property string|null $assigned_profile_name
 * @property TaskStatus $status
 * @property TransferMode|null $transport_tier
 * @property int $attempts
 * @property CarbonInterface|null $lease_until
 * @property CarbonInterface|null $last_heartbeat_at
 * @property int|null $bytes_transferred
 * @property string|null $artifact_ref
 * @property string|null $artifact_filename
 * @property string|null $artifact_mime
 * @property int|null $artifact_size_bytes
 * @property mixed $artifact_sha256
 * @property string|null $error_code
 * @property string|null $error_detail
 * @property array<string, mixed>|null $multipart_upload
 * @property CarbonInterface $created_at
 * @property CarbonInterface $updated_at
 */
#[Api(since: '1.0')]
final class Task extends Model
{
    use HasUuids;

    #[Override]
    public $incrementing = false;

    #[Override]
    protected $keyType = 'string';

    /** @var list<string> */
    #[Override]
    protected $fillable = [
        'id',
        'consumer_key',
        'consumer_ref',
        'idempotency_key',
        'operation_kind',
        'namespace',
        'target_url',
        'referer_url',
        'allowed_redirect_hosts',
        'expected_filename',
        'route_pool_key',
        'challenge_profile_key',
        'allow_html',
        'max_bytes',
        'context_payload',
        'assigned_workstation_id',
        'assigned_profile_name',
        'status',
        'transport_tier',
        'attempts',
        'lease_until',
        'last_heartbeat_at',
        'bytes_transferred',
        'artifact_ref',
        'artifact_filename',
        'artifact_mime',
        'artifact_size_bytes',
        'artifact_sha256',
        'error_code',
        'error_detail',
        'multipart_upload',
    ];

    #[Override]
    public function getTable(): string
    {
        return SchemaTables::table('tasks', $this->getConnection());
    }

    /** @return array<string, string> */
    #[Override]
    protected function casts(): array
    {
        return [
            'operation_kind' => OperationKind::class,
            'status' => TaskStatus::class,
            'transport_tier' => TransferMode::class,
            'allowed_redirect_hosts' => 'array',
            'allow_html' => 'bool',
            'max_bytes' => 'int',
            'context_payload' => 'array',
            'attempts' => 'int',
            'lease_until' => 'immutable_datetime',
            'last_heartbeat_at' => 'immutable_datetime',
            'bytes_transferred' => 'int',
            'artifact_size_bytes' => 'int',
            'multipart_upload' => 'array',
            'created_at' => 'immutable_datetime',
            'updated_at' => 'immutable_datetime',
        ];
    }
}

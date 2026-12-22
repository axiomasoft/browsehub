<?php

declare(strict_types=1);

namespace BrowseHub\Infrastructure\Eloquent;

use BrowseHub\Database\SchemaTables;
use BrowseHub\Domain\Enums\DriverKind;
use Carbon\CarbonInterface;
use Illuminate\Database\Eloquent\Concerns\HasUuids;
use Illuminate\Database\Eloquent\Model;
use Illuminate\Database\Eloquent\Relations\BelongsTo;
use Override;
use Packman\Attributes\Api;

/**
 * Browser profile binding attaching a workstation profile to an egress route reference.
 *
 * @property string $id
 * @property string $workstation_id
 * @property string $namespace
 * @property string $profile_name
 * @property string|null $route_ref
 * @property array<string, mixed> $metadata
 * @property bool $auto_managed
 * @property int $binding_revision
 * @property string|null $desired_generation
 * @property string|null $applied_generation
 * @property string $apply_status
 * @property string|null $apply_error
 * @property CarbonInterface|null $applied_at
 * @property CarbonInterface|null $last_seen_at
 * @property CarbonInterface $created_at
 * @property CarbonInterface $updated_at
 * @property-read Workstation $workstation
 */
#[Api(since: '1.0')]
final class ProfileBinding extends Model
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
        'workstation_id',
        'namespace',
        'profile_name',
        'route_ref',
        'metadata',
        'auto_managed',
        'binding_revision',
        'desired_generation',
        'applied_generation',
        'apply_status',
        'apply_error',
        'applied_at',
        'last_seen_at',
    ];

    #[Override]
    public function getTable(): string
    {
        return SchemaTables::table('profile_bindings', $this->getConnection());
    }

    /** @return array<string, string> */
    #[Override]
    protected function casts(): array
    {
        return [
            'metadata' => 'array',
            'auto_managed' => 'bool',
            'binding_revision' => 'int',
            'applied_at' => 'immutable_datetime',
            'last_seen_at' => 'immutable_datetime',
            'created_at' => 'immutable_datetime',
            'updated_at' => 'immutable_datetime',
        ];
    }

    /** @return BelongsTo<Workstation, $this> */
    public function workstation(): BelongsTo
    {
        return $this->belongsTo(Workstation::class, 'workstation_id');
    }

    public function driverKind(): DriverKind
    {
        $raw = $this->metadata['driver_kind'] ?? null;

        return is_string($raw) ? (DriverKind::tryFrom($raw) ?? DriverKind::YandexMv3) : DriverKind::YandexMv3;
    }

    public function desiredRunning(): ?bool
    {
        $value = $this->metadata['desired_running'] ?? null;

        return is_bool($value) ? $value : null;
    }

    public function allowDirect(): bool
    {
        return ($this->metadata['allow_direct'] ?? false) === true;
    }
}

<?php

declare(strict_types=1);

namespace BrowseHub\Infrastructure\Eloquent;

use BrowseHub\Database\SchemaTables;
use Carbon\CarbonInterface;
use Illuminate\Database\Eloquent\Collection;
use Illuminate\Database\Eloquent\Concerns\HasUuids;
use Illuminate\Database\Eloquent\Model;
use Illuminate\Database\Eloquent\Relations\HasMany;
use Override;
use Packman\Attributes\Api;

/**
 * Registered browser workstation node synchronizing profile bindings and leasing tasks.
 *
 * @property string $id
 * @property string $name
 * @property string|null $route_pool_key
 * @property string $token_hash
 * @property bool $enabled
 * @property array<string, mixed> $capabilities
 * @property CarbonInterface|null $last_seen_at
 * @property CarbonInterface $created_at
 * @property CarbonInterface $updated_at
 * @property-read int|null $bindings_count
 * @property-read Collection<int, ProfileBinding> $bindings
 */
#[Api(since: '1.0')]
final class Workstation extends Model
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
        'name',
        'route_pool_key',
        'token_hash',
        'enabled',
        'capabilities',
        'last_seen_at',
    ];

    /** @var list<string> */
    #[Override]
    protected $hidden = ['token_hash'];

    #[Override]
    public function getTable(): string
    {
        return SchemaTables::table('workstations', $this->getConnection());
    }

    /** @return array<string, string> */
    #[Override]
    protected function casts(): array
    {
        return [
            'enabled' => 'bool',
            'capabilities' => 'array',
            'last_seen_at' => 'immutable_datetime',
            'created_at' => 'immutable_datetime',
            'updated_at' => 'immutable_datetime',
        ];
    }

    /** @return HasMany<ProfileBinding, $this> */
    public function bindings(): HasMany
    {
        return $this->hasMany(ProfileBinding::class, 'workstation_id');
    }
}

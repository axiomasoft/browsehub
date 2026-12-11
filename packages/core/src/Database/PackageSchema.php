<?php

declare(strict_types=1);

namespace BrowseHub\Database;

use BrowseHub\Laravel\TablePrefixResolver;
use Illuminate\Database\Connection;
use Illuminate\Database\Query\Builder;
use InvalidArgumentException;
use Packman\Attributes\Internal;
use Packman\Config\Data\TablePrefix;

/**
 * Physical table registry for `axiomasoft/browsehub-core`.
 *
 * @internal
 */
#[Internal]
final class PackageSchema
{
    /** @var list<string> */
    public const array TABLE_NOUNS = [
        'workstations',
        'profile_bindings',
        'tasks',
        'control_outbox',
    ];

    public static function prefix(?Connection $connection = null): TablePrefix
    {
        return TablePrefixResolver::forConnection($connection);
    }

    public static function table(string $noun, ?Connection $connection = null): string
    {
        if (! in_array($noun, self::TABLE_NOUNS, true)) {
            throw new InvalidArgumentException("Unknown BrowseHub table noun '{$noun}'.");
        }

        return self::prefix($connection)->table($noun);
    }

    public static function query(Connection $db, string $noun): Builder
    {
        return $db->table(self::table($noun, $db));
    }

    /** @return array<string, string> */
    public static function tables(?Connection $connection = null): array
    {
        $prefix = self::prefix($connection);

        return array_combine(
            self::TABLE_NOUNS,
            array_map(static fn (string $noun): string => $prefix->table($noun), self::TABLE_NOUNS),
        );
    }
}

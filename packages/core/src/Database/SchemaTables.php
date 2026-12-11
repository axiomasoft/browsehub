<?php

declare(strict_types=1);

namespace BrowseHub\Database;

use Illuminate\Database\Connection;
use Packman\Attributes\Api;
use Packman\Config\Data\TablePrefix;

/**
 * Public table-name resolver for BrowseHub models, seeders, and host integrations.
 */
#[Api(since: '1.0')]
final class SchemaTables
{
    public static function prefix(?Connection $connection = null): TablePrefix
    {
        return PackageSchema::prefix($connection);
    }

    public static function table(string $noun, ?Connection $connection = null): string
    {
        return PackageSchema::table($noun, $connection);
    }

    /** @return array<string, string> */
    public static function tables(?Connection $connection = null): array
    {
        return PackageSchema::tables($connection);
    }
}

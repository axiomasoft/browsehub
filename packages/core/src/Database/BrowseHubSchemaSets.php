<?php

declare(strict_types=1);

namespace BrowseHub\Database;

use Override;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;
use Packman\Schema\Contracts\Migration\SchemaSetProvider;
use Packman\Schema\Data\Migration\SchemaSet;
use Packman\Schema\Enums\SchemaLifecycle;
use Packman\Schema\Enums\SchemaScope;

/**
 * Declares the central PostgreSQL schema set owned by `axiomasoft/browsehub-core`.
 */
#[Spi(kind: SpiKind::Call, since: '1.0')]
final readonly class BrowseHubSchemaSets implements SchemaSetProvider
{
    public static function migrationsPath(): string
    {
        return dirname(__DIR__, 2).'/database/migrations';
    }

    /** @return list<SchemaSet> */
    #[Override]
    public function sets(): array
    {
        return [
            new SchemaSet(
                package: 'axiomasoft/browsehub-core',
                name: 'browsehub',
                scope: SchemaScope::Central,
                path: self::migrationsPath(),
                version: 1,
                drivers: ['pgsql'],
                lifecycle: SchemaLifecycle::Platform,
            ),
        ];
    }
}

<?php

declare(strict_types=1);

namespace BrowseHub\Database;

use BrowseHub\Configuration\BrowseHubOptions;
use BrowseHub\Laravel\TablePrefixResolver;
use Illuminate\Container\Container;
use Override;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;
use Packman\Config\Data\TablePrefix;
use Packman\Schema\Data\Compiler\TableNames;
use Packman\Schema\Laravel\PackmanMigration;

/**
 * Base migration for BrowseHub schema sets extending {@see PackmanMigration}.
 */
#[Spi(kind: SpiKind::Implement, since: '1.0')]
abstract class BrowseHubMigration extends PackmanMigration
{
    #[Override]
    public function getConnection(): ?string
    {
        $container = Container::getInstance();

        if ($container->bound(TableNames::class)) {
            $schemaConnection = parent::getConnection();

            if ($schemaConnection !== null) {
                return $schemaConnection;
            }
        }

        if ($container->bound(BrowseHubOptions::class)) {
            return $container->make(BrowseHubOptions::class)->connection;
        }

        return null;
    }

    protected function tablePrefix(): TablePrefix
    {
        return TablePrefixResolver::forConnection($this->db());
    }

    protected function tableName(string $noun): string
    {
        return $this->tablePrefix()->table($noun);
    }

    protected function anchorExists(string ...$nouns): bool
    {
        $schema = $this->schema();

        foreach ($nouns as $noun) {
            if ($schema->hasTable($this->tableName($noun))) {
                return true;
            }
        }

        return false;
    }
}

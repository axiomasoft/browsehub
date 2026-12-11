<?php

declare(strict_types=1);

namespace BrowseHub\ProxymaBridge;

use BrowseHub\ProxymaBridge\Contracts\CatalogAuthRunner;
use Closure;
use Override;
use Packman\Attributes\Api;

/**
 * Default reentrant {@see CatalogAuthRunner} delegating to an optional host scope opener.
 */
#[Api(since: '1.0')]
final class ReentrantCatalogAuthRunner implements CatalogAuthRunner
{
    private int $depth = 0;

    /**
     * @param  (Closure(): (Closure(): void))|null  $openScope  Returns a cleanup closure to invoke in finally
     */
    public function __construct(
        private readonly ?Closure $openScope = null,
    ) {}

    /**
     * @template T
     *
     * @param  Closure(): T  $callback
     * @return T
     */
    #[Override]
    public function runWithCatalogReadAccess(Closure $callback): mixed
    {
        if ($this->depth > 0) {
            return $callback();
        }

        $closeScope = null;
        $this->depth++;

        try {
            $closeScope = $this->openScope !== null ? ($this->openScope)() : null;

            return $callback();
        } finally {
            try {
                if ($closeScope !== null) {
                    $closeScope();
                }
            } finally {
                $this->depth--;
            }
        }
    }
}

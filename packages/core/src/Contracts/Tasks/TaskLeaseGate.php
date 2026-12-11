<?php

declare(strict_types=1);

namespace BrowseHub\Contracts\Tasks;

use BrowseHub\Infrastructure\Eloquent\Task;
use Illuminate\Database\Query\Builder;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;

/**
 * Guards task claiming via SQL EXISTS predicates in the candidate CTE and locked post-claim verification.
 */
#[Spi(kind: SpiKind::Implement, since: '1.0')]
interface TaskLeaseGate
{
    /**
     * Append EXISTS / NOT EXISTS predicates referencing `$tasksAlias` (never JOINs).
     */
    public function applyClaimFilter(Builder $query, string $tasksAlias): void;

    /**
     * Secondary verification under `FOR UPDATE OF t` lock before returning the claimed task.
     */
    public function isClaimableLocked(Task $task): bool;
}

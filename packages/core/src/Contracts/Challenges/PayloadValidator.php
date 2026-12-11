<?php

declare(strict_types=1);

namespace BrowseHub\Contracts\Challenges;

use BrowseHub\Domain\Dto\PayloadValidationResult;
use BrowseHub\Infrastructure\Eloquent\Task;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;

/**
 * Validates the leading payload prefix (8 KiB) before quota reservation or artifact commit.
 */
#[Spi(kind: SpiKind::Implement, since: '1.0')]
interface PayloadValidator
{
    public function validate(Task $task, string $prefix, string $detectedMime, bool $allowHtml): PayloadValidationResult;
}

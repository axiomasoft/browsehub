<?php

declare(strict_types=1);

namespace BrowseHub\Contracts\Challenges;

use BrowseHub\Domain\Dto\ChallengeProfile;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;

/**
 * Provides validated {@see ChallengeProfile} definitions synced to workstations on `/config`.
 */
#[Spi(kind: SpiKind::Implement, since: '1.0')]
interface ChallengeProfileProvider
{
    public function find(string $profileKey): ?ChallengeProfile;

    /** @return array<string, ChallengeProfile> */
    public function all(): array;
}

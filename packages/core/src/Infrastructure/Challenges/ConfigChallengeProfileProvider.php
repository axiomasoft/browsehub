<?php

declare(strict_types=1);

namespace BrowseHub\Infrastructure\Challenges;

use BrowseHub\Configuration\ChallengeProfilesOptions;
use BrowseHub\Contracts\Challenges\ChallengeProfileProvider;
use BrowseHub\Domain\Dto\ChallengeProfile;
use Override;
use Packman\Attributes\Api;

/**
 * Serves pre-compiled and validated {@see ChallengeProfile} entries from {@see ChallengeProfilesOptions}.
 */
#[Api(since: '1.0')]
final readonly class ConfigChallengeProfileProvider implements ChallengeProfileProvider
{
    public function __construct(
        private ChallengeProfilesOptions $options,
    ) {}

    #[Override]
    public function find(string $profileKey): ?ChallengeProfile
    {
        return $this->options->profiles[$profileKey] ?? null;
    }

    /** @return array<string, ChallengeProfile> */
    #[Override]
    public function all(): array
    {
        return $this->options->profiles;
    }
}

<?php

declare(strict_types=1);

namespace BrowseHub\Configuration;

use BrowseHub\Domain\Dto\ChallengeProfile;
use BrowseHub\Infrastructure\Challenges\ChallengeProfileValidator;
use InvalidArgumentException;
use Packman\Attributes\Api;
use Packman\Config\Laravel\ConfigurationValidator;

/**
 * Compiled and ReDoS-validated challenge profile catalog.
 */
#[Api(since: '1.0')]
final readonly class ChallengeProfilesOptions
{
    /** @var list<string> */
    public const array DEFAULT_FORBIDDEN_COOKIE_SUFFIXES = [
        'com',
        'net',
        'org',
        'ru',
        'su',
        'rf',
        'gov.ru',
        'co.uk',
        'org.uk',
        'edu.ru',
    ];

    /**
     * @param  array<string, ChallengeProfile>  $profiles
     * @param  list<string>  $forbiddenCookieSuffixes
     */
    public function __construct(
        public array $profiles = [],
        public array $forbiddenCookieSuffixes = self::DEFAULT_FORBIDDEN_COOKIE_SUFFIXES,
    ) {}

    /**
     * @param  array<array-key, mixed>  $config
     * @param  list<string>  $forbiddenCookieSuffixes
     */
    public static function fromArray(
        array $config,
        string $path = 'browsehub.challenge_profiles',
        array $forbiddenCookieSuffixes = self::DEFAULT_FORBIDDEN_COOKIE_SUFFIXES,
    ): self {
        $validator = new ConfigurationValidator;
        $profileValidator = new ChallengeProfileValidator;
        $compiled = [];

        foreach ($config as $profileKey => $rawProfile) {
            if (! is_string($profileKey) || trim($profileKey) === '' || ! is_array($rawProfile)) {
                $validator->add($path, 'must map non-empty profile keys to challenge profile arrays');

                continue;
            }

            try {
                $dto = ChallengeProfile::fromArray($profileKey, $rawProfile);
                $compiled[$profileKey] = $profileValidator->validate($dto, $forbiddenCookieSuffixes);
            } catch (InvalidArgumentException $exception) {
                $validator->add($path.'.'.$profileKey, $exception->getMessage());
            }
        }

        $validator->failIfAny();

        return new self(
            profiles: $compiled,
            forbiddenCookieSuffixes: $forbiddenCookieSuffixes,
        );
    }
}

<?php

declare(strict_types=1);

use BrowseHub\Configuration\ChallengeProfilesOptions;
use BrowseHub\Domain\Dto\ChallengeProfile;
use BrowseHub\Infrastructure\Challenges\ChallengeProfileValidator;
use BrowseHub\Infrastructure\Challenges\ConfigChallengeProfileProvider;
use BrowseHub\Infrastructure\Challenges\DefaultHtmlGuardValidator;
use Packman\Config\Exceptions\InvalidConfiguration;

it('preserves the empty-body retry budget on the worker wire including zero', function (): void {
    $validator = new ChallengeProfileValidator;
    foreach ([[], ['max_empty_body_retries' => 0], ['max_empty_body_retries' => 10]] as $raw) {
        $profile = $validator->validate(ChallengeProfile::fromArray('portal', $raw));
        expect($profile->toArray()['max_empty_body_retries'])->toBe($raw['max_empty_body_retries'] ?? 2);
    }

    foreach ([-1, 11] as $invalid) {
        expect(fn (): ChallengeProfile => $validator->validate(new ChallengeProfile(maxEmptyBodyRetries: $invalid)))
            ->toThrow(InvalidArgumentException::class, 'max_empty_body_retries');
    }
});

it('matches all cross-runtime challenge-vectors.json conformance cases identically to Rust and JS', function (): void {
    $vectorsPath = dirname(__DIR__, 4).'/worker/tests/fixtures/challenge-vectors.json';
    expect(is_file($vectorsPath))->toBeTrue();

    /** @var list<array<string, mixed>> $cases */
    $cases = json_decode((string) file_get_contents($vectorsPath), true, 512, JSON_THROW_ON_ERROR);
    expect($cases)->not->toBeEmpty();

    $validator = new DefaultHtmlGuardValidator(
        new ConfigChallengeProfileProvider(new ChallengeProfilesOptions),
    );

    foreach ($cases as $case) {
        /** @var array<string, mixed> $rawProfile */
        $rawProfile = $case['profile'];
        $profile = ChallengeProfile::fromArray((string) ($rawProfile['profile_key'] ?? 'default'), $rawProfile);
        $prefix = base64_decode((string) $case['prefix_b64'], true);
        expect($prefix)->toBeString();

        /** @var array<string, string> $headers */
        $headers = is_array($case['headers'] ?? null) ? $case['headers'] : [];
        $status = is_int($case['status'] ?? null) ? $case['status'] : null;
        $contentType = is_string($case['content_type'] ?? null) ? $case['content_type'] : null;
        $allowHtml = (bool) $case['allow_html'];
        $cookies = is_string($case['cookies'] ?? null) ? $case['cookies'] : null;

        $result = $validator->classify(
            prefix: (string) $prefix,
            profile: $profile,
            status: $status,
            headers: $headers,
            contentType: $contentType,
            allowHtml: $allowHtml,
            cookies: $cookies,
        );

        expect($result->verdict)->toBe($case['expected_verdict'], 'Mismatch in vector: '.$case['name']);
    }
});

it('rejects ReDoS-unsafe title_regex patterns, unknown markers, and forbidden public cookie suffixes', function (): void {
    $validator = new ChallengeProfileValidator;

    foreach ([
        '^(a)+$',
        '(foo|bar)*',
        '([a-z]+)\1',
        '^(?P<x>a)\k<x>$',
        '^(?=maintenance).*',
        '^(?!ok).*',
        '^(?<=pre)err',
        '^(?<!ok)err',
        '(?i)maintenance',
        'a**',
        str_repeat('a', 129),
    ] as $unsafePattern) {
        expect(fn () => $validator->assertSafeTitleRegex($unsafePattern))
            ->toThrow(InvalidArgumentException::class);
    }

    expect(fn (): ChallengeProfilesOptions => ChallengeProfilesOptions::fromArray([
        'bad_marker' => [
            'schema_version' => 1,
            'challenge_markers' => [['type' => 'future_unknown']],
        ],
    ]))->toThrow(InvalidConfiguration::class);

    expect(fn (): ChallengeProfilesOptions => ChallengeProfilesOptions::fromArray([
        'bad_cookie_domain' => [
            'schema_version' => 1,
            'cookie_sync_domains' => ['gov.ru'],
        ],
    ]))->toThrow(InvalidConfiguration::class);

    $valid = ChallengeProfilesOptions::fromArray([
        'portal' => [
            'schema_version' => 1,
            'cookie_sync_domains' => ['portal.example.test', 'sub.portal.gov.ru'],
            'challenge_markers' => [
                ['type' => 'substring_ci', 'value' => 'VERIFY HUMAN'],
            ],
            'error_page_markers' => [
                ['type' => 'title_regex', 'value' => '^(maintenance|service unavailable)'],
            ],
        ],
    ]);

    expect($valid->profiles['portal']->challengeMarkers[0]->value)->toBe('verify human')
        ->and($valid->profiles['portal']->cookieSyncDomains)->toBe(['portal.example.test', 'sub.portal.gov.ru']);
});

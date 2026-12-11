<?php

declare(strict_types=1);

namespace BrowseHub\Infrastructure\Challenges;

use BrowseHub\Domain\Dto\ChallengeMarker;
use BrowseHub\Domain\Dto\ChallengeProfile;
use InvalidArgumentException;
use Packman\Attributes\Api;

/**
 * Validates ChallengeProfile v1 definitions for ReDoS safety, marker limits, and cookie-sync domain allowlisting.
 */
#[Api(since: '1.0')]
final class ChallengeProfileValidator
{
    public const int MIN_PREFIX_BYTES = 512;

    public const int MAX_PREFIX_BYTES = 65536;

    public const int MAX_MARKERS_PER_LIST = 32;

    public const int MAX_MARKER_VALUE_LEN = 256;

    public const int MAX_TITLE_REGEX_LEN = 128;

    public const int MAX_COOKIE_SYNC_DOMAINS = 16;

    /** @var list<string> */
    public const array ALLOWED_MARKER_TYPES = [
        'substring_ci',
        'title_regex',
        'cookie_required',
        'header_ci',
        'status_in',
    ];

    /**
     * @param  list<string>  $forbiddenCookieSuffixes
     */
    public function validate(ChallengeProfile $profile, array $forbiddenCookieSuffixes = []): ChallengeProfile
    {
        if ($profile->schemaVersion !== 1) {
            throw new InvalidArgumentException("ChallengeProfile '{$profile->profileKey}' must declare schema_version=1.");
        }

        if (preg_match('/^[a-z0-9][a-z0-9_-]{0,63}$/', $profile->profileKey) !== 1) {
            throw new InvalidArgumentException("Invalid ChallengeProfile profile_key '{$profile->profileKey}'.");
        }

        if ($profile->bodyPrefixBytes < self::MIN_PREFIX_BYTES || $profile->bodyPrefixBytes > self::MAX_PREFIX_BYTES) {
            throw new InvalidArgumentException(
                sprintf('ChallengeProfile "%s" body_prefix_bytes must be between %d and %d.', $profile->profileKey, self::MIN_PREFIX_BYTES, self::MAX_PREFIX_BYTES),
            );
        }

        if ($profile->maxEmptyBodyRetries < 0 || $profile->maxEmptyBodyRetries > 10) {
            throw new InvalidArgumentException("ChallengeProfile '{$profile->profileKey}' max_empty_body_retries must be between 0 and 10.");
        }

        $this->validateCookieSyncDomains($profile->profileKey, $profile->cookieSyncDomains, $forbiddenCookieSuffixes);
        $challengeMarkers = $this->validateAndNormalizeMarkers($profile->profileKey, 'challenge_markers', $profile->challengeMarkers);
        $errorPageMarkers = $this->validateAndNormalizeMarkers($profile->profileKey, 'error_page_markers', $profile->errorPageMarkers);

        if ($profile->allowHtmlMarker !== null && mb_strlen($profile->allowHtmlMarker, 'UTF-8') > self::MAX_MARKER_VALUE_LEN) {
            throw new InvalidArgumentException("ChallengeProfile '{$profile->profileKey}' allow_html_marker exceeds 256 characters.");
        }

        return new ChallengeProfile(
            schemaVersion: $profile->schemaVersion,
            profileKey: $profile->profileKey,
            bodyPrefixBytes: $profile->bodyPrefixBytes,
            cookieSyncDomains: $profile->cookieSyncDomains,
            sessionCookiePrefixes: $profile->sessionCookiePrefixes,
            acceptLanguage: $profile->acceptLanguage,
            challengeMarkers: $challengeMarkers,
            errorPageMarkers: $errorPageMarkers,
            allowHtmlMarker: $profile->allowHtmlMarker !== null ? mb_strtolower($profile->allowHtmlMarker, 'UTF-8') : null,
            disallowHtmlWhenBinary: $profile->disallowHtmlWhenBinary,
            maxEmptyBodyRetries: $profile->maxEmptyBodyRetries,
        );
    }

    public function assertSafeTitleRegex(string $pattern): void
    {
        if ($pattern === '' || mb_strlen($pattern, 'UTF-8') > self::MAX_TITLE_REGEX_LEN) {
            throw new InvalidArgumentException('title_regex pattern must be 1..128 characters.');
        }

        if (preg_match('/\\\\[1-9]|\\\\k</', $pattern) === 1) {
            throw new InvalidArgumentException('title_regex backreferences are forbidden.');
        }

        if (preg_match('/\(\?(?:=|!|<=|<!)/', $pattern) === 1) {
            throw new InvalidArgumentException('title_regex lookaround assertions are forbidden.');
        }

        if (preg_match('/\)[*+?{]/', $pattern) === 1) {
            throw new InvalidArgumentException('title_regex quantifiers after groups are forbidden.');
        }

        if (preg_match('/\(\?[imsxU-]+[:)]/', $pattern) === 1) {
            throw new InvalidArgumentException('title_regex inline regex flags are forbidden.');
        }

        if (preg_match('/(?:\*\*|\+\+|\+\*|\*\+|\?\*|\?\+|\}\s*[*+?{])/', $pattern) === 1) {
            throw new InvalidArgumentException('title_regex nested or stacked quantifiers are forbidden.');
        }

        $compiled = self::compileTitleRegex($pattern);
        if ($compiled === null) {
            throw new InvalidArgumentException("Invalid title_regex pattern: {$pattern}");
        }
    }

    public static function compileTitleRegex(string $pattern): ?string
    {
        $regex = '/'.str_replace('/', '\/', $pattern).'/iu';
        $ok = @preg_match($regex, '') !== false;

        return $ok ? $regex : null;
    }

    /**
     * @param  list<string>  $domains
     * @param  list<string>  $forbiddenCookieSuffixes
     */
    private function validateCookieSyncDomains(string $profileKey, array $domains, array $forbiddenCookieSuffixes): void
    {
        if (count($domains) > self::MAX_COOKIE_SYNC_DOMAINS) {
            throw new InvalidArgumentException("ChallengeProfile '{$profileKey}' cookie_sync_domains exceeds 16 items.");
        }

        $forbidden = array_map(static fn (string $s): string => strtolower(trim($s)), $forbiddenCookieSuffixes);

        foreach ($domains as $domain) {
            $normalized = strtolower(trim($domain));
            if (
                $normalized === ''
                || filter_var($normalized, FILTER_VALIDATE_IP) !== false
                || substr_count($normalized, '.') < 1
                || preg_match('/^(?=.{1,253}$)([a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}$/', $normalized) !== 1
            ) {
                throw new InvalidArgumentException("ChallengeProfile '{$profileKey}' has invalid cookie_sync_domain '{$domain}'.");
            }

            if (in_array($normalized, $forbidden, true)) {
                throw new InvalidArgumentException("ChallengeProfile '{$profileKey}' forbids public suffix '{$normalized}' in cookie_sync_domains.");
            }
        }
    }

    /**
     * @param  list<ChallengeMarker>  $markers
     * @return list<ChallengeMarker>
     */
    private function validateAndNormalizeMarkers(string $profileKey, string $field, array $markers): array
    {
        if (count($markers) > self::MAX_MARKERS_PER_LIST) {
            throw new InvalidArgumentException("ChallengeProfile '{$profileKey}' {$field} exceeds 32 markers.");
        }

        $normalized = [];
        foreach ($markers as $marker) {
            if (! in_array($marker->type, self::ALLOWED_MARKER_TYPES, true)) {
                throw new InvalidArgumentException("ChallengeProfile '{$profileKey}' contains unsupported marker type '{$marker->type}'.");
            }

            if ($marker->value !== null && mb_strlen($marker->value, 'UTF-8') > self::MAX_MARKER_VALUE_LEN) {
                throw new InvalidArgumentException("ChallengeProfile '{$profileKey}' marker value exceeds 256 characters.");
            }

            if ($marker->type === 'title_regex') {
                if ($marker->value === null || $marker->value === '') {
                    throw new InvalidArgumentException("ChallengeProfile '{$profileKey}' title_regex marker requires a non-empty value.");
                }
                $this->assertSafeTitleRegex($marker->value);
                $normalized[] = $marker;

                continue;
            }

            if ($marker->type === 'substring_ci') {
                if ($marker->value === null || $marker->value === '') {
                    throw new InvalidArgumentException("ChallengeProfile '{$profileKey}' substring_ci marker requires a non-empty value.");
                }
                $normalized[] = new ChallengeMarker(
                    type: 'substring_ci',
                    value: mb_strtolower($marker->value, 'UTF-8'),
                );

                continue;
            }

            if ($marker->type === 'cookie_required') {
                if ($marker->value === null || trim($marker->value) === '') {
                    throw new InvalidArgumentException("ChallengeProfile '{$profileKey}' cookie_required marker requires a non-empty value.");
                }
                $normalized[] = new ChallengeMarker(
                    type: 'cookie_required',
                    value: strtolower(trim($marker->value)),
                );

                continue;
            }

            if ($marker->type === 'header_ci') {
                if ($marker->name === null || trim($marker->name) === '' || $marker->value === null) {
                    throw new InvalidArgumentException("ChallengeProfile '{$profileKey}' header_ci marker requires name and value.");
                }
                $normalized[] = new ChallengeMarker(
                    type: 'header_ci',
                    value: mb_strtolower($marker->value, 'UTF-8'),
                    name: trim($marker->name),
                );

                continue;
            }

            if ($marker->values === null || $marker->values === []) {
                throw new InvalidArgumentException("ChallengeProfile '{$profileKey}' status_in marker requires non-empty integer values.");
            }
            $normalized[] = $marker;
        }

        return $normalized;
    }
}

<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Dto;

use Packman\Attributes\Api;

/**
 * Declarative challenge/error-page detection profile synced to workers on `/config`.
 */
#[Api(since: '1.0')]
final readonly class ChallengeProfile
{
    /**
     * @param  list<string>  $cookieSyncDomains
     * @param  list<string>  $sessionCookiePrefixes
     * @param  list<ChallengeMarker>  $challengeMarkers
     * @param  list<ChallengeMarker>  $errorPageMarkers
     */
    public function __construct(
        public int $schemaVersion = 1,
        public string $profileKey = 'default',
        public int $bodyPrefixBytes = 8192,
        public array $cookieSyncDomains = [],
        public array $sessionCookiePrefixes = [],
        public ?string $acceptLanguage = null,
        public array $challengeMarkers = [],
        public array $errorPageMarkers = [],
        public ?string $allowHtmlMarker = null,
        public bool $disallowHtmlWhenBinary = true,
        public int $maxEmptyBodyRetries = 2,
    ) {}

    /** @param array<array-key, mixed> $raw */
    public static function fromArray(string $profileKey, array $raw): self
    {
        $challengeMarkers = [];
        if (is_array($raw['challenge_markers'] ?? null)) {
            foreach ($raw['challenge_markers'] as $item) {
                if (is_array($item)) {
                    $challengeMarkers[] = ChallengeMarker::fromArray($item);
                }
            }
        }

        $errorPageMarkers = [];
        if (is_array($raw['error_page_markers'] ?? null)) {
            foreach ($raw['error_page_markers'] as $item) {
                if (is_array($item)) {
                    $errorPageMarkers[] = ChallengeMarker::fromArray($item);
                }
            }
        }

        $cookieSyncDomains = [];
        if (is_array($raw['cookie_sync_domains'] ?? null)) {
            foreach ($raw['cookie_sync_domains'] as $domain) {
                if (is_string($domain)) {
                    $cookieSyncDomains[] = strtolower(trim($domain));
                }
            }
        }

        $sessionPrefixes = [];
        if (is_array($raw['session_cookie_prefixes'] ?? null)) {
            foreach ($raw['session_cookie_prefixes'] as $prefix) {
                if (is_string($prefix) && trim($prefix) !== '') {
                    $sessionPrefixes[] = trim($prefix);
                }
            }
        }

        return new self(
            schemaVersion: is_int($raw['schema_version'] ?? null) ? $raw['schema_version'] : 1,
            profileKey: is_string($raw['profile_key'] ?? null) && $raw['profile_key'] !== '' ? $raw['profile_key'] : $profileKey,
            bodyPrefixBytes: is_int($raw['body_prefix_bytes'] ?? null) ? $raw['body_prefix_bytes'] : 8192,
            cookieSyncDomains: $cookieSyncDomains,
            sessionCookiePrefixes: $sessionPrefixes,
            acceptLanguage: is_string($raw['accept_language'] ?? null) && $raw['accept_language'] !== '' ? $raw['accept_language'] : null,
            challengeMarkers: $challengeMarkers,
            errorPageMarkers: $errorPageMarkers,
            allowHtmlMarker: is_string($raw['allow_html_marker'] ?? null) && trim($raw['allow_html_marker']) !== ''
                ? trim($raw['allow_html_marker'])
                : null,
            disallowHtmlWhenBinary: is_bool($raw['disallow_html_when_binary'] ?? null) ? $raw['disallow_html_when_binary'] : true,
            maxEmptyBodyRetries: is_int($raw['max_empty_body_retries'] ?? null) ? $raw['max_empty_body_retries'] : 2,
        );
    }

    /** @return array<string, mixed> */
    public function toArray(): array
    {
        return [
            'schema_version' => $this->schemaVersion,
            'profile_key' => $this->profileKey,
            'body_prefix_bytes' => $this->bodyPrefixBytes,
            'cookie_sync_domains' => $this->cookieSyncDomains,
            'session_cookie_prefixes' => $this->sessionCookiePrefixes,
            'accept_language' => $this->acceptLanguage,
            'challenge_markers' => array_map(static fn (ChallengeMarker $m): array => $m->toArray(), $this->challengeMarkers),
            'error_page_markers' => array_map(static fn (ChallengeMarker $m): array => $m->toArray(), $this->errorPageMarkers),
            'allow_html_marker' => $this->allowHtmlMarker,
            'disallow_html_when_binary' => $this->disallowHtmlWhenBinary,
            'max_empty_body_retries' => $this->maxEmptyBodyRetries,
        ];
    }
}

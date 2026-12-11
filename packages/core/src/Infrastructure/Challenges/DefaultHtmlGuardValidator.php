<?php

declare(strict_types=1);

namespace BrowseHub\Infrastructure\Challenges;

use BrowseHub\Contracts\Challenges\ChallengeProfileProvider;
use BrowseHub\Contracts\Challenges\PayloadValidator;
use BrowseHub\Domain\Dto\ChallengeMarker;
use BrowseHub\Domain\Dto\ChallengeProfile;
use BrowseHub\Domain\Dto\PayloadValidationResult;
use BrowseHub\Errors\BrowseHubErrorCode;
use BrowseHub\Infrastructure\Eloquent\Task;
use Override;
use Packman\Attributes\Api;

/**
 * Default ChallengeProfile v1 payload classifier conforming identically to Rust `ChallengeDetector` and JS extension.
 */
#[Api(since: '1.0')]
final readonly class DefaultHtmlGuardValidator implements PayloadValidator
{
    private const int MAX_TITLE_LEN = 256;

    public function __construct(
        private ChallengeProfileProvider $profiles,
    ) {}

    #[Override]
    public function validate(Task $task, string $prefix, string $detectedMime, bool $allowHtml): PayloadValidationResult
    {
        $profile = $task->challenge_profile_key !== null && $task->challenge_profile_key !== ''
            ? ($this->profiles->find($task->challenge_profile_key) ?? new ChallengeProfile)
            : new ChallengeProfile;

        return $this->classify(
            prefix: $prefix,
            profile: $profile,
            status: null,
            headers: [],
            contentType: $detectedMime,
            allowHtml: $allowHtml,
            cookies: null,
        );
    }

    /**
     * Classify response prefix against a ChallengeProfile using exact cross-runtime parity rules.
     *
     * @param  array<string, string>  $headers
     */
    public function classify(
        string $prefix,
        ChallengeProfile $profile,
        ?int $status = null,
        array $headers = [],
        ?string $contentType = null,
        bool $allowHtml = false,
        ?string $cookies = null,
    ): PayloadValidationResult {
        if ($prefix === '') {
            return PayloadValidationResult::rejected(
                BrowseHubErrorCode::UpstreamEmptyBody->wireCode(),
                'Upstream returned an empty response body.',
                'empty_body',
            );
        }

        $prefixLimit = max(ChallengeProfileValidator::MIN_PREFIX_BYTES, min(ChallengeProfileValidator::MAX_PREFIX_BYTES, $profile->bodyPrefixBytes));
        $slice = substr($prefix, 0, $prefixLimit);
        $utf8Text = mb_convert_encoding($slice, 'UTF-8', 'UTF-8');
        $lower = mb_strtolower($utf8Text, 'UTF-8');
        $title = $this->extractTitleTruncated($utf8Text, $lower);

        foreach ($profile->challengeMarkers as $marker) {
            if ($this->markerMatches($marker, $lower, $title, $status, $headers, $cookies)) {
                return PayloadValidationResult::rejected(
                    BrowseHubErrorCode::ChallengeBlocked->wireCode(),
                    'Target response matched a challenge marker.',
                    'challenge_required',
                );
            }
        }

        $allowHtmlMarkerMatched = $profile->allowHtmlMarker !== null
            && trim($profile->allowHtmlMarker) !== ''
            && str_contains($lower, mb_strtolower(trim($profile->allowHtmlMarker), 'UTF-8'));

        if (! $allowHtmlMarkerMatched) {
            foreach ($profile->errorPageMarkers as $marker) {
                if ($this->markerMatches($marker, $lower, $title, $status, $headers, $cookies)) {
                    return PayloadValidationResult::rejected(
                        BrowseHubErrorCode::UpstreamErrorPage->wireCode(),
                        'Target response matched an upstream error page marker.',
                        'upstream_error_page',
                    );
                }
            }
        }

        if (! $allowHtml && $profile->disallowHtmlWhenBinary && $this->isHtmlPayload($slice, $contentType)) {
            return PayloadValidationResult::rejected(
                BrowseHubErrorCode::ChallengeOrHtmlPayload->wireCode(),
                'HTML payload rejected for non-HTML task.',
                'unexpected_html',
            );
        }

        return PayloadValidationResult::ok();
    }

    public function isHtmlPayload(string $prefix, ?string $contentType): bool
    {
        if ($contentType !== null) {
            $lowerCt = strtolower(trim($contentType));
            if (str_starts_with($lowerCt, 'text/html') || str_starts_with($lowerCt, 'application/xhtml+xml')) {
                return true;
            }
        }

        $withoutBom = str_starts_with($prefix, "\xEF\xBB\xBF") ? substr($prefix, 3) : $prefix;
        $trimmed = ltrim($withoutBom, " \t\r\n\x0C");
        $headLower = strtolower(substr($trimmed, 0, 32));

        if (str_starts_with($headLower, '<!doctype')) {
            $afterDoctype = ltrim(substr($headLower, 9), " \t\r\n");
            if (str_starts_with($afterDoctype, 'html')) {
                $next = substr($afterDoctype, 4, 1);
                if ($next === '' || preg_match('/^[a-z0-9_]$/', $next) !== 1) {
                    return true;
                }
            }
        }

        if (str_starts_with($headLower, '<html')) {
            $next = substr($headLower, 5, 1);
            if ($next === '' || preg_match('/^[a-z0-9_]$/', $next) !== 1) {
                return true;
            }
        }

        return false;
    }

    /**
     * @param  array<string, string>  $headers
     */
    private function markerMatches(
        ChallengeMarker $marker,
        string $lowerBody,
        ?string $title,
        ?int $status,
        array $headers,
        ?string $cookies,
    ): bool {
        return match ($marker->type) {
            'substring_ci' => $marker->value !== null && $marker->value !== ''
                && str_contains($lowerBody, mb_strtolower($marker->value, 'UTF-8')),
            'title_regex' => $this->matchesTitleRegex($marker->value, $title),
            'cookie_required' => $this->matchesCookieRequired($marker->value, $cookies),
            'header_ci' => $this->matchesHeaderCi($marker->name, $marker->value, $headers),
            'status_in' => $status !== null && is_array($marker->values) && in_array($status, $marker->values, true),
            default => false,
        };
    }

    private function matchesTitleRegex(?string $pattern, ?string $title): bool
    {
        if ($pattern === null || $pattern === '' || $title === null) {
            return false;
        }

        $compiled = ChallengeProfileValidator::compileTitleRegex($pattern);
        if ($compiled === null) {
            return false;
        }

        return preg_match($compiled, $title) === 1;
    }

    private function matchesCookieRequired(?string $prefix, ?string $cookies): bool
    {
        if ($prefix === null || trim($prefix) === '' || $cookies === null) {
            return false;
        }

        $prefixLower = strtolower(trim($prefix));
        foreach (explode(';', $cookies) as $part) {
            $trimmedPart = trim($part);
            if ($trimmedPart === '' || ! str_contains($trimmedPart, '=')) {
                continue;
            }
            [$name, $val] = explode('=', $trimmedPart, 2);
            if (str_starts_with(strtolower(trim($name)), $prefixLower) && trim($val) !== '') {
                return false;
            }
        }

        return true;
    }

    /**
     * @param  array<string, string>  $headers
     */
    private function matchesHeaderCi(?string $name, ?string $value, array $headers): bool
    {
        if ($name === null || trim($name) === '' || $value === null) {
            return false;
        }

        $needleName = strtolower(trim($name));
        $needleVal = mb_strtolower($value, 'UTF-8');

        foreach ($headers as $k => $v) {
            if (strtolower($k) === $needleName && str_contains(mb_strtolower($v, 'UTF-8'), $needleVal)) {
                return true;
            }
        }

        return false;
    }

    private function extractTitleTruncated(string $original, string $lower): ?string
    {
        $startTag = strpos($lower, '<title');
        if ($startTag === false) {
            return null;
        }

        $gtPos = strpos($lower, '>', $startTag);
        if ($gtPos === false) {
            return null;
        }

        $contentStart = $gtPos + 1;
        $closePos = strpos($lower, '</title>', $contentStart);
        if ($closePos === false) {
            return null;
        }

        $rawTitle = strlen($original) === strlen($lower)
            ? substr($original, $contentStart, $closePos - $contentStart)
            : substr($lower, $contentStart, $closePos - $contentStart);

        $trimmed = trim($rawTitle);
        if ($trimmed === '') {
            return null;
        }

        return mb_substr($trimmed, 0, self::MAX_TITLE_LEN, 'UTF-8');
    }
}

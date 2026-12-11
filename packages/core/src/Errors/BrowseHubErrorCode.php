<?php

declare(strict_types=1);

namespace BrowseHub\Errors;

use Override;
use Packman\Attributes\Api;
use Packman\Errors\Contracts\ErrorCode;
use Packman\Errors\Enums\ErrorCategory;

/**
 * Stable closed list of neutral BrowseHub v1 error codes.
 */
#[Api(since: '1.0')]
enum BrowseHubErrorCode: string implements ErrorCode
{
    case ChallengeBlocked = 'browsehub.challenge_blocked';
    case ChallengeOrHtmlPayload = 'browsehub.challenge_or_html_payload';
    case UpstreamErrorPage = 'browsehub.upstream_error_page';
    case UpstreamEmptyBody = 'browsehub.upstream_empty_body';
    case LeaseSuperseded = 'browsehub.lease_superseded';
    case UploadInProgress = 'browsehub.upload_in_progress';
    case PayloadTooLarge = 'browsehub.payload_too_large';
    case Sha256Mismatch = 'browsehub.sha256_mismatch';
    case WorkstationDisabled = 'browsehub.workstation_disabled';
    case ProtocolUnsupported = 'browsehub.protocol_unsupported';
    case SecretUnavailable = 'browsehub.secret_unavailable';
    case SecretMissing = 'browsehub.secret_missing';

    #[Override]
    public function value(): string
    {
        return $this->value;
    }

    public function wireCode(): string
    {
        return substr($this->value, strlen('browsehub.'));
    }

    public function category(): ErrorCategory
    {
        return match ($this) {
            self::WorkstationDisabled => ErrorCategory::Authorization,
            self::ChallengeBlocked,
            self::ChallengeOrHtmlPayload,
            self::UpstreamErrorPage,
            self::UpstreamEmptyBody,
            self::PayloadTooLarge,
            self::Sha256Mismatch,
            self::ProtocolUnsupported => ErrorCategory::Validation,
            self::LeaseSuperseded,
            self::UploadInProgress => ErrorCategory::Conflict,
            self::SecretUnavailable,
            self::SecretMissing => ErrorCategory::Unavailable,
        };
    }

    public function defaultStatus(): int
    {
        return match ($this) {
            self::ChallengeBlocked,
            self::ChallengeOrHtmlPayload,
            self::UpstreamErrorPage,
            self::UpstreamEmptyBody,
            self::Sha256Mismatch => 422,
            self::LeaseSuperseded,
            self::UploadInProgress => 409,
            self::PayloadTooLarge => 413,
            self::WorkstationDisabled => 403,
            self::ProtocolUnsupported => 426,
            self::SecretUnavailable,
            self::SecretMissing => 503,
        };
    }

    public function title(): string
    {
        return match ($this) {
            self::ChallengeBlocked => 'Target blocked by challenge gate',
            self::ChallengeOrHtmlPayload => 'Unexpected HTML or challenge payload rejected',
            self::UpstreamErrorPage => 'Upstream error page rejected',
            self::UpstreamEmptyBody => 'Upstream returned empty response body',
            self::LeaseSuperseded => 'Task lease superseded or inactive',
            self::UploadInProgress => 'Another task upload is already in progress',
            self::PayloadTooLarge => 'Payload exceeds task max_bytes limit',
            self::Sha256Mismatch => 'Uploaded payload SHA-256 mismatch',
            self::WorkstationDisabled => 'Workstation is disabled',
            self::ProtocolUnsupported => 'Unsupported BrowseHub protocol version',
            self::SecretUnavailable => 'Proxy credential secret store unavailable',
            self::SecretMissing => 'Proxy credential secret missing',
        };
    }

    public function isRetryable(): bool
    {
        return match ($this) {
            self::ChallengeBlocked,
            self::UpstreamErrorPage,
            self::UpstreamEmptyBody,
            self::UploadInProgress,
            self::SecretUnavailable => true,
            default => false,
        };
    }

    /** @return list<string> */
    public function detailKeys(): array
    {
        return match ($this) {
            self::ProtocolUnsupported => ['protocol'],
            self::PayloadTooLarge => ['max_bytes'],
            default => [],
        };
    }
}

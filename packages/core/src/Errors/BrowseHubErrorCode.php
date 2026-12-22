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
    case InvalidLeaseAttempt = 'browsehub.invalid_lease_attempt';
    case InvalidContentType = 'browsehub.invalid_content_type';
    case InvalidSha256Header = 'browsehub.invalid_sha256_header';
    case InvalidTransferMode = 'browsehub.invalid_transfer_mode';
    case InvalidProfileName = 'browsehub.invalid_profile_name';
    case LengthRequired = 'browsehub.length_required';
    case InvalidContentLength = 'browsehub.invalid_content_length';
    case InvalidFilenameHeader = 'browsehub.invalid_filename_header';
    case StreamUnavailable = 'browsehub.stream_unavailable';
    case MultipartDisabled = 'browsehub.multipart_disabled';
    case InvalidPartCount = 'browsehub.invalid_part_count';
    case MultipartConflict = 'browsehub.multipart_conflict';
    case MultipartNotFound = 'browsehub.multipart_not_found';
    case MultipartIncomplete = 'browsehub.multipart_incomplete';

    #[Override]
    public function value(): string
    {
        return $this->value;
    }

    public function wireCode(): string
    {
        return substr($this->value, strlen('browsehub.'));
    }

    public static function fromWireCode(string $wireCode): ?self
    {
        return self::tryFrom('browsehub.'.$wireCode);
    }

    public function category(): ErrorCategory
    {
        return match ($this) {
            self::WorkstationDisabled => ErrorCategory::Authorization,
            self::MultipartDisabled,
            self::MultipartNotFound => ErrorCategory::NotFound,
            self::ChallengeBlocked,
            self::ChallengeOrHtmlPayload,
            self::UpstreamErrorPage,
            self::UpstreamEmptyBody,
            self::PayloadTooLarge,
            self::Sha256Mismatch,
            self::ProtocolUnsupported,
            self::InvalidLeaseAttempt,
            self::InvalidContentType,
            self::InvalidSha256Header,
            self::InvalidTransferMode,
            self::InvalidProfileName,
            self::LengthRequired,
            self::InvalidContentLength,
            self::InvalidFilenameHeader,
            self::StreamUnavailable,
            self::InvalidPartCount,
            self::MultipartIncomplete => ErrorCategory::Validation,
            self::LeaseSuperseded,
            self::UploadInProgress,
            self::MultipartConflict => ErrorCategory::Conflict,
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
            self::Sha256Mismatch,
            self::InvalidLeaseAttempt,
            self::InvalidContentType,
            self::InvalidSha256Header,
            self::InvalidTransferMode,
            self::InvalidProfileName,
            self::InvalidContentLength,
            self::InvalidFilenameHeader,
            self::StreamUnavailable,
            self::InvalidPartCount,
            self::MultipartIncomplete => 422,
            self::LeaseSuperseded,
            self::UploadInProgress,
            self::MultipartConflict => 409,
            self::LengthRequired => 411,
            self::PayloadTooLarge => 413,
            self::WorkstationDisabled => 403,
            self::MultipartDisabled,
            self::MultipartNotFound => 404,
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
            self::InvalidLeaseAttempt => 'Valid positive X-BrowseHub-Lease-Attempt header is required',
            self::InvalidContentType => 'Content-Type must be application/octet-stream',
            self::InvalidSha256Header => 'Valid lowercase X-Content-SHA256 header is required',
            self::InvalidTransferMode => 'Invalid X-Transfer-Mode header',
            self::InvalidProfileName => 'Valid X-Profile-Name header is required',
            self::LengthRequired => 'Content-Length header is required',
            self::InvalidContentLength => 'Invalid Content-Length header',
            self::InvalidFilenameHeader => 'Invalid X-Filename-Base64 header',
            self::StreamUnavailable => 'Request input stream unavailable',
            self::MultipartDisabled => 'Direct multipart uploads are disabled',
            self::InvalidPartCount => 'Unexpected multipart part count',
            self::MultipartConflict => 'Multipart session parameters changed',
            self::MultipartNotFound => 'Multipart session not found',
            self::MultipartIncomplete => 'Multipart upload is incomplete',
        };
    }

    public function isRetryable(): bool
    {
        return match ($this) {
            self::ChallengeBlocked,
            self::UpstreamErrorPage,
            self::UpstreamEmptyBody,
            self::UploadInProgress,
            self::StreamUnavailable,
            self::MultipartNotFound,
            self::MultipartIncomplete,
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

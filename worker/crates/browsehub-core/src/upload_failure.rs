//! Unified classification of task upload and staging failures.

use crate::challenge::Verdict;
use serde_json::Value;

pub const MAX_ERROR_BODY_BYTES: usize = 4096;

/// Structured error extracted from a BrowseHub HTTP API response body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiErrorResponse {
    pub status: Option<u16>,
    pub code: Option<String>,
    pub detail: String,
}

impl ApiErrorResponse {
    pub fn transport(detail: impl Into<String>) -> Self {
        Self {
            status: None,
            code: None,
            detail: redact_and_sanitize(&detail.into()),
        }
    }

    pub fn synthetic(status: Option<u16>, code: Option<&str>, detail: impl Into<String>) -> Self {
        Self {
            status,
            code: code.filter(|c| is_valid_wire_code(c)).map(str::to_string),
            detail: redact_and_sanitize(&detail.into()),
        }
    }

    pub fn from_http_parts(status: u16, body: &[u8]) -> Self {
        let bounded = &body[..body.len().min(MAX_ERROR_BODY_BYTES)];
        let text = String::from_utf8_lossy(bounded);
        if let Ok(val) = serde_json::from_str::<Value>(&text) {
            let code = val["code"]
                .as_str()
                .map(str::trim)
                .filter(|c| is_valid_wire_code(c))
                .map(str::to_string);
            let raw_detail = val["message"]
                .as_str()
                .or_else(|| val["error"].as_str())
                .or(code.as_deref())
                .unwrap_or("");
            let detail = redact_and_sanitize(raw_detail);
            return Self {
                status: Some(status),
                code,
                detail,
            };
        }
        Self {
            status: Some(status),
            code: None,
            detail: redact_and_sanitize(&text),
        }
    }

    pub fn from_legacy_tuple(status: Option<u16>, hint: String) -> Self {
        if let Some(code) = is_valid_wire_code(&hint).then_some(hint.as_str())
            && is_known_standard_code(code)
        {
            return Self {
                status,
                code: Some(code.to_string()),
                detail: hint,
            };
        }
        Self {
            status,
            code: None,
            detail: redact_and_sanitize(&hint),
        }
    }

    pub fn classify(&self) -> UploadFailure {
        UploadFailure::classify_response(self.status, self.code.as_deref(), &self.detail)
    }

    /// Format a compact diagnostic message without leaking secrets.
    pub fn display_hint(&self) -> String {
        if !self.detail.is_empty() {
            self.detail.clone()
        } else if let Some(code) = self.code.as_deref() {
            code.to_string()
        } else {
            String::new()
        }
    }
}

pub fn is_valid_wire_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 64
        && code.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        })
}

pub fn is_known_standard_code(code: &str) -> bool {
    matches!(
        code,
        "challenge_blocked"
            | "challenge_or_html_payload"
            | "upstream_error_page"
            | "upstream_empty_body"
            | "lease_superseded"
            | "upload_in_progress"
            | "payload_too_large"
            | "sha256_mismatch"
            | "workstation_disabled"
            | "protocol_unsupported"
            | "secret_unavailable"
            | "secret_missing"
            | "invalid_lease_attempt"
            | "invalid_content_type"
            | "invalid_sha256_header"
            | "invalid_transfer_mode"
            | "invalid_profile_name"
            | "length_required"
            | "invalid_content_length"
            | "invalid_filename_header"
            | "stream_unavailable"
            | "multipart_disabled"
            | "invalid_part_count"
            | "multipart_conflict"
            | "multipart_not_found"
            | "multipart_incomplete"
    )
}

pub fn redact_and_sanitize(raw: &str) -> String {
    let mut redacting = raw.replace(
        ['\\', '/'],
        if raw.contains("Authorization:") || raw.contains("Bearer ") {
            " "
        } else {
            "/"
        },
    );
    for needle in ["Bearer ", "Authorization:", "Basic ", "token=", "password="] {
        if let Some(pos) = redacting.find(needle) {
            redacting.truncate(pos);
            redacting.push_str("[redacted]");
            break;
        }
    }
    let mut out = String::with_capacity(redacting.len().min(223));
    for ch in redacting.chars() {
        if out.len() >= 220 {
            out.push_str("...");
            break;
        }
        if ch.is_control() {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out.trim().to_string()
}

/// High-level worker control action prescribed for an API response or upload failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerAction {
    /// Lease was superseded or lost: stop all actions for this attempt without calling `/fail`.
    StopAttempt,
    /// Another request holds the task upload lock: yield without parallel retry or `/fail`.
    YieldActiveUpload,
    /// Client sent an invalid request or unsupported protocol: abort without calling `/fail`.
    AbortProtocolError,
    /// Report a retryable failure so the server may requeue within attempt bounds.
    RequeueTask,
    /// Report a permanent failure (or terminal rejection) for this task/attempt.
    FailPermanent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadFailure {
    /// Lease lost or superseded (401/409 lease_superseded): do not report a task failure.
    LeaseLost,
    /// Another upload already owns the task (409 upload_in_progress): do not retry in parallel or report `/fail`.
    UploadInProgress,
    /// Multipart session parameters conflicted (409 multipart_conflict): do not mutate session or retry.
    MultipartConflict,
    /// Multipart session no longer exists (404 multipart_not_found): retryable task failure.
    MultipartNotFound,
    /// Multipart upload parts are incomplete (422 multipart_incomplete): retryable task failure.
    MultipartIncomplete,
    /// Invalid request or unsupported protocol version: abort without calling `/fail`.
    InvalidRequest,
    /// Server rejected lease or task state (403/404): terminal for this attempt.
    LeaseRejected,
    /// Payload exceeds task ceiling (413): permanent failure.
    TooLarge,
    /// Upstream returned an antibot challenge page.
    ChallengeBlocked,
    /// Upstream returned an error/maintenance HTML page.
    UpstreamErrorPage,
    /// Upstream returned an unexpected HTML document when binary was expected.
    UnexpectedHtml,
    /// Upstream returned an empty body.
    EmptyBody,
    /// Network, 5xx, stream interruption, or checksum mismatch: retryable.
    Transient,
}

impl UploadFailure {
    pub fn from_verdict(verdict: Verdict) -> Option<Self> {
        match verdict {
            Verdict::Ok => None,
            Verdict::EmptyBody => Some(Self::EmptyBody),
            Verdict::ChallengeRequired => Some(Self::ChallengeBlocked),
            Verdict::UpstreamErrorPage => Some(Self::UpstreamErrorPage),
            Verdict::UnexpectedHtml => Some(Self::UnexpectedHtml),
        }
    }

    /// Classify an API response using the structured `code` when present,
    /// never inspecting localized message text when a code is provided.
    pub fn classify_response(status: Option<u16>, code: Option<&str>, fallback_hint: &str) -> Self {
        if let Some(raw_code) = code {
            let normalized = raw_code.trim().to_ascii_lowercase();
            return match normalized.as_str() {
                "lease_superseded" => Self::LeaseLost,
                "upload_in_progress" => Self::UploadInProgress,
                "multipart_conflict" => Self::MultipartConflict,
                "multipart_not_found" => Self::MultipartNotFound,
                "multipart_incomplete" => Self::MultipartIncomplete,
                "payload_too_large" => Self::TooLarge,
                "challenge_blocked" => Self::ChallengeBlocked,
                "upstream_error_page" => Self::UpstreamErrorPage,
                "upstream_empty_body" => Self::EmptyBody,
                "challenge_or_html_payload" => Self::UnexpectedHtml,
                "sha256_mismatch" | "stream_unavailable" | "secret_unavailable" => Self::Transient,
                "workstation_disabled" => Self::LeaseRejected,
                "invalid_lease_attempt"
                | "invalid_content_type"
                | "invalid_sha256_header"
                | "invalid_transfer_mode"
                | "invalid_profile_name"
                | "length_required"
                | "invalid_content_length"
                | "invalid_filename_header"
                | "invalid_part_count"
                | "protocol_unsupported"
                | "multipart_disabled"
                | "secret_missing" => Self::InvalidRequest,
                // Unknown or extensible validator code: fall back by HTTP status only.
                _ => Self::classify_status_only(status),
            };
        }

        // Legacy server without structured `code` or non-JSON gateway response.
        let hint = fallback_hint.to_ascii_lowercase();
        match status {
            Some(422) if hint.contains("challenge_blocked") => Self::ChallengeBlocked,
            Some(422) if hint.contains("upstream_error_page") => Self::UpstreamErrorPage,
            Some(422) if hint.contains("upstream_empty_body") => Self::EmptyBody,
            Some(422)
                if hint.contains("challenge_or_html_payload")
                    || hint.contains("antibot")
                    || hint.contains("html") =>
            {
                Self::UnexpectedHtml
            }
            _ => Self::classify_status_only(status),
        }
    }

    fn classify_status_only(status: Option<u16>) -> Self {
        match status {
            Some(401 | 409) => Self::LeaseLost,
            Some(403 | 404) => Self::LeaseRejected,
            Some(411 | 426) => Self::InvalidRequest,
            Some(413) => Self::TooLarge,
            _ => Self::Transient,
        }
    }

    pub fn classify(status: Option<u16>, hint: &str) -> Self {
        let trimmed = hint.trim();
        let code =
            (is_valid_wire_code(trimmed) && is_known_standard_code(trimmed)).then_some(trimmed);
        Self::classify_response(status, code, hint)
    }

    pub const fn worker_action(self) -> WorkerAction {
        match self {
            Self::LeaseLost => WorkerAction::StopAttempt,
            Self::UploadInProgress => WorkerAction::YieldActiveUpload,
            Self::InvalidRequest => WorkerAction::AbortProtocolError,
            Self::LeaseRejected | Self::TooLarge | Self::MultipartConflict => {
                WorkerAction::FailPermanent
            }
            Self::MultipartNotFound
            | Self::MultipartIncomplete
            | Self::ChallengeBlocked
            | Self::UpstreamErrorPage
            | Self::UnexpectedHtml
            | Self::EmptyBody
            | Self::Transient => WorkerAction::RequeueTask,
        }
    }

    /// `None` means the worker must not call `/fail` on the server.
    pub const fn error_code(self) -> Option<&'static str> {
        match self {
            Self::LeaseLost | Self::UploadInProgress | Self::InvalidRequest => None,
            Self::LeaseRejected => Some("lease_superseded"),
            Self::MultipartConflict => Some("multipart_conflict"),
            Self::MultipartNotFound => Some("multipart_not_found"),
            Self::MultipartIncomplete => Some("multipart_incomplete"),
            Self::TooLarge => Some("payload_too_large"),
            Self::ChallengeBlocked => Some("challenge_blocked"),
            Self::UpstreamErrorPage => Some("upstream_error_page"),
            Self::UnexpectedHtml => Some("challenge_or_html_payload"),
            Self::EmptyBody => Some("upstream_empty_body"),
            Self::Transient => Some("source_unavailable"),
        }
    }

    pub const fn retryable(self) -> bool {
        matches!(
            self,
            Self::MultipartNotFound
                | Self::MultipartIncomplete
                | Self::ChallengeBlocked
                | Self::UpstreamErrorPage
                | Self::UnexpectedHtml
                | Self::EmptyBody
                | Self::Transient
        )
    }
}

#[cfg(test)]
mod tests {
    use super::UploadFailure::{self, *};
    use super::{ApiErrorResponse, WorkerAction};
    use crate::challenge::Verdict;
    use serde::Deserialize;
    use std::path::Path;

    #[derive(Deserialize)]
    struct ApiErrorFixture {
        standard_codes: Vec<StandardCodeEntry>,
        vectors: Vec<ApiErrorVector>,
    }

    #[derive(Deserialize)]
    struct StandardCodeEntry {
        code: String,
        status: u16,
        worker_action: String,
        upload_failure: String,
    }

    #[derive(Deserialize)]
    struct ApiErrorVector {
        name: String,
        status: u16,
        body: String,
        expected_code: Option<String>,
        expected_failure: String,
        expected_action: String,
        expected_report_code: Option<String>,
        expected_report_retryable: bool,
        #[serde(default)]
        forbidden_detail_substrings: Vec<String>,
    }

    fn parse_failure(name: &str) -> UploadFailure {
        match name {
            "lease_lost" => LeaseLost,
            "upload_in_progress" => UploadInProgress,
            "multipart_conflict" => MultipartConflict,
            "multipart_not_found" => MultipartNotFound,
            "multipart_incomplete" => MultipartIncomplete,
            "invalid_request" => InvalidRequest,
            "lease_rejected" => LeaseRejected,
            "too_large" => TooLarge,
            "challenge_blocked" => ChallengeBlocked,
            "upstream_error_page" => UpstreamErrorPage,
            "unexpected_html" => UnexpectedHtml,
            "empty_body" => EmptyBody,
            "transient" => Transient,
            other => panic!("unknown expected_failure '{other}'"),
        }
    }

    fn parse_action(name: &str) -> WorkerAction {
        match name {
            "stop_attempt" => WorkerAction::StopAttempt,
            "yield_active_upload" => WorkerAction::YieldActiveUpload,
            "abort_protocol_error" => WorkerAction::AbortProtocolError,
            "requeue_task" => WorkerAction::RequeueTask,
            "fail_permanent" => WorkerAction::FailPermanent,
            other => panic!("unknown expected_action '{other}'"),
        }
    }

    #[test]
    fn shared_api_error_vectors_match_structured_classification() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/api-error-vectors.json");
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let fixture: ApiErrorFixture = serde_json::from_str(&raw).unwrap();

        for entry in &fixture.standard_codes {
            let failure = UploadFailure::classify_response(
                Some(entry.status),
                Some(&entry.code),
                "unrelated localized message mentioning html antibot lease_superseded",
            );
            assert_eq!(
                failure,
                parse_failure(&entry.upload_failure),
                "standard code '{}'",
                entry.code
            );
            assert_eq!(
                failure.worker_action(),
                parse_action(&entry.worker_action),
                "standard action '{}'",
                entry.code
            );
        }

        for vec in fixture.vectors {
            let parsed = ApiErrorResponse::from_http_parts(vec.status, vec.body.as_bytes());
            assert_eq!(parsed.code, vec.expected_code, "vector '{}' code", vec.name);
            let failure = parsed.classify();
            assert_eq!(
                failure,
                parse_failure(&vec.expected_failure),
                "vector '{}' failure",
                vec.name
            );
            assert_eq!(
                failure.worker_action(),
                parse_action(&vec.expected_action),
                "vector '{}' action",
                vec.name
            );
            assert_eq!(
                failure.error_code(),
                vec.expected_report_code.as_deref(),
                "vector '{}' report code",
                vec.name
            );
            assert_eq!(
                failure.retryable(),
                vec.expected_report_retryable,
                "vector '{}' retryable",
                vec.name
            );
            for forbidden in vec.forbidden_detail_substrings {
                assert!(
                    !parsed.detail.contains(&forbidden),
                    "vector '{}' leaked secret substring '{forbidden}' in '{}'",
                    vec.name,
                    parsed.detail
                );
            }
        }
    }

    #[test]
    fn classifies_server_and_transport_outcomes() {
        let cases: [(Option<u16>, &str, UploadFailure); 15] = [
            (Some(401), "", LeaseLost),
            (Some(409), "lease_superseded", LeaseLost),
            (Some(409), "upload_in_progress", UploadInProgress),
            (Some(409), "multipart_conflict", MultipartConflict),
            (Some(404), "multipart_not_found", MultipartNotFound),
            (Some(422), "multipart_incomplete", MultipartIncomplete),
            (Some(422), "invalid_lease_attempt", InvalidRequest),
            (Some(403), "", LeaseRejected),
            (Some(404), "Task not found.", LeaseRejected),
            (Some(413), "payload_too_large", TooLarge),
            (Some(422), "challenge_blocked", ChallengeBlocked),
            (Some(422), "upstream_error_page", UpstreamErrorPage),
            (Some(422), "challenge_or_html_payload", UnexpectedHtml),
            (Some(422), "upstream_empty_body", EmptyBody),
            (Some(503), "Temporary spool unavailable.", Transient),
        ];
        for (status, hint, expected) in cases {
            assert_eq!(
                UploadFailure::classify(status, hint),
                expected,
                "{status:?} {hint}"
            );
        }
    }

    #[test]
    fn maps_verdicts_and_retry_flags() {
        assert_eq!(UploadFailure::from_verdict(Verdict::Ok), None);
        assert_eq!(
            UploadFailure::from_verdict(Verdict::ChallengeRequired),
            Some(ChallengeBlocked)
        );
        assert_eq!(ChallengeBlocked.error_code(), Some("challenge_blocked"));
        assert!(!TooLarge.retryable());
        assert!(!LeaseRejected.retryable());
        assert!(!UploadInProgress.retryable());
        assert!(!MultipartConflict.retryable());
        assert!(!InvalidRequest.retryable());
        assert!(ChallengeBlocked.retryable());
        assert!(MultipartNotFound.retryable());
        assert!(MultipartIncomplete.retryable());
        assert!(Transient.retryable());
        assert_eq!(LeaseLost.error_code(), None);
        assert_eq!(UploadInProgress.error_code(), None);
        assert_eq!(InvalidRequest.error_code(), None);
        assert_eq!(MultipartConflict.error_code(), Some("multipart_conflict"));
        assert_eq!(TooLarge.error_code(), Some("payload_too_large"));
    }
}

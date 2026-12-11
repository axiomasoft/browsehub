//! Unified classification of task upload and staging failures.

use crate::challenge::Verdict;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadFailure {
    /// Lease lost or superseded (401/409): do not report a task failure.
    LeaseLost,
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

    pub fn classify(status: Option<u16>, hint: &str) -> Self {
        let hint = hint.to_ascii_lowercase();
        match status {
            Some(401 | 409) => Self::LeaseLost,
            Some(403 | 404) => Self::LeaseRejected,
            Some(413) => Self::TooLarge,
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
            _ => Self::Transient,
        }
    }

    /// `None` means the worker must not call `/fail` on the server.
    pub const fn error_code(self) -> Option<&'static str> {
        match self {
            Self::LeaseLost => None,
            Self::LeaseRejected => Some("lease_superseded"),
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
            Self::ChallengeBlocked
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
    use crate::challenge::Verdict;

    #[test]
    fn classifies_server_and_transport_outcomes() {
        let cases: [(Option<u16>, &str, UploadFailure); 11] = [
            (Some(401), "", LeaseLost),
            (Some(409), "lease_superseded", LeaseLost),
            (Some(403), "", LeaseRejected),
            (Some(404), "Task not found.", LeaseRejected),
            (Some(413), "payload_too_large", TooLarge),
            (Some(422), "challenge_blocked", ChallengeBlocked),
            (Some(422), "upstream_error_page", UpstreamErrorPage),
            (Some(422), "challenge_or_html_payload", UnexpectedHtml),
            (Some(422), "upstream_empty_body", EmptyBody),
            (Some(422), "sha256_mismatch", Transient),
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
        assert!(ChallengeBlocked.retryable());
        assert!(Transient.retryable());
        assert_eq!(LeaseLost.error_code(), None);
        assert_eq!(TooLarge.error_code(), Some("payload_too_large"));
    }
}

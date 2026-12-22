#[cfg(feature = "cdp")]
pub mod cdp_pipe;
pub mod chips;
#[cfg(feature = "cdp")]
pub mod chromium_cdp;
#[cfg(feature = "yandex-mv3")]
pub mod yandex_mv3;

use crate::env;
use crate::protocol::ChallengeProfile;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use self::chips::ChipsCookieJar;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Supported browser execution drivers behind the unified `BrowserDriver` trait.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverKind {
    #[default]
    YandexMv3,
    ChromiumCdp,
}

impl DriverKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::YandexMv3 => "yandex_mv3",
            Self::ChromiumCdp => "chromium_cdp",
        }
    }

    pub fn from_env_or_default() -> Self {
        env::var("BROWSER_DRIVER")
            .and_then(|raw| raw.parse::<Self>().ok())
            .unwrap_or_default()
    }
}

impl fmt::Display for DriverKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DriverKind {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "yandex_mv3" | "yandex" | "mv3" => Ok(Self::YandexMv3),
            "chromium_cdp" | "chromium" | "cdp" => Ok(Self::ChromiumCdp),
            other => bail!(
                "unsupported browser driver '{other}'; expected 'yandex_mv3' or 'chromium_cdp'"
            ),
        }
    }
}

/// Profile context passed from the daemon into driver lifecycle methods.
#[derive(Debug, Clone)]
pub struct DriverProfileContext {
    pub db_path: PathBuf,
    pub profile: String,
    pub managed: bool,
}

/// Live health snapshot reported by a driver for a single profile.
#[derive(Debug, Clone)]
pub struct DriverProfileHealth {
    pub driver_kind: DriverKind,
    pub running: bool,
    pub connected: bool,
    pub pid: Option<u32>,
    pub detail: Option<String>,
}

/// Outcome of applying a profile's desired proxy/mode state on a driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyApplyOutcome {
    /// Driver applied the proxy/mode immediately inside the daemon.
    AppliedImmediately {
        apply_status: String,
        apply_error: Option<String>,
    },
    /// Driver delegates proxy acknowledgement to an out-of-band browser extension (`sync.sock`).
    DeferredToExtension,
}

/// Download/fetch job passed from the daemon to a driver.
#[derive(Debug, Clone)]
pub struct DriverDownloadRequest {
    pub job_id: String,
    pub profile: String,
    pub operation_kind: String,
    pub source_url: String,
    pub referer_url: Option<String>,
    pub expected_filename: Option<String>,
    pub max_bytes: u64,
    pub allow_html: bool,
    pub challenge_profile: ChallengeProfile,
    pub proxy_mode: String,
    pub local_proxy_port: Option<u16>,
    pub proxy_generation: Option<String>,
    pub staging_dir: PathBuf,
    pub cancel: CancellationToken,
}

/// File staged on disk by a driver, ready for the common upload pipeline.
#[derive(Debug, Clone)]
pub struct DriverStagedDownload {
    pub staging_path: PathBuf,
    pub sha256: String,
    pub size_bytes: u64,
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub transfer_mode: String,
    pub exported_cookies: Option<ChipsCookieJar>,
    pub exported_domain: Option<String>,
    pub exported_user_agent: Option<String>,
}

/// Result of invoking `BrowserDriver::execute_download`.
#[derive(Debug, Clone)]
pub enum DriverDownloadOutcome {
    /// Driver produced a verified local staging file ready for upload.
    Staged(Box<DriverStagedDownload>),
    /// Driver delegates execution to an attached browser extension.
    DeferredToExtension,
}

/// Typed download failure whose retry policy is known statically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum DriverDownloadError {
    #[error("source responded with HTTP {0}")]
    HttpStatus(u16),
    #[error("download size {bytes} exceeds max_bytes {max_bytes}")]
    TooLarge { bytes: u64, max_bytes: u64 },
    #[error("source returned an empty body")]
    EmptyBody,
    #[error("target blocked by challenge gate")]
    ChallengeBlocked,
    #[error("upstream returned an error page")]
    UpstreamErrorPage,
    #[error("target returned unexpected HTML payload")]
    UnexpectedHtml,
}

impl DriverDownloadError {
    /// Maps typed driver errors to BrowseHub protocol error codes.
    pub fn error_code(self) -> String {
        match self {
            Self::HttpStatus(status) => format!("http_{status}"),
            Self::TooLarge { .. } => "payload_too_large".to_string(),
            Self::EmptyBody => "upstream_empty_body".to_string(),
            Self::ChallengeBlocked => "challenge_blocked".to_string(),
            Self::UpstreamErrorPage => "upstream_error_page".to_string(),
            Self::UnexpectedHtml => "challenge_or_html_payload".to_string(),
        }
    }

    pub fn retryable(self) -> bool {
        match self {
            Self::HttpStatus(status) => matches!(status, 403 | 408 | 429) || status >= 500,
            Self::TooLarge { .. } => false,
            Self::EmptyBody
            | Self::ChallengeBlocked
            | Self::UpstreamErrorPage
            | Self::UnexpectedHtml => true,
        }
    }

    pub fn classify(error: &anyhow::Error) -> (String, bool) {
        match error.downcast_ref::<Self>() {
            Some(failure) => (failure.error_code(), failure.retryable()),
            None => ("source_unavailable".to_string(), true),
        }
    }
}

/// Unified browser backend interface implemented by every supported browser method.
pub trait BrowserDriver: Send + Sync {
    fn kind(&self) -> DriverKind;

    /// Whether this driver relies on an external MV3 extension + Native Messaging host.
    fn requires_mv3_extension(&self) -> bool;

    /// Ensure profile directories / preferences / local host files exist on disk.
    fn provision_profile<'a>(
        &'a self,
        ctx: &'a DriverProfileContext,
    ) -> BoxFuture<'a, Result<Value>>;

    /// Start the managed browser or virtual profile instance (idempotent).
    fn start_profile<'a>(
        &'a self,
        ctx: &'a DriverProfileContext,
        local_proxy: std::result::Result<Option<u16>, String>,
        max_open: usize,
    ) -> BoxFuture<'a, Result<Value>>;

    /// Stop a managed profile instance (idempotent).
    fn stop_profile<'a>(
        &'a self,
        db_path: &'a Path,
        profile: &'a str,
    ) -> BoxFuture<'a, Result<Value>>;

    /// Inspect current process/session readiness of a profile.
    fn inspect_profile<'a>(
        &'a self,
        db_path: &'a Path,
        profile: &'a str,
    ) -> BoxFuture<'a, DriverProfileHealth>;

    /// Apply desired proxy state (loopback forwarder port / direct / blocked) to the profile.
    fn apply_proxy_state<'a>(
        &'a self,
        profile: &'a str,
        generation: &'a str,
        mode: &'a str,
        local_proxy_port: Option<u16>,
    ) -> BoxFuture<'a, Result<ProxyApplyOutcome>>;

    /// Execute a download/fetch job (or defer to the MV3 extension loop).
    fn execute_download<'a>(
        &'a self,
        req: DriverDownloadRequest,
    ) -> BoxFuture<'a, Result<DriverDownloadOutcome>>;

    /// Driver-specific readiness diagnostics for `browsehub-worker doctor`.
    fn doctor_checks<'a>(&'a self, db_path: &'a Path) -> BoxFuture<'a, Value>;

    /// Graceful shutdown hook when the daemon exits.
    fn shutdown<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// Registry holding all configured browser drivers for simultaneous multi-driver operation.
pub struct DriverRegistry {
    default_kind: DriverKind,
    drivers: HashMap<DriverKind, Arc<dyn BrowserDriver>>,
}

impl DriverRegistry {
    pub fn new(default_kind: DriverKind) -> Self {
        Self {
            default_kind,
            drivers: HashMap::new(),
        }
    }

    pub fn register(&mut self, driver: Arc<dyn BrowserDriver>) {
        self.drivers.insert(driver.kind(), driver);
    }

    pub fn default_kind(&self) -> DriverKind {
        self.default_kind
    }

    pub fn get(&self, kind: DriverKind) -> Option<Arc<dyn BrowserDriver>> {
        self.drivers.get(&kind).cloned()
    }

    pub fn resolve(&self, requested: Option<DriverKind>) -> Arc<dyn BrowserDriver> {
        let kind = requested.unwrap_or(self.default_kind);
        self.drivers
            .get(&kind)
            .or_else(|| self.drivers.get(&self.default_kind))
            .expect("DriverRegistry must have at least the default driver registered")
            .clone()
    }

    pub async fn shutdown_all(&self) {
        for driver in self.drivers.values() {
            driver.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_kind_roundtrip_and_aliases() {
        assert_eq!(DriverKind::YandexMv3.as_str(), "yandex_mv3");
        assert_eq!(DriverKind::ChromiumCdp.as_str(), "chromium_cdp");
        assert_eq!(
            "yandex_mv3".parse::<DriverKind>().unwrap(),
            DriverKind::YandexMv3
        );
        assert_eq!(
            "chromium_cdp".parse::<DriverKind>().unwrap(),
            DriverKind::ChromiumCdp
        );
        assert_eq!(
            "cdp".parse::<DriverKind>().unwrap(),
            DriverKind::ChromiumCdp
        );
        assert!("unknown_driver".parse::<DriverKind>().is_err());
    }

    #[test]
    fn download_errors_map_to_server_codes_and_retry_policy() {
        let cases = [
            (DriverDownloadError::HttpStatus(404), "http_404", false),
            (DriverDownloadError::HttpStatus(410), "http_410", false),
            (DriverDownloadError::HttpStatus(403), "http_403", true),
            (DriverDownloadError::HttpStatus(429), "http_429", true),
            (DriverDownloadError::HttpStatus(502), "http_502", true),
            (
                DriverDownloadError::TooLarge {
                    bytes: 9,
                    max_bytes: 8,
                },
                "payload_too_large",
                false,
            ),
            (DriverDownloadError::EmptyBody, "upstream_empty_body", true),
            (
                DriverDownloadError::ChallengeBlocked,
                "challenge_blocked",
                true,
            ),
            (
                DriverDownloadError::UpstreamErrorPage,
                "upstream_error_page",
                true,
            ),
            (
                DriverDownloadError::UnexpectedHtml,
                "challenge_or_html_payload",
                true,
            ),
        ];
        for (failure, code, retryable) in cases {
            let wrapped = anyhow::Error::from(failure).context("while downloading");
            assert_eq!(
                DriverDownloadError::classify(&wrapped),
                (code.to_string(), retryable)
            );
        }

        let untyped = anyhow::anyhow!("CDP event stream closed unexpectedly");
        assert_eq!(
            DriverDownloadError::classify(&untyped),
            ("source_unavailable".to_string(), true)
        );
    }

    #[test]
    fn worker_failure_contract_matches_driver_and_upload_failure_rules() {
        use crate::upload_failure::UploadFailure;
        use std::path::Path;

        #[derive(Deserialize)]
        struct Fixture {
            direction: String,
            http_status_family: HttpFamily,
            codes: Vec<CodeEntry>,
            not_reported_scenarios: Vec<NotReported>,
        }

        #[derive(Deserialize)]
        struct HttpFamily {
            worker_retryable_statuses: Vec<u16>,
            worker_retryable_min_status: u16,
            server_permanent_statuses: Vec<u16>,
        }

        #[derive(Deserialize)]
        struct CodeEntry {
            code: String,
            worker_retryable: bool,
            server_policy: String,
        }

        #[derive(Deserialize)]
        struct NotReported {
            scenario: String,
            sent_to_fail_endpoint: bool,
        }

        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/worker-failure-codes.json");
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let fixture: Fixture = serde_json::from_str(&raw).unwrap();
        assert_eq!(fixture.direction, "rust_to_php");

        for status in &fixture.http_status_family.worker_retryable_statuses {
            assert!(
                DriverDownloadError::HttpStatus(*status).retryable(),
                "http_{status} must be retryable"
            );
        }
        assert!(
            DriverDownloadError::HttpStatus(fixture.http_status_family.worker_retryable_min_status)
                .retryable()
        );
        for status in &fixture.http_status_family.server_permanent_statuses {
            assert!(
                !DriverDownloadError::HttpStatus(*status).retryable(),
                "http_{status} must be permanent"
            );
        }

        for entry in fixture.codes {
            if let Some(status_str) = entry.code.strip_prefix("http_")
                && let Ok(status) = status_str.parse::<u16>()
            {
                let err = DriverDownloadError::HttpStatus(status);
                assert_eq!(err.error_code(), entry.code);
                assert_eq!(err.retryable(), entry.worker_retryable, "{}", entry.code);
                if entry.server_policy == "force_permanent" {
                    assert!(!err.retryable(), "{} should not be retryable", entry.code);
                }
            }
        }

        for scenario in fixture.not_reported_scenarios {
            assert!(!scenario.sent_to_fail_endpoint);
            let failure = match scenario.scenario.as_str() {
                "UploadFailure::LeaseLost" => UploadFailure::LeaseLost,
                "UploadFailure::UploadInProgress" => UploadFailure::UploadInProgress,
                "UploadFailure::InvalidRequest" => UploadFailure::InvalidRequest,
                other => panic!("unexpected not_reported scenario '{other}'"),
            };
            assert_eq!(failure.error_code(), None, "{}", scenario.scenario);
        }
    }
}

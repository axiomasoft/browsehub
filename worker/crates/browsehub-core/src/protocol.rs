use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use thiserror::Error;

pub const PROTOCOL_VERSION: &str = "1";
pub const HEADER_PROTOCOL: &str = "X-BrowseHub-Protocol";
pub const HEADER_LEASE_ATTEMPT: &str = "X-BrowseHub-Lease-Attempt";
pub const HEADER_CONTENT_SHA256: &str = "X-Content-SHA256";
pub const HEADER_TRANSFER_MODE: &str = "X-Transfer-Mode";
pub const HEADER_PROFILE_NAME: &str = "X-Profile-Name";
pub const HEADER_FILENAME_BASE64: &str = "X-Filename-Base64";
pub const HEADER_HTTP_CONTENT_TYPE: &str = "X-Http-Content-Type";
pub const HEADER_PROXY_ERROR: &str = "X-BrowseHub-Proxy-Error";
pub const HEADER_UPSTREAM_STATUS: &str = "X-BrowseHub-Upstream-Status";

pub const MAX_REDIRECT_HOPS: usize = 10;

pub fn user_agent() -> String {
    format!("browsehub-worker/{}", env!("CARGO_PKG_VERSION"))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WorkstationInfo {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub route_pool_key: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct WorkstationConfigResponse {
    #[serde(default)]
    pub workstation: Option<WorkstationInfo>,
    #[serde(default)]
    pub server_time: Option<String>,
    #[serde(default)]
    pub challenge_profiles: HashMap<String, ChallengeProfile>,
    #[serde(default)]
    pub profiles: Vec<ProfileSpec>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProfileSpec {
    pub profile_name: String,
    #[serde(default = "default_namespace")]
    pub namespace: String,
    #[serde(default = "default_driver_kind")]
    pub driver_kind: String,
    #[serde(default = "default_true")]
    pub desired_running: bool,
    #[serde(default)]
    pub auto_managed: bool,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub route_ref: Option<String>,
    #[serde(default)]
    pub route_key: Option<String>,
    pub desired_generation: String,
    #[serde(default)]
    pub binding_revision: Option<i64>,
    #[serde(default)]
    pub force_revoke: bool,
    #[serde(default)]
    pub block_reason: Option<String>,
    #[serde(default)]
    pub cookie_sync_domains: Vec<String>,
    #[serde(default)]
    pub default_challenge_profile: Option<String>,
    #[serde(default)]
    pub proxy: Option<ProxyCredentialsSpec>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct ProxyCredentialsSpec {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub credential_version: Option<i64>,
}

impl fmt::Debug for ProxyCredentialsSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyCredentialsSpec")
            .field("scheme", &self.scheme)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username.as_ref().map(|_| "[redacted]"))
            .field("password", &self.password.as_ref().map(|_| "[redacted]"))
            .field("credential_version", &self.credential_version)
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ChallengeProfile {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub profile_key: String,
    #[serde(default = "default_body_prefix_bytes")]
    pub body_prefix_bytes: usize,
    #[serde(default)]
    pub cookie_sync_domains: Vec<String>,
    #[serde(default)]
    pub session_cookie_prefixes: Vec<String>,
    #[serde(default)]
    pub accept_language: Option<String>,
    #[serde(default)]
    pub challenge_markers: Vec<ChallengeMarker>,
    #[serde(default)]
    pub error_page_markers: Vec<ChallengeMarker>,
    #[serde(default)]
    pub allow_html_marker: Option<String>,
    #[serde(default = "default_true")]
    pub disallow_html_when_binary: bool,
    #[serde(default = "default_max_empty_retries")]
    pub max_empty_body_retries: u32,
}

impl Default for ChallengeProfile {
    fn default() -> Self {
        Self {
            schema_version: 1,
            profile_key: "default".to_string(),
            body_prefix_bytes: default_body_prefix_bytes(),
            cookie_sync_domains: Vec::new(),
            session_cookie_prefixes: Vec::new(),
            accept_language: None,
            challenge_markers: Vec::new(),
            error_page_markers: Vec::new(),
            allow_html_marker: None,
            disallow_html_when_binary: true,
            max_empty_body_retries: default_max_empty_retries(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ChallengeMarker {
    #[serde(rename = "type")]
    pub marker_type: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub values: Option<Vec<u16>>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AckPayload {
    pub profiles: Vec<AckProfileItem>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AckProfileItem {
    pub profile_name: String,
    #[serde(default)]
    pub route_ref: Option<String>,
    pub desired_generation: String,
    #[serde(default)]
    pub applied_generation: Option<String>,
    pub apply_status: String,
    #[serde(default)]
    pub apply_error: Option<String>,
    #[serde(default)]
    pub applied_at: Option<String>,
    #[serde(default)]
    pub extension_version: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct AckResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub updated: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NextTaskRequest {
    pub profile_name: String,
    #[serde(default)]
    pub route_pool_key: Option<String>,
    pub lease_seconds: u64,
    #[serde(default)]
    pub applied_generation: Option<String>,
    #[serde(default)]
    pub allowed_operations: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct NextTaskResponse {
    #[serde(default)]
    pub task: Option<TaskPayload>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TaskPayload {
    pub id: String,
    pub consumer_key: String,
    pub operation_kind: String,
    #[serde(default)]
    pub namespace: Option<String>,
    pub target_url: String,
    #[serde(default)]
    pub referer_url: Option<String>,
    #[serde(default)]
    pub allowed_redirect_hosts: Vec<String>,
    #[serde(default)]
    pub expected_filename: Option<String>,
    #[serde(default = "default_max_bytes")]
    pub max_bytes: u64,
    #[serde(default)]
    pub allow_html: bool,
    #[serde(default)]
    pub challenge_profile_key: Option<String>,
    #[serde(default)]
    pub route_pool_key: Option<String>,
    pub lease_attempt: u64,
    #[serde(default)]
    pub lease_until: Option<String>,
    #[serde(default)]
    pub s3_multipart_enabled: bool,
    #[serde(default)]
    pub s3_part_size_bytes: Option<u64>,
    #[serde(default)]
    pub s3_max_bytes: Option<u64>,
    #[serde(default)]
    pub context_payload: Value,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum UrlValidationError {
    #[error("invalid URL")]
    InvalidUrl,
    #[error("unsupported URL scheme: {0}")]
    UnsupportedScheme(String),
    #[error("URL is missing a host")]
    MissingHost,
    #[error("target host is private or loopback: {0}")]
    PrivateOrLoopbackTarget(String),
    #[error("redirect downgrade from https to http is forbidden")]
    HttpsDowngradeForbidden,
    #[error("redirect host is not in allowlist: {0}")]
    RedirectHostDisallowed(String),
}

pub fn is_private_or_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_or_loopback_v4(v4),
        IpAddr::V6(v6) => is_private_or_loopback_v6(v6),
    }
}

fn is_private_or_loopback_v4(ip: Ipv4Addr) -> bool {
    ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
}

fn is_private_or_loopback_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_private_or_loopback_v4(mapped);
    }
    let seg0 = ip.segments()[0];
    let is_unique_local = (seg0 & 0xfe00) == 0xfc00;
    let is_link_local = (seg0 & 0xffc0) == 0xfe80;
    ip.is_loopback() || ip.is_unspecified() || is_unique_local || is_link_local
}

pub fn is_localhost_name(host: &str) -> bool {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    lower == "localhost" || lower.ends_with(".localhost")
}

/// Validates an outbound target/referer URL against SSRF rules.
pub fn validate_outbound_url(raw: &str, allow_private: bool) -> Result<Url, UrlValidationError> {
    let url = Url::parse(raw).map_err(|_| UrlValidationError::InvalidUrl)?;
    match url.scheme() {
        "https" | "http" => {}
        other => return Err(UrlValidationError::UnsupportedScheme(other.to_string())),
    }
    let Some(host_str) = url.host_str() else {
        return Err(UrlValidationError::MissingHost);
    };
    if !allow_private {
        if is_localhost_name(host_str) {
            return Err(UrlValidationError::PrivateOrLoopbackTarget(
                host_str.to_string(),
            ));
        }
        match url.host() {
            Some(url::Host::Ipv4(v4)) if is_private_or_loopback_v4(v4) => {
                return Err(UrlValidationError::PrivateOrLoopbackTarget(v4.to_string()));
            }
            Some(url::Host::Ipv6(v6)) if is_private_or_loopback_v6(v6) => {
                return Err(UrlValidationError::PrivateOrLoopbackTarget(v6.to_string()));
            }
            _ => {}
        }
    }
    Ok(url)
}

/// Validates a redirect hop against scheme downgrade, SSRF, and exact lowercase `allowed_redirect_hosts`.
pub fn validate_redirect_url(
    current: &Url,
    location: &str,
    initial_host: &str,
    allowed_redirect_hosts: &[String],
    allow_private: bool,
) -> Result<Url, UrlValidationError> {
    let next = current
        .join(location)
        .map_err(|_| UrlValidationError::InvalidUrl)?;
    if current.scheme() == "https" && next.scheme() == "http" {
        return Err(UrlValidationError::HttpsDowngradeForbidden);
    }
    let validated = validate_outbound_url(next.as_str(), allow_private)?;
    let Some(next_host) = validated.host_str() else {
        return Err(UrlValidationError::MissingHost);
    };
    let next_lower = next_host.trim().to_ascii_lowercase();
    let initial_lower = initial_host.trim().to_ascii_lowercase();
    if next_lower != initial_lower
        && !allowed_redirect_hosts
            .iter()
            .any(|allowed| allowed.trim().to_ascii_lowercase() == next_lower)
    {
        return Err(UrlValidationError::RedirectHostDisallowed(next_lower));
    }
    Ok(validated)
}

fn default_true() -> bool {
    true
}

fn default_namespace() -> String {
    "default".to_string()
}

fn default_driver_kind() -> String {
    "yandex_mv3".to_string()
}

fn default_mode() -> String {
    "blocked".to_string()
}

fn default_schema_version() -> u32 {
    1
}

fn default_body_prefix_bytes() -> usize {
    8192
}

fn default_max_empty_retries() -> u32 {
    2
}

fn default_max_bytes() -> u64 {
    256 * 1024 * 1024
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dto_deserialization_ignores_unknown_additive_fields() {
        let raw = serde_json::json!({
            "workstation": {
                "id": "ws-1",
                "name": "ws-node-01",
                "enabled": true,
                "route_pool_key": "default-pool",
                "future_field": 42
            },
            "server_time": "2026-12-11T17:00:00Z",
            "future_top_level": "ignored",
            "profiles": [
                {
                    "profile_name": "p01",
                    "desired_generation": "b1:r1:e1:c1",
                    "extra_profile_field": true
                }
            ]
        });
        let cfg: WorkstationConfigResponse = serde_json::from_value(raw).unwrap();
        assert_eq!(cfg.profiles.len(), 1);
        assert_eq!(cfg.profiles[0].profile_name, "p01");
        assert_eq!(cfg.profiles[0].driver_kind, "yandex_mv3");
    }

    #[test]
    fn ssrf_rejects_private_and_loopback_targets_unless_allowed() {
        for bad in [
            "http://localhost/secret",
            "http://sub.localhost:8080/x",
            "http://127.0.0.1/a",
            "http://127.1.2.3/a",
            "http://10.0.0.1/a",
            "http://172.16.0.5/a",
            "http://192.168.1.10/a",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]/a",
            "http://[fc00::1]/a",
            "http://[fd12:3456::1]/a",
            "http://[fe80::1]/a",
            "ftp://example.test/file",
        ] {
            assert!(
                validate_outbound_url(bad, false).is_err(),
                "expected rejection for {bad}"
            );
        }

        assert!(validate_outbound_url("http://127.0.0.1/a", true).is_ok());
        assert!(validate_outbound_url("https://example.test/doc.pdf", false).is_ok());
    }

    #[test]
    fn redirect_validation_enforces_exact_allowlist_and_blocks_https_downgrade() {
        let cur = Url::parse("https://cdn.example.test/start").unwrap();
        assert_eq!(
            validate_redirect_url(
                &cur,
                "http://cdn.example.test/next",
                "cdn.example.test",
                &[],
                false
            ),
            Err(UrlValidationError::HttpsDowngradeForbidden)
        );
        assert_eq!(
            validate_redirect_url(
                &cur,
                "https://other.example.test/next",
                "cdn.example.test",
                &["files.example.test".to_string()],
                false
            ),
            Err(UrlValidationError::RedirectHostDisallowed(
                "other.example.test".to_string()
            ))
        );
        assert!(
            validate_redirect_url(
                &cur,
                "https://FILES.example.test/next",
                "cdn.example.test",
                &["files.example.test".to_string()],
                false
            )
            .is_ok()
        );
    }
}

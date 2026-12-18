use crate::challenge::{ChallengeDetector, ChallengeInput, Verdict};
use crate::driver::chips::ChipsCookieJar;
use crate::env;
use crate::protocol::{
    ChallengeProfile, MAX_REDIRECT_HOPS, is_private_or_loopback_ip, validate_outbound_url,
    validate_redirect_url,
};
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use reqwest::header::{
    ACCEPT, ACCEPT_LANGUAGE, COOKIE, HeaderMap, HeaderValue, REFERER, USER_AGENT,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const SESSION_EXPIRY_SAFETY_MARGIN_SECS: u64 = 60;
const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionBrokerMode {
    Auto,
    BrowserOnly,
    BrokerOnly,
}

impl SessionBrokerMode {
    pub fn from_env() -> Self {
        match env::var("SESSION_BROKER_MODE")
            .unwrap_or_else(|| "auto".to_string())
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "browser_only" | "browser" | "off" | "disabled" => Self::BrowserOnly,
            "broker_only" | "broker" => Self::BrokerOnly,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::BrowserOnly => "browser_only",
            Self::BrokerOnly => "broker_only",
        }
    }
}

/// RAM-only session entry bound to a specific sticky proxy generation.
/// Never serialized to SQLite, JSON logs, or disk.
#[derive(Clone)]
pub struct ProfileSession {
    pub profile: String,
    pub domain: String,
    pub proxy_generation: Option<String>,
    pub cookie_header: Zeroizing<String>,
    pub chips_jar: Option<ChipsCookieJar>,
    pub user_agent: String,
    pub session_auth_present: bool,
    pub expires_at: Option<u64>,
    pub updated_at: u64,
}

impl ProfileSession {
    pub fn cookie_header_for_url(
        &self,
        url: &reqwest::Url,
        top_level_site: Option<&str>,
    ) -> Zeroizing<String> {
        if let Some(jar) = &self.chips_jar
            && let Some(host) = url.host_str()
        {
            let site = top_level_site
                .map(str::to_string)
                .or_else(|| ChipsCookieJar::extract_site_origin(url.as_str()));
            let built = jar.build_cookie_header(
                host,
                url.path(),
                url.scheme().eq_ignore_ascii_case("https"),
                site.as_deref(),
                now_unix_secs() as i64,
            );
            if !built.trim().is_empty() {
                return built;
            }
        }
        self.cookie_header.clone()
    }

    pub fn is_valid(&self, now_unix: u64, expected_generation: Option<&str>) -> bool {
        if !self.session_auth_present || self.cookie_header.trim().is_empty() {
            return false;
        }
        if let Some(exp_gen) = expected_generation
            && self.proxy_generation.as_deref() != Some(exp_gen)
        {
            return false;
        }
        if let Some(exp) = self.expires_at
            && exp <= now_unix.saturating_add(SESSION_EXPIRY_SAFETY_MARGIN_SECS)
        {
            return false;
        }
        true
    }

    pub fn metadata_json(&self, now_unix: u64, expected_generation: Option<&str>) -> Value {
        json!({
            "profile": self.profile,
            "domain": self.domain,
            "proxyGeneration": self.proxy_generation,
            "sessionAuthPresent": self.session_auth_present,
            "expiresAt": self.expires_at,
            "updatedAt": self.updated_at,
            "active": self.is_valid(now_unix, expected_generation),
            "chipsCookieCount": self.chips_jar.as_ref().map_or(0, ChipsCookieJar::cookie_count),
            "chipsPartitionedCount": self.chips_jar.as_ref().map_or(0, ChipsCookieJar::partitioned_count),
        })
    }
}

#[derive(Default)]
pub struct SessionStore {
    sessions: HashMap<String, ProfileSession>,
}

impl SessionStore {
    #[allow(clippy::too_many_arguments)]
    pub fn upsert(
        &mut self,
        profile: &str,
        domain: &str,
        proxy_generation: Option<String>,
        cookie_header: String,
        user_agent: Option<String>,
        reported_expires_at: Option<u64>,
        session_cookie_prefixes: &[String],
    ) -> Value {
        let now_unix = now_unix_secs();
        let trimmed_cookie = cookie_header.trim().to_string();
        if trimmed_cookie.is_empty() {
            self.sessions.remove(profile);
            return json!({
                "profile": profile,
                "stored": false,
                "sessionAuthPresent": false,
            });
        }
        let session_auth_present =
            has_session_cookie_with_prefixes(&trimmed_cookie, session_cookie_prefixes);
        let jwt_exp = extract_session_jwt_exp(&trimmed_cookie, session_cookie_prefixes);
        let expires_at = jwt_exp.or(reported_expires_at);
        let ua = user_agent
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| DEFAULT_USER_AGENT.to_string());

        let entry = ProfileSession {
            profile: profile.to_string(),
            domain: domain.to_ascii_lowercase(),
            proxy_generation: proxy_generation.clone(),
            cookie_header: Zeroizing::new(trimmed_cookie),
            chips_jar: None,
            user_agent: ua,
            session_auth_present,
            expires_at,
            updated_at: now_unix,
        };
        let meta = entry.metadata_json(now_unix, proxy_generation.as_deref());
        self.sessions.insert(profile.to_string(), entry);
        meta
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_chips(
        &mut self,
        profile: &str,
        domain: &str,
        proxy_generation: Option<String>,
        chips_jar: ChipsCookieJar,
        user_agent: Option<String>,
        session_cookie_prefixes: &[String],
    ) -> Value {
        let now_unix = now_unix_secs();
        let top_level_site = format!("https://{}", domain.to_ascii_lowercase());
        let rendered = chips_jar.build_cookie_header(
            domain,
            "/",
            true,
            Some(&top_level_site),
            now_unix as i64,
        );
        let trimmed_cookie = rendered.trim().to_string();
        if trimmed_cookie.is_empty() && chips_jar.cookie_count() == 0 {
            self.sessions.remove(profile);
            return json!({
                "profile": profile,
                "stored": false,
                "sessionAuthPresent": false,
            });
        }
        let session_auth_present =
            has_session_cookie_with_prefixes(&trimmed_cookie, session_cookie_prefixes);
        let expires_at = extract_session_jwt_exp(&trimmed_cookie, session_cookie_prefixes);
        let ua = user_agent
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| DEFAULT_USER_AGENT.to_string());

        let entry = ProfileSession {
            profile: profile.to_string(),
            domain: domain.to_ascii_lowercase(),
            proxy_generation: proxy_generation.clone(),
            cookie_header: Zeroizing::new(trimmed_cookie),
            chips_jar: Some(chips_jar),
            user_agent: ua,
            session_auth_present,
            expires_at,
            updated_at: now_unix,
        };
        let meta = entry.metadata_json(now_unix, proxy_generation.as_deref());
        self.sessions.insert(profile.to_string(), entry);
        meta
    }

    pub fn get_valid(
        &self,
        profile: &str,
        expected_generation: Option<&str>,
    ) -> Option<ProfileSession> {
        let now_unix = now_unix_secs();
        let session = self.sessions.get(profile)?;
        if session.is_valid(now_unix, expected_generation) {
            Some(session.clone())
        } else {
            None
        }
    }

    pub fn invalidate(&mut self, profile: &str) {
        self.sessions.remove(profile);
    }

    pub fn invalidate_all(&mut self) {
        self.sessions.clear();
    }

    pub fn list_metadata(
        &self,
        active_generations: &HashMap<String, Option<String>>,
    ) -> Vec<Value> {
        let now_unix = now_unix_secs();
        let mut names: Vec<&String> = self.sessions.keys().collect();
        names.sort();
        names
            .into_iter()
            .filter_map(|name| {
                let s = self.sessions.get(name)?;
                let expected_gen = active_generations.get(name).and_then(|g| g.as_deref());
                Some(s.metadata_json(now_unix, expected_gen))
            })
            .collect()
    }
}

pub fn has_session_cookie_with_prefixes(cookie_header: &str, prefixes: &[String]) -> bool {
    if prefixes.is_empty() {
        return false;
    }
    for part in cookie_header.split(';') {
        let Some((name, val)) = part.trim().split_once('=') else {
            continue;
        };
        let lower = name.trim().to_ascii_lowercase();
        if !val.trim().is_empty()
            && prefixes
                .iter()
                .map(|p| p.trim().to_ascii_lowercase())
                .filter(|p| !p.is_empty())
                .any(|p| lower.starts_with(&p))
        {
            return true;
        }
    }
    false
}

/// Decodes the unverified `exp` claim from a session JWT cookie (for local TTL tracking only).
pub fn extract_session_jwt_exp(cookie_header: &str, prefixes: &[String]) -> Option<u64> {
    if prefixes.is_empty() {
        return None;
    }
    for part in cookie_header.split(';') {
        let Some((name, val)) = part.trim().split_once('=') else {
            continue;
        };
        let lower = name.trim().to_ascii_lowercase();
        let matched = prefixes
            .iter()
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty())
            .any(|p| lower.starts_with(&p));
        if !matched {
            continue;
        }
        let mut segs = val.trim().split('.');
        let _header = segs.next()?;
        let payload_b64 = segs.next()?;
        let _sig = segs.next()?;
        let decoded = URL_SAFE_NO_PAD
            .decode(payload_b64)
            .or_else(|_| URL_SAFE.decode(payload_b64))
            .ok()?;
        let parsed: Value = serde_json::from_slice(&decoded).ok()?;
        if let Some(exp) = parsed.get("exp").and_then(Value::as_u64) {
            return Some(exp);
        }
    }
    None
}

#[derive(Debug)]
pub enum BrokerDownloadOutcome {
    Downloaded {
        bytes_written: u64,
        sha256: String,
        content_type: Option<String>,
        filename: Option<String>,
    },
    ChallengeRequired,
    FallbackRecommended(String),
}

pub fn locate_trusted_ca_bundle() -> Option<PathBuf> {
    if let Some(explicit) = env::var("TRUSTED_CA_PEM") {
        let path = PathBuf::from(explicit.trim());
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn build_broker_http_client(
    local_proxy_port: Option<u16>,
    ca_bundle_path: Option<&Path>,
) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(300))
        .redirect(reqwest::redirect::Policy::none());

    if let Some(port) = local_proxy_port {
        let proxy_url = format!("http://127.0.0.1:{port}");
        builder = builder.proxy(reqwest::Proxy::all(&proxy_url).context("configure broker proxy")?);
    } else {
        builder = builder.no_proxy();
    }

    if let Some(ca_path) = ca_bundle_path {
        let pem = std::fs::read(ca_path)
            .with_context(|| format!("read trusted CA bundle {}", ca_path.display()))?;
        let certs = reqwest::Certificate::from_pem_bundle(&pem)
            .with_context(|| format!("parse trusted CA bundle {}", ca_path.display()))?;
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }

    builder.build().context("build session broker HTTP client")
}

async fn check_dns_ssrf(url: &reqwest::Url, allow_private: bool) -> Result<()> {
    if allow_private {
        return Ok(());
    }
    let Some(host) = url.host_str() else {
        bail!("missing host");
    };
    let port = url.port_or_known_default().unwrap_or(443);
    if let Ok(addrs) = tokio::net::lookup_host((host, port)).await {
        for addr in addrs {
            if is_private_or_loopback_ip(addr.ip()) {
                bail!(
                    "resolved private/loopback IP {} for host {}",
                    addr.ip(),
                    host
                );
            }
        }
    }
    Ok(())
}

fn parse_filename_from_disposition(header: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    if let Some(idx) = lower.find("filename*=") {
        let rest = &header[idx + 10..];
        let token = rest.split(';').next().unwrap_or(rest).trim();
        let raw = token
            .strip_prefix("UTF-8''")
            .or_else(|| token.strip_prefix("utf-8''"))
            .unwrap_or(token)
            .trim_matches('"');
        if !raw.is_empty() {
            return Some(raw.to_string());
        }
    }
    if let Some(idx) = lower.find("filename=") {
        let rest = &header[idx + 9..];
        let token = rest
            .split(';')
            .next()
            .unwrap_or(rest)
            .trim()
            .trim_matches('"');
        if !token.is_empty() {
            return Some(token.to_string());
        }
    }
    None
}

pub struct BrokerDownloadRequest<'a> {
    pub source_url: &'a str,
    pub referer_url: Option<&'a str>,
    pub allowed_redirect_hosts: &'a [String],
    pub max_bytes: u64,
    pub local_proxy_port: Option<u16>,
    pub ca_bundle_path: Option<&'a Path>,
    pub session: &'a ProfileSession,
    pub dest_path: &'a Path,
    pub allow_html: bool,
    pub challenge_profile: &'a ChallengeProfile,
    pub allow_private_targets: bool,
}

/// Streams a target URL to `dest_path` using the profile's sticky local proxy and RAM-cached session cookie.
pub async fn download_to_staging_with_session(
    req: &BrokerDownloadRequest<'_>,
    cancel: &CancellationToken,
) -> Result<BrokerDownloadOutcome> {
    let allow_private = req.allow_private_targets || env::bool_flag("ALLOW_PRIVATE_TARGETS");
    let initial_url =
        validate_outbound_url(req.source_url, allow_private).context("validate source_url")?;
    if let Some(ref_url) = req.referer_url {
        validate_outbound_url(ref_url, allow_private).context("validate referer_url")?;
    }
    let initial_host = initial_url
        .host_str()
        .context("missing host in source_url")?
        .to_string();

    let detector = ChallengeDetector::from_profile(req.challenge_profile)
        .context("compile challenge profile")?;
    let prefix_limit = detector.body_prefix_bytes();
    let max_empty_retries = req.challenge_profile.max_empty_body_retries;

    let client = build_broker_http_client(req.local_proxy_port, req.ca_bundle_path)?;

    let mut headers = HeaderMap::new();
    headers.insert(
        USER_AGENT,
        HeaderValue::from_str(&req.session.user_agent)
            .unwrap_or_else(|_| HeaderValue::from_static(DEFAULT_USER_AGENT)),
    );
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
    );
    if let Some(lang) = req
        .challenge_profile
        .accept_language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Ok(val) = HeaderValue::from_str(lang)
    {
        headers.insert(ACCEPT_LANGUAGE, val);
    }
    headers.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
    headers.insert("sec-fetch-mode", HeaderValue::from_static("navigate"));
    let initial_top_level_site = ChipsCookieJar::extract_site_origin(initial_url.as_str());
    if let Some(ref_url) = req.referer_url
        && let Ok(val) = HeaderValue::from_str(ref_url)
    {
        headers.insert(REFERER, val);
    }

    for attempt in 0..=max_empty_retries {
        if cancel.is_cancelled() {
            bail!("download cancelled");
        }

        let mut current_url = initial_url.clone();
        let mut resp_opt = None;
        for _hop in 0..=MAX_REDIRECT_HOPS {
            if req.local_proxy_port.is_none()
                && let Err(err) = check_dns_ssrf(&current_url, allow_private).await
            {
                return Ok(BrokerDownloadOutcome::FallbackRecommended(format!(
                    "ssrf_blocked: {err}"
                )));
            }

            let mut hop_headers = headers.clone();
            let cookie_val = req
                .session
                .cookie_header_for_url(&current_url, initial_top_level_site.as_deref());
            if !cookie_val.trim().is_empty() {
                hop_headers.insert(
                    COOKIE,
                    HeaderValue::from_str(cookie_val.as_str()).context("invalid cookie header")?,
                );
            }
            let send_fut = client.get(current_url.clone()).headers(hop_headers).send();
            let resp = tokio::select! {
                _ = cancel.cancelled() => bail!("download cancelled"),
                r = send_fut => match r {
                    Ok(resp) => resp,
                    Err(err) => return Ok(BrokerDownloadOutcome::FallbackRecommended(format!("http_error: {err}"))),
                }
            };
            if resp.status().is_redirection() {
                let Some(loc) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                else {
                    return Ok(BrokerDownloadOutcome::FallbackRecommended(
                        "redirect_missing_location".to_string(),
                    ));
                };
                let next_url = match validate_redirect_url(
                    &current_url,
                    loc,
                    &initial_host,
                    req.allowed_redirect_hosts,
                    allow_private,
                ) {
                    Ok(u) => u,
                    Err(err) => {
                        return Ok(BrokerDownloadOutcome::FallbackRecommended(format!(
                            "redirect_rejected: {err}"
                        )));
                    }
                };
                current_url = next_url;
                continue;
            }
            resp_opt = Some(resp);
            break;
        }

        let Some(mut resp) = resp_opt else {
            return Ok(BrokerDownloadOutcome::FallbackRecommended(
                "too_many_redirects".to_string(),
            ));
        };

        let status = resp.status();
        let status_u16 = status.as_u16();
        let resp_headers: Vec<(String, String)> = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|val| (k.as_str().to_string(), val.to_string()))
            })
            .collect();

        if status_u16 == 403 || status_u16 == 429 {
            // Let ChallengeDetector check if status/headers indicate a challenge.
            let hdr_verdict = detector.classify(&ChallengeInput {
                prefix: b" ",
                status: Some(status_u16),
                headers: &resp_headers,
                content_type: None,
                allow_html: req.allow_html,
                cookies: None,
            });
            if hdr_verdict == Verdict::ChallengeRequired {
                return Ok(BrokerDownloadOutcome::ChallengeRequired);
            }
            return Ok(BrokerDownloadOutcome::FallbackRecommended(format!(
                "http_{status_u16}"
            )));
        }
        if !status.is_success() {
            return Ok(BrokerDownloadOutcome::FallbackRecommended(format!(
                "http_{status_u16}"
            )));
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let filename = resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_filename_from_disposition);

        let mut prefix_buf: Vec<u8> = Vec::new();
        let mut prefix_checked = false;
        let mut file_opt: Option<tokio::fs::File> = None;
        let mut hasher = Sha256::new();
        let mut total_bytes: u64 = 0;

        while let Some(chunk_res) = tokio::select! {
            _ = cancel.cancelled() => bail!("download cancelled"),
            c = resp.chunk() => c.transpose(),
        } {
            let chunk = match chunk_res {
                Ok(c) => c,
                Err(err) => {
                    let _ = tokio::fs::remove_file(req.dest_path).await;
                    return Ok(BrokerDownloadOutcome::FallbackRecommended(format!(
                        "stream_error: {err}"
                    )));
                }
            };
            total_bytes = total_bytes.saturating_add(chunk.len() as u64);
            if total_bytes > req.max_bytes {
                let _ = tokio::fs::remove_file(req.dest_path).await;
                bail!("broker download exceeded max_bytes ({})", req.max_bytes);
            }

            if !prefix_checked {
                prefix_buf.extend_from_slice(&chunk);
                if prefix_buf.len() >= prefix_limit {
                    let verdict = detector.classify(&ChallengeInput {
                        prefix: &prefix_buf,
                        status: Some(status_u16),
                        headers: &resp_headers,
                        content_type: content_type.as_deref(),
                        allow_html: req.allow_html,
                        cookies: None,
                    });
                    match verdict {
                        Verdict::Ok => {}
                        Verdict::ChallengeRequired => {
                            return Ok(BrokerDownloadOutcome::ChallengeRequired);
                        }
                        Verdict::UpstreamErrorPage
                        | Verdict::UnexpectedHtml
                        | Verdict::EmptyBody => {
                            return Ok(BrokerDownloadOutcome::FallbackRecommended(
                                verdict
                                    .error_code()
                                    .unwrap_or("challenge_or_html_payload")
                                    .to_string(),
                            ));
                        }
                    }
                    let mut f = tokio::fs::File::create(req.dest_path)
                        .await
                        .context("create broker staging file")?;
                    f.write_all(&prefix_buf).await?;
                    hasher.update(&prefix_buf);
                    prefix_buf.clear();
                    file_opt = Some(f);
                    prefix_checked = true;
                }
            } else if let Some(ref mut f) = file_opt {
                f.write_all(&chunk).await?;
                hasher.update(&chunk);
            }
        }

        if total_bytes == 0 {
            if attempt < max_empty_retries {
                let backoff = Duration::from_secs(1u64 << attempt);
                tokio::select! {
                    _ = cancel.cancelled() => bail!("download cancelled"),
                    _ = tokio::time::sleep(backoff) => {}
                }
                continue;
            }
            return Ok(BrokerDownloadOutcome::FallbackRecommended(
                "upstream_empty_body".to_string(),
            ));
        }

        if !prefix_checked {
            let verdict = detector.classify(&ChallengeInput {
                prefix: &prefix_buf,
                status: Some(status_u16),
                headers: &resp_headers,
                content_type: content_type.as_deref(),
                allow_html: req.allow_html,
                cookies: None,
            });
            match verdict {
                Verdict::Ok => {}
                Verdict::ChallengeRequired => {
                    return Ok(BrokerDownloadOutcome::ChallengeRequired);
                }
                Verdict::UpstreamErrorPage | Verdict::UnexpectedHtml | Verdict::EmptyBody => {
                    return Ok(BrokerDownloadOutcome::FallbackRecommended(
                        verdict
                            .error_code()
                            .unwrap_or("challenge_or_html_payload")
                            .to_string(),
                    ));
                }
            }
            let mut f = tokio::fs::File::create(req.dest_path)
                .await
                .context("create broker staging file")?;
            f.write_all(&prefix_buf).await?;
            hasher.update(&prefix_buf);
            f.flush().await?;
            f.sync_all().await?;
        } else if let Some(mut f) = file_opt {
            f.flush().await?;
            f.sync_all().await?;
        }

        let sha256 = hex::encode(hasher.finalize());
        return Ok(BrokerDownloadOutcome::Downloaded {
            bytes_written: total_bytes,
            sha256,
            content_type,
            filename,
        });
    }

    Ok(BrokerDownloadOutcome::FallbackRecommended(
        "upstream_empty_body".to_string(),
    ))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ChallengeMarker;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn make_jwt_with_exp(exp: u64) -> String {
        let hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"EdDSA","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(format!(r#"{{"exp":{exp}}}"#).as_bytes());
        format!("{hdr}.{payload}.sig")
    }

    fn test_challenge_profile() -> ChallengeProfile {
        ChallengeProfile {
            schema_version: 1,
            profile_key: "test-portal".to_string(),
            body_prefix_bytes: 8192,
            cookie_sync_domains: vec!["portal.example.test".to_string()],
            session_cookie_prefixes: vec![
                "challenge-auth".to_string(),
                "challenge-cookie".to_string(),
            ],
            accept_language: Some("en-US,en;q=0.9".to_string()),
            challenge_markers: vec![ChallengeMarker {
                marker_type: "substring_ci".to_string(),
                value: Some("verify that you are human".to_string()),
                name: None,
                values: None,
            }],
            error_page_markers: vec![ChallengeMarker {
                marker_type: "title_regex".to_string(),
                value: Some("^maintenance".to_string()),
                name: None,
                values: None,
            }],
            allow_html_marker: Some("data-detail-page".to_string()),
            disallow_html_when_binary: true,
            max_empty_body_retries: 2,
        }
    }

    #[test]
    fn session_store_decodes_jwt_exp_and_enforces_sticky_proxy_generation() {
        let future_exp = now_unix_secs() + 3600;
        let jwt = make_jwt_with_exp(future_exp);
        let cookie = format!("challenge-auth-347ddb4a={jwt}; session-cookie=abc");
        let prefixes = vec!["challenge-auth".to_string()];

        let mut store = SessionStore::default();
        let meta = store.upsert(
            "node-1",
            "portal.example.test",
            Some("b1:r1:e2:c2".to_string()),
            cookie,
            None,
            None,
            &prefixes,
        );
        assert_eq!(meta["sessionAuthPresent"], true);
        assert_eq!(meta["expiresAt"], future_exp);
        assert_eq!(meta["active"], true);

        assert!(store.get_valid("node-1", Some("b1:r1:e2:c2")).is_some());
        assert!(store.get_valid("node-1", Some("b2:r1:e2:c2")).is_none());

        store.invalidate("node-1");
        assert!(store.get_valid("node-1", Some("b1:r1:e2:c2")).is_none());
    }

    #[test]
    fn broker_distinguishes_an_omitted_retry_budget_from_explicit_zero() -> Result<()> {
        for (wire, expected) in [
            (r#"{}"#, 2),
            (r#"{"max_empty_body_retries":0}"#, 0),
            (r#"{"max_empty_body_retries":10}"#, 10),
        ] {
            let profile: ChallengeProfile = serde_json::from_str(wire)?;
            assert_eq!(profile.max_empty_body_retries, expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn broker_retries_zero_byte_responses_and_succeeds() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await.unwrap();
                let n = hits_srv.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    sock.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
                } else {
                    let body = b"%PDF-1.7\nhello-doc";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"doc.pdf\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                    sock.write_all(body).await.unwrap();
                }
            }
        });

        let session = ProfileSession {
            profile: "node-1".to_string(),
            domain: "portal.example.test".to_string(),
            proxy_generation: Some("g1".to_string()),
            cookie_header: Zeroizing::new("challenge-auth-1=tok".to_string()),
            chips_jar: None,
            user_agent: DEFAULT_USER_AGENT.to_string(),
            session_auth_present: true,
            expires_at: Some(now_unix_secs() + 3600),
            updated_at: now_unix_secs(),
        };
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out.bin");
        let cancel = CancellationToken::new();
        let profile = test_challenge_profile();
        let url = format!("http://127.0.0.1:{port}/file.pdf");

        let outcome = download_to_staging_with_session(
            &BrokerDownloadRequest {
                source_url: &url,
                referer_url: Some("https://portal.example.test/"),
                allowed_redirect_hosts: &["127.0.0.1".to_string()],
                max_bytes: 1024 * 1024,
                local_proxy_port: None,
                ca_bundle_path: None,
                session: &session,
                dest_path: &dest,
                allow_html: false,
                challenge_profile: &profile,
                allow_private_targets: true,
            },
            &cancel,
        )
        .await
        .unwrap();

        match outcome {
            BrokerDownloadOutcome::Downloaded {
                bytes_written,
                filename,
                ..
            } => {
                assert_eq!(bytes_written, b"%PDF-1.7\nhello-doc".len() as u64);
                assert_eq!(filename.as_deref(), Some("doc.pdf"));
            }
            other => panic!("expected Downloaded outcome after empty-body retry, got {other:?}"),
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn broker_detects_challenge_html_and_signals_challenge_required() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await.unwrap();
            let body = b"<!doctype html><html><body>Verify that you are human</body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.write_all(body).await.unwrap();
        });

        let session = ProfileSession {
            profile: "node-1".to_string(),
            domain: "portal.example.test".to_string(),
            proxy_generation: Some("g1".to_string()),
            cookie_header: Zeroizing::new("challenge-auth-1=expired".to_string()),
            chips_jar: None,
            user_agent: DEFAULT_USER_AGENT.to_string(),
            session_auth_present: true,
            expires_at: Some(now_unix_secs() + 3600),
            updated_at: now_unix_secs(),
        };
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out.bin");
        let cancel = CancellationToken::new();
        let profile = test_challenge_profile();
        let url = format!("http://127.0.0.1:{port}/file.pdf");

        let outcome = download_to_staging_with_session(
            &BrokerDownloadRequest {
                source_url: &url,
                referer_url: None,
                allowed_redirect_hosts: &["127.0.0.1".to_string()],
                max_bytes: 1024 * 1024,
                local_proxy_port: None,
                ca_bundle_path: None,
                session: &session,
                dest_path: &dest,
                allow_html: false,
                challenge_profile: &profile,
                allow_private_targets: true,
            },
            &cancel,
        )
        .await
        .unwrap();

        assert!(matches!(outcome, BrokerDownloadOutcome::ChallengeRequired));
        assert!(!dest.exists());
        server.await.unwrap();
    }
}

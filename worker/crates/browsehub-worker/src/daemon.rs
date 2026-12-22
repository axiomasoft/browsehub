use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use browsehub_core::challenge::{ChallengeDetector, ChallengeInput, Verdict};
use browsehub_core::control_rpc::ControlRpc;
use browsehub_core::driver::chromium_cdp::{ChromiumCdpConfig, ChromiumCdpDriver};
use browsehub_core::driver::yandex_mv3::YandexMv3Driver;
use browsehub_core::driver::{
    BrowserDriver, DriverDownloadError, DriverDownloadOutcome, DriverDownloadRequest, DriverKind,
    DriverProfileContext, DriverRegistry, ProxyApplyOutcome,
};
use browsehub_core::env;
use browsehub_core::ingest::{CommittedUpload, IngestJobRegistration, IngestServer};
use browsehub_core::local_control;
use browsehub_core::multipart_upload;
use browsehub_core::os;
use browsehub_core::profiles::{self, ProfileConfig};
use browsehub_core::protocol::{
    self, AckPayload, AckProfileItem, AckResponse, ChallengeProfile, HEADER_CONTENT_SHA256,
    HEADER_FILENAME_BASE64, HEADER_HTTP_CONTENT_TYPE, HEADER_LEASE_ATTEMPT, HEADER_PROFILE_NAME,
    HEADER_PROTOCOL, HEADER_TRANSFER_MODE, NextTaskRequest, NextTaskResponse, PROTOCOL_VERSION,
    ProfileSpec, WorkstationConfigResponse,
};
use browsehub_core::proxy::{AuthFailureEvent, ProxyManager, UpstreamProxyConfig};
use browsehub_core::session_broker::{
    self, BrokerDownloadOutcome, BrokerDownloadRequest, SessionBrokerMode, SessionStore,
};
use browsehub_core::state_db;
use browsehub_core::upload_failure::{ApiErrorResponse, UploadFailure};
use rand::TryRng as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{RwLock, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const MAX_SOCKETS: usize = 32;
const SOCK_READ_TIMEOUT: Duration = Duration::from_secs(2);
const SOCK_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
const PUSH_RECONCILE_INTERVAL: Duration = Duration::from_secs(15);
const DEFAULT_DOWNLOAD_LEASE_SECS: u64 = 180;
const HEARTBEAT_REMAINING_THRESHOLD_MS: u64 = 60_000;
const HEARTBEAT_MIN_INTERVAL_MS: u64 = 20_000;
const DEFAULT_UPLOAD_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(35);
const MIN_UPLOAD_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);
const MAX_UPLOAD_HEARTBEAT_FAILURES: u32 = 3;

pub struct DaemonOptions {
    pub db_path: PathBuf,
    pub server_url: String,
    pub token: Zeroizing<String>,
    pub interval_ms: u64,
    pub fetch_timeout_ms: u64,
    pub bypass_list: Vec<String>,
    pub allow_insecure_http: bool,
    pub socket_path: Option<PathBuf>,
    pub once: bool,
    pub browser: PathBuf,
    pub default_driver: DriverKind,
    pub chromium_bin: Option<PathBuf>,
    pub max_open_profiles: usize,
    pub centrifugo: bool,
    pub s3_multipart: bool,
}

#[derive(Clone)]
struct LocalProxyInfo {
    port: u16,
    mode: String,
    generation: Option<String>,
}

struct ActiveDownloadJob {
    job_id: String,
    lease_attempt: u64,
    server_lease_attempt: u64,
    lease_token: String,
    source_url: String,
    referer_url: Option<String>,
    expected_filename: Option<String>,
    allowed_redirect_hosts: Vec<String>,
    max_bytes: u64,
    s3_part_size_bytes: u64,
    s3_max_bytes: u64,
    operation_kind: String,
    allow_html: bool,
    challenge_profile: ChallengeProfile,
    mode: String,
    upload: Option<IngestJobRegistration>,
    relative_filename: Option<String>,
    lease_until_ms: u64,
    last_heartbeat_ms: u64,
    uploading: bool,
    upload_cancel: CancellationToken,
    bytes_sent: u64,
    observed_filename: Option<String>,
    observed_content_type: Option<String>,
}

impl ActiveDownloadJob {
    fn to_job_start_json(&self) -> Value {
        let upload_json = match &self.upload {
            Some(reg) if self.mode == "mv3_loopback" => json!({
                "endpoint": reg.endpoint,
                "bearer_token": reg.bearer_token.as_str(),
                "chunk_bytes": reg.chunk_bytes,
                "token_expires_at_ms": reg.token_expires_at_ms,
            }),
            _ => Value::Null,
        };
        let mut obj = json!({
            "v": 1,
            "type": "JOB_START",
            "job_id": self.job_id,
            "lease_attempt": self.lease_attempt,
            "lease_token": self.lease_token,
            "mode": self.mode,
            "target_url": self.source_url,
            "referer_url": self.referer_url,
            "expected_filename": self.expected_filename,
            "allowed_redirect_hosts": self.allowed_redirect_hosts,
            "max_bytes": self.max_bytes,
            "operation_kind": self.operation_kind,
            "allow_html": self.allow_html,
            "challenge_profile": self.challenge_profile,
            "upload": upload_json,
        });
        if self.mode == "downloads_api"
            && let Some(rel) = &self.relative_filename
            && let Some(map) = obj.as_object_mut()
        {
            map.insert("relative_filename".to_string(), json!(rel));
        }
        obj
    }
}

#[derive(Default)]
struct DaemonSharedState {
    live_configs: HashMap<String, Value>,
    local_ports: HashMap<String, LocalProxyInfo>,
    profile_drivers: HashMap<String, DriverKind>,
    profile_session_prefixes: HashMap<String, Vec<String>>,
    active_downloads: HashMap<String, ActiveDownloadJob>,
    pending_tier2_cleanups: HashMap<String, Vec<i64>>,
    tier2_ready_profiles: HashSet<String>,
    session_store: SessionStore,
}

struct DownloadTaskDbUpdate {
    job_id: String,
    status: &'static str,
    sha256: Option<String>,
    size_bytes: Option<i64>,
    filename: Option<String>,
    content_type: Option<String>,
    transport_tier: Option<&'static str>,
}

struct DaemonRuntime {
    shared: Arc<RwLock<DaemonSharedState>>,
    ingest: IngestServer,
    db_path: PathBuf,
    base_url: String,
    token: Zeroizing<String>,
    control_client: reqwest::Client,
    control_rpc: Option<ControlRpc>,
    s3_multipart: bool,
    upload_client: reqwest::Client,
    upload_heartbeat_interval: Duration,
    db_tx: mpsc::UnboundedSender<DownloadTaskDbUpdate>,
    lease_seq: AtomicU64,
    drivers: Arc<DriverRegistry>,
    max_open_profiles: usize,
    profile_ops_lock: tokio::sync::Mutex<()>,
}

impl DaemonRuntime {
    fn next_lease_attempt(&self) -> u64 {
        self.lease_seq.fetch_add(1, Ordering::Relaxed)
    }

    async fn resolve_driver(&self, profile: &str) -> Arc<dyn BrowserDriver> {
        let kind = {
            let guard = self.shared.read().await;
            guard.profile_drivers.get(profile).copied()
        };
        self.drivers.resolve(kind)
    }
}

fn build_driver_registry(
    default_driver: DriverKind,
    yandex_browser: PathBuf,
    chromium_bin: Option<PathBuf>,
    db_path: &Path,
) -> Arc<DriverRegistry> {
    let mut registry = DriverRegistry::new(default_driver);
    registry.register(Arc::new(YandexMv3Driver::new(yandex_browser)));

    let mut cdp_cfg = ChromiumCdpConfig::for_db_path(db_path);
    if let Some(bin) = chromium_bin {
        cdp_cfg.binary = Some(bin);
    }
    registry.register(Arc::new(ChromiumCdpDriver::new(cdp_cfg)));

    Arc::new(registry)
}

fn generate_lease_token() -> String {
    let mut raw = [0u8; 16];
    if rand::rngs::SysRng.try_fill_bytes(&mut raw).is_ok() {
        hex::encode(raw)
    } else {
        format!("{:016x}", now_unix_ms())
    }
}

#[derive(Debug)]
struct SyncHttpError {
    msg: String,
    retry_after: Option<Duration>,
}

impl std::fmt::Display for SyncHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for SyncHttpError {}

pub fn harden_process() {
    #[cfg(target_os = "linux")]
    unsafe {
        let _ = libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
}

pub fn read_token_from_env(env_name: &str) -> Result<Zeroizing<String>> {
    ensure!(
        !env_name.is_empty()
            && env_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "invalid token environment variable name: {env_name:?}"
    );
    let val = if env_name == "BROWSEHUB_SYNC_TOKEN" {
        env::var("SYNC_TOKEN")
    } else {
        env::var_raw(env_name)
    }
    .with_context(|| {
        format!(
            "Sync token environment variable {env_name} is required (never pass tokens in argv)"
        )
    })?;
    ensure!(
        !val.trim().is_empty(),
        "Sync token environment variable {env_name} must not be empty"
    );
    Ok(Zeroizing::new(val))
}

pub fn validate_server_url(raw: &str, allow_insecure_http: bool) -> Result<String> {
    let parsed =
        reqwest::Url::parse(raw).context("Invalid server URL: expected a valid http(s) URL")?;
    ensure!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "Server URL must not contain embedded credentials"
    );
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let is_loopback = matches!(host.as_str(), "127.0.0.1" | "::1" | "[::1]" | "localhost");
    match parsed.scheme() {
        "https" => {}
        "http" if is_loopback || allow_insecure_http => {}
        _ => bail!(
            "Server URL must use https:// for non-loopback host '{host}' (pass --allow-insecure-http only for local tests)"
        ),
    }
    let trimmed = parsed.as_str().trim_end_matches('/');
    let origin = trimmed
        .strip_suffix("/api/browsehub/v1")
        .or_else(|| trimmed.strip_suffix("/api/desktop/v1"))
        .unwrap_or(trimmed);
    Ok(origin.to_string())
}

/// Strictly ban `<-loopback>` in proxy mode bypass lists so loopback ingest
/// PUT chunks and one-time Bearer tokens can never leak through an external upstream proxy.
pub fn validate_bypass_list(raw: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let trimmed = entry.trim();
        ensure!(
            !trimmed.is_empty(),
            "Invalid empty bypass entry in --bypass"
        );
        ensure!(
            !trimmed.eq_ignore_ascii_case("<-loopback>"),
            "Bypass entry '<-loopback>' is strictly forbidden (would leak loopback ingest PUTs through upstream proxy)"
        );
        out.push(trimmed.to_string());
    }
    Ok(out)
}

fn sanitize_error_text(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len().min(240));
    for ch in msg.chars() {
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
    out
}

pub(crate) fn sanitize_fail_detail(msg: &str) -> String {
    let mut redacting = msg.replace(
        ['\\', '/'],
        if msg.contains("Authorization:") || msg.contains("Bearer ") {
            " "
        } else {
            "/"
        },
    );
    for needle in ["Bearer ", "Authorization:", "Basic ", "token="] {
        if let Some(pos) = redacting.find(needle) {
            redacting.truncate(pos);
            redacting.push_str("[redacted]");
            break;
        }
    }
    sanitize_error_text(&redacting)
}

fn next_sync_backoff(current: Duration, base: Duration, retry_after: Option<Duration>) -> Duration {
    current
        .saturating_mul(2)
        .max(base)
        .max(retry_after.unwrap_or_default())
        .min(MAX_RETRY_AFTER)
}

fn parse_retry_after(res: &reqwest::Response) -> Option<Duration> {
    let raw = res
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?;
    let secs = raw.trim().parse::<u64>().ok()?;
    Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER))
}

async fn read_safe_api_error(res: reqwest::Response) -> ApiErrorResponse {
    let status = res.status().as_u16();
    let Ok(bytes) = res.bytes().await else {
        return ApiErrorResponse::synthetic(Some(status), None, "");
    };
    ApiErrorResponse::from_http_parts(status, &bytes)
}

async fn read_safe_error_hint(res: reqwest::Response) -> String {
    read_safe_api_error(res).await.display_hint()
}

fn acquire_sync_lock(lock_path: &Path) -> Result<File> {
    if let Some(parent) = lock_path.parent() {
        os::create_private_dir(parent)?;
    }
    let file = File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .with_context(|| format!("open sync lock {}", lock_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            bail!(
                "another browsehub-worker daemon already holds {}",
                lock_path.display()
            );
        }
    }
    #[cfg(windows)]
    {
        // set_permissions() ignores the mode on Windows and restricts the file to its owner.
        os::set_permissions(lock_path, 0o600)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => bail!(
                "another browsehub-worker daemon already holds {}",
                lock_path.display()
            ),
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(error)
                    .with_context(|| format!("lock sync file {}", lock_path.display()));
            }
        }
    }
    Ok(file)
}

async fn connect_db(db_path: PathBuf) -> Result<SqliteConnection> {
    if let Some(parent) = db_path.parent() {
        os::create_private_dir(parent)?;
    }
    let mut db = state_db::connect(&db_path, true).await?;
    state_db::init_schema(&mut db).await?;
    Ok(db)
}

#[allow(clippy::too_many_arguments)]
async fn upsert_download_task_record(
    db: &mut SqliteConnection,
    job_id: &str,
    profile: &str,
    source_url: &str,
    status: &str,
    staging_path: Option<&str>,
    sha256: Option<&str>,
    size_bytes: Option<i64>,
    filename: Option<&str>,
    content_type: Option<&str>,
    transport_tier: Option<&str>,
) {
    let _ = sqlx::query(
        "INSERT INTO bh_local_tasks(
            job_id, profile, source_url, status, staging_path, sha256,
            size_bytes, filename, content_type, transport_tier, updated_at
         ) VALUES(?,?,?,?,?,?,?,?,?,?, unixepoch())
         ON CONFLICT(job_id) DO UPDATE SET
            status=excluded.status,
            staging_path=COALESCE(excluded.staging_path, bh_local_tasks.staging_path),
            sha256=COALESCE(excluded.sha256, bh_local_tasks.sha256),
            size_bytes=COALESCE(excluded.size_bytes, bh_local_tasks.size_bytes),
            filename=COALESCE(excluded.filename, bh_local_tasks.filename),
            content_type=COALESCE(excluded.content_type, bh_local_tasks.content_type),
            transport_tier=COALESCE(excluded.transport_tier, bh_local_tasks.transport_tier),
            updated_at=unixepoch()",
    )
    .bind(job_id)
    .bind(profile)
    .bind(source_url)
    .bind(status)
    .bind(staging_path)
    .bind(sha256)
    .bind(size_bytes)
    .bind(filename)
    .bind(content_type)
    .bind(transport_tier)
    .execute(db)
    .await;
}

async fn flush_download_db_updates(
    db: &mut SqliteConnection,
    db_rx: &mut mpsc::UnboundedReceiver<DownloadTaskDbUpdate>,
) {
    while let Ok(upd) = db_rx.try_recv() {
        apply_download_db_update(db, &upd).await;
    }
}

async fn apply_download_db_update(db: &mut SqliteConnection, upd: &DownloadTaskDbUpdate) {
    let _ = sqlx::query(
        "UPDATE bh_local_tasks
         SET status=?,
             sha256=COALESCE(?, sha256),
             size_bytes=COALESCE(?, size_bytes),
             filename=COALESCE(?, filename),
             content_type=COALESCE(?, content_type),
             transport_tier=COALESCE(?, transport_tier),
             updated_at=unixepoch()
         WHERE job_id=?",
    )
    .bind(upd.status)
    .bind(upd.sha256.as_deref())
    .bind(upd.size_bytes)
    .bind(upd.filename.as_deref())
    .bind(upd.content_type.as_deref())
    .bind(upd.transport_tier)
    .bind(&upd.job_id)
    .execute(db)
    .await;
}

fn spawn_local_server(
    endpoint: &Path,
    runtime: Arc<DaemonRuntime>,
    cancel: CancellationToken,
) -> Result<tokio::task::JoinHandle<()>> {
    let mut listener = local_control::Listener::bind(endpoint)?;
    let sem = Arc::new(Semaphore::new(MAX_SOCKETS));
    Ok(tokio::spawn(async move {
        loop {
            let stream = tokio::select! {
                _ = cancel.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok(stream) => stream,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        continue;
                    }
                },
            };
            let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else {
                continue;
            };
            let rt = Arc::clone(&runtime);
            tokio::spawn(async move {
                let _permit = permit;
                handle_local_client(stream, rt).await;
            });
        }
    }))
}

async fn handle_local_client(stream: local_control::ServerStream, runtime: Arc<DaemonRuntime>) {
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half).take(local_control::MAX_LINE_BYTES + 1);
    let mut line = String::new();
    let read_res = tokio::time::timeout(SOCK_READ_TIMEOUT, reader.read_line(&mut line)).await;
    let Ok(Ok(n)) = read_res else {
        return;
    };
    if n == 0 || n as u64 > local_control::MAX_LINE_BYTES {
        return;
    }

    let reply = match serde_json::from_str::<Value>(line.trim()) {
        Ok(req) => {
            if req["ping"].as_bool() == Some(true) {
                json!({
                    "ok": true,
                    "daemon": "rust",
                    "pid": std::process::id(),
                    "ingest_port": runtime.ingest.port(),
                })
            } else if req["cdp_status"] == true {
                cdp_status(&runtime).await
            } else if let Some(profile) = req["local_proxy"].as_str() {
                let guard = runtime.shared.read().await;
                if let Some(info) = guard.local_ports.get(profile) {
                    json!({
                        "profile": profile,
                        "port": info.port,
                        "mode": info.mode,
                        "generation": info.generation,
                    })
                } else {
                    json!({
                        "profile": profile,
                        "port": Value::Null,
                        "mode": Value::Null,
                        "generation": Value::Null,
                    })
                }
            } else if let Some(profile) = req["profile"].as_str() {
                let guard = runtime.shared.read().await;
                guard
                    .live_configs
                    .get(profile)
                    .cloned()
                    .unwrap_or(Value::Null)
            } else if let Some(profile) = req["download_job"].as_str() {
                let guard = runtime.shared.read().await;
                let now_ms = now_unix_ms();
                match guard.active_downloads.get(profile) {
                    Some(job) if !job.uploading && job.lease_until_ms > now_ms => {
                        job.to_job_start_json()
                    }
                    _ => Value::Null,
                }
            } else if let Some(profile) = req["download_poll"].as_str() {
                let allow_job = req["allow_job"].as_bool().unwrap_or(false);
                let mut guard = runtime.shared.write().await;
                let now_ms = now_unix_ms();
                let download_job = if allow_job {
                    match guard.active_downloads.get(profile) {
                        Some(job) if !job.uploading && job.lease_until_ms > now_ms => {
                            job.to_job_start_json()
                        }
                        _ => Value::Null,
                    }
                } else {
                    Value::Null
                };
                let cleanups = guard
                    .pending_tier2_cleanups
                    .remove(profile)
                    .unwrap_or_default();
                json!({
                    "downloadJob": download_job,
                    "cleanupDownloadIds": cleanups,
                })
            } else if let Some(evt) = req.get("download_event") {
                handle_download_event(Arc::clone(&runtime), evt.clone()).await
            } else if let Some(sc) = req.get("session_cookies") {
                let profile = sc["profile"].as_str().unwrap_or_default();
                let domain = sc["domain"].as_str().unwrap_or_default();
                let cookie_header = sc["cookie_header"]
                    .as_str()
                    .or_else(|| sc["cookieHeader"].as_str())
                    .unwrap_or_default()
                    .to_string();
                let user_agent = sc["user_agent"]
                    .as_str()
                    .or_else(|| sc["userAgent"].as_str())
                    .map(str::to_string);
                let expires_at = sc["expires_at"]
                    .as_u64()
                    .or_else(|| sc["expiresAt"].as_u64());
                if profile.is_empty() || domain.is_empty() {
                    json!({"ok": false, "error": "missing_profile_or_domain"})
                } else {
                    let mut guard = runtime.shared.write().await;
                    let proxy_gen = guard
                        .local_ports
                        .get(profile)
                        .and_then(|p| p.generation.clone());
                    let prefixes = guard
                        .profile_session_prefixes
                        .get(profile)
                        .cloned()
                        .unwrap_or_default();
                    let meta = guard.session_store.upsert(
                        profile,
                        domain,
                        proxy_gen,
                        cookie_header,
                        user_agent,
                        expires_at,
                        &prefixes,
                    );
                    json!({"ok": true, "session": meta})
                }
            } else if req["sessions_list"].as_bool() == Some(true) {
                let guard = runtime.shared.read().await;
                let active_gens: HashMap<String, Option<String>> = guard
                    .local_ports
                    .iter()
                    .map(|(k, v)| (k.clone(), v.generation.clone()))
                    .collect();
                json!({
                    "mode": SessionBrokerMode::from_env().as_str(),
                    "ca_bundle": session_broker::locate_trusted_ca_bundle().map(|p| p.display().to_string()),
                    "sessions": guard.session_store.list_metadata(&active_gens),
                })
            } else if let Some(profile) = req["profile_start"].as_str() {
                handle_profile_start(Arc::clone(&runtime), Some(profile.to_string()), false).await
            } else if req["profile_start_all"].as_bool() == Some(true) {
                handle_profile_start(Arc::clone(&runtime), None, true).await
            } else if let Some(profile) = req["profile_stop"].as_str() {
                handle_profile_stop(Arc::clone(&runtime), Some(profile.to_string()), false).await
            } else if req["profile_stop_all"].as_bool() == Some(true) {
                handle_profile_stop(Arc::clone(&runtime), None, true).await
            } else {
                Value::Null
            }
        }
        Err(_) => Value::Null,
    };

    let mut payload = serde_json::to_vec(&reply).unwrap_or_else(|_| b"null".to_vec());
    payload.push(b'\n');
    let _ = tokio::time::timeout(SOCK_WRITE_TIMEOUT, write_half.write_all(&payload)).await;
    let _ = write_half.shutdown().await;
}

// Only the daemon owns the live browser. Never return the proxy configuration itself.
async fn cdp_status(runtime: &DaemonRuntime) -> Value {
    let Some(driver) = runtime.drivers.get(DriverKind::ChromiumCdp) else {
        return Value::Null;
    };
    let mut checks = driver.doctor_checks(&runtime.db_path).await;
    if let Some(live) = checks["live_profiles"].as_array_mut() {
        // The daemon can receive a new generation before the driver has applied it.
        let state = runtime.shared.read().await;
        live.retain(|entry| {
            let Some(name) = entry["profile"].as_str() else {
                return false;
            };
            state.profile_drivers.get(name) == Some(&DriverKind::ChromiumCdp)
                && state.local_ports.get(name).is_some_and(|binding| {
                    matches!(binding.mode.as_str(), "proxy" | "direct")
                        && binding.generation.as_deref() == entry["generation"].as_str()
                })
        });
    }
    checks
}

async fn handle_profile_start(
    runtime: Arc<DaemonRuntime>,
    single: Option<String>,
    all: bool,
) -> Value {
    let _op_guard = runtime.profile_ops_lock.lock().await;
    let targets: Vec<(String, Option<LocalProxyInfo>)> = {
        let guard = runtime.shared.read().await;
        if all {
            let mut names: Vec<String> = guard
                .local_ports
                .iter()
                .filter(|(_, info)| matches!(info.mode.as_str(), "proxy" | "direct"))
                .map(|(k, _)| k.clone())
                .collect();
            names.sort();
            names
                .into_iter()
                .map(|n| {
                    let info = guard.local_ports.get(&n).cloned();
                    (n, info)
                })
                .collect()
        } else if let Some(name) = single {
            let info = guard.local_ports.get(&name).cloned();
            vec![(name, info)]
        } else {
            Vec::new()
        }
    };

    let mut results = Vec::new();
    for (name, info) in targets {
        let driver = runtime.resolve_driver(&name).await;
        let max_open = runtime.max_open_profiles;
        let managed = matches!(
            info.as_ref().map(|p| p.mode.as_str()),
            Some("proxy" | "blocked")
        );
        let local_proxy = match info {
            Some(ref p) if p.mode == "proxy" => Ok(Some(p.port)),
            Some(ref p) if p.mode == "direct" => Ok(None),
            Some(ref p) => Err(format!("profile '{name}' is blocked (mode={})", p.mode)),
            None => Ok(None),
        };
        let ctx = DriverProfileContext {
            db_path: runtime.db_path.clone(),
            profile: name.clone(),
            managed,
        };
        match driver.start_profile(&ctx, local_proxy, max_open).await {
            Ok(val) => results.push(val),
            Err(err) => results.push(json!({"status": "error", "error": err.to_string()})),
        }
    }

    if all {
        json!({"results": results})
    } else {
        results.into_iter().next().unwrap_or(Value::Null)
    }
}

async fn handle_profile_stop(
    runtime: Arc<DaemonRuntime>,
    single: Option<String>,
    all: bool,
) -> Value {
    let _op_guard = runtime.profile_ops_lock.lock().await;
    let targets: Vec<String> = if all {
        let mut names: HashSet<String> = {
            let guard = runtime.shared.read().await;
            guard.local_ports.keys().cloned().collect()
        };
        let base = runtime.db_path.with_extension("profiles");
        if let Ok(entries) = fs::read_dir(&base) {
            for entry in entries.flatten() {
                if let Some(n) = entry.file_name().to_str() {
                    names.insert(n.to_string());
                }
            }
        }
        let mut sorted: Vec<String> = names.into_iter().collect();
        sorted.sort();
        sorted
    } else if let Some(name) = single {
        vec![name]
    } else {
        Vec::new()
    };

    let mut results = Vec::new();
    for name in targets {
        let driver = runtime.resolve_driver(&name).await;
        match driver.stop_profile(&runtime.db_path, &name).await {
            Ok(val) => results.push(val),
            Err(err) => results.push(json!({"status": "error", "error": err.to_string()})),
        }
    }

    if all {
        json!({"results": results})
    } else {
        results.into_iter().next().unwrap_or(Value::Null)
    }
}

async fn send_download_heartbeat(
    runtime: &DaemonRuntime,
    job_id: &str,
    profile: &str,
    server_lease_attempt: u64,
    bytes_transferred: u64,
) -> std::result::Result<u64, (Option<u16>, String)> {
    let auth_header = Zeroizing::new(format!("Bearer {}", runtime.token.as_str()));
    let resp = runtime
        .control_client
        .post(format!(
            "{}/api/browsehub/v1/tasks/{job_id}/heartbeat",
            runtime.base_url
        ))
        .header(reqwest::header::AUTHORIZATION, auth_header.as_str())
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, protocol::user_agent())
        .header(HEADER_PROTOCOL, PROTOCOL_VERSION)
        .json(&json!({
            "profile_name": profile,
            "lease_attempt": server_lease_attempt,
            "bytes_transferred": bytes_transferred,
            "lease_seconds": DEFAULT_DOWNLOAD_LEASE_SECS,
        }))
        .send()
        .await
        .map_err(|e| (None, sanitize_error_text(&e.to_string())))?;

    let status = resp.status();
    if status.is_success() {
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let next_ms = body["lease_until"]
            .as_str()
            .and_then(parse_rfc3339_to_unix_ms)
            .unwrap_or_else(|| now_unix_ms() + DEFAULT_DOWNLOAD_LEASE_SECS * 1000);
        Ok(next_ms)
    } else {
        let hint = read_safe_error_hint(resp).await;
        Err((Some(status.as_u16()), hint))
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_download_fail(
    runtime: Arc<DaemonRuntime>,
    job_id: String,
    profile: String,
    server_lease_attempt: u64,
    error_code: String,
    detail: Option<String>,
    retryable: bool,
    recommend_tier2: bool,
) {
    let auth_header = Zeroizing::new(format!("Bearer {}", runtime.token.as_str()));
    let safe_code = sanitize_error_code(&error_code);
    let safe_detail = detail.map(|d| sanitize_fail_detail(&d));
    let _ = runtime
        .control_client
        .post(format!(
            "{}/api/browsehub/v1/tasks/{job_id}/fail",
            runtime.base_url
        ))
        .header(reqwest::header::AUTHORIZATION, auth_header.as_str())
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, protocol::user_agent())
        .header(HEADER_PROTOCOL, PROTOCOL_VERSION)
        .json(&json!({
            "profile_name": profile,
            "lease_attempt": server_lease_attempt,
            "error_code": safe_code,
            "detail": safe_detail,
            "retryable": retryable,
            "recommend_tier2": recommend_tier2,
        }))
        .send()
        .await;
}

/// Sanitize a document filename to a pure basename, stripping any workstation path
/// prefixes and rejecting internal `.bin`/`.part` staging filenames.
pub fn sanitize_upload_basename(raw: &str, job_id: &str) -> Option<String> {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|&c| !c.is_control())
        .collect::<String>();
    let trimmed = base.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let job_lower = job_id.to_ascii_lowercase();
    if !job_lower.is_empty()
        && (lower == format!("{job_lower}.bin")
            || lower == format!("{job_lower}.part")
            || lower == format!("{job_lower}.tier2.part"))
    {
        return None;
    }
    let mut end = trimmed.len().min(255);
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let out = trimmed[..end].trim();
    if out.is_empty() || out == "." || out == ".." {
        None
    } else {
        Some(out.to_string())
    }
}

pub(crate) fn compute_upload_heartbeat_interval(remaining_ms: u64, cap: Duration) -> Duration {
    let cap_ms = cap.as_millis().max(1) as u64;
    let floor_ms = (MIN_UPLOAD_HEARTBEAT_INTERVAL.as_millis() as u64).min(cap_ms);
    let half_ms = remaining_ms / 2;
    Duration::from_millis(half_ms.clamp(floor_ms, cap_ms))
}

#[allow(clippy::too_many_arguments)]
async fn stream_upload_task_artifact(
    runtime: Arc<DaemonRuntime>,
    job_id: String,
    profile: String,
    server_lease_attempt: u64,
    file_path: PathBuf,
    size_bytes: u64,
    s3_part_size_bytes: u64,
    s3_max_bytes: u64,
    sha256_hex: String,
    transfer_mode: &'static str,
    filename: Option<String>,
    content_type: Option<String>,
    job_cancel: CancellationToken,
    initial_lease_until_ms: Option<u64>,
) -> std::result::Result<Value, (Option<u16>, String)> {
    let file = tokio::fs::File::open(&file_path)
        .await
        .map_err(|_| (None, "upload_file_open_failed".to_string()))?;
    let auth_header = Zeroizing::new(format!("Bearer {}", runtime.token.as_str()));
    let safe_filename = filename
        .as_deref()
        .and_then(|f| sanitize_upload_basename(f, &job_id));

    let mut req = runtime
        .upload_client
        .post(format!(
            "{}/api/browsehub/v1/tasks/{job_id}/upload",
            runtime.base_url
        ))
        .header(reqwest::header::AUTHORIZATION, auth_header.as_str())
        .header(reqwest::header::USER_AGENT, protocol::user_agent())
        .header(HEADER_PROTOCOL, PROTOCOL_VERSION)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .header(reqwest::header::CONTENT_LENGTH, size_bytes)
        .header(HEADER_CONTENT_SHA256, &sha256_hex)
        .header(HEADER_TRANSFER_MODE, transfer_mode)
        .header(HEADER_PROFILE_NAME, &profile)
        .header(HEADER_LEASE_ATTEMPT, server_lease_attempt.to_string());

    if let Some(fname) = safe_filename.as_deref() {
        req = req.header(HEADER_FILENAME_BASE64, STANDARD.encode(fname.as_bytes()));
    }
    if let Some(ct) = content_type.as_deref().filter(|s| !s.trim().is_empty()) {
        req = req.header(HEADER_HTTP_CONTENT_TYPE, ct);
    }

    type UploadErrorSlot = Arc<tokio::sync::Mutex<Option<(Option<u16>, String)>>>;
    let hb_cancel = CancellationToken::new();
    let abort_cancel = CancellationToken::new();
    let lease_err: UploadErrorSlot = Arc::new(tokio::sync::Mutex::new(None));

    let hb_task = {
        let hb_rt = Arc::clone(&runtime);
        let hb_job = job_id.clone();
        let hb_prof = profile.clone();
        let hb_tok = hb_cancel.clone();
        let ab_tok = abort_cancel.clone();
        let jc_tok = job_cancel.clone();
        let err_slot = Arc::clone(&lease_err);
        let cap_interval = runtime.upload_heartbeat_interval;
        let had_active_entry = initial_lease_until_ms.is_some();
        tokio::spawn(async move {
            let mut current_lease_ms = initial_lease_until_ms;
            let mut consecutive_failures: u32 = 0;
            loop {
                if had_active_entry {
                    let active_lease = {
                        let guard = hb_rt.shared.read().await;
                        guard
                            .active_downloads
                            .get(&hb_prof)
                            .filter(|j| j.job_id == hb_job)
                            .map(|j| j.lease_until_ms)
                    };
                    match active_lease {
                        Some(until) => current_lease_ms = Some(until),
                        None => {
                            *err_slot.lock().await = Some((
                                Some(409),
                                "profile or job removed during upload".to_string(),
                            ));
                            ab_tok.cancel();
                            break;
                        }
                    }
                }
                let now_ms = now_unix_ms();
                if let Some(until) = current_lease_ms
                    && until <= now_ms
                {
                    *err_slot.lock().await =
                        Some((Some(409), "lease expired during upload".to_string()));
                    ab_tok.cancel();
                    break;
                }
                let sleep_dur = match current_lease_ms {
                    Some(until) => compute_upload_heartbeat_interval(
                        until.saturating_sub(now_ms),
                        cap_interval,
                    ),
                    None => cap_interval,
                };
                tokio::select! {
                    _ = hb_tok.cancelled() => break,
                    _ = jc_tok.cancelled() => break,
                    _ = tokio::time::sleep(sleep_dur) => {
                        match send_download_heartbeat(&hb_rt, &hb_job, &hb_prof, server_lease_attempt, size_bytes).await {
                            Ok(new_lease_ms) => {
                                consecutive_failures = 0;
                                current_lease_ms = Some(new_lease_ms);
                                let mut guard = hb_rt.shared.write().await;
                                if let Some(job) = guard.active_downloads.get_mut(&hb_prof)
                                    && job.job_id == hb_job
                                {
                                    job.lease_until_ms = new_lease_ms;
                                    job.last_heartbeat_ms = now_unix_ms();
                                } else if had_active_entry {
                                    *err_slot.lock().await = Some((Some(409), "profile or job removed during upload".to_string()));
                                    ab_tok.cancel();
                                    break;
                                }
                            }
                            Err((Some(code @ (401 | 403 | 404 | 409)), hint)) => {
                                *err_slot.lock().await = Some((Some(code), hint));
                                ab_tok.cancel();
                                break;
                            }
                            Err((status_opt, hint)) => {
                                consecutive_failures = consecutive_failures.saturating_add(1);
                                let expired = current_lease_ms.is_some_and(|u| now_unix_ms() >= u);
                                if expired || consecutive_failures >= MAX_UPLOAD_HEARTBEAT_FAILURES {
                                    let code = if expired { Some(409) } else { status_opt };
                                    let msg = if expired {
                                        "lease expired after heartbeat failure".to_string()
                                    } else {
                                        format!("repeated upload heartbeat failure: {hint}")
                                    };
                                    *err_slot.lock().await = Some((code, msg));
                                    ab_tok.cancel();
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        })
    };

    let send = async {
        if runtime.s3_multipart {
            let endpoint = format!(
                "{}/api/browsehub/v1/tasks/{job_id}/multipart",
                runtime.base_url
            );
            let multipart = multipart_upload::Upload {
                endpoint: &endpoint,
                authorization: &auth_header,
                path: &file_path,
                profile: &profile,
                lease_attempt: server_lease_attempt,
                bytes: size_bytes,
                part_size_bytes: s3_part_size_bytes,
                max_bytes: s3_max_bytes,
                sha256: &sha256_hex,
                mode: transfer_mode,
                filename: safe_filename.as_deref(),
                content_type: content_type.as_deref(),
            };
            if let Some(receipt) = multipart.send(&runtime.upload_client).await? {
                return Ok(receipt);
            }
        }

        match req.body(reqwest::Body::from(file)).send().await {
            Ok(response) if response.status().is_success() => Ok(response
                .json()
                .await
                .unwrap_or_else(|_| json!({"ok": true}))),
            Ok(response) => {
                let api_err = read_safe_api_error(response).await;
                let code_or_hint = api_err.code.unwrap_or(api_err.detail);
                Err((api_err.status, code_or_hint))
            }
            Err(error) => Err((None, sanitize_fail_detail(&error.to_string()))),
        }
    };

    let send_result = tokio::select! {
        _ = job_cancel.cancelled() => {
            Err((Some(409), "upload aborted due to lease loss or profile revocation".to_string()))
        }
        _ = abort_cancel.cancelled() => {
            let err = lease_err.lock().await.take().unwrap_or((Some(409), "lease lost during upload".to_string()));
            Err(err)
        }
        result = send => result,
    };

    hb_cancel.cancel();
    let _ = hb_task.await;
    send_result
}

pub fn resolve_tier2_path_contained(downloads_root: &Path, relative_path: &str) -> Result<PathBuf> {
    let rel = Path::new(relative_path);
    ensure!(
        !relative_path.is_empty() && !rel.is_absolute(),
        "tier2 relative_path must be a non-empty relative path"
    );
    for comp in rel.components() {
        match comp {
            Component::Normal(_) => {}
            _ => bail!("tier2 relative_path contains disallowed path component: {relative_path:?}"),
        }
    }
    let canon_root = fs::canonicalize(downloads_root)
        .with_context(|| format!("canonicalize downloads dir {}", downloads_root.display()))?;
    let candidate = downloads_root.join(rel);
    let canon_file = fs::canonicalize(&candidate)
        .with_context(|| format!("canonicalize tier2 download {}", candidate.display()))?;
    ensure!(
        canon_file.starts_with(&canon_root) && canon_file != canon_root,
        "tier2 download path escapes profile downloads directory"
    );
    Ok(canon_file)
}

fn resolve_tier2_job_file(
    downloads_root: &Path,
    relative_path: &str,
    job_id: &str,
) -> Result<PathBuf> {
    if let Ok(found) = resolve_tier2_path_contained(downloads_root, relative_path) {
        return Ok(found);
    }
    for subdir in env::list("LEGACY_JOBS_SUBDIRS") {
        let candidate_rel = format!("{}/{job_id}.bin", subdir.trim_matches(['/', '\\']));
        if let Ok(found) = resolve_tier2_path_contained(downloads_root, &candidate_rel) {
            return Ok(found);
        }
    }
    resolve_tier2_path_contained(downloads_root, relative_path)
}

fn verify_job_lease_match(
    job: &ActiveDownloadJob,
    job_id: &str,
    evt: &Value,
) -> std::result::Result<(), &'static str> {
    if job.job_id != job_id {
        return Err("job_id_mismatch");
    }
    if evt["lease_attempt"].as_u64() != Some(job.lease_attempt) {
        return Err("lease_attempt_mismatch");
    }
    if evt["lease_token"].as_str() != Some(job.lease_token.as_str()) {
        return Err("lease_token_mismatch");
    }
    Ok(())
}

async fn handle_download_event(runtime: Arc<DaemonRuntime>, evt: Value) -> Value {
    let method = evt["method"].as_str().unwrap_or_default();
    let profile = evt["profile"].as_str().unwrap_or_default().to_string();
    let job_id = evt["job_id"].as_str().unwrap_or_default().to_string();
    if profile.is_empty() || job_id.is_empty() {
        return json!({"ok": false, "error": "missing_profile_or_job_id"});
    }

    match method {
        "download_headers" => {
            let mut guard = runtime.shared.write().await;
            let Some(job) = guard.active_downloads.get_mut(&profile) else {
                return json!({"ok": false, "abort": true, "error": "no_active_job"});
            };
            if let Err(err_code) = verify_job_lease_match(job, &job_id, &evt) {
                return json!({"ok": false, "abort": true, "ignored": true, "error": err_code});
            }
            if let Some(f) = evt["filename"].as_str().filter(|s| !s.trim().is_empty()) {
                job.observed_filename = Some(f.to_string());
            }
            if let Some(ct) = evt["content_type"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
            {
                job.observed_content_type = Some(ct.to_string());
            }
            let expired = job.lease_until_ms <= now_unix_ms();
            json!({"ok": !expired, "abort": expired})
        }
        "download_progress" => {
            let bytes_sent = evt["bytes_sent"].as_u64().unwrap_or(0);
            let now_ms = now_unix_ms();
            let (lease_attempt, server_lease_attempt, should_heartbeat) = {
                let mut guard = runtime.shared.write().await;
                let Some(job) = guard.active_downloads.get_mut(&profile) else {
                    return json!({"ok": false, "abort": true});
                };
                if let Err(err_code) = verify_job_lease_match(job, &job_id, &evt) {
                    return json!({"ok": false, "abort": true, "ignored": true, "error": err_code});
                }
                job.bytes_sent = bytes_sent;
                if job.lease_until_ms <= now_ms {
                    return json!({"ok": false, "abort": true});
                }
                let remaining_ms = job.lease_until_ms.saturating_sub(now_ms);
                let since_hb_ms = now_ms.saturating_sub(job.last_heartbeat_ms);
                let need_hb = remaining_ms < HEARTBEAT_REMAINING_THRESHOLD_MS
                    && since_hb_ms >= HEARTBEAT_MIN_INTERVAL_MS;
                (job.lease_attempt, job.server_lease_attempt, need_hb)
            };

            if should_heartbeat {
                match send_download_heartbeat(
                    &runtime,
                    &job_id,
                    &profile,
                    server_lease_attempt,
                    bytes_sent,
                )
                .await
                {
                    Ok(next_ms) => {
                        let mut guard = runtime.shared.write().await;
                        if let Some(job) = guard.active_downloads.get_mut(&profile)
                            && job.job_id == job_id
                            && job.lease_attempt == lease_attempt
                        {
                            job.lease_until_ms = next_ms;
                            job.last_heartbeat_ms = now_unix_ms();
                        }
                    }
                    Err((Some(401 | 403 | 404 | 409), _)) => {
                        return json!({"ok": false, "abort": true});
                    }
                    Err(_) => {}
                }
            }
            json!({"ok": true, "abort": false})
        }
        "download_committed" => {
            let now_ms = now_unix_ms();
            let (
                lease_attempt,
                server_lease_attempt,
                upload_cancel,
                lease_until_ms,
                s3_part_size_bytes,
                s3_max_bytes,
                fallback_filename,
                fallback_ct,
            ) = {
                let mut guard = runtime.shared.write().await;
                let Some(job) = guard.active_downloads.get_mut(&profile) else {
                    return json!({"ok": false, "ignored": true, "error": "no_active_job"});
                };
                if let Err(err_code) = verify_job_lease_match(job, &job_id, &evt) {
                    return json!({"ok": false, "ignored": true, "error": err_code});
                }
                if job.uploading {
                    return json!({"ok": false, "ignored": true, "error": "already_uploading"});
                }
                if job.lease_until_ms <= now_ms {
                    return json!({"ok": false, "ignored": true, "error": "lease_expired"});
                }
                job.uploading = true;
                (
                    job.lease_attempt,
                    job.server_lease_attempt,
                    job.upload_cancel.clone(),
                    job.lease_until_ms,
                    job.s3_part_size_bytes,
                    job.s3_max_bytes,
                    job.observed_filename
                        .clone()
                        .or_else(|| job.expected_filename.clone()),
                    job.observed_content_type.clone(),
                )
            };

            let Some(committed) = runtime
                .ingest
                .take_committed_for_lease(&job_id, &profile, lease_attempt)
                .await
            else {
                send_download_fail(
                    Arc::clone(&runtime),
                    job_id.clone(),
                    profile.clone(),
                    server_lease_attempt,
                    "source_unavailable".to_string(),
                    Some("ingest_commit_missing".to_string()),
                    true,
                    false,
                )
                .await;
                clear_active_download(&runtime, &profile, &job_id, lease_attempt).await;
                return json!({"ok": false, "error": "not_committed"});
            };

            let filename = committed
                .filename
                .clone()
                .and_then(|s| sanitize_upload_basename(&s, &job_id))
                .or_else(|| {
                    fallback_filename
                        .as_deref()
                        .and_then(|s| sanitize_upload_basename(s, &job_id))
                });
            let content_type = committed
                .content_type
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or(fallback_ct);
            let sha_out = committed.sha256_hex.clone();
            let size_out = committed.size_bytes;

            let rt = Arc::clone(&runtime);
            tokio::spawn(run_tier1_upload_task(
                rt,
                profile,
                job_id,
                lease_attempt,
                server_lease_attempt,
                committed,
                s3_part_size_bytes,
                s3_max_bytes,
                filename,
                content_type,
                upload_cancel,
                lease_until_ms,
            ));

            json!({
                "ok": true,
                "queued_upload": true,
                "sha256": sha_out,
                "bytes": size_out,
            })
        }
        "download_tier2_complete" => {
            let download_id = evt["download_id"].as_i64().unwrap_or(0);
            let relative_path = evt["relative_path"].as_str().unwrap_or_default();
            let now_ms = now_unix_ms();

            let (
                lease_attempt,
                server_lease_attempt,
                upload_cancel,
                lease_until_ms,
                max_bytes,
                s3_part_size_bytes,
                s3_max_bytes,
                fallback_filename,
                allow_html,
                challenge_profile,
            ) = {
                let mut guard = runtime.shared.write().await;
                let Some(job) = guard.active_downloads.get_mut(&profile) else {
                    return json!({"ok": false, "ignored": true, "error": "no_active_job"});
                };
                if let Err(err_code) = verify_job_lease_match(job, &job_id, &evt) {
                    return json!({"ok": false, "ignored": true, "error": err_code});
                }
                if job.uploading {
                    return json!({"ok": false, "ignored": true, "error": "already_uploading"});
                }
                if job.lease_until_ms <= now_ms {
                    return json!({"ok": false, "ignored": true, "error": "lease_expired"});
                }
                job.uploading = true;
                (
                    job.lease_attempt,
                    job.server_lease_attempt,
                    job.upload_cancel.clone(),
                    job.lease_until_ms,
                    job.max_bytes,
                    job.s3_part_size_bytes,
                    job.s3_max_bytes,
                    job.expected_filename.clone(),
                    job.allow_html,
                    job.challenge_profile.clone(),
                )
            };

            let downloads_root =
                profiles::profile_root(&runtime.db_path, &profile).join("downloads");
            let canon_file = match resolve_tier2_job_file(&downloads_root, relative_path, &job_id) {
                Ok(p) => p,
                Err(_) => {
                    send_download_fail(
                        Arc::clone(&runtime),
                        job_id.clone(),
                        profile.clone(),
                        server_lease_attempt,
                        "source_unavailable".to_string(),
                        Some("tier2_path_resolution_failed".to_string()),
                        false,
                        false,
                    )
                    .await;
                    clear_active_download(&runtime, &profile, &job_id, lease_attempt).await;
                    return json!({"ok": false, "error": "tier2_path_resolution_failed"});
                }
            };

            let meta_len = match fs::metadata(&canon_file) {
                Ok(m) if m.is_file() => m.len(),
                _ => {
                    send_download_fail(
                        Arc::clone(&runtime),
                        job_id.clone(),
                        profile.clone(),
                        server_lease_attempt,
                        "source_unavailable".to_string(),
                        Some("tier2_file_missing_or_not_regular".to_string()),
                        true,
                        false,
                    )
                    .await;
                    clear_active_download(&runtime, &profile, &job_id, lease_attempt).await;
                    return json!({"ok": false, "error": "missing_file"});
                }
            };

            if meta_len == 0 || meta_len > max_bytes {
                let (code, retryable) = if meta_len == 0 {
                    ("upstream_empty_body", true)
                } else {
                    ("payload_too_large", false)
                };
                send_download_fail(
                    Arc::clone(&runtime),
                    job_id.clone(),
                    profile.clone(),
                    server_lease_attempt,
                    code.to_string(),
                    Some(format!(
                        "tier2 file size {meta_len} out of bounds 1..={max_bytes}"
                    )),
                    retryable,
                    false,
                )
                .await;
                let _ = runtime.db_tx.send(DownloadTaskDbUpdate {
                    job_id: job_id.clone(),
                    status: "failed",
                    sha256: None,
                    size_bytes: Some(meta_len as i64),
                    filename: None,
                    content_type: None,
                    transport_tier: Some("chrome_downloads"),
                });
                clear_active_download(&runtime, &profile, &job_id, lease_attempt).await;
                return json!({"ok": false, "error": code});
            }

            let filename = fallback_filename
                .as_deref()
                .and_then(|s| sanitize_upload_basename(s, &job_id))
                .or_else(|| {
                    evt["filename"]
                        .as_str()
                        .and_then(|s| sanitize_upload_basename(s, &job_id))
                });
            let mime = evt["mime"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string);

            let staged_path = runtime
                .ingest
                .staging_dir()
                .join(format!("{job_id}.tier2.part"));
            match try_rename_to_private_staging(&canon_file, &staged_path) {
                Ok(()) => {
                    let rt = Arc::clone(&runtime);
                    tokio::spawn(run_tier2_upload_task(
                        rt,
                        profile,
                        job_id,
                        lease_attempt,
                        server_lease_attempt,
                        staged_path,
                        meta_len,
                        s3_part_size_bytes,
                        s3_max_bytes,
                        filename,
                        mime,
                        allow_html,
                        challenge_profile,
                        upload_cancel,
                        lease_until_ms,
                    ));
                    let mut reply = json!({
                        "ok": true,
                        "queued_upload": true,
                    });
                    if download_id > 0
                        && let Some(obj) = reply.as_object_mut()
                    {
                        obj.insert("cleanup_download_id".to_string(), json!(download_id));
                    }
                    reply
                }
                Err((true, _exdev)) => {
                    let rt = Arc::clone(&runtime);
                    tokio::spawn(async move {
                        let src_clone = canon_file.clone();
                        let dst_clone = staged_path.clone();
                        let copy_res = tokio::task::spawn_blocking(move || {
                            copy_to_private_staging_blocking(&src_clone, &dst_clone)
                        })
                        .await;
                        match copy_res {
                            Ok(Ok(())) => {
                                if download_id > 0 {
                                    rt.shared
                                        .write()
                                        .await
                                        .pending_tier2_cleanups
                                        .entry(profile.clone())
                                        .or_default()
                                        .push(download_id);
                                }
                                run_tier2_upload_task(
                                    rt,
                                    profile,
                                    job_id,
                                    lease_attempt,
                                    server_lease_attempt,
                                    staged_path,
                                    meta_len,
                                    s3_part_size_bytes,
                                    s3_max_bytes,
                                    filename,
                                    mime,
                                    allow_html,
                                    challenge_profile,
                                    upload_cancel,
                                    lease_until_ms,
                                )
                                .await;
                            }
                            Ok(Err(_)) | Err(_) => {
                                send_download_fail(
                                    Arc::clone(&rt),
                                    job_id.clone(),
                                    profile.clone(),
                                    server_lease_attempt,
                                    "source_unavailable".to_string(),
                                    Some("tier2_staging_copy_failed".to_string()),
                                    true,
                                    false,
                                )
                                .await;
                                let _ = rt.db_tx.send(DownloadTaskDbUpdate {
                                    job_id: job_id.clone(),
                                    status: "failed",
                                    sha256: None,
                                    size_bytes: Some(meta_len as i64),
                                    filename: None,
                                    content_type: None,
                                    transport_tier: Some("chrome_downloads"),
                                });
                                clear_active_download(&rt, &profile, &job_id, lease_attempt).await;
                            }
                        }
                    });
                    json!({
                        "ok": true,
                        "queued_upload": true,
                        "staging_pending": true,
                    })
                }
                Err((false, _move_err)) => {
                    send_download_fail(
                        Arc::clone(&runtime),
                        job_id.clone(),
                        profile.clone(),
                        server_lease_attempt,
                        "source_unavailable".to_string(),
                        Some("tier2_staging_move_failed".to_string()),
                        true,
                        false,
                    )
                    .await;
                    let _ = runtime.db_tx.send(DownloadTaskDbUpdate {
                        job_id: job_id.clone(),
                        status: "failed",
                        sha256: None,
                        size_bytes: Some(meta_len as i64),
                        filename: None,
                        content_type: None,
                        transport_tier: Some("chrome_downloads"),
                    });
                    clear_active_download(&runtime, &profile, &job_id, lease_attempt).await;
                    json!({"ok": false, "error": "staging_move_failed"})
                }
            }
        }
        "download_failed" => {
            let error_code = evt["error_code"].as_str().unwrap_or("source_unavailable");
            let detail = evt["detail"].as_str();
            let retryable = evt["retryable"].as_bool().unwrap_or(true);
            let fallback_recommended = evt["fallback_to_downloads_recommended"]
                .as_bool()
                .unwrap_or(false);
            let now_ms = now_unix_ms();

            let (prev_lease_attempt, server_lease_attempt, escalated) = {
                let mut guard = runtime.shared.write().await;
                let tier2_ready = guard.tier2_ready_profiles.contains(&profile);
                let Some(job) = guard.active_downloads.get_mut(&profile) else {
                    return json!({"ok": false, "ignored": true, "error": "no_active_job"});
                };
                if let Err(err_code) = verify_job_lease_match(job, &job_id, &evt) {
                    return json!({"ok": false, "ignored": true, "error": err_code});
                }
                if job.uploading {
                    return json!({"ok": false, "ignored": true, "error": "already_uploading"});
                }
                if job.lease_until_ms <= now_ms {
                    return json!({"ok": false, "ignored": true, "error": "lease_expired"});
                }
                let prev_attempt = job.lease_attempt;
                let srv_attempt = job.server_lease_attempt;
                if fallback_recommended && job.mode == "mv3_loopback" && tier2_ready {
                    job.mode = "downloads_api".to_string();
                    job.upload = None;
                    job.relative_filename = Some(format!("browsehub-jobs/{job_id}.bin"));
                    job.uploading = false;
                    job.lease_attempt = runtime.next_lease_attempt();
                    job.lease_token = generate_lease_token();
                    job.upload_cancel = CancellationToken::new();
                    (prev_attempt, srv_attempt, true)
                } else {
                    if let Some(removed) = guard.active_downloads.remove(&profile) {
                        removed.upload_cancel.cancel();
                    }
                    (prev_attempt, srv_attempt, false)
                }
            };

            runtime
                .ingest
                .abort_job_for_lease(&job_id, &profile, prev_lease_attempt)
                .await;

            if escalated {
                let _ = runtime.db_tx.send(DownloadTaskDbUpdate {
                    job_id: job_id.clone(),
                    status: "escalated_tier2",
                    sha256: None,
                    size_bytes: None,
                    filename: None,
                    content_type: None,
                    transport_tier: Some("chrome_downloads"),
                });
                return json!({"ok": true, "escalated_to_tier2": true});
            }

            send_download_fail(
                Arc::clone(&runtime),
                job_id.clone(),
                profile.clone(),
                server_lease_attempt,
                error_code.to_string(),
                detail.map(str::to_string),
                retryable,
                false,
            )
            .await;
            let _ = runtime.db_tx.send(DownloadTaskDbUpdate {
                job_id: job_id.clone(),
                status: "failed",
                sha256: None,
                size_bytes: None,
                filename: None,
                content_type: None,
                transport_tier: None,
            });
            json!({"ok": true})
        }
        other => json!({"ok": false, "error": format!("unknown download event: {other}")}),
    }
}

fn try_rename_to_private_staging(
    src: &Path,
    dst: &Path,
) -> std::result::Result<(), (bool, String)> {
    let _ = fs::remove_file(dst);
    match fs::rename(src, dst) {
        Ok(()) => {
            #[cfg(unix)]
            {
                let _ = os::set_permissions(dst, 0o600);
            }
            Ok(())
        }
        Err(err) => {
            #[cfg(unix)]
            let is_exdev = err.raw_os_error() == Some(libc::EXDEV);
            #[cfg(windows)]
            let is_exdev = err.raw_os_error() == Some(17);
            #[cfg(not(any(unix, windows)))]
            let is_exdev = false;
            Err((is_exdev, err.to_string()))
        }
    }
}

fn copy_to_private_staging_blocking(src: &Path, dst: &Path) -> Result<()> {
    let tmp = dst.with_extension("tmp");
    let _ = fs::remove_file(&tmp);
    fs::copy(src, &tmp)?;
    let f = fs::File::open(&tmp)?;
    f.sync_all()?;
    drop(f);
    #[cfg(unix)]
    {
        os::set_permissions(&tmp, 0o600)?;
    }
    fs::rename(&tmp, dst)?;
    let _ = fs::remove_file(src);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_tier2_upload_task(
    rt: Arc<DaemonRuntime>,
    profile_bg: String,
    job_id_bg: String,
    lease_attempt_bg: u64,
    server_lease_attempt_bg: u64,
    staged_path: PathBuf,
    size_bytes: u64,
    s3_part_size_bytes: u64,
    s3_max_bytes: u64,
    filename: Option<String>,
    content_type: Option<String>,
    allow_html: bool,
    challenge_profile: ChallengeProfile,
    job_cancel: CancellationToken,
    lease_until_ms: u64,
) {
    let detector = ChallengeDetector::from_profile(&challenge_profile)
        .unwrap_or_else(|_| ChallengeDetector::default_neutral());
    let prefix_limit = detector.body_prefix_bytes();

    let scan_res: Result<(String, u64, Verdict)> = async {
        let mut f = tokio::fs::File::open(&staged_path).await?;
        let mut hasher = Sha256::new();
        let mut prefix = Vec::with_capacity(prefix_limit);
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let n = f.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            if prefix.len() < prefix_limit {
                let need = prefix_limit - prefix.len();
                let take = need.min(n);
                prefix.extend_from_slice(&buf[..take]);
            }
            hasher.update(&buf[..n]);
            total += n as u64;
        }
        let verdict = detector.classify(&ChallengeInput {
            prefix: &prefix,
            status: None,
            headers: &[],
            content_type: content_type.as_deref(),
            allow_html,
            cookies: None,
        });
        Ok((hex::encode(hasher.finalize()), total, verdict))
    }
    .await;

    let (sha256_hex, verified_size, verdict) = match scan_res {
        Ok(v) => v,
        Err(_) => {
            let _ = fs::remove_file(&staged_path);
            send_download_fail(
                Arc::clone(&rt),
                job_id_bg.clone(),
                profile_bg.clone(),
                server_lease_attempt_bg,
                "source_unavailable".to_string(),
                Some("tier2_staging_read_failed".to_string()),
                true,
                false,
            )
            .await;
            let _ = rt.db_tx.send(DownloadTaskDbUpdate {
                job_id: job_id_bg.clone(),
                status: "failed",
                sha256: None,
                size_bytes: Some(size_bytes as i64),
                filename: None,
                content_type: None,
                transport_tier: Some("chrome_downloads"),
            });
            clear_active_download(&rt, &profile_bg, &job_id_bg, lease_attempt_bg).await;
            return;
        }
    };

    if let Some(err_code) = verdict.error_code() {
        let _ = fs::remove_file(&staged_path);
        send_download_fail(
            Arc::clone(&rt),
            job_id_bg.clone(),
            profile_bg.clone(),
            server_lease_attempt_bg,
            err_code.to_string(),
            Some(format!(
                "tier2 payload rejected by ChallengeDetector ({err_code})"
            )),
            true,
            false,
        )
        .await;
        let _ = rt.db_tx.send(DownloadTaskDbUpdate {
            job_id: job_id_bg.clone(),
            status: "failed",
            sha256: None,
            size_bytes: Some(verified_size as i64),
            filename: None,
            content_type: None,
            transport_tier: Some("chrome_downloads"),
        });
        clear_active_download(&rt, &profile_bg, &job_id_bg, lease_attempt_bg).await;
        return;
    }

    let _ = rt.db_tx.send(DownloadTaskDbUpdate {
        job_id: job_id_bg.clone(),
        status: "uploading",
        sha256: Some(sha256_hex.clone()),
        size_bytes: Some(verified_size as i64),
        filename: filename.clone(),
        content_type: content_type.clone(),
        transport_tier: Some("chrome_downloads"),
    });

    let upload_res = stream_upload_task_artifact(
        Arc::clone(&rt),
        job_id_bg.clone(),
        profile_bg.clone(),
        server_lease_attempt_bg,
        staged_path.clone(),
        verified_size,
        s3_part_size_bytes,
        s3_max_bytes,
        sha256_hex.clone(),
        "chrome_downloads",
        filename.clone(),
        content_type.clone(),
        job_cancel,
        Some(lease_until_ms),
    )
    .await;

    let _ = fs::remove_file(&staged_path);

    match upload_res {
        Ok(_) => {
            let _ = rt.db_tx.send(DownloadTaskDbUpdate {
                job_id: job_id_bg.clone(),
                status: "uploaded",
                sha256: Some(sha256_hex),
                size_bytes: Some(verified_size as i64),
                filename,
                content_type,
                transport_tier: Some("chrome_downloads"),
            });
        }
        Err((status_opt, hint)) => {
            let failure = UploadFailure::classify(status_opt, &hint);
            if let Some(code) = failure.error_code() {
                send_download_fail(
                    Arc::clone(&rt),
                    job_id_bg.clone(),
                    profile_bg.clone(),
                    server_lease_attempt_bg,
                    code.to_string(),
                    Some(hint),
                    failure.retryable(),
                    false,
                )
                .await;
            }
            let _ = rt.db_tx.send(DownloadTaskDbUpdate {
                job_id: job_id_bg.clone(),
                status: "failed",
                sha256: None,
                size_bytes: None,
                filename: None,
                content_type: None,
                transport_tier: Some("chrome_downloads"),
            });
        }
    }

    clear_active_download(&rt, &profile_bg, &job_id_bg, lease_attempt_bg).await;
}

#[allow(clippy::too_many_arguments)]
async fn run_tier1_upload_task(
    rt: Arc<DaemonRuntime>,
    profile: String,
    job_id: String,
    lease_attempt: u64,
    server_lease_attempt: u64,
    committed: CommittedUpload,
    s3_part_size_bytes: u64,
    s3_max_bytes: u64,
    filename: Option<String>,
    content_type: Option<String>,
    job_cancel: CancellationToken,
    lease_until_ms: u64,
) {
    run_staged_upload_task(
        rt,
        profile,
        job_id,
        lease_attempt,
        server_lease_attempt,
        committed,
        s3_part_size_bytes,
        s3_max_bytes,
        "mv3_loopback",
        filename,
        content_type,
        job_cancel,
        lease_until_ms,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn run_staged_upload_task(
    rt: Arc<DaemonRuntime>,
    profile: String,
    job_id: String,
    lease_attempt: u64,
    server_lease_attempt: u64,
    committed: CommittedUpload,
    s3_part_size_bytes: u64,
    s3_max_bytes: u64,
    transfer_mode: &'static str,
    filename: Option<String>,
    content_type: Option<String>,
    job_cancel: CancellationToken,
    lease_until_ms: u64,
) {
    let _ = rt.db_tx.send(DownloadTaskDbUpdate {
        job_id: job_id.clone(),
        status: "uploading",
        sha256: Some(committed.sha256_hex.clone()),
        size_bytes: Some(committed.size_bytes as i64),
        filename: filename.clone(),
        content_type: content_type.clone(),
        transport_tier: Some(transfer_mode),
    });

    let upload_res = stream_upload_task_artifact(
        Arc::clone(&rt),
        job_id.clone(),
        profile.clone(),
        server_lease_attempt,
        committed.staging_path.clone(),
        committed.size_bytes,
        s3_part_size_bytes,
        s3_max_bytes,
        committed.sha256_hex.clone(),
        transfer_mode,
        filename.clone(),
        content_type.clone(),
        job_cancel,
        Some(lease_until_ms),
    )
    .await;

    let _ = fs::remove_file(&committed.staging_path);

    match upload_res {
        Ok(_) => {
            let _ = rt.db_tx.send(DownloadTaskDbUpdate {
                job_id: job_id.clone(),
                status: "uploaded",
                sha256: Some(committed.sha256_hex),
                size_bytes: Some(committed.size_bytes as i64),
                filename,
                content_type,
                transport_tier: Some(transfer_mode),
            });
        }
        Err((status_opt, hint)) => {
            let failure = UploadFailure::classify(status_opt, &hint);
            if let Some(code) = failure.error_code() {
                send_download_fail(
                    Arc::clone(&rt),
                    job_id.clone(),
                    profile.clone(),
                    server_lease_attempt,
                    code.to_string(),
                    Some(hint),
                    failure.retryable(),
                    false,
                )
                .await;
            }
            let _ = rt.db_tx.send(DownloadTaskDbUpdate {
                job_id: job_id.clone(),
                status: "failed",
                sha256: None,
                size_bytes: None,
                filename: None,
                content_type: None,
                transport_tier: Some(transfer_mode),
            });
        }
    }

    clear_active_download(&rt, &profile, &job_id, lease_attempt).await;
}

fn static_transfer_mode(mode: &str) -> &'static str {
    match mode {
        "session_broker" => "session_broker",
        "chrome_downloads" => "chrome_downloads",
        "mv3_loopback" => "mv3_loopback",
        _ => "browser_download",
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_driver_download(
    rt: Arc<DaemonRuntime>,
    driver: Arc<dyn BrowserDriver>,
    job_id: String,
    profile: String,
    lease_attempt: u64,
    server_lease_attempt: u64,
    operation_kind: String,
    source_url: String,
    referer_url: Option<String>,
    expected_filename: Option<String>,
    max_bytes: u64,
    s3_part_size_bytes: u64,
    s3_max_bytes: u64,
    lease_until_ms: u64,
    proxy_mode: String,
    local_proxy_port: Option<u16>,
    proxy_generation: Option<String>,
    allow_html: bool,
    challenge_profile: ChallengeProfile,
    cookie_domain: Option<String>,
    cancel: CancellationToken,
) {
    let req = DriverDownloadRequest {
        job_id: job_id.clone(),
        profile: profile.clone(),
        operation_kind,
        source_url,
        referer_url,
        expected_filename: expected_filename.clone(),
        max_bytes,
        allow_html,
        challenge_profile,
        proxy_mode,
        local_proxy_port,
        proxy_generation: proxy_generation.clone(),
        staging_dir: rt.ingest.staging_dir().to_path_buf(),
        cancel: cancel.clone(),
    };

    match driver.execute_download(req).await {
        Ok(DriverDownloadOutcome::Staged(staged)) => {
            if let Some(cookies) = staged.exported_cookies
                && cookies.cookie_count() > 0
            {
                let domain = staged
                    .exported_domain
                    .or(cookie_domain)
                    .unwrap_or_else(|| "default".to_string());
                let mut guard = rt.shared.write().await;
                let prefixes = guard
                    .profile_session_prefixes
                    .get(&profile)
                    .cloned()
                    .unwrap_or_default();
                guard.session_store.upsert_chips(
                    &profile,
                    &domain,
                    proxy_generation,
                    cookies,
                    staged.exported_user_agent,
                    &prefixes,
                );
            }

            let final_name = staged.filename.or(expected_filename);
            let committed = CommittedUpload {
                job_id: job_id.clone(),
                profile: profile.clone(),
                staging_path: staged.staging_path,
                size_bytes: staged.size_bytes,
                sha256_hex: staged.sha256,
                filename: final_name.clone(),
                content_type: staged.content_type.clone(),
            };
            let transfer_mode = static_transfer_mode(&staged.transfer_mode);
            run_staged_upload_task(
                rt,
                profile,
                job_id,
                lease_attempt,
                server_lease_attempt,
                committed,
                s3_part_size_bytes,
                s3_max_bytes,
                transfer_mode,
                final_name,
                staged.content_type,
                cancel,
                lease_until_ms,
            )
            .await;
        }
        Ok(DriverDownloadOutcome::DeferredToExtension) => {
            let mut guard = rt.shared.write().await;
            if let Some(job) = guard.active_downloads.get_mut(&profile)
                && job.job_id == job_id
                && job.lease_attempt == lease_attempt
            {
                job.uploading = false;
            }
        }
        Err(err) => {
            let (code, retryable) = DriverDownloadError::classify(&err);
            send_download_fail(
                Arc::clone(&rt),
                job_id.clone(),
                profile.clone(),
                server_lease_attempt,
                code,
                Some(err.to_string()),
                retryable,
                false,
            )
            .await;
            let _ = rt.db_tx.send(DownloadTaskDbUpdate {
                job_id: job_id.clone(),
                status: "failed",
                sha256: None,
                size_bytes: None,
                filename: None,
                content_type: None,
                transport_tier: Some("browser_download"),
            });
            clear_active_download(&rt, &profile, &job_id, lease_attempt).await;
        }
    }
}

async fn clear_active_download(
    rt: &DaemonRuntime,
    profile: &str,
    job_id: &str,
    lease_attempt: u64,
) {
    let mut guard = rt.shared.write().await;
    if guard
        .active_downloads
        .get(profile)
        .is_some_and(|j| j.job_id == job_id && j.lease_attempt == lease_attempt)
    {
        guard.active_downloads.remove(profile);
    }
}

fn sanitize_error_code(raw: &str) -> String {
    let clean: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '.' | '-'))
        .take(64)
        .collect();
    if clean.is_empty() {
        "source_unavailable".to_string()
    } else {
        clean
    }
}

#[cfg(test)]
mod error_code_tests {
    use super::sanitize_error_code;

    #[test]
    fn sanitize_error_code_matches_server_wire_format() {
        assert_eq!(sanitize_error_code("HTTP_503"), "http_503");
        assert_eq!(sanitize_error_code("bad code!"), "badcode");
        assert_eq!(sanitize_error_code("a.b-c_1"), "a.b-c_1");
        assert_eq!(sanitize_error_code("!!!"), "source_unavailable");
        assert_eq!(sanitize_error_code(&"x".repeat(100)).len(), 64);
    }
}

async fn flush_auth_failures(
    db: &mut SqliteConnection,
    auth_rx: &mut mpsc::UnboundedReceiver<AuthFailureEvent>,
    sent_acks: &mut HashMap<String, String>,
) {
    while let Ok(evt) = auth_rx.try_recv() {
        let _ = sqlx::query(
            "UPDATE bh_local_profile_proxies
             SET apply_status = 'proxy_auth_failed',
                 apply_error = ?,
                 applied_generation = COALESCE(applied_generation, desired_generation),
                 updated_at = unixepoch()
             WHERE profile = ? AND desired_generation = ?",
        )
        .bind(&evt.detail)
        .bind(&evt.profile)
        .bind(&evt.generation)
        .execute(&mut *db)
        .await;
        sent_acks.remove(&evt.profile);
    }
}

struct SyncState<'a> {
    db: &'a mut SqliteConnection,
    db_path: &'a Path,
    runtime: &'a Arc<DaemonRuntime>,
    bypass_list: &'a [String],
    proxy_manager: &'a mut ProxyManager,
    auth_rx: &'a mut mpsc::UnboundedReceiver<AuthFailureEvent>,
    db_rx: &'a mut mpsc::UnboundedReceiver<DownloadTaskDbUpdate>,
    sent_acks: &'a mut HashMap<String, String>,
    created_profiles: &'a mut HashSet<String>,
    reconciled_prefs: &'a mut HashSet<String>,
    prefs_blocked_while_running: &'a mut HashSet<String>,
}

async fn abort_all_active_downloads(runtime: &DaemonRuntime) {
    let to_abort: Vec<(String, u64, CancellationToken)> = {
        let mut guard = runtime.shared.write().await;
        guard
            .active_downloads
            .drain()
            .map(|(_, job)| (job.job_id, job.lease_attempt, job.upload_cancel))
            .collect()
    };
    for (job_id, _, cancel_tok) in to_abort {
        cancel_tok.cancel();
        runtime.ingest.abort_job(&job_id).await;
    }
}

async fn abort_profile_download(runtime: &DaemonRuntime, profile: &str) {
    let removed = {
        let mut guard = runtime.shared.write().await;
        guard.active_downloads.remove(profile)
    };
    if let Some(job) = removed {
        job.upload_cancel.cancel();
        runtime
            .ingest
            .abort_job_for_lease(&job.job_id, profile, job.lease_attempt)
            .await;
    }
}

fn build_desired_proxy_batch(
    workstation_id: &str,
    incoming_profiles: &[ProfileSpec],
    prune_missing: bool,
) -> Value {
    let clean_profiles: Vec<Value> = incoming_profiles
        .iter()
        .map(|item| {
            let mut obj = json!({
                "profile_name": item.profile_name,
                "mode": item.mode,
                "route_ref": item.route_ref,
                "desired_generation": item.desired_generation,
                "force_revoke": item.force_revoke,
                "block_reason": item.block_reason,
            });
            if item.mode == "proxy"
                && let Some(proxy) = &item.proxy
                && let Some(map) = obj.as_object_mut()
            {
                map.insert(
                    "proxy".to_string(),
                    json!({
                        "scheme": proxy.scheme,
                        "host": proxy.host,
                        "port": proxy.port,
                        "credential_version": proxy.credential_version,
                    }),
                );
            }
            obj
        })
        .collect();

    json!({
        "workstation_id": workstation_id,
        "prune_missing": prune_missing,
        "profiles": clean_profiles,
    })
}

async fn reconcile_profile_preferences_if_stopped(
    db: &mut SqliteConnection,
    db_path: &Path,
    profile_name: &str,
    reconciled_prefs: &mut HashSet<String>,
    prefs_blocked_while_running: &mut HashSet<String>,
) {
    if reconciled_prefs.contains(profile_name) {
        return;
    }
    if profiles::is_profile_running(db, db_path, profile_name)
        .await
        .unwrap_or(false)
    {
        prefs_blocked_while_running.insert(profile_name.to_string());
        return;
    }
    match profiles::ensure_profile_download_preferences(db_path, profile_name) {
        Ok(()) => {
            reconciled_prefs.insert(profile_name.to_string());
            prefs_blocked_while_running.remove(profile_name);
        }
        Err(err) => {
            prefs_blocked_while_running.insert(profile_name.to_string());
            eprintln!(
                "[daemon][WARN] Preferences reconciliation skipped for '{profile_name}': {err}"
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn provision_profiles_fail_closed(
    db: &mut SqliteConnection,
    db_path: &Path,
    workstation_id: &str,
    incoming_profiles: &[ProfileSpec],
    created_profiles: &mut HashSet<String>,
    reconciled_prefs: &mut HashSet<String>,
    prefs_blocked_while_running: &mut HashSet<String>,
    prune_missing: bool,
) -> Result<HashSet<String>> {
    let mut incoming_names = HashSet::with_capacity(incoming_profiles.len());
    for item in incoming_profiles {
        let profile_name = item.profile_name.as_str();
        if profile_name.is_empty() {
            continue;
        }
        incoming_names.insert(profile_name.to_string());
        if !created_profiles.contains(profile_name) {
            if let Err(err) = profiles::create(db, db_path, profile_name).await {
                eprintln!("[daemon] Profile provisioning failed for '{profile_name}': {err}");
            } else {
                created_profiles.insert(profile_name.to_string());
            }
        }
        reconcile_profile_preferences_if_stopped(
            db,
            db_path,
            profile_name,
            reconciled_prefs,
            prefs_blocked_while_running,
        )
        .await;
    }

    let sync_batch = build_desired_proxy_batch(workstation_id, incoming_profiles, prune_missing);
    profiles::set_proxy_desired_sync(db, sync_batch).await?;

    Ok(incoming_names)
}

fn filter_cookie_sync_domains(server_domains: &[String]) -> Vec<String> {
    let allowlist = env::list("COOKIE_SYNC_ALLOWLIST");
    if allowlist.is_empty() {
        return server_domains.to_vec();
    }
    let allowed_set: HashSet<String> = allowlist
        .into_iter()
        .map(|d| d.trim().to_ascii_lowercase())
        .filter(|d| !d.is_empty())
        .collect();
    server_domains
        .iter()
        .filter(|d| allowed_set.contains(&d.trim().to_ascii_lowercase()))
        .cloned()
        .collect()
}

fn resolve_challenge_profile(
    profiles: &HashMap<String, ChallengeProfile>,
    key: Option<&str>,
) -> ChallengeProfile {
    key.and_then(|k| profiles.get(k))
        .cloned()
        .unwrap_or_default()
}

async fn sync_once(state: &mut SyncState<'_>) -> Result<()> {
    flush_auth_failures(state.db, state.auth_rx, state.sent_acks).await;
    flush_download_db_updates(state.db, state.db_rx).await;

    let auth_header = Zeroizing::new(format!("Bearer {}", state.runtime.token.as_str()));

    let rpc_config = match &state.runtime.control_rpc {
        Some(rpc) => rpc.call("browsehub:config", json!({})).await.ok(),
        None => None,
    };
    let using_rpc = rpc_config.is_some();
    let (status, retry_after, config) = if let Some(reply) = rpc_config {
        (
            reply.status(),
            reply
                .retry_after
                .map(|seconds| Duration::from_secs(seconds).min(MAX_RETRY_AFTER)),
            if reply.status().is_success() {
                Ok(reply.body)
            } else {
                Err(reply.body["error"]
                    .as_str()
                    .map(sanitize_error_text)
                    .unwrap_or_default())
            },
        )
    } else {
        let response = state
            .runtime
            .control_client
            .get(format!(
                "{}/api/browsehub/v1/config",
                state.runtime.base_url
            ))
            .header(reqwest::header::AUTHORIZATION, auth_header.as_str())
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, protocol::user_agent())
            .header(HEADER_PROTOCOL, PROTOCOL_VERSION)
            .send()
            .await
            .context("config fetch transport error")?;
        let status = response.status();
        let retry_after = parse_retry_after(&response);
        let config = if status.is_success() {
            Ok(response
                .json::<Value>()
                .await
                .context("invalid config JSON from server")?)
        } else if matches!(
            status,
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        ) {
            Err(String::new())
        } else {
            Err(read_safe_error_hint(response).await)
        };
        (status, retry_after, config)
    };

    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        state.proxy_manager.revoke_all().await;
        abort_all_active_downloads(state.runtime).await;
        {
            let mut guard = state.runtime.shared.write().await;
            guard.live_configs.clear();
            guard.session_store.invalidate_all();
            for info in guard.local_ports.values_mut() {
                info.mode = "blocked".to_string();
                info.generation = None;
            }
        }
        state.sent_acks.clear();
        let _ = profiles::set_proxy_desired_sync(
            state.db,
            json!({
                "revoke_all": true,
                "block_reason": "workstation_unauthorized",
            }),
        )
        .await;
        return Err(SyncHttpError {
            msg: format!(
                "Server rejected workstation (HTTP {status}): check token and enabled status"
            ),
            retry_after,
        }
        .into());
    }

    let cfg_val = config.map_err(|hint| SyncHttpError {
        msg: if hint.is_empty() {
            format!("config fetch failed: HTTP {status}")
        } else {
            format!("config fetch failed: HTTP {status} ({hint})")
        },
        retry_after,
    })?;

    let cfg: WorkstationConfigResponse =
        serde_json::from_value(cfg_val).context("invalid WorkstationConfigResponse payload")?;
    let workstation_id = cfg
        .workstation
        .as_ref()
        .map(|w| w.id.clone())
        .unwrap_or_default();
    let route_pool_key = cfg
        .workstation
        .as_ref()
        .and_then(|w| w.route_pool_key.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let incoming_profiles = &cfg.profiles;
    let challenge_profiles = &cfg.challenge_profiles;

    let existing_list = profiles::list(state.db, &state.runtime.db_path).await?;
    if let Some(arr) = existing_list.as_array() {
        for p in arr {
            if let Some(name) = p["name"].as_str() {
                state.created_profiles.insert(name.to_string());
                reconcile_profile_preferences_if_stopped(
                    state.db,
                    state.db_path,
                    name,
                    state.reconciled_prefs,
                    state.prefs_blocked_while_running,
                )
                .await;
            }
        }
    }

    let incoming_names = provision_profiles_fail_closed(
        state.db,
        state.db_path,
        &workstation_id,
        incoming_profiles,
        state.created_profiles,
        state.reconciled_prefs,
        state.prefs_blocked_while_running,
        false,
    )
    .await?;

    let mut next_tier2_ready = HashSet::with_capacity(incoming_names.len());
    for name in &incoming_names {
        if !state.prefs_blocked_while_running.contains(name)
            && profiles::is_profile_tier2_download_dir_effective(state.db_path, name)
        {
            next_tier2_ready.insert(name.clone());
        }
    }
    {
        let mut guard = state.runtime.shared.write().await;
        guard.tier2_ready_profiles = next_tier2_ready;
    }

    let mut next_live_configs: HashMap<String, Value> =
        HashMap::with_capacity(incoming_profiles.len());
    let mut next_local_ports: HashMap<String, LocalProxyInfo> =
        HashMap::with_capacity(incoming_profiles.len());

    let stale_profiles: Vec<String> = {
        let guard = state.runtime.shared.read().await;
        guard
            .local_ports
            .keys()
            .filter(|k| !incoming_names.contains(*k))
            .cloned()
            .collect()
    };
    for removed in stale_profiles {
        state.proxy_manager.block_profile(&removed).await;
        abort_profile_download(state.runtime, &removed).await;
        state.sent_acks.remove(&removed);
    }

    let safe_bypass: Vec<String> = state
        .bypass_list
        .iter()
        .filter(|b| !b.trim().eq_ignore_ascii_case("<-loopback>"))
        .cloned()
        .collect();

    let mut next_profile_drivers: HashMap<String, DriverKind> = HashMap::new();
    let mut next_profile_prefixes: HashMap<String, Vec<String>> = HashMap::new();
    let mut profile_cookie_domains: HashMap<String, Vec<String>> = HashMap::new();
    let mut profile_default_challenge: HashMap<String, Option<String>> = HashMap::new();

    for item in incoming_profiles {
        let profile_name = item.profile_name.as_str();
        let generation = item.desired_generation.clone();
        let mode = item.mode.as_str();
        let force_revoke = item.force_revoke;
        let route_ref = item.route_ref.clone();
        let driver_kind = item
            .driver_kind
            .parse::<DriverKind>()
            .unwrap_or_else(|_| state.runtime.drivers.default_kind());
        let cookie_domains = filter_cookie_sync_domains(&item.cookie_sync_domains);
        let default_cp = item.default_challenge_profile.clone();

        if !profile_name.is_empty() {
            next_profile_drivers.insert(profile_name.to_string(), driver_kind);
            let prefixes = resolve_challenge_profile(challenge_profiles, default_cp.as_deref())
                .session_cookie_prefixes;
            next_profile_prefixes.insert(profile_name.to_string(), prefixes);
            profile_cookie_domains.insert(profile_name.to_string(), cookie_domains.clone());
            profile_default_challenge.insert(profile_name.to_string(), default_cp.clone());
        }

        if mode == "proxy"
            && let Some(proxy_obj) = &item.proxy
        {
            let username = proxy_obj.username.as_deref().unwrap_or("");
            let password = proxy_obj.password.as_deref().unwrap_or("");
            let auth_header_val = if !username.is_empty() || !password.is_empty() {
                Some(UpstreamProxyConfig::build_basic_auth(username, password)?)
            } else {
                None
            };

            let upstream_cfg = UpstreamProxyConfig {
                generation: generation.clone(),
                route_ref: route_ref.clone(),
                scheme: proxy_obj.scheme.clone(),
                host: proxy_obj.host.clone(),
                port: proxy_obj.port,
                credential_version: proxy_obj.credential_version,
                proxy_auth_header: auth_header_val,
            };

            let local_port = state
                .proxy_manager
                .set_active(profile_name, upstream_cfg, force_revoke)
                .await?;

            next_live_configs.insert(
                profile_name.to_string(),
                json!({
                    "profile": profile_name,
                    "route_ref": route_ref,
                    "generation": generation,
                    "mode": "proxy",
                    "force_revoke": force_revoke,
                    "bypassList": safe_bypass,
                    "cookie_sync_domains": cookie_domains,
                    "local_proxy_port": local_port,
                    "proxy": {
                        "scheme": "http",
                        "host": "127.0.0.1",
                        "port": local_port,
                        "credential_version": proxy_obj.credential_version,
                    }
                }),
            );
            next_local_ports.insert(
                profile_name.to_string(),
                LocalProxyInfo {
                    port: local_port,
                    mode: "proxy".to_string(),
                    generation: Some(generation),
                },
            );
        } else if mode == "direct" {
            state.proxy_manager.block_profile(profile_name).await;
            next_live_configs.insert(
                profile_name.to_string(),
                json!({
                    "profile": profile_name,
                    "route_ref": route_ref,
                    "generation": generation,
                    "mode": "direct",
                    "force_revoke": false,
                    "cookie_sync_domains": cookie_domains,
                }),
            );
            next_local_ports.insert(
                profile_name.to_string(),
                LocalProxyInfo {
                    port: 0,
                    mode: "direct".to_string(),
                    generation: Some(generation),
                },
            );
        } else {
            let local_port = state.proxy_manager.ensure_profile(profile_name).await?;
            state.proxy_manager.block_profile(profile_name).await;
            abort_profile_download(state.runtime, profile_name).await;
            next_live_configs.insert(
                profile_name.to_string(),
                json!({
                    "profile": profile_name,
                    "route_ref": route_ref,
                    "generation": generation,
                    "mode": "blocked",
                    "block_reason": item.block_reason,
                    "force_revoke": true,
                    "cookie_sync_domains": cookie_domains,
                    "local_proxy_port": local_port,
                }),
            );
            next_local_ports.insert(
                profile_name.to_string(),
                LocalProxyInfo {
                    port: local_port,
                    mode: "blocked".to_string(),
                    generation: Some(generation),
                },
            );
        }
    }

    {
        let mut guard = state.runtime.shared.write().await;
        for (prof, new_info) in &next_local_ports {
            let prev_gen = guard
                .local_ports
                .get(prof)
                .and_then(|p| p.generation.as_deref());
            if new_info.mode == "blocked" || prev_gen != new_info.generation.as_deref() {
                guard.session_store.invalidate(prof);
            }
        }
        guard.live_configs = next_live_configs;
        guard.local_ports = next_local_ports.clone();
        guard.profile_drivers = next_profile_drivers.clone();
        guard.profile_session_prefixes = next_profile_prefixes;
    }

    for (profile_name, info) in &next_local_ports {
        let driver = state.runtime.resolve_driver(profile_name).await;
        if driver.requires_mv3_extension() {
            continue;
        }
        let gen_str = info.generation.as_deref().unwrap_or_default();
        let port_opt = (info.mode == "proxy" && info.port > 0).then_some(info.port);
        if let Ok(ProxyApplyOutcome::AppliedImmediately {
            apply_status,
            apply_error,
        }) = driver
            .apply_proxy_state(profile_name, gen_str, &info.mode, port_opt)
            .await
        {
            let _ = sqlx::query(
                "UPDATE bh_local_profile_proxies
                 SET applied_generation = desired_generation,
                     apply_status = ?,
                     apply_error = ?,
                     applied_at = unixepoch(),
                     updated_at = unixepoch()
                 WHERE profile = ? AND desired_generation = ?",
            )
            .bind(&apply_status)
            .bind(&apply_error)
            .bind(profile_name)
            .bind(gen_str)
            .execute(&mut *state.db)
            .await;
        }
    }

    for item in incoming_profiles {
        let desired_running = item.desired_running;
        let profile_name = item.profile_name.as_str();
        let driver = state.runtime.resolve_driver(profile_name).await;
        let health = driver
            .inspect_profile(&state.runtime.db_path, profile_name)
            .await;
        if desired_running {
            if matches!(item.mode.as_str(), "proxy" | "direct") && !health.running {
                let res = handle_profile_start(
                    Arc::clone(state.runtime),
                    Some(profile_name.to_string()),
                    false,
                )
                .await;
                if res["status"].as_str() == Some("error") {
                    eprintln!(
                        "[daemon][WARN] desired_running=true start failed for {profile_name}: {}",
                        res["error"].as_str().unwrap_or("unknown")
                    );
                }
            }
        } else if health.running {
            let _ = handle_profile_stop(
                Arc::clone(state.runtime),
                Some(profile_name.to_string()),
                false,
            )
            .await;
        }
    }

    flush_auth_failures(state.db, state.auth_rx, state.sent_acks).await;

    let profile_states = profiles::list(state.db, &state.runtime.db_path).await?;
    let mut connected_map: HashMap<String, bool> = HashMap::new();
    let mut ext_version_map: HashMap<String, Option<String>> = HashMap::new();
    if let Some(arr) = profile_states.as_array() {
        for p in arr {
            if let Some(name) = p["name"].as_str() {
                connected_map.insert(name.to_string(), p["connected"].as_bool().unwrap_or(false));
                ext_version_map.insert(
                    name.to_string(),
                    p["extension_version"].as_str().map(str::to_string),
                );
            }
        }
    }
    for profile_name in &incoming_names {
        let driver = state.runtime.resolve_driver(profile_name).await;
        if !driver.requires_mv3_extension() {
            let health = driver
                .inspect_profile(&state.runtime.db_path, profile_name)
                .await;
            connected_map.insert(profile_name.clone(), health.connected);
        }
    }

    let statuses = profiles::proxy_status(state.db).await?;
    let mut status_by_profile: HashMap<String, Value> = HashMap::new();
    let mut ack_items: Vec<(String, String, AckProfileItem)> = Vec::new();
    if let Some(arr) = statuses.as_array() {
        for st in arr {
            let Some(profile) = st["profile"].as_str() else {
                continue;
            };
            status_by_profile.insert(profile.to_string(), st.clone());
            if !incoming_names.contains(profile) {
                continue;
            }
            let connected = connected_map.get(profile).copied().unwrap_or(false);
            let effective_status = if !connected {
                "browser_disconnected"
            } else {
                st["apply_status"].as_str().unwrap_or("pending_sync")
            };
            let effective_error = if !connected {
                Some("Browser closed or extension disconnected (connected=false)".to_string())
            } else {
                st["apply_error"].as_str().map(str::to_string)
            };
            if effective_status == "pending_sync" && st["applied_generation"].is_null() {
                continue;
            }
            let desired_gen = st["desired_generation"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let applied_gen = st["applied_generation"].as_str().map(str::to_string);
            let fingerprint = serde_json::to_string(&json!([
                desired_gen,
                applied_gen,
                effective_status,
                effective_error
            ]))?;
            if state.sent_acks.get(profile) == Some(&fingerprint) {
                continue;
            }
            ack_items.push((
                profile.to_string(),
                fingerprint,
                AckProfileItem {
                    profile_name: profile.to_string(),
                    route_ref: st["route_ref"].as_str().map(str::to_string),
                    desired_generation: desired_gen,
                    applied_generation: applied_gen,
                    apply_status: effective_status.to_string(),
                    apply_error: effective_error,
                    applied_at: None,
                    extension_version: ext_version_map.get(profile).cloned().flatten(),
                },
            ));
        }
    }

    if !ack_items.is_empty() {
        for (prof, _, _) in &ack_items {
            state.sent_acks.remove(prof);
        }
        let payload = AckPayload {
            profiles: ack_items.iter().map(|(_, _, item)| item.clone()).collect(),
        };
        let ack_res = state
            .runtime
            .control_client
            .post(format!("{}/api/browsehub/v1/ack", state.runtime.base_url))
            .header(reqwest::header::AUTHORIZATION, auth_header.as_str())
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, protocol::user_agent())
            .header(HEADER_PROTOCOL, PROTOCOL_VERSION)
            .json(&payload)
            .send()
            .await;
        match ack_res {
            Ok(resp) if resp.status().is_success() => {
                let updated = resp
                    .json::<AckResponse>()
                    .await
                    .map(|r| r.updated)
                    .unwrap_or(0);
                if updated == ack_items.len() as u64 {
                    for (prof, fp, _) in ack_items {
                        state.sent_acks.insert(prof, fp);
                    }
                }
            }
            Ok(resp) => {
                let code = resp.status();
                let hint = read_safe_error_hint(resp).await;
                eprintln!(
                    "[daemon] Failed sending ACK batch (HTTP {code}{})",
                    if hint.is_empty() {
                        String::new()
                    } else {
                        format!(": {hint}")
                    }
                );
            }
            Err(err) => {
                eprintln!(
                    "[daemon] Error sending ACK batch: {}",
                    sanitize_error_text(&err.to_string())
                );
            }
        }
    }

    // Expire overdue active downloads
    let now_ms = now_unix_ms();
    let expired_jobs: Vec<(String, String, CancellationToken)> = {
        let mut guard = state.runtime.shared.write().await;
        let expired_profiles: Vec<String> = guard
            .active_downloads
            .iter()
            .filter(|(_, job)| job.lease_until_ms <= now_ms)
            .map(|(k, _)| k.clone())
            .collect();
        let mut out = Vec::with_capacity(expired_profiles.len());
        for prof in expired_profiles {
            if let Some(job) = guard.active_downloads.remove(&prof) {
                out.push((prof, job.job_id, job.upload_cancel));
            }
        }
        out
    };
    for (_, expired_id, cancel_tok) in expired_jobs {
        cancel_tok.cancel();
        state.runtime.ingest.abort_job(&expired_id).await;
        let _ = sqlx::query(
            "UPDATE bh_local_tasks SET status='expired', updated_at=unixepoch() WHERE job_id=?",
        )
        .bind(&expired_id)
        .execute(&mut *state.db)
        .await;
    }

    for item in incoming_profiles {
        let profile_name = item.profile_name.as_str();
        let connected = connected_map.get(profile_name).copied().unwrap_or(false);
        if !connected {
            continue;
        }
        let Some(st) = status_by_profile.get(profile_name) else {
            continue;
        };
        let is_applied = matches!(st["mode"].as_str(), Some("proxy" | "direct"))
            && st["apply_status"].as_str() == Some("applied")
            && st["desired_generation"].is_string()
            && st["applied_generation"] == st["desired_generation"];
        if !is_applied {
            continue;
        }

        let (has_active, tier2_ready) = {
            let guard = state.runtime.shared.read().await;
            (
                guard.active_downloads.contains_key(profile_name),
                guard.tier2_ready_profiles.contains(profile_name),
            )
        };
        if has_active {
            continue;
        }

        let claim = NextTaskRequest {
            profile_name: profile_name.to_string(),
            route_pool_key: route_pool_key.clone(),
            lease_seconds: DEFAULT_DOWNLOAD_LEASE_SECS,
            applied_generation: st["applied_generation"].as_str().map(str::to_string),
            allowed_operations: vec!["fetch_binary".to_string(), "fetch_text".to_string()],
        };

        let next_resp: NextTaskResponse =
            if let Some(rpc) = state.runtime.control_rpc.as_ref().filter(|_| using_rpc) {
                let claim_val = serde_json::to_value(&claim)?;
                match rpc.call("browsehub:next", claim_val).await {
                    Ok(reply) if reply.status() == reqwest::StatusCode::OK => {
                        match serde_json::from_value(reply.body) {
                            Ok(parsed) => parsed,
                            Err(_) => continue,
                        }
                    }
                    _ => continue,
                }
            } else {
                let Ok(response) = state
                    .runtime
                    .control_client
                    .post(format!(
                        "{}/api/browsehub/v1/tasks/next",
                        state.runtime.base_url
                    ))
                    .header(reqwest::header::AUTHORIZATION, auth_header.as_str())
                    .header(reqwest::header::ACCEPT, "application/json")
                    .header(reqwest::header::USER_AGENT, protocol::user_agent())
                    .header(HEADER_PROTOCOL, PROTOCOL_VERSION)
                    .json(&claim)
                    .send()
                    .await
                else {
                    continue;
                };
                if response.status() == reqwest::StatusCode::NO_CONTENT
                    || !response.status().is_success()
                {
                    continue;
                }
                let Ok(parsed) = response.json::<NextTaskResponse>().await else {
                    continue;
                };
                parsed
            };

        let Some(task) = next_resp.task else {
            continue;
        };
        let job_id = task.id.clone();
        let source_url = task.target_url.clone();
        let server_lease_attempt = task.lease_attempt.max(1);

        let allow_private = env::bool_flag("ALLOW_PRIVATE_TARGETS");
        if let Err(err) = protocol::validate_outbound_url(&source_url, allow_private) {
            send_download_fail(
                Arc::clone(state.runtime),
                job_id,
                profile_name.to_string(),
                server_lease_attempt,
                "source_unavailable".to_string(),
                Some(format!("ssrf_rejected: {err}")),
                false,
                false,
            )
            .await;
            continue;
        }

        let driver = state.runtime.resolve_driver(profile_name).await;
        let uses_mv3 = driver.requires_mv3_extension();

        let preferred_tier = task
            .context_payload
            .get("preferred_tier")
            .and_then(Value::as_str)
            .unwrap_or("mv3_loopback");
        if uses_mv3
            && matches!(preferred_tier, "chrome_downloads" | "downloads_api")
            && !tier2_ready
        {
            send_download_fail(
                Arc::clone(state.runtime),
                job_id,
                profile_name.to_string(),
                server_lease_attempt,
                "source_unavailable".to_string(),
                Some("tier2_download_dir_not_confirmed_restart_required".to_string()),
                true,
                false,
            )
            .await;
            continue;
        }

        let max_bytes = task.max_bytes.max(1);
        let s3_part_size_bytes = task
            .s3_part_size_bytes
            .unwrap_or(multipart_upload::PART_BYTES as u64);
        let s3_max_bytes = max_bytes.min(
            task.s3_max_bytes
                .filter(|&v| v > 0)
                .unwrap_or(multipart_upload::MAX_BYTES),
        );
        let operation_kind = task.operation_kind.clone();
        let allow_html = task.allow_html;
        let cp_key = task.challenge_profile_key.as_deref().or_else(|| {
            profile_default_challenge
                .get(profile_name)
                .and_then(|o| o.as_deref())
        });
        let challenge_profile = resolve_challenge_profile(challenge_profiles, cp_key);
        let detector = Arc::new(
            ChallengeDetector::from_profile(&challenge_profile)
                .unwrap_or_else(|_| ChallengeDetector::default_neutral()),
        );

        let referer_url = task.referer_url.clone();
        let expected_filename = task.expected_filename.clone();
        let allowed_redirect_hosts: Vec<String> = task
            .allowed_redirect_hosts
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        let now_ms = now_unix_ms();
        let lease_until_ms = task
            .lease_until
            .as_deref()
            .and_then(parse_rfc3339_to_unix_ms)
            .unwrap_or_else(|| now_ms + DEFAULT_DOWNLOAD_LEASE_SECS * 1000);
        let ttl_ms = lease_until_ms.saturating_sub(now_ms).max(30_000);
        let lease_attempt = state.runtime.next_lease_attempt();
        let lease_token = generate_lease_token();

        let (mode, upload_reg, relative_filename, transport_tier) = if !uses_mv3 {
            ("driver_direct".to_string(), None, None, "browser_download")
        } else if matches!(preferred_tier, "chrome_downloads" | "downloads_api") {
            (
                "downloads_api".to_string(),
                None,
                Some(format!("browsehub-jobs/{job_id}.bin")),
                "chrome_downloads",
            )
        } else {
            match state
                .runtime
                .ingest
                .register_job_with_options(
                    &job_id,
                    profile_name,
                    lease_attempt,
                    max_bytes,
                    Duration::from_millis(ttl_ms),
                    allow_html,
                    Arc::clone(&detector),
                )
                .await
            {
                Ok(reg) => ("mv3_loopback".to_string(), Some(reg), None, "mv3_loopback"),
                Err(err) => {
                    eprintln!("[daemon] Failed registering ingest job {job_id}: {err}");
                    continue;
                }
            }
        };

        upsert_download_task_record(
            state.db,
            &job_id,
            profile_name,
            &source_url,
            "leased",
            None,
            None,
            None,
            expected_filename.as_deref(),
            None,
            Some(transport_tier),
        )
        .await;

        let mut guard = state.runtime.shared.write().await;
        let broker_mode = SessionBrokerMode::from_env();
        let local_proxy_info = guard.local_ports.get(profile_name).cloned();
        let broker_session = if broker_mode != SessionBrokerMode::BrowserOnly
            && matches!(mode.as_str(), "mv3_loopback" | "driver_direct")
        {
            let expected_gen = local_proxy_info
                .as_ref()
                .and_then(|p| p.generation.as_deref());
            guard.session_store.get_valid(profile_name, expected_gen)
        } else {
            None
        };
        let job_cancel = CancellationToken::new();
        let will_start_direct = broker_session.is_some() || !uses_mv3;
        guard.active_downloads.insert(
            profile_name.to_string(),
            ActiveDownloadJob {
                job_id: job_id.clone(),
                lease_attempt,
                server_lease_attempt,
                lease_token,
                source_url: source_url.clone(),
                referer_url: referer_url.clone(),
                expected_filename: expected_filename.clone(),
                allowed_redirect_hosts: allowed_redirect_hosts.clone(),
                max_bytes,
                s3_part_size_bytes,
                s3_max_bytes,
                operation_kind: operation_kind.clone(),
                allow_html,
                challenge_profile: challenge_profile.clone(),
                mode: mode.clone(),
                upload: upload_reg,
                relative_filename,
                lease_until_ms,
                last_heartbeat_ms: now_ms,
                uploading: will_start_direct,
                upload_cancel: job_cancel.clone(),
                bytes_sent: 0,
                observed_filename: None,
                observed_content_type: None,
            },
        );
        drop(guard);

        let cookie_domain = profile_cookie_domains
            .get(profile_name)
            .and_then(|v| v.first().cloned());

        if let Some(session) = broker_session {
            let rt = Arc::clone(state.runtime);
            let drv = Arc::clone(&driver);
            let prof = profile_name.to_string();
            let proxy_mode = local_proxy_info
                .as_ref()
                .map(|p| p.mode.clone())
                .unwrap_or_else(|| "direct".to_string());
            let proxy_port = local_proxy_info
                .as_ref()
                .filter(|p| p.mode == "proxy" && p.port > 0)
                .map(|p| p.port);
            let proxy_gen = local_proxy_info.and_then(|p| p.generation);
            tokio::spawn(run_session_broker_download(
                rt,
                drv,
                job_id,
                prof,
                lease_attempt,
                server_lease_attempt,
                operation_kind,
                source_url,
                referer_url,
                expected_filename,
                allowed_redirect_hosts,
                max_bytes,
                s3_part_size_bytes,
                s3_max_bytes,
                lease_until_ms,
                proxy_mode,
                proxy_port,
                proxy_gen,
                session,
                broker_mode,
                allow_html,
                challenge_profile,
                cookie_domain,
                job_cancel,
            ));
        } else if !uses_mv3 {
            let rt = Arc::clone(state.runtime);
            let drv = Arc::clone(&driver);
            let prof = profile_name.to_string();
            let proxy_mode = local_proxy_info
                .as_ref()
                .map(|p| p.mode.clone())
                .unwrap_or_else(|| "direct".to_string());
            let proxy_port = local_proxy_info
                .as_ref()
                .filter(|p| p.mode == "proxy" && p.port > 0)
                .map(|p| p.port);
            let proxy_gen = local_proxy_info.and_then(|p| p.generation);
            tokio::spawn(run_driver_download(
                rt,
                drv,
                job_id,
                prof,
                lease_attempt,
                server_lease_attempt,
                operation_kind,
                source_url,
                referer_url,
                expected_filename,
                max_bytes,
                s3_part_size_bytes,
                s3_max_bytes,
                lease_until_ms,
                proxy_mode,
                proxy_port,
                proxy_gen,
                allow_html,
                challenge_profile,
                cookie_domain,
                job_cancel,
            ));
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_session_broker_download(
    rt: Arc<DaemonRuntime>,
    driver: Arc<dyn BrowserDriver>,
    job_id: String,
    profile: String,
    lease_attempt: u64,
    server_lease_attempt: u64,
    operation_kind: String,
    source_url: String,
    referer_url: Option<String>,
    expected_filename: Option<String>,
    allowed_redirect_hosts: Vec<String>,
    max_bytes: u64,
    s3_part_size_bytes: u64,
    s3_max_bytes: u64,
    lease_until_ms: u64,
    proxy_mode: String,
    local_proxy_port: Option<u16>,
    proxy_generation: Option<String>,
    session: session_broker::ProfileSession,
    broker_mode: SessionBrokerMode,
    allow_html: bool,
    challenge_profile: ChallengeProfile,
    cookie_domain: Option<String>,
    cancel: CancellationToken,
) {
    let staging_path = rt
        .ingest
        .staging_dir()
        .join(format!("{job_id}.{lease_attempt}.broker.part"));
    let ca_bundle = session_broker::locate_trusted_ca_bundle();
    let allow_private = env::bool_flag("ALLOW_PRIVATE_TARGETS");

    let outcome = session_broker::download_to_staging_with_session(
        &BrokerDownloadRequest {
            source_url: &source_url,
            referer_url: referer_url.as_deref(),
            allowed_redirect_hosts: &allowed_redirect_hosts,
            max_bytes,
            local_proxy_port,
            ca_bundle_path: ca_bundle.as_deref(),
            session: &session,
            dest_path: &staging_path,
            allow_html,
            challenge_profile: &challenge_profile,
            allow_private_targets: allow_private,
        },
        &cancel,
    )
    .await;

    let mut fallback_to_direct_driver = false;

    match outcome {
        Ok(BrokerDownloadOutcome::Downloaded {
            bytes_written,
            sha256,
            content_type,
            filename,
        }) => {
            let final_name = filename.or(expected_filename);
            let committed = CommittedUpload {
                job_id: job_id.clone(),
                profile: profile.clone(),
                staging_path,
                size_bytes: bytes_written,
                sha256_hex: sha256,
                filename: final_name.clone(),
                content_type: content_type.clone(),
            };
            let transfer_mode = if driver.requires_mv3_extension() {
                "mv3_loopback"
            } else {
                "session_broker"
            };
            run_staged_upload_task(
                rt,
                profile,
                job_id,
                lease_attempt,
                server_lease_attempt,
                committed,
                s3_part_size_bytes,
                s3_max_bytes,
                transfer_mode,
                final_name,
                content_type,
                cancel,
                lease_until_ms,
            )
            .await;
            return;
        }
        Ok(BrokerDownloadOutcome::ChallengeRequired) => {
            let _ = fs::remove_file(&staging_path);
            let mut guard = rt.shared.write().await;
            guard.session_store.invalidate(&profile);
            if broker_mode == SessionBrokerMode::BrokerOnly {
                if guard
                    .active_downloads
                    .get(&profile)
                    .is_some_and(|j| j.job_id == job_id && j.lease_attempt == lease_attempt)
                {
                    guard.active_downloads.remove(&profile);
                }
                drop(guard);
                send_download_fail(
                    rt,
                    job_id,
                    profile,
                    server_lease_attempt,
                    "challenge_blocked".to_string(),
                    Some("session_broker_challenge_blocked".to_string()),
                    true,
                    false,
                )
                .await;
                return;
            } else if !driver.requires_mv3_extension() {
                fallback_to_direct_driver = true;
            } else if let Some(job) = guard.active_downloads.get_mut(&profile)
                && job.job_id == job_id
                && job.lease_attempt == lease_attempt
            {
                job.uploading = false;
            }
        }
        Ok(BrokerDownloadOutcome::FallbackRecommended(reason)) => {
            let _ = fs::remove_file(&staging_path);
            eprintln!(
                "[session-broker:{profile}] fallback to driver ({}) for {job_id}: {reason}",
                driver.kind()
            );
            let mut guard = rt.shared.write().await;
            if broker_mode == SessionBrokerMode::BrokerOnly {
                if guard
                    .active_downloads
                    .get(&profile)
                    .is_some_and(|j| j.job_id == job_id && j.lease_attempt == lease_attempt)
                {
                    guard.active_downloads.remove(&profile);
                }
                drop(guard);
                send_download_fail(
                    rt,
                    job_id,
                    profile,
                    server_lease_attempt,
                    "source_unavailable".to_string(),
                    Some(reason),
                    true,
                    false,
                )
                .await;
                return;
            } else if !driver.requires_mv3_extension() {
                fallback_to_direct_driver = true;
            } else if let Some(job) = guard.active_downloads.get_mut(&profile)
                && job.job_id == job_id
                && job.lease_attempt == lease_attempt
            {
                job.uploading = false;
            }
        }
        Err(err) => {
            let _ = fs::remove_file(&staging_path);
            eprintln!("[session-broker:{profile}] error for {job_id}: {err}");
            if !driver.requires_mv3_extension() {
                fallback_to_direct_driver = true;
            } else {
                let mut guard = rt.shared.write().await;
                if let Some(job) = guard.active_downloads.get_mut(&profile)
                    && job.job_id == job_id
                    && job.lease_attempt == lease_attempt
                {
                    job.uploading = false;
                }
            }
        }
    }

    if fallback_to_direct_driver {
        run_driver_download(
            rt,
            driver,
            job_id,
            profile,
            lease_attempt,
            server_lease_attempt,
            operation_kind,
            source_url,
            referer_url,
            expected_filename,
            max_bytes,
            s3_part_size_bytes,
            s3_max_bytes,
            lease_until_ms,
            proxy_mode,
            local_proxy_port,
            proxy_generation,
            allow_html,
            challenge_profile,
            cookie_domain,
            cancel,
        )
        .await;
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn parse_rfc3339_to_unix_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    let s = s.strip_suffix('Z').or_else(|| s.strip_suffix('z'))?;
    let (date_part, time_part) = s.split_once('T').or_else(|| s.split_once('t'))?;
    let mut d = date_part.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let (hms, frac) = match time_part.split_once('.') {
        Some((h, f)) => (h, f),
        None => (time_part, ""),
    };
    let mut t = hms.split(':');
    let hour: u64 = t.next()?.parse().ok()?;
    let min: u64 = t.next()?.parse().ok()?;
    let sec: u64 = t.next()?.parse().ok()?;
    if t.next().is_some() || hour > 23 || min > 59 || sec > 60 {
        return None;
    }

    let mut ms: u64 = 0;
    if !frac.is_empty() {
        let digits: Vec<u8> = frac
            .bytes()
            .take(3)
            .take_while(|b| b.is_ascii_digit())
            .collect();
        for (i, b) in digits.iter().enumerate() {
            let mult = match i {
                0 => 100,
                1 => 10,
                _ => 1,
            };
            ms += ((*b - b'0') as u64) * mult;
        }
    }

    let y = if month <= 2 { year - 1 } else { year };
    let m = if month <= 2 {
        month as i64 + 9
    } else {
        month as i64 - 3
    };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * m + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era * 146_097 + doe - 719_468;
    if days_since_epoch < 0 {
        return None;
    }
    let total_secs = (days_since_epoch as u64) * 86_400 + hour * 3600 + min * 60 + sec;
    Some(total_secs * 1000 + ms)
}

async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            res = tokio::signal::ctrl_c() => res?,
            _ = sigterm.recv() => {}
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await?;
        Ok(())
    }
}

pub async fn run(opts: DaemonOptions) -> Result<()> {
    harden_process();
    let base_url = validate_server_url(&opts.server_url, opts.allow_insecure_http)?;
    let validated_bypass = validate_bypass_list(&opts.bypass_list)?;

    let sock_path = local_control::endpoint(&opts.db_path, opts.socket_path);
    #[cfg(windows)]
    ensure!(
        opts.default_driver == DriverKind::YandexMv3 && opts.chromium_bin.is_none(),
        "Windows supports yandex_mv3 driver only"
    );
    let lock_path = opts.db_path.with_extension("sync.lock");
    let staging_dir = opts
        .db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("downloads");

    let _lock = acquire_sync_lock(&lock_path)?;
    if let Some(policy_warn) = profiles::inspect_default_managed_policy().warning_summary() {
        eprintln!("[daemon][WARN] {policy_warn}");
    }
    let mut db = connect_db(opts.db_path.clone()).await?;

    let control_client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(opts.fetch_timeout_ms.max(500)))
        .build()?;
    let control_rpc = if opts.centrifugo {
        Some(ControlRpc::start(
            "browsehub",
            &base_url,
            opts.token.clone(),
            Duration::from_millis(opts.fetch_timeout_ms.clamp(500, 3000)),
        )?)
    } else {
        None
    };

    let upload_client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .build()?;

    let profile_cfg = ProfileConfig::from_env();
    let ingest = IngestServer::start(staging_dir, profile_cfg.extension_origin).await?;
    let (auth_tx, mut auth_rx) = mpsc::unbounded_channel();
    let (db_tx, mut db_rx) = mpsc::unbounded_channel();
    let mut proxy_manager = ProxyManager::new(auth_tx);
    let shared = Arc::new(RwLock::new(DaemonSharedState::default()));
    let drivers = build_driver_registry(
        opts.default_driver,
        opts.browser.clone(),
        opts.chromium_bin.clone(),
        &opts.db_path,
    );
    let runtime = Arc::new(DaemonRuntime {
        shared: Arc::clone(&shared),
        ingest,
        db_path: opts.db_path.clone(),
        base_url: base_url.clone(),
        token: opts.token.clone(),
        control_client,
        control_rpc,
        s3_multipart: opts.s3_multipart,
        upload_client,
        upload_heartbeat_interval: DEFAULT_UPLOAD_HEARTBEAT_INTERVAL,
        db_tx,
        lease_seq: AtomicU64::new(1),
        drivers,
        max_open_profiles: opts.max_open_profiles.max(1),
        profile_ops_lock: tokio::sync::Mutex::new(()),
    });

    let sock_cancel = CancellationToken::new();
    let sock_task = spawn_local_server(&sock_path, Arc::clone(&runtime), sock_cancel.clone())?;

    let mut sent_acks = HashMap::new();
    let mut created_profiles = HashSet::new();
    let mut reconciled_prefs = HashSet::new();
    let mut prefs_blocked_while_running = HashSet::new();

    let mut state = SyncState {
        db: &mut db,
        db_path: &opts.db_path,
        runtime: &runtime,
        bypass_list: &validated_bypass,
        proxy_manager: &mut proxy_manager,
        auth_rx: &mut auth_rx,
        db_rx: &mut db_rx,
        sent_acks: &mut sent_acks,
        created_profiles: &mut created_profiles,
        reconciled_prefs: &mut reconciled_prefs,
        prefs_blocked_while_running: &mut prefs_blocked_while_running,
    };

    if opts.once {
        let res = sync_once(&mut state).await;
        sock_cancel.cancel();
        let _ = sock_task.await;
        runtime.drivers.shutdown_all().await;
        runtime.ingest.shutdown().await;
        state.proxy_manager.shutdown().await;
        return res;
    }

    let base_interval = Duration::from_millis(opts.interval_ms.max(100));
    let mut current_backoff = base_interval;

    let mut shutdown = std::pin::pin!(shutdown_signal());

    loop {
        let (sleep_dur, sync_healthy) = match sync_once(&mut state).await {
            Ok(()) => {
                current_backoff = base_interval;
                let interval = if runtime
                    .control_rpc
                    .as_ref()
                    .is_some_and(|rpc| rpc.push_active())
                {
                    base_interval.max(PUSH_RECONCILE_INTERVAL)
                } else {
                    base_interval
                };
                (interval, true)
            }
            Err(sync_err) => {
                eprintln!("[daemon] {}", sanitize_error_text(&sync_err.to_string()));
                let retry_after = sync_err
                    .downcast_ref::<SyncHttpError>()
                    .and_then(|e| e.retry_after);
                current_backoff = next_sync_backoff(current_backoff, base_interval, retry_after);
                (current_backoff, false)
            }
        };

        let now = tokio::time::Instant::now();
        let mut deadline = now + sleep_dur;
        let earliest_push_sync = now + base_interval.min(Duration::from_secs(1));
        loop {
            tokio::select! {
                result = &mut shutdown => {
                    sock_cancel.cancel();
                    let _ = sock_task.await;
                    runtime.drivers.shutdown_all().await;
                    runtime.ingest.shutdown().await;
                    state.proxy_manager.shutdown().await;
                    return result;
                }
                maybe_auth = state.auth_rx.recv() => {
                    if let Some(evt) = maybe_auth {
                        let _ = sqlx::query(
                            "UPDATE bh_local_profile_proxies
                             SET apply_status = 'proxy_auth_failed',
                                 apply_error = ?,
                                 applied_generation = COALESCE(applied_generation, desired_generation),
                                 updated_at = unixepoch()
                             WHERE profile = ? AND desired_generation = ?",
                        )
                        .bind(&evt.detail)
                        .bind(&evt.profile)
                        .bind(&evt.generation)
                        .execute(&mut *state.db)
                        .await;
                        state.sent_acks.remove(&evt.profile);
                        flush_auth_failures(state.db, state.auth_rx, state.sent_acks).await;
                    }
                }
                maybe_db = state.db_rx.recv() => {
                    if let Some(upd) = maybe_db {
                        apply_download_db_update(state.db, &upd).await;
                        flush_download_db_updates(state.db, state.db_rx).await;
                        if sync_healthy && runtime.control_rpc.as_ref().is_some_and(|rpc| rpc.push_active())
                            && matches!(upd.status, "uploaded" | "failed" | "expired") {
                            deadline = deadline.min(earliest_push_sync);
                        }
                    }
                }
                _ = async {
                    if let Some(rpc) = &runtime.control_rpc {
                        rpc.wait_for_push().await;
                    }
                }, if sync_healthy && runtime.control_rpc.is_some() && deadline > earliest_push_sync => {
                    deadline = earliest_push_sync;
                }
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_backoff_respects_retry_after_without_shortening_or_exceeding_the_cap() {
        let secs = Duration::from_secs;
        let base = secs(2);
        let mut delay = base;
        for (hint, expected) in [
            (None, 4),
            (Some(12), 12),
            (Some(1), 24),
            (Some(0), 48),
            (None, 60),
        ] {
            delay = next_sync_backoff(delay, base, hint.map(secs));
            assert_eq!(delay, secs(expected));
        }
        assert_eq!(next_sync_backoff(base, base, Some(secs(3600))), secs(60));
        assert_eq!(next_sync_backoff(Duration::ZERO, base, None), base);
    }

    #[test]
    fn sanitize_upload_basename_strips_paths_and_rejects_internal_staging_names() {
        assert_eq!(
            sanitize_upload_basename(r"C:\Users\op\Downloads\estimate.pdf", "job-1"),
            Some("estimate.pdf".to_string())
        );
        assert_eq!(sanitize_upload_basename("job-1.bin", "job-1"), None);
        assert_eq!(sanitize_upload_basename("job-1.part", "job-1"), None);
        assert_eq!(sanitize_upload_basename("..", "job-1"), None);
    }

    #[test]
    fn validate_server_url_enforces_https_outside_loopback_and_strips_api_suffix() {
        assert_eq!(
            validate_server_url("https://hub.example.test/api/browsehub/v1/", false).unwrap(),
            "https://hub.example.test"
        );
        assert_eq!(
            validate_server_url("http://127.0.0.1:8080/", false).unwrap(),
            "http://127.0.0.1:8080"
        );
        assert!(validate_server_url("http://hub.example.test/", false).is_err());
        assert!(validate_server_url("http://hub.example.test/", true).is_ok());
    }

    #[test]
    fn validate_bypass_list_rejects_negated_loopback() {
        assert!(validate_bypass_list(&["<-loopback>".to_string()]).is_err());
        assert!(validate_bypass_list(&["localhost".to_string()]).is_ok());
    }

    #[test]
    fn parse_rfc3339_to_unix_ms_parses_utc_timestamps() {
        assert_eq!(
            parse_rfc3339_to_unix_ms("2026-12-11T17:00:00Z"),
            Some(1_797_008_400_000)
        );
        assert_eq!(
            parse_rfc3339_to_unix_ms("2026-12-11T17:00:00.250Z"),
            Some(1_797_008_400_250)
        );
    }
}

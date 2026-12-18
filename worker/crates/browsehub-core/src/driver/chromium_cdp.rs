use crate::challenge::{ChallengeDetector, ChallengeInput, Verdict};
use crate::{env, os};
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use rand::TryRng as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore, broadcast};

use super::cdp_pipe::{CdpEvent, CdpPipeClient, CdpPipeConfig, extract_spki_hashes_from_pem_file};
use super::chips::ChipsCookieJar;
use super::{
    BoxFuture, BrowserDriver, DriverDownloadError, DriverDownloadOutcome, DriverDownloadRequest,
    DriverKind, DriverProfileContext, DriverProfileHealth, DriverStagedDownload, ProxyApplyOutcome,
};

pub const DEFAULT_MAX_CONCURRENT_CONTEXTS: usize = 4;
pub const MIN_CONCURRENT_CONTEXTS: usize = 1;
pub const MAX_CONCURRENT_CONTEXTS: usize = 32;
pub const DEFAULT_MAX_TASKS_PER_SHARD: u64 = 100;
pub const DEFAULT_NAVIGATION_TIMEOUT: Duration = Duration::from_secs(45);
pub const DEFAULT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
pub const DEFAULT_CHALLENGE_TIMEOUT: Duration = Duration::from_secs(45);

const DEFAULT_WINDOW_SIZE: (u32, u32) = (1366, 768);
const CDP_CONTROL_TIMEOUT: Duration = Duration::from_secs(15);
const ABORTED_DOWNLOAD_GRACE: Duration = Duration::from_secs(5);
const UNEXPECTED_HTML_REDIRECT_GRACE: Duration = Duration::from_secs(3);
const MAX_CHALLENGE_HOPS: usize = 5;
const DOWNLOAD_FILE_POLL_ATTEMPTS: usize = 20;
const DOWNLOAD_FILE_POLL_DELAY: Duration = Duration::from_millis(50);

#[cfg(unix)]
const DEFAULT_CHROMIUM_CANDIDATES: &[&str] = &[
    "/usr/bin/google-chrome",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
    "/snap/bin/chromium",
];

type SingleflightKey = (String, String);
type SingleflightMap = Arc<Mutex<HashMap<SingleflightKey, Arc<Notify>>>>;

/// Runtime configuration for `ChromiumCdpDriver`.
#[derive(Debug, Clone)]
pub struct ChromiumCdpConfig {
    pub binary: Option<PathBuf>,
    pub ca_pem_path: Option<PathBuf>,
    pub max_concurrent_contexts: usize,
    pub max_tasks_per_shard: u64,
    pub navigation_timeout: Duration,
    pub download_timeout: Duration,
    pub challenge_timeout: Duration,
    pub shard_root_dir: PathBuf,
}

impl Default for ChromiumCdpConfig {
    fn default() -> Self {
        Self::from_env(env::temp_dir().join("browsehub-cdp-shards"))
    }
}

impl ChromiumCdpConfig {
    pub fn from_env(shard_root_dir: PathBuf) -> Self {
        let max_concurrent_contexts = env::var("CDP_MAX_CONCURRENCY")
            .and_then(|raw| raw.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_MAX_CONCURRENT_CONTEXTS)
            .clamp(MIN_CONCURRENT_CONTEXTS, MAX_CONCURRENT_CONTEXTS);

        Self {
            binary: None,
            ca_pem_path: None,
            max_concurrent_contexts,
            max_tasks_per_shard: DEFAULT_MAX_TASKS_PER_SHARD,
            navigation_timeout: DEFAULT_NAVIGATION_TIMEOUT,
            download_timeout: DEFAULT_DOWNLOAD_TIMEOUT,
            challenge_timeout: DEFAULT_CHALLENGE_TIMEOUT,
            shard_root_dir,
        }
    }

    pub fn for_db_path(db_path: &Path) -> Self {
        Self::from_env(db_path.with_extension("cdp-shards"))
    }

    pub fn resolve_binary(&self) -> Option<PathBuf> {
        resolve_chromium_binary(self.binary.as_deref())
    }

    pub fn resolve_ca_pem_path(&self) -> Option<PathBuf> {
        resolve_ca_pem_path(self.ca_pem_path.as_deref())
    }
}

#[derive(Debug, Clone)]
struct ProfileBindingState {
    generation: Option<String>,
    mode: String,
    local_proxy_port: Option<u16>,
    started: bool,
    last_error: Option<String>,
}

impl ProfileBindingState {
    fn live_generation(&self) -> Option<&str> {
        let bound = self.mode == "direct"
            || (self.mode == "proxy" && self.local_proxy_port.is_some_and(|port| port > 0));
        if !self.started || !bound || self.last_error.is_some() {
            return None;
        }
        self.generation.as_deref().filter(|value| !value.is_empty())
    }
}

impl Default for ProfileBindingState {
    fn default() -> Self {
        Self {
            generation: None,
            mode: "unconfigured".to_string(),
            local_proxy_port: None,
            started: false,
            last_error: None,
        }
    }
}

struct ShardHandle {
    shard_id: u64,
    client: Arc<CdpPipeClient>,
    user_data_dir: PathBuf,
    user_agent: Option<String>,
    started_at: Instant,
    cleaned: AtomicBool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProxyBindingSignature {
    mode: String,
    local_proxy_port: Option<u16>,
    proxy_generation: Option<String>,
}

struct ProfileContextEntry {
    shard_id: u64,
    client: Arc<CdpPipeClient>,
    browser_context_id: String,
    download_dir: PathBuf,
    proxy_signature: ProxyBindingSignature,
}

struct SavedProfileCookies {
    proxy_signature: ProxyBindingSignature,
    cookies: Vec<Value>,
}

impl ShardHandle {
    async fn shutdown_and_cleanup(&self) {
        self.client.shutdown().await;
        if !self.cleaned.swap(true, Ordering::SeqCst) {
            let _ = fs::remove_dir_all(&self.user_data_dir);
        }
    }
}

impl Drop for ShardHandle {
    fn drop(&mut self) {
        if !self.cleaned.swap(true, Ordering::SeqCst) {
            let _ = fs::remove_dir_all(&self.user_data_dir);
        }
    }
}

struct ActiveShard {
    handle: Arc<ShardHandle>,
    tasks_executed: u64,
}

#[derive(Default)]
struct CdpShardState {
    shard: Option<ActiveShard>,
}

struct SingleflightGuard {
    map: SingleflightMap,
    key: SingleflightKey,
    notify: Arc<Notify>,
    released: bool,
}

impl SingleflightGuard {
    async fn acquire(
        map: SingleflightMap,
        key: SingleflightKey,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Self> {
        loop {
            if cancel.is_cancelled() {
                bail!("download cancelled while waiting on singleflight gate");
            }

            let wait_fut = {
                let mut guard = map.lock().await;
                if let Some(existing) = guard.get(&key) {
                    let mut notified = Box::pin(Arc::clone(existing).notified_owned());
                    notified.as_mut().enable();
                    Some(notified)
                } else {
                    let notify = Arc::new(Notify::new());
                    guard.insert(key.clone(), Arc::clone(&notify));
                    return Ok(Self {
                        map: Arc::clone(&map),
                        key,
                        notify,
                        released: false,
                    });
                }
            };

            if let Some(notified) = wait_fut {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        bail!("download cancelled while waiting on singleflight gate");
                    }
                    _ = notified => {}
                }
            }
        }
    }

    async fn release(mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let mut guard = self.map.lock().await;
        if let Some(current) = guard.get(&self.key)
            && Arc::ptr_eq(current, &self.notify)
        {
            guard.remove(&self.key);
        }
        drop(guard);
        self.notify.notify_waiters();
    }
}

impl Drop for SingleflightGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        if let Ok(mut guard) = self.map.try_lock() {
            if let Some(current) = guard.get(&self.key)
                && Arc::ptr_eq(current, &self.notify)
            {
                guard.remove(&self.key);
            }
            drop(guard);
            self.notify.notify_waiters();
        } else {
            let map = Arc::clone(&self.map);
            let key = self.key.clone();
            let notify = Arc::clone(&self.notify);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let mut guard = map.lock().await;
                    if let Some(current) = guard.get(&key)
                        && Arc::ptr_eq(current, &notify)
                    {
                        guard.remove(&key);
                    }
                    drop(guard);
                    notify.notify_waiters();
                });
            }
        }
    }
}

struct TargetCleanupGuard {
    client: Arc<CdpPipeClient>,
    target_id: String,
    disarmed: bool,
}

impl TargetCleanupGuard {
    fn new(client: Arc<CdpPipeClient>, target_id: String) -> Self {
        Self {
            client,
            target_id,
            disarmed: false,
        }
    }

    async fn cleanup(mut self) {
        self.disarmed = true;
        let _ = self
            .client
            .send_with_timeout(
                "Target.closeTarget",
                json!({ "targetId": self.target_id }),
                None,
                CDP_CONTROL_TIMEOUT,
            )
            .await;
    }
}

impl Drop for TargetCleanupGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        self.disarmed = true;
        let client = Arc::clone(&self.client);
        let target_id = self.target_id.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = client
                    .send_with_timeout(
                        "Target.closeTarget",
                        json!({ "targetId": target_id }),
                        None,
                        CDP_CONTROL_TIMEOUT,
                    )
                    .await;
            });
        }
    }
}

enum NavigationResult {
    FileDownload {
        guid: String,
        suggested_filename: Option<String>,
        content_type: Option<String>,
        final_url: String,
    },
    InlineDocument {
        bytes: Vec<u8>,
        content_type: Option<String>,
        content_disposition_filename: Option<String>,
        final_url: String,
        status: Option<u16>,
    },
}

/// Concrete `BrowserDriver` running a sharded headless Chromium process over
/// `--remote-debugging-pipe` with per-profile persistent `BrowserContext`s.
pub struct ChromiumCdpDriver {
    config: ChromiumCdpConfig,
    resolved_binary: Option<PathBuf>,
    spki_hashes: Vec<String>,
    shard_state: Arc<Mutex<CdpShardState>>,
    profile_contexts: Arc<Mutex<HashMap<String, ProfileContextEntry>>>,
    profile_cookies: Arc<RwLock<HashMap<String, SavedProfileCookies>>>,
    concurrency_semaphore: Arc<Semaphore>,
    singleflight: SingleflightMap,
    profiles: RwLock<HashMap<String, ProfileBindingState>>,
}

impl ChromiumCdpDriver {
    pub fn new(mut config: ChromiumCdpConfig) -> Self {
        config.max_concurrent_contexts = config
            .max_concurrent_contexts
            .clamp(MIN_CONCURRENT_CONTEXTS, MAX_CONCURRENT_CONTEXTS);
        if config.max_tasks_per_shard == 0 {
            config.max_tasks_per_shard = DEFAULT_MAX_TASKS_PER_SHARD;
        }
        if config.challenge_timeout.is_zero() {
            config.challenge_timeout = DEFAULT_CHALLENGE_TIMEOUT;
        }

        let resolved_binary = config.resolve_binary();
        let spki_hashes = config
            .resolve_ca_pem_path()
            .and_then(|pem_path| extract_spki_hashes_from_pem_file(&pem_path).ok())
            .unwrap_or_default();

        let semaphore = Arc::new(Semaphore::new(config.max_concurrent_contexts));

        Self {
            config,
            resolved_binary,
            spki_hashes,
            shard_state: Arc::new(Mutex::new(CdpShardState::default())),
            profile_contexts: Arc::new(Mutex::new(HashMap::new())),
            profile_cookies: Arc::new(RwLock::new(HashMap::new())),
            concurrency_semaphore: semaphore,
            singleflight: Arc::new(Mutex::new(HashMap::new())),
            profiles: RwLock::new(HashMap::new()),
        }
    }

    pub fn for_db_path(db_path: &Path) -> Self {
        Self::new(ChromiumCdpConfig::for_db_path(db_path))
    }

    pub fn config(&self) -> &ChromiumCdpConfig {
        &self.config
    }

    pub fn spki_hashes(&self) -> &[String] {
        &self.spki_hashes
    }

    pub async fn is_shard_alive(&self) -> bool {
        let state = self.shard_state.lock().await;
        state
            .shard
            .as_ref()
            .is_some_and(|active| active.handle.client.is_alive())
    }

    fn effective_binary(&self) -> Option<PathBuf> {
        self.resolved_binary
            .clone()
            .or_else(|| self.config.resolve_binary())
    }

    async fn ensure_shard(&self, increment_task: bool) -> Result<Arc<ShardHandle>> {
        let mut state = self.shard_state.lock().await;

        let reuse = state.shard.as_ref().is_some_and(|active| {
            active.handle.client.is_alive()
                && active.tasks_executed < self.config.max_tasks_per_shard
        });

        if reuse {
            let active = state.shard.as_mut().expect("checked above");
            if increment_task {
                active.tasks_executed = active.tasks_executed.saturating_add(1);
            }
            return Ok(Arc::clone(&active.handle));
        }

        if let Some(old) = state.shard.take() {
            let handle = old.handle;
            if Arc::strong_count(&handle) == 1 {
                handle.shutdown_and_cleanup().await;
            } else {
                let wait_limit = self.config.download_timeout + Duration::from_secs(10);
                tokio::spawn(async move {
                    let deadline = Instant::now() + wait_limit;
                    while Arc::strong_count(&handle) > 1
                        && handle.client.is_alive()
                        && Instant::now() < deadline
                    {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    handle.shutdown_and_cleanup().await;
                });
            }
        }

        let binary = self
            .effective_binary()
            .filter(|p| p.is_file())
            .ok_or_else(|| {
                anyhow!(
                    "Chromium binary not found; set BROWSEHUB_CHROMIUM_BIN or install google-chrome/chromium"
                )
            })?;

        create_private_dir(&self.config.shard_root_dir)?;
        let user_data_dir = self
            .config
            .shard_root_dir
            .join(format!("shard-{}", unique_token()));
        create_private_dir(&user_data_dir)?;

        let pipe_cfg = CdpPipeConfig {
            binary,
            user_data_dir: user_data_dir.clone(),
            spki_hashes: self.spki_hashes.clone(),
            window_size: DEFAULT_WINDOW_SIZE,
            extra_args: Vec::new(),
        };

        let client = match CdpPipeClient::spawn(pipe_cfg).await {
            Ok(client) => Arc::new(client),
            Err(err) => {
                let _ = fs::remove_dir_all(&user_data_dir);
                return Err(err);
            }
        };

        let version_res = client
            .send_with_timeout("Browser.getVersion", json!({}), None, CDP_CONTROL_TIMEOUT)
            .await;

        let user_agent = match version_res {
            Ok(val) => val
                .get("userAgent")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            Err(err) => {
                client.shutdown().await;
                let _ = fs::remove_dir_all(&user_data_dir);
                return Err(err).context("Browser.getVersion handshake failed for new CDP shard");
            }
        };

        static NEXT_SHARD_ID: AtomicU64 = AtomicU64::new(1);
        let handle = Arc::new(ShardHandle {
            shard_id: NEXT_SHARD_ID.fetch_add(1, Ordering::Relaxed),
            client,
            user_data_dir,
            user_agent,
            started_at: Instant::now(),
            cleaned: AtomicBool::new(false),
        });

        let tasks_executed = if increment_task { 1 } else { 0 };
        state.shard = Some(ActiveShard {
            handle: Arc::clone(&handle),
            tasks_executed,
        });

        Ok(handle)
    }

    async fn shutdown_shard(&self) -> bool {
        {
            let mut contexts = self.profile_contexts.lock().await;
            contexts.clear();
        }
        if let Ok(mut cookies) = self.profile_cookies.write() {
            cookies.clear();
        }
        let old = {
            let mut state = self.shard_state.lock().await;
            state.shard.take()
        };
        if let Some(active) = old {
            active.handle.shutdown_and_cleanup().await;
            true
        } else {
            false
        }
    }

    async fn invalidate_profile_context(&self, profile: &str, clear_cookies: bool) {
        if clear_cookies && let Ok(mut cookies) = self.profile_cookies.write() {
            cookies.remove(profile);
        }
        let removed = {
            let mut contexts = self.profile_contexts.lock().await;
            contexts.remove(profile)
        };
        if let Some(entry) = removed
            && entry.client.is_alive()
        {
            let _ = entry
                .client
                .send_with_timeout(
                    "Target.disposeBrowserContext",
                    json!({ "browserContextId": entry.browser_context_id }),
                    None,
                    CDP_CONTROL_TIMEOUT,
                )
                .await;
        }
    }

    async fn acquire_profile_context(
        &self,
        shard: &ShardHandle,
        profile: &str,
        proxy_sig: &ProxyBindingSignature,
    ) -> Result<(String, PathBuf, bool)> {
        let mut contexts = self.profile_contexts.lock().await;

        if let Some(existing) = contexts.get(profile) {
            if existing.shard_id == shard.shard_id
                && existing.client.is_alive()
                && &existing.proxy_signature == proxy_sig
            {
                create_private_dir(&existing.download_dir)?;
                return Ok((
                    existing.browser_context_id.clone(),
                    existing.download_dir.clone(),
                    true,
                ));
            }
            let stale = contexts.remove(profile).expect("checked above");
            if stale.proxy_signature != *proxy_sig
                && let Ok(mut cookies) = self.profile_cookies.write()
            {
                cookies.remove(profile);
            }
            if stale.client.is_alive() {
                let stale_client = Arc::clone(&stale.client);
                let stale_ctx_id = stale.browser_context_id;
                tokio::spawn(async move {
                    let _ = stale_client
                        .send_with_timeout(
                            "Target.disposeBrowserContext",
                            json!({ "browserContextId": stale_ctx_id }),
                            None,
                            CDP_CONTROL_TIMEOUT,
                        )
                        .await;
                });
            }
        }

        let mut context_params = serde_json::Map::new();
        context_params.insert("disposeOnDetach".to_string(), Value::Bool(false));
        if proxy_sig.mode == "proxy" {
            let port = proxy_sig
                .local_proxy_port
                .ok_or_else(|| anyhow!("missing local loopback proxy port"))?;
            context_params.insert(
                "proxyServer".to_string(),
                Value::String(format!("http://127.0.0.1:{port}")),
            );
            context_params.insert(
                "proxyBypassList".to_string(),
                Value::String("<-loopback>".to_string()),
            );
        }

        let ctx_res = shard
            .client
            .send_with_timeout(
                "Target.createBrowserContext",
                Value::Object(context_params),
                None,
                CDP_CONTROL_TIMEOUT,
            )
            .await
            .context("Target.createBrowserContext failed")?;

        let browser_context_id = ctx_res
            .get("browserContextId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Target.createBrowserContext returned empty browserContextId"))?
            .to_string();

        let download_dir = shard
            .user_data_dir
            .join("downloads")
            .join(sanitize_name(profile));
        if let Err(err) = create_private_dir(&download_dir) {
            let _ = shard
                .client
                .send_with_timeout(
                    "Target.disposeBrowserContext",
                    json!({ "browserContextId": browser_context_id }),
                    None,
                    CDP_CONTROL_TIMEOUT,
                )
                .await;
            return Err(err);
        }

        if let Err(err) = shard
            .client
            .send_with_timeout(
                "Browser.setDownloadBehavior",
                json!({
                    "behavior": "allowAndName",
                    "downloadPath": download_dir.to_string_lossy(),
                    "browserContextId": browser_context_id,
                    "eventsEnabled": true,
                }),
                None,
                CDP_CONTROL_TIMEOUT,
            )
            .await
            .context("Browser.setDownloadBehavior failed")
        {
            let _ = shard
                .client
                .send_with_timeout(
                    "Target.disposeBrowserContext",
                    json!({ "browserContextId": browser_context_id }),
                    None,
                    CDP_CONTROL_TIMEOUT,
                )
                .await;
            return Err(err);
        }

        let restore_cookies = {
            let now_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            self.profile_cookies
                .read()
                .ok()
                .and_then(|map| {
                    map.get(profile)
                        .filter(|saved| &saved.proxy_signature == proxy_sig)
                        .map(|saved| sanitize_cdp_cookies_for_set(&saved.cookies, now_secs))
                })
                .unwrap_or_default()
        };
        if !restore_cookies.is_empty() {
            let _ = shard
                .client
                .send_with_timeout(
                    "Storage.setCookies",
                    json!({
                        "cookies": restore_cookies,
                        "browserContextId": browser_context_id,
                    }),
                    None,
                    CDP_CONTROL_TIMEOUT,
                )
                .await;
        }

        contexts.insert(
            profile.to_string(),
            ProfileContextEntry {
                shard_id: shard.shard_id,
                client: Arc::clone(&shard.client),
                browser_context_id: browser_context_id.clone(),
                download_dir: download_dir.clone(),
                proxy_signature: proxy_sig.clone(),
            },
        );

        Ok((browser_context_id, download_dir, false))
    }

    fn save_profile_cookies(
        &self,
        profile: &str,
        proxy_sig: &ProxyBindingSignature,
        raw_cookies: Vec<Value>,
    ) {
        if raw_cookies.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.profile_cookies.write() {
            guard.insert(
                profile.to_string(),
                SavedProfileCookies {
                    proxy_signature: proxy_sig.clone(),
                    cookies: raw_cookies,
                },
            );
        }
    }

    async fn acquire_concurrency_permit(
        &self,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<OwnedSemaphorePermit> {
        if cancel.is_cancelled() {
            bail!("download cancelled before acquiring concurrency permit");
        }
        tokio::select! {
            _ = cancel.cancelled() => {
                bail!("download cancelled while waiting for concurrency permit");
            }
            permit = Arc::clone(&self.concurrency_semaphore).acquire_owned() => {
                permit.map_err(|_| anyhow!("CDP concurrency semaphore closed"))
            }
        }
    }

    async fn run_download(&self, req: DriverDownloadRequest) -> Result<DriverDownloadOutcome> {
        let mode = req.proxy_mode.trim().to_ascii_lowercase();
        if mode == "blocked" {
            bail!(
                "download '{}' rejected: proxy mode is blocked (fail-closed)",
                req.job_id
            );
        }
        if mode == "proxy" && req.local_proxy_port.is_none() {
            bail!(
                "download '{}' rejected: proxy mode requires local loopback proxy port (fail-closed)",
                req.job_id
            );
        }
        if mode != "proxy" && mode != "direct" {
            bail!(
                "download '{}' rejected: unsupported proxy mode '{}'",
                req.job_id,
                req.proxy_mode
            );
        }
        ensure!(
            req.max_bytes > 0,
            "download '{}' rejected: max_bytes must be > 0",
            req.job_id
        );
        if req.cancel.is_cancelled() {
            bail!("download '{}' cancelled before execution", req.job_id);
        }

        let origin = ChipsCookieJar::extract_site_origin(&req.source_url)
            .unwrap_or_else(|| req.source_url.clone());
        let sf_guard = SingleflightGuard::acquire(
            Arc::clone(&self.singleflight),
            (req.profile.clone(), origin),
            &req.cancel,
        )
        .await?;

        let result = self.run_download_inner(&req, &mode).await;
        sf_guard.release().await;
        result
    }

    async fn run_download_inner(
        &self,
        req: &DriverDownloadRequest,
        mode: &str,
    ) -> Result<DriverDownloadOutcome> {
        let _permit = self.acquire_concurrency_permit(&req.cancel).await?;
        let shard = self.ensure_shard(true).await?;

        create_private_dir(&req.staging_dir)?;

        let proxy_sig = ProxyBindingSignature {
            mode: mode.to_string(),
            local_proxy_port: req.local_proxy_port,
            proxy_generation: req.proxy_generation.clone(),
        };

        let (mut browser_context_id, mut download_dir, reused) = self
            .acquire_profile_context(&shard, &req.profile, &proxy_sig)
            .await?;

        let target_res = match shard
            .client
            .send_with_timeout(
                "Target.createTarget",
                json!({
                    "url": "about:blank",
                    "browserContextId": browser_context_id,
                }),
                None,
                CDP_CONTROL_TIMEOUT,
            )
            .await
        {
            Ok(val) => val,
            Err(_) if reused => {
                // Persistent context may have been closed out-of-band; recreate and restore cookies.
                self.invalidate_profile_context(&req.profile, false).await;
                let fresh = self
                    .acquire_profile_context(&shard, &req.profile, &proxy_sig)
                    .await?;
                browser_context_id = fresh.0;
                download_dir = fresh.1;
                shard
                    .client
                    .send_with_timeout(
                        "Target.createTarget",
                        json!({
                            "url": "about:blank",
                            "browserContextId": browser_context_id,
                        }),
                        None,
                        CDP_CONTROL_TIMEOUT,
                    )
                    .await
                    .context("Target.createTarget failed")?
            }
            Err(err) => return Err(err).context("Target.createTarget failed"),
        };

        let target_id = target_res
            .get("targetId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Target.createTarget returned empty targetId"))?
            .to_string();

        let target_guard = TargetCleanupGuard::new(Arc::clone(&shard.client), target_id.clone());

        let staged_res = self
            .execute_in_target(
                &shard,
                &browser_context_id,
                &target_id,
                &download_dir,
                req,
                &proxy_sig,
            )
            .await;

        target_guard.cleanup().await;

        if staged_res.is_err() && shard.client.is_alive() {
            let _ = self
                .export_context_session(
                    &shard,
                    &browser_context_id,
                    &req.source_url,
                    &req.source_url,
                    &req.profile,
                    &proxy_sig,
                )
                .await;
        }

        staged_res.map(|staged| DriverDownloadOutcome::Staged(Box::new(staged)))
    }

    async fn execute_in_target(
        &self,
        shard: &ShardHandle,
        browser_context_id: &str,
        target_id: &str,
        download_dir: &Path,
        req: &DriverDownloadRequest,
        proxy_sig: &ProxyBindingSignature,
    ) -> Result<DriverStagedDownload> {
        let client = &shard.client;

        let attach_res = client
            .send_with_timeout(
                "Target.attachToTarget",
                json!({
                    "targetId": target_id,
                    "flatten": true,
                }),
                None,
                CDP_CONTROL_TIMEOUT,
            )
            .await
            .context("Target.attachToTarget failed")?;

        let session_id = attach_res
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Target.attachToTarget returned empty sessionId"))?
            .to_string();

        // Enable only Page and Network domains — intentionally never Runtime or Debugger.
        client
            .send_with_timeout(
                "Page.enable",
                json!({}),
                Some(&session_id),
                CDP_CONTROL_TIMEOUT,
            )
            .await
            .context("Page.enable failed")?;
        client
            .send_with_timeout(
                "Network.enable",
                json!({}),
                Some(&session_id),
                CDP_CONTROL_TIMEOUT,
            )
            .await
            .context("Network.enable failed")?;

        if let Some(lang) = req
            .challenge_profile
            .accept_language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let _ = client
                .send_with_timeout(
                    "Network.setExtraHTTPHeaders",
                    json!({ "headers": { "Accept-Language": lang } }),
                    Some(&session_id),
                    CDP_CONTROL_TIMEOUT,
                )
                .await;
        }

        let mut events_rx = client.subscribe_events();

        let mut nav_params = serde_json::Map::new();
        nav_params.insert("url".to_string(), Value::String(req.source_url.clone()));
        if let Some(referer) = req
            .referer_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            nav_params.insert("referrer".to_string(), Value::String(referer.to_string()));
        }

        let nav_res = client
            .send_with_timeout(
                "Page.navigate",
                Value::Object(nav_params),
                Some(&session_id),
                self.config.navigation_timeout,
            )
            .await
            .context("Page.navigate failed")?;

        let main_frame_id = nav_res
            .get("frameId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| target_id.to_string());

        let nav_aborted = if let Some(err_text) = nav_res
            .get("errorText")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if err_text == "net::ERR_ABORTED" {
                true
            } else if err_text == "net::ERR_HTTP_RESPONSE_CODE_FAILURE" {
                if let Some(code) = extract_http_error_status(
                    &mut events_rx,
                    &session_id,
                    target_id,
                    &main_frame_id,
                )
                .await
                {
                    return Err(DriverDownloadError::HttpStatus(code).into());
                }
                bail!("navigation failed for '{}': {}", req.source_url, err_text);
            } else {
                bail!("navigation failed for '{}': {}", req.source_url, err_text);
            }
        } else {
            false
        };

        let nav_outcome = self
            .wait_for_navigation_or_download(
                client,
                &mut events_rx,
                &session_id,
                target_id,
                &main_frame_id,
                nav_aborted,
                req,
            )
            .await?;

        let (staging_path, sha256, size_bytes, filename, content_type, transfer_mode, final_url) =
            match nav_outcome {
                NavigationResult::FileDownload {
                    guid,
                    suggested_filename,
                    content_type,
                    final_url,
                } => {
                    let downloaded_file = wait_for_downloaded_file(download_dir, &guid).await?;
                    let finalized = finalize_downloaded_file(
                        &downloaded_file,
                        &req.staging_dir,
                        &req.job_id,
                        req.max_bytes,
                    );
                    let (staging_path, sha256, size_bytes) = match finalized {
                        Ok(ok) => ok,
                        Err(err) => {
                            let _ = fs::remove_file(&downloaded_file);
                            return Err(err);
                        }
                    };
                    let filename = suggested_filename
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| req.expected_filename.clone());
                    (
                        staging_path,
                        sha256,
                        size_bytes,
                        filename,
                        content_type,
                        "browser_download".to_string(),
                        final_url,
                    )
                }
                NavigationResult::InlineDocument {
                    bytes,
                    content_type,
                    content_disposition_filename,
                    final_url,
                    status,
                } => {
                    if let Some(code) = status
                        && code >= 400
                    {
                        return Err(DriverDownloadError::HttpStatus(code).into());
                    }

                    let size_bytes = bytes.len() as u64;
                    if size_bytes == 0 {
                        return Err(DriverDownloadError::EmptyBody.into());
                    }
                    if size_bytes > req.max_bytes {
                        return Err(DriverDownloadError::TooLarge {
                            bytes: size_bytes,
                            max_bytes: req.max_bytes,
                        }
                        .into());
                    }

                    let (staging_path, sha256) =
                        write_private_staging_file(&req.staging_dir, &req.job_id, &bytes)?;
                    let filename = content_disposition_filename
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| req.expected_filename.clone());

                    (
                        staging_path,
                        sha256,
                        size_bytes,
                        filename,
                        content_type,
                        "browser_fetch".to_string(),
                        final_url,
                    )
                }
            };

        let (exported_cookies, exported_domain, exported_user_agent) = self
            .export_context_session(
                shard,
                browser_context_id,
                &final_url,
                &req.source_url,
                &req.profile,
                proxy_sig,
            )
            .await;

        Ok(DriverStagedDownload {
            staging_path,
            sha256,
            size_bytes,
            filename,
            content_type,
            transfer_mode,
            exported_cookies,
            exported_domain,
            exported_user_agent,
        })
    }

    async fn export_context_session(
        &self,
        shard: &ShardHandle,
        browser_context_id: &str,
        final_url: &str,
        source_url: &str,
        profile: &str,
        proxy_sig: &ProxyBindingSignature,
    ) -> (Option<ChipsCookieJar>, Option<String>, Option<String>) {
        let client = &shard.client;

        let raw_cookies = match client
            .send_with_timeout(
                "Storage.getCookies",
                json!({ "browserContextId": browser_context_id }),
                None,
                CDP_CONTROL_TIMEOUT,
            )
            .await
        {
            Ok(val) => val
                .get("cookies")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };

        if !raw_cookies.is_empty() {
            self.save_profile_cookies(profile, proxy_sig, raw_cookies.clone());
        }

        let exported_cookies = Some(ChipsCookieJar::from_cdp_cookies(&raw_cookies))
            .filter(|jar| jar.cookie_count() > 0);

        let exported_user_agent = match &shard.user_agent {
            Some(ua) => Some(ua.clone()),
            None => client
                .send_with_timeout("Browser.getVersion", json!({}), None, CDP_CONTROL_TIMEOUT)
                .await
                .ok()
                .and_then(|v| {
                    v.get("userAgent")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                }),
        };

        let exported_domain =
            extract_host_from_url(final_url).or_else(|| extract_host_from_url(source_url));

        (exported_cookies, exported_domain, exported_user_agent)
    }

    #[allow(clippy::too_many_arguments)]
    async fn wait_for_navigation_or_download(
        &self,
        client: &CdpPipeClient,
        events_rx: &mut broadcast::Receiver<CdpEvent>,
        session_id: &str,
        target_id: &str,
        main_frame_id: &str,
        nav_aborted: bool,
        req: &DriverDownloadRequest,
    ) -> Result<NavigationResult> {
        let detector = ChallengeDetector::from_profile(&req.challenge_profile)
            .unwrap_or_else(|_| ChallengeDetector::default_neutral());

        let mut state = NavWaitState::new(
            target_id,
            main_frame_id,
            &req.source_url,
            nav_aborted,
            self.config.navigation_timeout,
            self.config.download_timeout,
            self.config.challenge_timeout,
        );

        loop {
            if let Some(req_id) = state.ready_to_inspect() {
                if let Some(result) = self
                    .inspect_main_document(
                        client, events_rx, session_id, req_id, &detector, req, &mut state,
                    )
                    .await?
                {
                    return Ok(result);
                }
                continue;
            }

            let sleep_until_deadline = tokio::time::sleep_until(state.deadline);
            tokio::pin!(sleep_until_deadline);

            let event = tokio::select! {
                _ = req.cancel.cancelled() => {
                    bail!("download '{}' cancelled", req.job_id);
                }
                _ = &mut sleep_until_deadline => {
                    if let Some(req_id) = state.ready_on_deadline() {
                        if let Some(result) = self
                            .inspect_main_document(
                                client,
                                events_rx,
                                session_id,
                                req_id,
                                &detector,
                                req,
                                &mut state,
                            )
                            .await?
                        {
                            return Ok(result);
                        }
                        continue;
                    }
                    return Err(state.timeout_error(&req.source_url));
                }
                recv = events_rx.recv() => {
                    match recv {
                        Ok(ev) => ev,
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => {
                            bail!("CDP event stream closed unexpectedly while waiting for '{}'", req.source_url);
                        }
                    }
                }
            };

            if let Some(result) = state.apply_event(event, session_id, req)? {
                return Ok(result);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn inspect_main_document(
        &self,
        client: &CdpPipeClient,
        events_rx: &mut broadcast::Receiver<CdpEvent>,
        session_id: &str,
        req_id: String,
        detector: &ChallengeDetector,
        req: &DriverDownloadRequest,
        state: &mut NavWaitState,
    ) -> Result<Option<NavigationResult>> {
        let body_res = client
            .send_with_timeout(
                "Network.getResponseBody",
                json!({ "requestId": req_id }),
                Some(session_id),
                self.config.download_timeout,
            )
            .await;

        // Drain any events that arrived while awaiting Network.getResponseBody (e.g. fast redirect).
        while let Ok(ev) = events_rx.try_recv() {
            if let Some(res) = state.apply_event(ev, session_id, req)? {
                return Ok(Some(res));
            }
        }

        if state.main_request_id.as_deref() != Some(req_id.as_str())
            || state.active_download_guid.is_some()
            || !state.page_loaded
        {
            return Ok(None);
        }

        let body_val = match body_res {
            Ok(val) => val,
            Err(err) => {
                if let Some(code) = state.response_status
                    && code >= 400
                {
                    return Err(DriverDownloadError::HttpStatus(code).into());
                }
                return Err(err).context("Network.getResponseBody failed");
            }
        };

        let bytes = decode_cdp_response_body(&body_val)?;
        let prefix_len = bytes.len().min(detector.body_prefix_bytes());
        let verdict = detector.classify(&ChallengeInput {
            prefix: &bytes[..prefix_len],
            status: state.response_status,
            headers: &state.response_headers,
            content_type: state.response_content_type.as_deref(),
            allow_html: req.allow_html,
            cookies: None,
        });

        match verdict {
            Verdict::ChallengeRequired => {
                state.challenge_hops += 1;
                if state.challenge_hops > MAX_CHALLENGE_HOPS {
                    return Err(DriverDownloadError::ChallengeBlocked.into());
                }
                state.inspected_request_id = Some(req_id);
                state.last_verdict = Some(Verdict::ChallengeRequired);
                let now = tokio::time::Instant::now();
                let ch_dl = *state
                    .challenge_deadline
                    .get_or_insert_with(|| now + self.config.challenge_timeout);
                state.deadline = ch_dl;
                Ok(None)
            }
            _ if state.response_status.is_some_and(|code| code >= 400) => {
                let code = state.response_status.unwrap_or(500);
                Err(DriverDownloadError::HttpStatus(code).into())
            }
            Verdict::UnexpectedHtml => {
                state.challenge_hops += 1;
                if state.challenge_hops > MAX_CHALLENGE_HOPS {
                    return Err(DriverDownloadError::UnexpectedHtml.into());
                }
                state.inspected_request_id = Some(req_id);
                state.last_verdict = Some(Verdict::UnexpectedHtml);
                state.deadline = tokio::time::Instant::now() + UNEXPECTED_HTML_REDIRECT_GRACE;
                Ok(None)
            }
            Verdict::UpstreamErrorPage => Err(DriverDownloadError::UpstreamErrorPage.into()),
            Verdict::EmptyBody => Err(DriverDownloadError::EmptyBody.into()),
            Verdict::Ok => Ok(Some(NavigationResult::InlineDocument {
                bytes,
                content_type: state.response_content_type.clone(),
                content_disposition_filename: state.response_disposition_filename.clone(),
                final_url: state.final_url.clone(),
                status: state.response_status,
            })),
        }
    }
}

struct NavWaitState {
    target_id: String,
    main_frame_id: String,
    source_url: String,
    nav_aborted: bool,
    navigation_timeout: Duration,
    download_timeout: Duration,
    challenge_timeout: Duration,
    nav_started_at: tokio::time::Instant,
    known_frames: HashSet<String>,
    main_request_id: Option<String>,
    main_response_received: bool,
    main_loading_finished: bool,
    page_loaded: bool,
    response_content_type: Option<String>,
    response_disposition_filename: Option<String>,
    response_status: Option<u16>,
    response_headers: Vec<(String, String)>,
    final_url: String,
    active_download_guid: Option<String>,
    suggested_filename: Option<String>,
    download_url: Option<String>,
    inspected_request_id: Option<String>,
    last_verdict: Option<Verdict>,
    challenge_hops: usize,
    challenge_deadline: Option<tokio::time::Instant>,
    deadline: tokio::time::Instant,
}

impl NavWaitState {
    fn new(
        target_id: &str,
        main_frame_id: &str,
        source_url: &str,
        nav_aborted: bool,
        navigation_timeout: Duration,
        download_timeout: Duration,
        challenge_timeout: Duration,
    ) -> Self {
        let mut known_frames = HashSet::new();
        known_frames.insert(target_id.to_string());
        known_frames.insert(main_frame_id.to_string());
        let nav_started_at = tokio::time::Instant::now();
        let deadline = nav_started_at
            + if nav_aborted {
                navigation_timeout.min(ABORTED_DOWNLOAD_GRACE)
            } else {
                navigation_timeout
            };

        Self {
            target_id: target_id.to_string(),
            main_frame_id: main_frame_id.to_string(),
            source_url: source_url.to_string(),
            nav_aborted,
            navigation_timeout,
            download_timeout,
            challenge_timeout,
            nav_started_at,
            known_frames,
            main_request_id: None,
            main_response_received: false,
            main_loading_finished: false,
            page_loaded: false,
            response_content_type: None,
            response_disposition_filename: None,
            response_status: None,
            response_headers: Vec::new(),
            final_url: source_url.to_string(),
            active_download_guid: None,
            suggested_filename: None,
            download_url: None,
            inspected_request_id: None,
            last_verdict: None,
            challenge_hops: 0,
            challenge_deadline: None,
            deadline,
        }
    }

    fn ready_to_inspect(&self) -> Option<String> {
        if self.main_response_received
            && self.main_loading_finished
            && self.page_loaded
            && self.active_download_guid.is_none()
            && self.inspected_request_id.as_deref() != self.main_request_id.as_deref()
        {
            self.main_request_id.clone()
        } else {
            None
        }
    }

    fn ready_on_deadline(&self) -> Option<String> {
        if self.page_loaded
            && self.main_response_received
            && self.active_download_guid.is_none()
            && self.inspected_request_id.as_deref() != self.main_request_id.as_deref()
        {
            self.main_request_id.clone()
        } else {
            None
        }
    }

    fn timeout_error(&self, source_url: &str) -> anyhow::Error {
        if self.last_verdict == Some(Verdict::ChallengeRequired) {
            return DriverDownloadError::ChallengeBlocked.into();
        }
        if self.last_verdict == Some(Verdict::UnexpectedHtml) {
            return DriverDownloadError::UnexpectedHtml.into();
        }
        if self.active_download_guid.is_some() {
            return anyhow!(
                "browser download timed out after {:?} for '{}'",
                self.download_timeout,
                source_url
            );
        }
        if self.nav_aborted {
            return anyhow!(
                "navigation aborted (net::ERR_ABORTED) without triggering a download for '{}'",
                source_url
            );
        }
        anyhow!(
            "navigation timed out after {:?} for '{}'",
            self.navigation_timeout,
            source_url
        )
    }

    fn apply_event(
        &mut self,
        event: CdpEvent,
        session_id: &str,
        req: &DriverDownloadRequest,
    ) -> Result<Option<NavigationResult>> {
        let is_our_session = event.session_id.as_deref() == Some(session_id);
        let is_browser_event = event.session_id.is_none();

        if is_browser_event || is_our_session {
            match event.method.as_str() {
                "Browser.downloadWillBegin" => {
                    let ev_frame = event
                        .params
                        .get("frameId")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let frame_matches =
                        !ev_frame.is_empty() && self.known_frames.contains(ev_frame);
                    let url_matches = event
                        .params
                        .get("url")
                        .and_then(Value::as_str)
                        .is_some_and(|u| u == self.source_url || u == self.final_url);

                    if self.active_download_guid.is_none()
                        && (frame_matches || (ev_frame.is_empty() && url_matches))
                        && let Some(guid) = event
                            .params
                            .get("guid")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    {
                        self.active_download_guid = Some(guid.to_string());
                        self.suggested_filename = event
                            .params
                            .get("suggestedFilename")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned);
                        self.download_url = event
                            .params
                            .get("url")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned);
                        self.deadline = tokio::time::Instant::now() + self.download_timeout;
                    }
                    return Ok(None);
                }
                "Browser.downloadProgress" => {
                    let Some(expected_guid) = self.active_download_guid.as_deref() else {
                        return Ok(None);
                    };
                    let ev_guid = event
                        .params
                        .get("guid")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if ev_guid != expected_guid {
                        return Ok(None);
                    }

                    if let Some(total) = event
                        .params
                        .get("totalBytes")
                        .and_then(Value::as_f64)
                        .filter(|v| v.is_finite() && *v > 0.0)
                        && (total as u64) > req.max_bytes
                    {
                        return Err(DriverDownloadError::TooLarge {
                            bytes: total as u64,
                            max_bytes: req.max_bytes,
                        }
                        .into());
                    }
                    if let Some(received) = event
                        .params
                        .get("receivedBytes")
                        .and_then(Value::as_f64)
                        .filter(|v| v.is_finite() && *v > 0.0)
                        && (received as u64) > req.max_bytes
                    {
                        return Err(DriverDownloadError::TooLarge {
                            bytes: received as u64,
                            max_bytes: req.max_bytes,
                        }
                        .into());
                    }

                    match event.params.get("state").and_then(Value::as_str) {
                        Some("completed") => {
                            return Ok(Some(NavigationResult::FileDownload {
                                guid: expected_guid.to_string(),
                                suggested_filename: self.suggested_filename.clone(),
                                content_type: self.response_content_type.clone(),
                                final_url: self
                                    .download_url
                                    .clone()
                                    .unwrap_or_else(|| self.final_url.clone()),
                            }));
                        }
                        Some("canceled") => {
                            bail!(
                                "browser download '{}' was canceled for '{}'",
                                expected_guid,
                                self.source_url
                            );
                        }
                        _ => {}
                    }
                    return Ok(None);
                }
                _ => {}
            }
        }

        if !is_our_session {
            return Ok(None);
        }

        match event.method.as_str() {
            "Page.frameAttached" => {
                if let Some(fid) = event.params.get("frameId").and_then(Value::as_str) {
                    self.known_frames.insert(fid.to_string());
                }
            }
            "Network.requestWillBeSent" => {
                let frame_id = event
                    .params
                    .get("frameId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !frame_id.is_empty() {
                    self.known_frames.insert(frame_id.to_string());
                }
                let resource_type = event
                    .params
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let is_main_frame = frame_id == self.main_frame_id || frame_id == self.target_id;
                if (resource_type == "Document" && is_main_frame)
                    || (self.main_request_id.is_none() && is_main_frame)
                {
                    if let Some(req_id) = event.params.get("requestId").and_then(Value::as_str) {
                        self.main_request_id = Some(req_id.to_string());
                        self.main_response_received = false;
                        self.main_loading_finished = false;
                        self.page_loaded = false;
                        self.inspected_request_id = None;
                        self.last_verdict = None;
                        self.response_content_type = None;
                        self.response_disposition_filename = None;
                        self.response_status = None;
                        self.response_headers.clear();
                    }
                    if let Some(url) = event
                        .params
                        .get("request")
                        .and_then(|r| r.get("url"))
                        .and_then(Value::as_str)
                    {
                        self.final_url = url.to_string();
                    }
                    let now = tokio::time::Instant::now();
                    let cap = self.nav_started_at
                        + self.navigation_timeout
                        + self.challenge_timeout
                        + Duration::from_secs(15);
                    let next_dl = match self.challenge_deadline {
                        Some(ch_dl) => ch_dl.max(now + Duration::from_secs(10)),
                        None => now + self.navigation_timeout,
                    };
                    if self.active_download_guid.is_none() {
                        self.deadline = next_dl.min(cap);
                    }
                }
            }
            "Network.responseReceived" => {
                let req_id = event
                    .params
                    .get("requestId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let frame_id = event
                    .params
                    .get("frameId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let resource_type = event
                    .params
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("");

                let matches_main = self.main_request_id.as_deref() == Some(req_id)
                    || (resource_type == "Document"
                        && (frame_id == self.main_frame_id || frame_id == self.target_id));

                if matches_main {
                    if !req_id.is_empty() {
                        self.main_request_id = Some(req_id.to_string());
                    }
                    self.main_response_received = true;
                    if let Some(resp) = event.params.get("response") {
                        if let Some(url) = resp.get("url").and_then(Value::as_str) {
                            self.final_url = url.to_string();
                        }
                        self.response_status = resp
                            .get("status")
                            .and_then(Value::as_u64)
                            .and_then(|s| u16::try_from(s).ok());
                        let headers = resp.get("headers");
                        self.response_headers =
                            headers.map(headers_value_to_pairs).unwrap_or_default();
                        self.response_content_type = headers
                            .and_then(|h| get_header_case_insensitive(h, "content-type"))
                            .or_else(|| {
                                resp.get("mimeType")
                                    .and_then(Value::as_str)
                                    .map(ToOwned::to_owned)
                            });
                        self.response_disposition_filename = headers
                            .and_then(|h| get_header_case_insensitive(h, "content-disposition"))
                            .and_then(|cd| extract_filename_from_content_disposition(&cd));
                    }
                }
            }
            "Network.loadingFinished" => {
                let req_id = event
                    .params
                    .get("requestId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if self.main_request_id.as_deref() == Some(req_id) {
                    self.main_loading_finished = true;
                }
            }
            "Network.loadingFailed" => {
                let req_id = event
                    .params
                    .get("requestId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if self.main_request_id.as_deref() == Some(req_id) {
                    let canceled = event
                        .params
                        .get("canceled")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let err_text = event
                        .params
                        .get("errorText")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown network error");
                    if canceled {
                        if self.active_download_guid.is_none()
                            && self.inspected_request_id.as_deref() != Some(req_id)
                        {
                            let grace_deadline =
                                tokio::time::Instant::now() + ABORTED_DOWNLOAD_GRACE;
                            if grace_deadline < self.deadline {
                                self.deadline = grace_deadline;
                            }
                        }
                    } else if self.active_download_guid.is_none() {
                        bail!(
                            "network loading failed for '{}': {}",
                            self.final_url,
                            err_text
                        );
                    }
                }
            }
            "Page.loadEventFired" => {
                self.page_loaded = true;
                if self.main_response_received
                    && !self.main_loading_finished
                    && self.active_download_guid.is_none()
                    && self.inspected_request_id.as_deref() != self.main_request_id.as_deref()
                {
                    let short_deadline = tokio::time::Instant::now() + Duration::from_millis(500);
                    if short_deadline < self.deadline {
                        self.deadline = short_deadline;
                    }
                }
            }
            _ => {}
        }
        Ok(None)
    }
}

fn decode_cdp_response_body(body_res: &Value) -> Result<Vec<u8>> {
    let body_str = body_res
        .get("body")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Network.getResponseBody missing 'body' field"))?;
    let base64_encoded = body_res
        .get("base64Encoded")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if base64_encoded {
        BASE64_STANDARD
            .decode(body_str.as_bytes())
            .context("failed to base64-decode CDP response body")
    } else {
        Ok(body_str.as_bytes().to_vec())
    }
}

fn headers_value_to_pairs(headers: &Value) -> Vec<(String, String)> {
    let Some(obj) = headers.as_object() else {
        return Vec::new();
    };
    obj.iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
        .collect()
}

async fn extract_http_error_status(
    events_rx: &mut broadcast::Receiver<CdpEvent>,
    session_id: &str,
    target_id: &str,
    main_frame_id: &str,
) -> Option<u16> {
    let scan_event = |event: &CdpEvent| -> Option<u16> {
        if event.session_id.as_deref() != Some(session_id)
            || event.method != "Network.responseReceived"
        {
            return None;
        }
        let frame_id = event
            .params
            .get("frameId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let resource_type = event
            .params
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("");
        if resource_type != "Document" && frame_id != main_frame_id && frame_id != target_id {
            return None;
        }
        event
            .params
            .get("response")
            .and_then(|r| r.get("status"))
            .and_then(Value::as_u64)
            .and_then(|s| u16::try_from(s).ok())
            .filter(|&code| code >= 400)
    };

    let mut matched = None;
    while let Ok(ev) = events_rx.try_recv() {
        if let Some(code) = scan_event(&ev) {
            matched = Some(code);
        }
    }
    if matched.is_some() {
        return matched;
    }

    let deadline = tokio::time::Instant::now() + Duration::from_millis(50);
    while let Ok(Ok(ev)) = tokio::time::timeout_at(deadline, events_rx.recv()).await {
        if let Some(code) = scan_event(&ev) {
            return Some(code);
        }
    }
    None
}

fn sanitize_cdp_cookies_for_set(raw_cookies: &[Value], now_unix_secs: f64) -> Vec<Value> {
    let mut out = Vec::with_capacity(raw_cookies.len());
    for item in raw_cookies {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(name) = obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(domain) = obj
            .get("domain")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let value = obj.get("value").and_then(Value::as_str).unwrap_or("");
        let path = obj.get("path").and_then(Value::as_str).unwrap_or("/");
        let secure = obj.get("secure").and_then(Value::as_bool).unwrap_or(false);
        let http_only = obj
            .get("httpOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_session = obj.get("session").and_then(Value::as_bool).unwrap_or(false);
        let expires = obj
            .get("expires")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0);

        if !is_session
            && let Some(exp) = expires
            && exp <= now_unix_secs
        {
            continue;
        }

        let mut param = serde_json::Map::new();
        param.insert("name".to_string(), Value::String(name.to_string()));
        param.insert("value".to_string(), Value::String(value.to_string()));
        param.insert("domain".to_string(), Value::String(domain.to_string()));
        param.insert("path".to_string(), Value::String(path.to_string()));
        param.insert("secure".to_string(), Value::Bool(secure));
        param.insert("httpOnly".to_string(), Value::Bool(http_only));
        if !is_session && let Some(exp) = expires {
            param.insert("expires".to_string(), Value::from(exp));
        }
        if let Some(same_site) = obj.get("sameSite").and_then(Value::as_str) {
            param.insert("sameSite".to_string(), Value::String(same_site.to_string()));
        }
        if let Some(pk) = obj.get("partitionKey")
            && pk.is_object()
        {
            param.insert("partitionKey".to_string(), pk.clone());
        }
        out.push(Value::Object(param));
    }
    out
}

impl BrowserDriver for ChromiumCdpDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::ChromiumCdp
    }

    fn requires_mv3_extension(&self) -> bool {
        false
    }

    fn provision_profile<'a>(
        &'a self,
        ctx: &'a DriverProfileContext,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            let safe_name = sanitize_name(&ctx.profile);
            let profile_dir = ctx.db_path.with_extension("cdp-profiles").join(&safe_name);
            create_private_dir(&profile_dir)?;

            {
                let mut map = self.profiles.write().unwrap_or_else(|e| e.into_inner());
                map.entry(ctx.profile.clone()).or_default();
            }

            Ok(json!({
                "driver": DriverKind::ChromiumCdp.as_str(),
                "profile": ctx.profile,
                "managed": ctx.managed,
                "provisioned": true,
                "directory": profile_dir,
            }))
        })
    }

    fn start_profile<'a>(
        &'a self,
        ctx: &'a DriverProfileContext,
        local_proxy: std::result::Result<Option<u16>, String>,
        max_open: usize,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            let local_port = match local_proxy {
                Ok(port) => port,
                Err(reason) => {
                    let mut map = self.profiles.write().unwrap_or_else(|e| e.into_inner());
                    let entry = map.entry(ctx.profile.clone()).or_default();
                    entry.started = false;
                    entry.last_error = Some(reason.clone());
                    bail!("failed to start profile '{}': {}", ctx.profile, reason);
                }
            };

            let (already_started, started_count) = {
                let map = self.profiles.read().unwrap_or_else(|e| e.into_inner());
                let already = map.get(&ctx.profile).is_some_and(|s| s.started);
                let count = map.values().filter(|s| s.started).count();
                (already, count)
            };

            if !already_started && max_open > 0 && started_count >= max_open {
                bail!(
                    "max open profiles limit reached (running={}, max_open={})",
                    started_count,
                    max_open
                );
            }

            let binary = self
                .effective_binary()
                .filter(|p| p.is_file())
                .ok_or_else(|| {
                    let msg = "Chromium binary not found".to_string();
                    let mut map = self.profiles.write().unwrap_or_else(|e| e.into_inner());
                    let entry = map.entry(ctx.profile.clone()).or_default();
                    entry.started = false;
                    entry.last_error = Some(msg.clone());
                    anyhow!(msg)
                })?;

            let shard = match self.ensure_shard(false).await {
                Ok(shard) => shard,
                Err(err) => {
                    let mut map = self.profiles.write().unwrap_or_else(|e| e.into_inner());
                    let entry = map.entry(ctx.profile.clone()).or_default();
                    entry.started = false;
                    entry.last_error = Some(err.to_string());
                    return Err(err);
                }
            };

            {
                let mut map = self.profiles.write().unwrap_or_else(|e| e.into_inner());
                let entry = map.entry(ctx.profile.clone()).or_default();
                entry.started = true;
                entry.last_error = None;
                if let Some(port) = local_port {
                    entry.mode = "proxy".to_string();
                    entry.local_proxy_port = Some(port);
                } else if entry.mode == "unconfigured" {
                    entry.mode = "direct".to_string();
                    entry.local_proxy_port = None;
                }
            }

            Ok(json!({
                "driver": DriverKind::ChromiumCdp.as_str(),
                "profile": ctx.profile,
                "status": if already_started { "already_running" } else { "started" },
                "pid": shard.client.pid(),
                "binary": binary,
                "local_proxy_port": local_port,
                "shard_uptime_ms": shard.started_at.elapsed().as_millis() as u64,
            }))
        })
    }

    fn stop_profile<'a>(
        &'a self,
        _db_path: &'a Path,
        profile: &'a str,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            let (was_started, any_remaining_started) = {
                let mut map = self.profiles.write().unwrap_or_else(|e| e.into_inner());
                let was = map
                    .get_mut(profile)
                    .map(|entry| {
                        let prev = entry.started;
                        entry.started = false;
                        prev
                    })
                    .unwrap_or(false);
                let remaining = map.values().any(|entry| entry.started);
                (was, remaining)
            };

            let shard_stopped = if !any_remaining_started {
                self.shutdown_shard().await
            } else {
                self.invalidate_profile_context(profile, true).await;
                false
            };

            Ok(json!({
                "driver": DriverKind::ChromiumCdp.as_str(),
                "profile": profile,
                "status": if was_started { "stopped" } else { "already_stopped" },
                "shard_stopped": shard_stopped,
            }))
        })
    }

    fn inspect_profile<'a>(
        &'a self,
        _db_path: &'a Path,
        profile: &'a str,
    ) -> BoxFuture<'a, DriverProfileHealth> {
        Box::pin(async move {
            let binary_exists = self.effective_binary().is_some_and(|p| p.is_file());
            let (shard_alive, shard_pid) = {
                let state = self.shard_state.lock().await;
                match state.shard.as_ref() {
                    Some(active) if active.handle.client.is_alive() => {
                        (true, Some(active.handle.client.pid()))
                    }
                    _ => (false, None),
                }
            };

            let profile_state = {
                let map = self.profiles.read().unwrap_or_else(|e| e.into_inner());
                map.get(profile).cloned()
            };

            let started = profile_state.as_ref().is_some_and(|s| s.started);
            let blocked = profile_state.as_ref().is_some_and(|s| s.mode == "blocked");
            let bound_ready = profile_state.as_ref().is_some_and(|s| {
                (s.mode == "proxy" && s.local_proxy_port.is_some()) || s.mode == "direct"
            });

            let backend_available = shard_alive || binary_exists;
            let connected = !blocked && (bound_ready || started) && backend_available;
            let running = started && backend_available;
            let pid = if running || shard_alive {
                shard_pid
            } else {
                None
            };

            let detail = if let Some(err) = profile_state.and_then(|s| s.last_error) {
                Some(err)
            } else if !backend_available {
                Some("chromium binary not found".to_string())
            } else if blocked {
                Some("proxy mode blocked".to_string())
            } else {
                None
            };

            DriverProfileHealth {
                driver_kind: DriverKind::ChromiumCdp,
                running,
                connected,
                pid,
                detail,
            }
        })
    }

    fn apply_proxy_state<'a>(
        &'a self,
        profile: &'a str,
        generation: &'a str,
        mode: &'a str,
        local_proxy_port: Option<u16>,
    ) -> BoxFuture<'a, Result<ProxyApplyOutcome>> {
        Box::pin(async move {
            let normalized = mode.trim().to_ascii_lowercase();
            let (outcome, should_invalidate) = {
                let mut map = self.profiles.write().unwrap_or_else(|e| e.into_inner());
                let entry = map.entry(profile.to_string()).or_default();
                let prev_mode = entry.mode.clone();
                let prev_port = entry.local_proxy_port;
                let prev_gen = entry.generation.clone();
                entry.generation = Some(generation.to_string());

                let outcome = match normalized.as_str() {
                    "blocked" => {
                        entry.mode = "blocked".to_string();
                        entry.local_proxy_port = None;
                        entry.last_error = None;
                        ProxyApplyOutcome::AppliedImmediately {
                            apply_status: "blocked".to_string(),
                            apply_error: None,
                        }
                    }
                    "proxy" => {
                        if let Some(port) = local_proxy_port {
                            entry.mode = "proxy".to_string();
                            entry.local_proxy_port = Some(port);
                            entry.last_error = None;
                            ProxyApplyOutcome::AppliedImmediately {
                                apply_status: "applied".to_string(),
                                apply_error: None,
                            }
                        } else {
                            let err = "missing local loopback proxy port".to_string();
                            entry.mode = "proxy".to_string();
                            entry.local_proxy_port = None;
                            entry.last_error = Some(err.clone());
                            ProxyApplyOutcome::AppliedImmediately {
                                apply_status: "apply_failed".to_string(),
                                apply_error: Some(err),
                            }
                        }
                    }
                    "direct" => {
                        entry.mode = "direct".to_string();
                        entry.local_proxy_port = None;
                        entry.last_error = None;
                        ProxyApplyOutcome::AppliedImmediately {
                            apply_status: "applied".to_string(),
                            apply_error: None,
                        }
                    }
                    _ => {
                        let err = format!("unsupported proxy mode '{mode}'");
                        entry.mode = normalized;
                        entry.local_proxy_port = None;
                        entry.last_error = Some(err.clone());
                        ProxyApplyOutcome::AppliedImmediately {
                            apply_status: "apply_failed".to_string(),
                            apply_error: Some(err),
                        }
                    }
                };
                let changed = entry.mode == "blocked"
                    || prev_mode != entry.mode
                    || prev_port != entry.local_proxy_port
                    || prev_gen != entry.generation;
                (outcome, changed)
            };

            if should_invalidate {
                self.invalidate_profile_context(profile, true).await;
            }

            Ok(outcome)
        })
    }

    fn execute_download<'a>(
        &'a self,
        req: DriverDownloadRequest,
    ) -> BoxFuture<'a, Result<DriverDownloadOutcome>> {
        Box::pin(async move { self.run_download(req).await })
    }

    fn doctor_checks<'a>(&'a self, _db_path: &'a Path) -> BoxFuture<'a, Value> {
        Box::pin(async move {
            let binary_path = self.effective_binary();
            let binary_exists = binary_path.as_deref().is_some_and(Path::is_file);
            let (shard_alive, shard_pid) = {
                let state = self.shard_state.lock().await;
                match state.shard.as_ref() {
                    Some(active) if active.handle.client.is_alive() => {
                        (true, Some(active.handle.client.pid()))
                    }
                    _ => (false, None),
                }
            };
            let (registered_profiles, live_profiles) = {
                let map = self.profiles.read().unwrap_or_else(|e| e.into_inner());
                let mut names: Vec<String> = map.keys().cloned().collect();
                names.sort();
                let mut live = Vec::new();
                if shard_alive {
                    for name in &names {
                        if let Some(generation) = map[name].live_generation() {
                            live.push(json!({"profile": name, "generation": generation}));
                        }
                    }
                }
                (names, live)
            };

            json!({
                "driver": DriverKind::ChromiumCdp.as_str(),
                "live_profiles": live_profiles,
                "binary_path": binary_path,
                "binary_exists": binary_exists,
                "spki_hashes_count": self.spki_hashes.len(),
                "max_concurrent_contexts": self.config.max_concurrent_contexts,
                "shard_alive": shard_alive,
                "shard_pid": shard_pid,
                "registered_profiles": registered_profiles,
            })
        })
    }

    fn shutdown<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let _ = self.shutdown_shard().await;
        })
    }
}

pub fn resolve_chromium_binary(configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = configured {
        return Some(path.to_path_buf());
    }
    if let Some(env_bin) = env::var("CHROMIUM_BIN") {
        let trimmed = env_bin.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    #[cfg(unix)]
    return DEFAULT_CHROMIUM_CANDIDATES
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file());

    #[cfg(windows)]
    ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(env::platform_dir)
        .filter(|root| root.is_absolute())
        .flat_map(|root| {
            [
                root.join("Google/Chrome/Application/chrome.exe"),
                root.join("Chromium/Application/chrome.exe"),
            ]
        })
        .find(|path| path.is_file())
}

pub fn resolve_ca_pem_path(configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = configured {
        return Some(path.to_path_buf());
    }
    if let Some(env_pem) = env::var("TRUSTED_CA_PEM") {
        let trimmed = env_pem.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn create_private_dir(path: &Path) -> Result<()> {
    os::create_private_dir(path)
        .with_context(|| format!("failed to create private directory '{}'", path.display()))?;
    os::set_permissions(path, 0o700)
        .with_context(|| format!("failed to restrict private directory '{}'", path.display()))?;
    Ok(())
}

fn unique_token() -> String {
    static FALLBACK_SEQ: AtomicU64 = AtomicU64::new(1);
    let mut raw = [0u8; 12];
    if rand::rngs::SysRng.try_fill_bytes(&mut raw).is_ok() {
        return hex::encode(raw);
    }
    let seq = FALLBACK_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{:x}-{:x}-{:x}", std::process::id(), nanos, seq)
}

fn sanitize_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "default".to_string()
    } else {
        cleaned.chars().take(64).collect()
    }
}

fn write_private_staging_file(
    staging_dir: &Path,
    job_id: &str,
    bytes: &[u8],
) -> Result<(PathBuf, String)> {
    let sha256 = hex::encode(Sha256::digest(bytes));
    let dest = staging_dir.join(format!(
        "cdp-{}-{}.bin",
        sanitize_name(job_id),
        unique_token()
    ));
    let mut file = os::private_open(OpenOptions::new().create_new(true).write(true), &dest)
        .with_context(|| format!("failed to create staging file '{}'", dest.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("failed to write staging file '{}'", dest.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to sync staging file '{}'", dest.display()))?;
    Ok((dest, sha256))
}

async fn wait_for_downloaded_file(download_dir: &Path, guid: &str) -> Result<PathBuf> {
    let candidate = download_dir.join(guid);
    for attempt in 0..DOWNLOAD_FILE_POLL_ATTEMPTS {
        if candidate.is_file() {
            return Ok(candidate);
        }
        if attempt + 1 < DOWNLOAD_FILE_POLL_ATTEMPTS {
            tokio::time::sleep(DOWNLOAD_FILE_POLL_DELAY).await;
        }
    }
    bail!(
        "completed download file '{}' not found in '{}'",
        guid,
        download_dir.display()
    );
}

fn finalize_downloaded_file(
    src_path: &Path,
    staging_dir: &Path,
    job_id: &str,
    max_bytes: u64,
) -> Result<(PathBuf, String, u64)> {
    let mut file = File::open(src_path)
        .with_context(|| format!("failed to open downloaded file '{}'", src_path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total_bytes: u64 = 0;

    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("failed to read downloaded file '{}'", src_path.display()))?;
        if n == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(n as u64);
        if total_bytes > max_bytes {
            return Err(DriverDownloadError::TooLarge {
                bytes: total_bytes,
                max_bytes,
            }
            .into());
        }
        hasher.update(&buf[..n]);
    }
    drop(file);

    if total_bytes == 0 {
        return Err(DriverDownloadError::EmptyBody.into());
    }

    let sha256 = hex::encode(hasher.finalize());
    let dest = staging_dir.join(format!(
        "cdp-{}-{}.bin",
        sanitize_name(job_id),
        unique_token()
    ));

    if fs::rename(src_path, &dest).is_err() {
        fs::copy(src_path, &dest).with_context(|| {
            format!(
                "failed to copy downloaded file '{}' to '{}'",
                src_path.display(),
                dest.display()
            )
        })?;
        let _ = fs::remove_file(src_path);
    }
    if let Err(error) = os::set_permissions(&dest, 0o600) {
        let _ = fs::remove_file(&dest);
        return Err(error)
            .with_context(|| format!("failed to restrict staged file '{}'", dest.display()));
    }

    Ok((dest, sha256, total_bytes))
}

fn get_header_case_insensitive(headers: &Value, name: &str) -> Option<String> {
    let obj = headers.as_object()?;
    for (k, v) in obj {
        if k.eq_ignore_ascii_case(name)
            && let Some(s) = v.as_str()
        {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn extract_filename_from_content_disposition(header: &str) -> Option<String> {
    for part in header.split(';').skip(1) {
        let trimmed = part.trim();
        let Some((key, val)) = trimmed.split_once('=') else {
            continue;
        };
        let key_lower = key.trim().to_ascii_lowercase();
        if key_lower == "filename" {
            let unquoted = val.trim().trim_matches('"').trim();
            if !unquoted.is_empty() {
                return Some(unquoted.to_string());
            }
        }
    }
    None
}

fn extract_host_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let scheme_end = trimmed.find("://")?;
    let after_scheme = &trimmed[scheme_end + 3..];
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if host_port.is_empty() {
        return None;
    }
    if let Some(rest) = host_port.strip_prefix('[') {
        let close = rest.find(']')?;
        let ipv6 = &rest[..close];
        if ipv6.is_empty() {
            return None;
        }
        return Some(ipv6.to_ascii_lowercase());
    }
    let host = host_port.split(':').next().unwrap_or("").trim();
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ChallengeProfile;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn cdp_download_is_bound_to_its_session_frame_and_guid() -> Result<()> {
        let req = DriverDownloadRequest {
            job_id: "job".into(),
            profile: "p1".into(),
            operation_kind: "fetch_binary".into(),
            source_url: "https://portal.example.test/file".into(),
            referer_url: None,
            expected_filename: None,
            max_bytes: 1024,
            allow_html: false,
            challenge_profile: ChallengeProfile::default(),
            proxy_mode: "direct".into(),
            local_proxy_port: None,
            proxy_generation: None,
            staging_dir: PathBuf::new(),
            cancel: CancellationToken::new(),
        };
        let timeout = Duration::from_secs(5);
        let mut nav = NavWaitState::new(
            "tab",
            "main",
            &req.source_url,
            false,
            timeout,
            timeout,
            timeout,
        );
        let mut apply = |session: Option<&str>, method: &str, params| {
            nav.apply_event(
                CdpEvent {
                    session_id: session.map(str::to_owned),
                    method: method.into(),
                    params,
                },
                "ours",
                &req,
            )
        };
        // Two tabs may request the same URL. Only our session may register a child frame.
        apply(
            Some("other"),
            "Page.frameAttached",
            json!({"frameId":"foreign"}),
        )?;
        apply(
            Some("ours"),
            "Page.frameAttached",
            json!({"frameId":"child"}),
        )?;
        for (session, frame, guid) in [
            (Some("other"), "main", "wrong-session"),
            (None, "foreign", "wrong-frame"),
            (None, "child", "ours"),
            (None, "main", "late"),
        ] {
            apply(
                session,
                "Browser.downloadWillBegin",
                json!({
                    "frameId":frame, "guid":guid, "url":req.source_url,
                }),
            )?;
        }
        for (session, guid) in [(None, "late"), (Some("other"), "ours")] {
            assert!(
                apply(
                    session,
                    "Browser.downloadProgress",
                    json!({
                        "guid":guid, "state":"completed", "receivedBytes":2048,
                    })
                )?
                .is_none()
            );
        }
        let result = apply(
            None,
            "Browser.downloadProgress",
            json!({
                "guid":"ours", "state":"completed", "receivedBytes":1024,
            }),
        )?;
        assert!(
            matches!(result, Some(NavigationResult::FileDownload { guid, final_url, .. })
            if guid == "ours" && final_url == req.source_url)
        );
        Ok(())
    }

    #[test]
    fn only_a_started_and_applied_profile_reports_a_generation() {
        let mut profile = ProfileBindingState {
            mode: "proxy".to_string(),
            generation: Some("b2".to_string()),
            ..Default::default()
        };
        assert_eq!(profile.live_generation(), None);
        profile.started = true;
        assert_eq!(profile.live_generation(), None);
        profile.local_proxy_port = Some(8080);
        assert_eq!(profile.live_generation(), Some("b2"));
        profile.last_error = Some("failed".to_string());
        assert_eq!(profile.live_generation(), None);
        profile.last_error = None;
        profile.mode = "blocked".to_string();
        assert_eq!(profile.live_generation(), None);
        profile.mode = "direct".to_string();
        assert_eq!(profile.live_generation(), Some("b2"));
        profile.started = false;
        assert_eq!(profile.live_generation(), None);
    }

    #[test]
    fn finalize_downloaded_file_reports_typed_size_failures() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let oversized = tmp.path().join("big.bin");
        fs::write(&oversized, vec![7u8; 2048]).expect("write");
        let error = finalize_downloaded_file(&oversized, tmp.path(), "job", 1024).unwrap_err();
        assert_eq!(
            error.downcast_ref::<DriverDownloadError>(),
            Some(&DriverDownloadError::TooLarge {
                bytes: 2048,
                max_bytes: 1024
            })
        );
        assert!(oversized.exists());

        let empty = tmp.path().join("empty.bin");
        fs::write(&empty, b"").expect("write");
        let error = finalize_downloaded_file(&empty, tmp.path(), "job", 1024).unwrap_err();
        assert_eq!(
            DriverDownloadError::classify(&error),
            ("upstream_empty_body".to_string(), true)
        );
    }

    #[tokio::test]
    async fn apply_proxy_state_enforces_fail_closed_rules() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let driver = ChromiumCdpDriver::new(ChromiumCdpConfig {
            binary: None,
            ca_pem_path: None,
            max_concurrent_contexts: 2,
            max_tasks_per_shard: 10,
            navigation_timeout: Duration::from_secs(15),
            download_timeout: Duration::from_secs(30),
            challenge_timeout: Duration::from_secs(15),
            shard_root_dir: tmp.path().join("shards"),
        });

        let blocked = driver
            .apply_proxy_state("p1", "gen-1", "blocked", Some(18080))
            .await
            .expect("apply blocked");
        assert_eq!(
            blocked,
            ProxyApplyOutcome::AppliedImmediately {
                apply_status: "blocked".to_string(),
                apply_error: None,
            }
        );

        let missing_port = driver
            .apply_proxy_state("p1", "gen-2", "proxy", None)
            .await
            .expect("apply missing port");
        assert_eq!(
            missing_port,
            ProxyApplyOutcome::AppliedImmediately {
                apply_status: "apply_failed".to_string(),
                apply_error: Some("missing local loopback proxy port".to_string()),
            }
        );

        let proxy_ok = driver
            .apply_proxy_state("p1", "gen-3", "proxy", Some(19001))
            .await
            .expect("apply proxy ok");
        assert_eq!(
            proxy_ok,
            ProxyApplyOutcome::AppliedImmediately {
                apply_status: "applied".to_string(),
                apply_error: None,
            }
        );

        let direct_ok = driver
            .apply_proxy_state("p2", "gen-4", "direct", None)
            .await
            .expect("apply direct ok");
        assert_eq!(
            direct_ok,
            ProxyApplyOutcome::AppliedImmediately {
                apply_status: "applied".to_string(),
                apply_error: None,
            }
        );

        let blocked_req = DriverDownloadRequest {
            job_id: "job-blocked".to_string(),
            profile: "p1".to_string(),
            operation_kind: "fetch_binary".to_string(),
            source_url: "http://127.0.0.1:9/test".to_string(),
            referer_url: None,
            expected_filename: None,
            max_bytes: 1024,
            allow_html: false,
            challenge_profile: ChallengeProfile::default(),
            proxy_mode: "blocked".to_string(),
            local_proxy_port: None,
            proxy_generation: Some("gen-1".to_string()),
            staging_dir: tmp.path().join("staging"),
            cancel: CancellationToken::new(),
        };
        assert!(driver.execute_download(blocked_req).await.is_err());

        let proxy_no_port_req = DriverDownloadRequest {
            job_id: "job-proxy-noport".to_string(),
            profile: "p1".to_string(),
            operation_kind: "fetch_binary".to_string(),
            source_url: "http://127.0.0.1:9/test".to_string(),
            referer_url: None,
            expected_filename: None,
            max_bytes: 1024,
            allow_html: false,
            challenge_profile: ChallengeProfile::default(),
            proxy_mode: "proxy".to_string(),
            local_proxy_port: None,
            proxy_generation: Some("gen-2".to_string()),
            staging_dir: tmp.path().join("staging"),
            cancel: CancellationToken::new(),
        };
        assert!(driver.execute_download(proxy_no_port_req).await.is_err());

        let doctor = driver
            .doctor_checks(&tmp.path().join("worker.sqlite"))
            .await;
        assert_eq!(doctor["driver"], "chromium_cdp");
        assert_eq!(doctor["max_concurrent_contexts"], 2);
        assert_eq!(doctor["shard_alive"], false);
        assert!(doctor["registered_profiles"].is_array());
    }

    #[tokio::test]
    async fn local_end_to_end_inline_and_download_with_real_chromium() {
        let Some(binary) = resolve_chromium_binary(None).filter(|p| p.is_file()) else {
            return;
        };

        let inline_body: &[u8] = b"col1,col2\n1,2\n";
        let download_body: Vec<u8> = (0u8..=255u8).cycle().take(4096).collect();
        let expected_inline_sha = hex::encode(Sha256::digest(inline_body));
        let expected_download_sha = hex::encode(Sha256::digest(&download_body));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback test server");
        let addr = listener.local_addr().expect("local addr");
        let server_cancel = CancellationToken::new();
        let server_cancel_task = server_cancel.clone();
        let download_body_srv = download_body.clone();

        let server_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = server_cancel_task.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((mut stream, _)) = accepted else {
                            break;
                        };
                        let dl_body = download_body_srv.clone();
                        tokio::spawn(async move {
                            let mut buf = [0u8; 4096];
                            let Ok(n) = stream.read(&mut buf).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            let req_text = String::from_utf8_lossy(&buf[..n]);
                            let path = req_text
                                .lines()
                                .next()
                                .and_then(|line| line.split_whitespace().nth(1))
                                .unwrap_or("/");

                            match path {
                                "/inline" => {
                                    let resp = format!(
                                        "HTTP/1.1 200 OK\r\n\
                                         Set-Cookie: session_id=abc123; Path=/\r\n\
                                         Content-Type: text/plain; charset=utf-8\r\n\
                                         Content-Length: {}\r\n\
                                         Connection: close\r\n\r\n",
                                        inline_body.len()
                                    );
                                    let _ = stream.write_all(resp.as_bytes()).await;
                                    let _ = stream.write_all(inline_body).await;
                                }
                                "/csv" => {
                                    let resp = format!(
                                        "HTTP/1.1 200 OK\r\n\
                                         Set-Cookie: csv_sid=xyz789; Path=/\r\n\
                                         Content-Type: text/csv\r\n\
                                         Content-Length: {}\r\n\
                                         Connection: close\r\n\r\n",
                                        inline_body.len()
                                    );
                                    let _ = stream.write_all(resp.as_bytes()).await;
                                    let _ = stream.write_all(inline_body).await;
                                }
                                "/download" => {
                                    let resp = format!(
                                        "HTTP/1.1 200 OK\r\n\
                                         Content-Disposition: attachment; filename=\"doc.bin\"\r\n\
                                         Content-Type: application/octet-stream\r\n\
                                         Content-Length: {}\r\n\
                                         Connection: close\r\n\r\n",
                                        dl_body.len()
                                    );
                                    let _ = stream.write_all(resp.as_bytes()).await;
                                    let _ = stream.write_all(&dl_body).await;
                                }
                                _ => {
                                    let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                    let _ = stream.write_all(resp.as_bytes()).await;
                                }
                            }
                            let _ = stream.shutdown().await;
                        });
                    }
                }
            }
        });

        let tmp = tempfile::tempdir().expect("tempdir");
        let staging_dir = tmp.path().join("staging");
        let driver = ChromiumCdpDriver::new(ChromiumCdpConfig {
            binary: Some(binary),
            ca_pem_path: None,
            max_concurrent_contexts: 2,
            max_tasks_per_shard: 50,
            navigation_timeout: Duration::from_secs(30),
            download_timeout: Duration::from_secs(60),
            challenge_timeout: Duration::from_secs(30),
            shard_root_dir: tmp.path().join("shards"),
        });

        let inline_outcome = driver
            .execute_download(DriverDownloadRequest {
                job_id: "test-inline".to_string(),
                profile: "test-prof".to_string(),
                operation_kind: "fetch_text".to_string(),
                source_url: format!("http://{addr}/inline"),
                referer_url: None,
                expected_filename: Some("listing.csv".to_string()),
                max_bytes: 1024 * 1024,
                allow_html: false,
                challenge_profile: ChallengeProfile::default(),
                proxy_mode: "direct".to_string(),
                local_proxy_port: None,
                proxy_generation: None,
                staging_dir: staging_dir.clone(),
                cancel: CancellationToken::new(),
            })
            .await
            .expect("inline execute_download succeeded");

        let DriverDownloadOutcome::Staged(inline_staged) = inline_outcome else {
            panic!("expected Staged outcome for /inline");
        };
        assert_eq!(inline_staged.transfer_mode, "browser_fetch");
        assert_eq!(inline_staged.sha256, expected_inline_sha);
        assert_eq!(inline_staged.size_bytes, inline_body.len() as u64);
        assert_eq!(
            fs::read(&inline_staged.staging_path).expect("read staged inline"),
            inline_body
        );
        let cookies = inline_staged
            .exported_cookies
            .expect("expected exported cookies from /inline");
        let cookie_hdr = cookies.build_cookie_header("127.0.0.1", "/", false, None, 0);
        assert!(cookie_hdr.as_str().contains("session_id=abc123"));

        let csv_outcome = driver
            .execute_download(DriverDownloadRequest {
                job_id: "test-csv".to_string(),
                profile: "test-prof".to_string(),
                operation_kind: "fetch_text".to_string(),
                source_url: format!("http://{addr}/csv"),
                referer_url: None,
                expected_filename: Some("listing.csv".to_string()),
                max_bytes: 1024 * 1024,
                allow_html: false,
                challenge_profile: ChallengeProfile::default(),
                proxy_mode: "direct".to_string(),
                local_proxy_port: None,
                proxy_generation: None,
                staging_dir: staging_dir.clone(),
                cancel: CancellationToken::new(),
            })
            .await
            .expect("csv execute_download succeeded");

        let DriverDownloadOutcome::Staged(csv_staged) = csv_outcome else {
            panic!("expected Staged outcome for /csv");
        };
        assert_eq!(csv_staged.sha256, expected_inline_sha);

        let dl_outcome = driver
            .execute_download(DriverDownloadRequest {
                job_id: "test-download".to_string(),
                profile: "test-prof".to_string(),
                operation_kind: "fetch_binary".to_string(),
                source_url: format!("http://{addr}/download"),
                referer_url: None,
                expected_filename: None,
                max_bytes: 1024 * 1024,
                allow_html: false,
                challenge_profile: ChallengeProfile::default(),
                proxy_mode: "direct".to_string(),
                local_proxy_port: None,
                proxy_generation: None,
                staging_dir: staging_dir.clone(),
                cancel: CancellationToken::new(),
            })
            .await
            .expect("attachment execute_download succeeded");

        let DriverDownloadOutcome::Staged(dl_staged) = dl_outcome else {
            panic!("expected Staged outcome for /download");
        };
        assert_eq!(dl_staged.transfer_mode, "browser_download");
        assert_eq!(dl_staged.filename.as_deref(), Some("doc.bin"));
        assert_eq!(dl_staged.sha256, expected_download_sha);

        let oversized = driver
            .execute_download(DriverDownloadRequest {
                job_id: "test-oversized".to_string(),
                profile: "test-prof".to_string(),
                operation_kind: "fetch_binary".to_string(),
                source_url: format!("http://{addr}/download"),
                referer_url: None,
                expected_filename: None,
                max_bytes: 100,
                allow_html: false,
                challenge_profile: ChallengeProfile::default(),
                proxy_mode: "direct".to_string(),
                local_proxy_port: None,
                proxy_generation: None,
                staging_dir: staging_dir.clone(),
                cancel: CancellationToken::new(),
            })
            .await;
        assert!(oversized.is_err());

        let db_path = tmp.path().join("worker.sqlite");
        let prof_ctx = DriverProfileContext {
            db_path: db_path.clone(),
            profile: "test-prof".to_string(),
            managed: false,
        };
        let provisioned = driver.provision_profile(&prof_ctx).await.unwrap();
        assert_eq!(provisioned["provisioned"], true);

        let started = driver.start_profile(&prof_ctx, Ok(None), 4).await.unwrap();
        assert_eq!(started["status"], "started");

        let health = driver.inspect_profile(&db_path, "test-prof").await;
        assert_eq!(health.driver_kind, DriverKind::ChromiumCdp);
        assert!(health.running);
        assert!(health.connected);

        let stopped = driver.stop_profile(&db_path, "test-prof").await.unwrap();
        assert_eq!(stopped["status"], "stopped");
        assert_eq!(stopped["shard_stopped"], true);

        driver.shutdown().await;
        server_cancel.cancel();
        let _ = server_handle.await;
    }

    #[test]
    fn sanitize_cdp_cookies_for_set_filters_expired_and_preserves_session_cookies() {
        let raw = vec![
            json!({
                "name": "session_tok",
                "value": "s1",
                "domain": ".example.test",
                "path": "/",
                "secure": true,
                "httpOnly": true,
                "session": true,
                "expires": -1
            }),
            json!({
                "name": "expired_tok",
                "value": "old",
                "domain": ".example.test",
                "path": "/",
                "secure": true,
                "httpOnly": false,
                "session": false,
                "expires": 1000.0
            }),
            json!({
                "name": "fresh_tok",
                "value": "v2",
                "domain": ".example.test",
                "path": "/",
                "secure": true,
                "httpOnly": true,
                "session": false,
                "expires": 2000.0,
                "sameSite": "Lax",
                "partitionKey": {
                    "topLevelSite": "https://example.test",
                    "hasCrossSiteAncestor": false
                }
            }),
        ];

        let sanitized = sanitize_cdp_cookies_for_set(&raw, 1500.0);
        assert_eq!(sanitized.len(), 2);
        assert_eq!(sanitized[0]["name"], "session_tok");
        assert!(sanitized[0].get("expires").is_none());
        assert_eq!(sanitized[1]["name"], "fresh_tok");
        assert_eq!(sanitized[1]["expires"], 2000.0);
        assert_eq!(sanitized[1]["sameSite"], "Lax");
        assert!(sanitized[1]["partitionKey"].is_object());
    }

    #[tokio::test]
    async fn persistent_context_restores_cookies_and_waits_for_js_challenge_resolution() {
        let Some(binary) = resolve_chromium_binary(None).filter(|p| p.is_file()) else {
            return;
        };

        let protected_csv = b"id,amount\n1,4200.50\n";
        let protected_bin: Vec<u8> = (0u8..=255u8).cycle().take(2048).collect();
        let expected_csv_sha = hex::encode(Sha256::digest(protected_csv));
        let expected_bin_sha = hex::encode(Sha256::digest(&protected_bin));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback test server");
        let addr = listener.local_addr().expect("local addr");
        let server_cancel = CancellationToken::new();
        let server_cancel_task = server_cancel.clone();
        let bin_srv = protected_bin.clone();

        let server_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = server_cancel_task.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((mut stream, _)) = accepted else {
                            break;
                        };
                        let dl_bin = bin_srv.clone();
                        tokio::spawn(async move {
                            let mut buf = [0u8; 8192];
                            let Ok(n) = stream.read(&mut buf).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            let req_text = String::from_utf8_lossy(&buf[..n]);
                            let path = req_text
                                .lines()
                                .next()
                                .and_then(|line| line.split_whitespace().nth(1))
                                .unwrap_or("/");
                            let has_solved_cookie = req_text.lines().any(|line| {
                                line.split_once(':').is_some_and(|(k, v)| {
                                    k.eq_ignore_ascii_case("cookie")
                                        && v.contains("gate_auth=solved_ok")
                                })
                            });

                            match path {
                                "/protected-csv" if has_solved_cookie => {
                                    let resp = format!(
                                        "HTTP/1.1 200 OK\r\n\
                                         Content-Type: text/csv; charset=utf-8\r\n\
                                         Content-Length: {}\r\n\
                                         Connection: close\r\n\r\n",
                                        protected_csv.len()
                                    );
                                    let _ = stream.write_all(resp.as_bytes()).await;
                                    let _ = stream.write_all(protected_csv).await;
                                }
                                "/protected-download" if has_solved_cookie => {
                                    let resp = format!(
                                        "HTTP/1.1 200 OK\r\n\
                                         Content-Disposition: attachment; filename=\"estimate.bin\"\r\n\
                                         Content-Type: application/octet-stream\r\n\
                                         Content-Length: {}\r\n\
                                         Connection: close\r\n\r\n",
                                        dl_bin.len()
                                    );
                                    let _ = stream.write_all(resp.as_bytes()).await;
                                    let _ = stream.write_all(&dl_bin).await;
                                }
                                "/protected-csv" | "/protected-download" => {
                                    // Takes 900ms (> old 500ms loadEventFired timeout) before solving & redirecting.
                                    let html = format!(
                                        "<!doctype html><html><body>\
                                         <div id=\"challenge_gate\">Verifying browser...</div>\
                                         <script>\
                                         setTimeout(function() {{\
                                             document.cookie = 'gate_auth=solved_ok; Path=/';\
                                             window.location.replace('{path}');\
                                         }}, 900);\
                                         </script></body></html>"
                                    );
                                    let resp = format!(
                                        "HTTP/1.1 200 OK\r\n\
                                         Content-Type: text/html; charset=utf-8\r\n\
                                         Content-Length: {}\r\n\
                                         Connection: close\r\n\r\n",
                                        html.len()
                                    );
                                    let _ = stream.write_all(resp.as_bytes()).await;
                                    let _ = stream.write_all(html.as_bytes()).await;
                                }
                                "/stuck-challenge" => {
                                    let html = "<!doctype html><html><body><div id=\"challenge_gate\">Blocked</div></body></html>";
                                    let resp = format!(
                                        "HTTP/1.1 200 OK\r\n\
                                         Content-Type: text/html; charset=utf-8\r\n\
                                         Content-Length: {}\r\n\
                                         Connection: close\r\n\r\n",
                                        html.len()
                                    );
                                    let _ = stream.write_all(resp.as_bytes()).await;
                                    let _ = stream.write_all(html.as_bytes()).await;
                                }
                                "/require-persisted-cookie" => {
                                    if has_solved_cookie {
                                        let resp = format!(
                                            "HTTP/1.1 200 OK\r\n\
                                             Content-Type: text/csv\r\n\
                                             Content-Length: {}\r\n\
                                             Connection: close\r\n\r\n",
                                            protected_csv.len()
                                        );
                                        let _ = stream.write_all(resp.as_bytes()).await;
                                        let _ = stream.write_all(protected_csv).await;
                                    } else {
                                        let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                        let _ = stream.write_all(resp.as_bytes()).await;
                                    }
                                }
                                _ => {
                                    let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                    let _ = stream.write_all(resp.as_bytes()).await;
                                }
                            }
                            let _ = stream.shutdown().await;
                        });
                    }
                }
            }
        });

        let challenge_profile = ChallengeProfile {
            profile_key: "test_gate".to_string(),
            challenge_markers: vec![crate::protocol::ChallengeMarker {
                marker_type: "substring_ci".to_string(),
                value: Some("id=\"challenge_gate\"".to_string()),
                name: None,
                values: None,
            }],
            ..Default::default()
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let staging_dir = tmp.path().join("staging");
        // 0. On the same shard (max_tasks_per_shard=50), the profile keeps the exact same persistent BrowserContext.
        let persistent_driver = ChromiumCdpDriver::new(ChromiumCdpConfig {
            binary: Some(binary.clone()),
            ca_pem_path: None,
            max_concurrent_contexts: 2,
            max_tasks_per_shard: 50,
            navigation_timeout: Duration::from_secs(15),
            download_timeout: Duration::from_secs(30),
            challenge_timeout: Duration::from_secs(5),
            shard_root_dir: tmp.path().join("shards-persistent"),
        });
        let first_same_shard = persistent_driver
            .execute_download(DriverDownloadRequest {
                job_id: "same-shard-1".to_string(),
                profile: "p_same".to_string(),
                operation_kind: "fetch_text".to_string(),
                source_url: format!("http://{addr}/protected-csv"),
                referer_url: None,
                expected_filename: None,
                max_bytes: 1024 * 1024,
                allow_html: false,
                challenge_profile: challenge_profile.clone(),
                proxy_mode: "direct".to_string(),
                local_proxy_port: None,
                proxy_generation: Some("g1".to_string()),
                staging_dir: staging_dir.clone(),
                cancel: CancellationToken::new(),
            })
            .await
            .expect("same-shard challenge fetch succeeds");
        assert!(matches!(first_same_shard, DriverDownloadOutcome::Staged(_)));
        let ctx_id_1 = {
            let map = persistent_driver.profile_contexts.lock().await;
            map.get("p_same")
                .map(|e| e.browser_context_id.clone())
                .expect("persistent BrowserContext must remain registered")
        };
        let second_same_shard = persistent_driver
            .execute_download(DriverDownloadRequest {
                job_id: "same-shard-2".to_string(),
                profile: "p_same".to_string(),
                operation_kind: "fetch_text".to_string(),
                source_url: format!("http://{addr}/require-persisted-cookie"),
                referer_url: None,
                expected_filename: None,
                max_bytes: 1024 * 1024,
                allow_html: false,
                challenge_profile: challenge_profile.clone(),
                proxy_mode: "direct".to_string(),
                local_proxy_port: None,
                proxy_generation: Some("g1".to_string()),
                staging_dir: staging_dir.clone(),
                cancel: CancellationToken::new(),
            })
            .await
            .expect("same-shard persisted BrowserContext must keep cookies");
        assert!(matches!(
            second_same_shard,
            DriverDownloadOutcome::Staged(_)
        ));
        let ctx_id_2 = {
            let map = persistent_driver.profile_contexts.lock().await;
            map.get("p_same")
                .map(|e| e.browser_context_id.clone())
                .expect("persistent BrowserContext must remain registered")
        };
        assert_eq!(ctx_id_1, ctx_id_2);
        persistent_driver.shutdown().await;

        // Set max_tasks_per_shard=1 so the 2nd & 3rd tasks exercise shard rotation + Storage.setCookies!
        let driver = ChromiumCdpDriver::new(ChromiumCdpConfig {
            binary: Some(binary),
            ca_pem_path: None,
            max_concurrent_contexts: 2,
            max_tasks_per_shard: 1,
            navigation_timeout: Duration::from_secs(15),
            download_timeout: Duration::from_secs(30),
            challenge_timeout: Duration::from_secs(3),
            shard_root_dir: tmp.path().join("shards"),
        });

        // 1. Solve JS challenge (900ms) -> redirects to /protected-csv and exports gate_auth cookie.
        let out1 = driver
            .execute_download(DriverDownloadRequest {
                job_id: "ch-csv".to_string(),
                profile: "p01".to_string(),
                operation_kind: "fetch_text".to_string(),
                source_url: format!("http://{addr}/protected-csv"),
                referer_url: None,
                expected_filename: Some("data.csv".to_string()),
                max_bytes: 1024 * 1024,
                allow_html: false,
                challenge_profile: challenge_profile.clone(),
                proxy_mode: "direct".to_string(),
                local_proxy_port: None,
                proxy_generation: Some("g1".to_string()),
                staging_dir: staging_dir.clone(),
                cancel: CancellationToken::new(),
            })
            .await
            .expect("JS challenge CSV fetch must succeed");
        let DriverDownloadOutcome::Staged(staged1) = out1 else {
            panic!("expected staged outcome");
        };
        assert_eq!(staged1.sha256, expected_csv_sha);
        let jar1 = staged1.exported_cookies.expect("exported cookies");
        assert!(
            jar1.build_cookie_header("127.0.0.1", "/", false, None, 0)
                .as_str()
                .contains("gate_auth=solved_ok")
        );

        // 2. Across shard rotation (max_tasks_per_shard=1), /require-persisted-cookie receives gate_auth immediately!
        let out2 = driver
            .execute_download(DriverDownloadRequest {
                job_id: "persisted-cookie".to_string(),
                profile: "p01".to_string(),
                operation_kind: "fetch_text".to_string(),
                source_url: format!("http://{addr}/require-persisted-cookie"),
                referer_url: None,
                expected_filename: None,
                max_bytes: 1024 * 1024,
                allow_html: false,
                challenge_profile: challenge_profile.clone(),
                proxy_mode: "direct".to_string(),
                local_proxy_port: None,
                proxy_generation: Some("g1".to_string()),
                staging_dir: staging_dir.clone(),
                cancel: CancellationToken::new(),
            })
            .await
            .expect("persisted cookie across shard rotation must succeed");
        let DriverDownloadOutcome::Staged(staged2) = out2 else {
            panic!("expected staged outcome");
        };
        assert_eq!(staged2.sha256, expected_csv_sha);

        // 3. Another profile (no cookie) hits JS challenge -> redirects to attachment download.
        let out3 = driver
            .execute_download(DriverDownloadRequest {
                job_id: "ch-dl".to_string(),
                profile: "p02".to_string(),
                operation_kind: "fetch_binary".to_string(),
                source_url: format!("http://{addr}/protected-download"),
                referer_url: None,
                expected_filename: None,
                max_bytes: 1024 * 1024,
                allow_html: false,
                challenge_profile: challenge_profile.clone(),
                proxy_mode: "direct".to_string(),
                local_proxy_port: None,
                proxy_generation: Some("g1".to_string()),
                staging_dir: staging_dir.clone(),
                cancel: CancellationToken::new(),
            })
            .await
            .expect("JS challenge redirect to attachment download must succeed");
        let DriverDownloadOutcome::Staged(staged3) = out3 else {
            panic!("expected staged outcome");
        };
        assert_eq!(staged3.transfer_mode, "browser_download");
        assert_eq!(staged3.filename.as_deref(), Some("estimate.bin"));
        assert_eq!(staged3.sha256, expected_bin_sha);

        // 4. Proxy change invalidates saved cookies for p01, so /require-persisted-cookie gets 403!
        driver
            .apply_proxy_state("p01", "g2", "direct", None)
            .await
            .unwrap();
        let after_proxy_change = driver
            .execute_download(DriverDownloadRequest {
                job_id: "after-gen".to_string(),
                profile: "p01".to_string(),
                operation_kind: "fetch_text".to_string(),
                source_url: format!("http://{addr}/require-persisted-cookie"),
                referer_url: None,
                expected_filename: None,
                max_bytes: 1024 * 1024,
                allow_html: false,
                challenge_profile: challenge_profile.clone(),
                proxy_mode: "direct".to_string(),
                local_proxy_port: None,
                proxy_generation: Some("g2".to_string()),
                staging_dir: staging_dir.clone(),
                cancel: CancellationToken::new(),
            })
            .await
            .unwrap_err();
        assert_eq!(
            after_proxy_change.downcast_ref::<DriverDownloadError>(),
            Some(&DriverDownloadError::HttpStatus(403)),
            "unexpected error for after_proxy_change: {after_proxy_change:#}"
        );

        // 5. Unresolved challenge times out cleanly with DriverDownloadError::ChallengeBlocked.
        let stuck_err = driver
            .execute_download(DriverDownloadRequest {
                job_id: "stuck-ch".to_string(),
                profile: "p02".to_string(),
                operation_kind: "fetch_text".to_string(),
                source_url: format!("http://{addr}/stuck-challenge"),
                referer_url: None,
                expected_filename: None,
                max_bytes: 1024 * 1024,
                allow_html: false,
                challenge_profile,
                proxy_mode: "direct".to_string(),
                local_proxy_port: None,
                proxy_generation: Some("g1".to_string()),
                staging_dir: staging_dir.clone(),
                cancel: CancellationToken::new(),
            })
            .await
            .unwrap_err();
        assert_eq!(
            stuck_err.downcast_ref::<DriverDownloadError>(),
            Some(&DriverDownloadError::ChallengeBlocked)
        );
        assert_eq!(
            DriverDownloadError::classify(&stuck_err),
            ("challenge_blocked".to_string(), true)
        );

        driver.shutdown().await;
        server_cancel.cancel();
        let _ = server_handle.await;
    }
}

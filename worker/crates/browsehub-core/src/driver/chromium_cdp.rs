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

const DEFAULT_WINDOW_SIZE: (u32, u32) = (1366, 768);
const CDP_CONTROL_TIMEOUT: Duration = Duration::from_secs(15);
const ABORTED_DOWNLOAD_GRACE: Duration = Duration::from_secs(5);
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
    client: Arc<CdpPipeClient>,
    user_data_dir: PathBuf,
    user_agent: Option<String>,
    started_at: Instant,
    cleaned: AtomicBool,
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

struct ContextCleanupGuard {
    client: Arc<CdpPipeClient>,
    browser_context_id: String,
    temp_download_dir: Option<PathBuf>,
    disarmed: bool,
}

impl ContextCleanupGuard {
    fn new(
        client: Arc<CdpPipeClient>,
        browser_context_id: String,
        temp_download_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            client,
            browser_context_id,
            temp_download_dir,
            disarmed: false,
        }
    }

    async fn cleanup(mut self) {
        self.disarmed = true;
        let _ = self
            .client
            .send_with_timeout(
                "Target.disposeBrowserContext",
                json!({ "browserContextId": self.browser_context_id }),
                None,
                CDP_CONTROL_TIMEOUT,
            )
            .await;
        if let Some(dir) = &self.temp_download_dir {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

impl Drop for ContextCleanupGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        self.disarmed = true;
        if let Some(dir) = &self.temp_download_dir {
            let _ = fs::remove_dir_all(dir);
        }
        let client = Arc::clone(&self.client);
        let context_id = self.browser_context_id.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = client
                    .send_with_timeout(
                        "Target.disposeBrowserContext",
                        json!({ "browserContextId": context_id }),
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
        request_id: String,
        content_type: Option<String>,
        content_disposition_filename: Option<String>,
        final_url: String,
        status: Option<u16>,
    },
}

/// Concrete `BrowserDriver` running a sharded headless Chromium process over
/// `--remote-debugging-pipe` with per-task isolated `BrowserContext`s.
pub struct ChromiumCdpDriver {
    config: ChromiumCdpConfig,
    resolved_binary: Option<PathBuf>,
    spki_hashes: Vec<String>,
    shard_state: Arc<Mutex<CdpShardState>>,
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

        let handle = Arc::new(ShardHandle {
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
        let client = Arc::clone(&shard.client);

        create_private_dir(&req.staging_dir)?;
        let temp_download_dir = req.staging_dir.join(format!(".cdp-dl-{}", unique_token()));
        create_private_dir(&temp_download_dir)?;

        let mut context_params = serde_json::Map::new();
        context_params.insert("disposeOnDetach".to_string(), Value::Bool(true));
        if mode == "proxy" {
            let port = req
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

        let ctx_res = match client
            .send_with_timeout(
                "Target.createBrowserContext",
                Value::Object(context_params),
                None,
                CDP_CONTROL_TIMEOUT,
            )
            .await
        {
            Ok(val) => val,
            Err(err) => {
                let _ = fs::remove_dir_all(&temp_download_dir);
                return Err(err).context("Target.createBrowserContext failed");
            }
        };

        let browser_context_id = match ctx_res
            .get("browserContextId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(id) => id.to_string(),
            None => {
                let _ = fs::remove_dir_all(&temp_download_dir);
                bail!("Target.createBrowserContext returned empty browserContextId");
            }
        };

        let cleanup_guard = ContextCleanupGuard::new(
            Arc::clone(&client),
            browser_context_id.clone(),
            Some(temp_download_dir.clone()),
        );

        let staged_res = self
            .execute_in_context(&shard, &browser_context_id, &temp_download_dir, req)
            .await;

        cleanup_guard.cleanup().await;

        staged_res.map(|staged| DriverDownloadOutcome::Staged(Box::new(staged)))
    }

    async fn execute_in_context(
        &self,
        shard: &ShardHandle,
        browser_context_id: &str,
        temp_download_dir: &Path,
        req: &DriverDownloadRequest,
    ) -> Result<DriverStagedDownload> {
        let client = &shard.client;

        client
            .send_with_timeout(
                "Browser.setDownloadBehavior",
                json!({
                    "behavior": "allowAndName",
                    "downloadPath": temp_download_dir.to_string_lossy(),
                    "browserContextId": browser_context_id,
                    "eventsEnabled": true,
                }),
                None,
                CDP_CONTROL_TIMEOUT,
            )
            .await
            .context("Browser.setDownloadBehavior failed")?;

        let target_res = client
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
            .context("Target.createTarget failed")?;

        let target_id = target_res
            .get("targetId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Target.createTarget returned empty targetId"))?
            .to_string();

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
            .unwrap_or_else(|| target_id.clone());

        let nav_aborted = if let Some(err_text) = nav_res
            .get("errorText")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if err_text == "net::ERR_ABORTED" {
                true
            } else {
                bail!("navigation failed for '{}': {}", req.source_url, err_text);
            }
        } else {
            false
        };

        let nav_outcome = self
            .wait_for_navigation_or_download(
                &mut events_rx,
                &session_id,
                &target_id,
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
                    let downloaded_file =
                        wait_for_downloaded_file(temp_download_dir, &guid).await?;
                    let (staging_path, sha256, size_bytes) = finalize_downloaded_file(
                        &downloaded_file,
                        &req.staging_dir,
                        &req.job_id,
                        req.max_bytes,
                    )?;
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
                    request_id,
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
                    let body_res = client
                        .send_with_timeout(
                            "Network.getResponseBody",
                            json!({ "requestId": request_id }),
                            Some(&session_id),
                            self.config.download_timeout,
                        )
                        .await
                        .context("Network.getResponseBody failed")?;

                    let body_str = body_res
                        .get("body")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("Network.getResponseBody missing 'body' field"))?;
                    let base64_encoded = body_res
                        .get("base64Encoded")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);

                    let bytes = if base64_encoded {
                        BASE64_STANDARD
                            .decode(body_str.as_bytes())
                            .context("failed to base64-decode CDP response body")?
                    } else {
                        body_str.as_bytes().to_vec()
                    };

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
            .export_context_session(shard, browser_context_id, &final_url, &req.source_url)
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
    ) -> (Option<ChipsCookieJar>, Option<String>, Option<String>) {
        let client = &shard.client;

        let exported_cookies = match client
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
                .map(|arr| ChipsCookieJar::from_cdp_cookies(arr))
                .filter(|jar| jar.cookie_count() > 0),
            Err(_) => None,
        };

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

    async fn wait_for_navigation_or_download(
        &self,
        events_rx: &mut broadcast::Receiver<CdpEvent>,
        session_id: &str,
        target_id: &str,
        main_frame_id: &str,
        nav_aborted: bool,
        req: &DriverDownloadRequest,
    ) -> Result<NavigationResult> {
        let mut known_frames: HashSet<String> = HashSet::new();
        known_frames.insert(target_id.to_string());
        known_frames.insert(main_frame_id.to_string());

        let mut main_request_id: Option<String> = None;
        let mut main_response_received = false;
        let mut main_loading_finished = false;
        let mut page_loaded = false;
        let mut response_content_type: Option<String> = None;
        let mut response_disposition_filename: Option<String> = None;
        let mut response_status: Option<u16> = None;
        let mut final_url = req.source_url.clone();

        let mut active_download_guid: Option<String> = None;
        let mut suggested_filename: Option<String> = None;
        let mut download_url: Option<String> = None;

        let mut deadline = tokio::time::Instant::now()
            + if nav_aborted {
                self.config.navigation_timeout.min(ABORTED_DOWNLOAD_GRACE)
            } else {
                self.config.navigation_timeout
            };

        loop {
            let sleep_until_deadline = tokio::time::sleep_until(deadline);
            tokio::pin!(sleep_until_deadline);

            let event = tokio::select! {
                _ = req.cancel.cancelled() => {
                    bail!("download '{}' cancelled", req.job_id);
                }
                _ = &mut sleep_until_deadline => {
                    if page_loaded && main_response_received && let Some(request_id) = main_request_id {
                        return Ok(NavigationResult::InlineDocument {
                            request_id,
                            content_type: response_content_type,
                            content_disposition_filename: response_disposition_filename,
                            final_url,
                            status: response_status,
                        });
                    }
                    if active_download_guid.is_some() {
                        bail!(
                            "browser download timed out after {:?} for '{}'",
                            self.config.download_timeout,
                            req.source_url
                        );
                    }
                    if nav_aborted {
                        bail!(
                            "navigation aborted (net::ERR_ABORTED) without triggering a download for '{}'",
                            req.source_url
                        );
                    }
                    bail!(
                        "navigation timed out after {:?} for '{}'",
                        self.config.navigation_timeout,
                        req.source_url
                    );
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
                        let frame_matches = !ev_frame.is_empty() && known_frames.contains(ev_frame);
                        let url_matches = event
                            .params
                            .get("url")
                            .and_then(Value::as_str)
                            .is_some_and(|u| u == req.source_url || u == final_url);

                        if active_download_guid.is_none()
                            && (frame_matches || (ev_frame.is_empty() && url_matches))
                            && let Some(guid) = event
                                .params
                                .get("guid")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                        {
                            active_download_guid = Some(guid.to_string());
                            suggested_filename = event
                                .params
                                .get("suggestedFilename")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned);
                            download_url = event
                                .params
                                .get("url")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned);
                            deadline = tokio::time::Instant::now() + self.config.download_timeout;
                        }
                        continue;
                    }
                    "Browser.downloadProgress" => {
                        let Some(expected_guid) = active_download_guid.as_deref() else {
                            continue;
                        };
                        let ev_guid = event
                            .params
                            .get("guid")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if ev_guid != expected_guid {
                            continue;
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
                                return Ok(NavigationResult::FileDownload {
                                    guid: expected_guid.to_string(),
                                    suggested_filename,
                                    content_type: response_content_type,
                                    final_url: download_url.unwrap_or(final_url),
                                });
                            }
                            Some("canceled") => {
                                bail!(
                                    "browser download '{}' was canceled for '{}'",
                                    expected_guid,
                                    req.source_url
                                );
                            }
                            _ => {}
                        }
                        continue;
                    }
                    _ => {}
                }
            }

            if !is_our_session {
                continue;
            }

            match event.method.as_str() {
                "Page.frameAttached" => {
                    if let Some(fid) = event.params.get("frameId").and_then(Value::as_str) {
                        known_frames.insert(fid.to_string());
                    }
                }
                "Network.requestWillBeSent" => {
                    let frame_id = event
                        .params
                        .get("frameId")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !frame_id.is_empty() {
                        known_frames.insert(frame_id.to_string());
                    }
                    let resource_type = event
                        .params
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let is_main_frame = frame_id == main_frame_id || frame_id == target_id;
                    if (resource_type == "Document" && is_main_frame)
                        || (main_request_id.is_none() && is_main_frame)
                    {
                        if let Some(req_id) = event.params.get("requestId").and_then(Value::as_str)
                        {
                            main_request_id = Some(req_id.to_string());
                            main_response_received = false;
                            main_loading_finished = false;
                            page_loaded = false;
                        }
                        if let Some(url) = event
                            .params
                            .get("request")
                            .and_then(|r| r.get("url"))
                            .and_then(Value::as_str)
                        {
                            final_url = url.to_string();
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

                    let matches_main = main_request_id.as_deref() == Some(req_id)
                        || (resource_type == "Document"
                            && (frame_id == main_frame_id || frame_id == target_id));

                    if matches_main {
                        if !req_id.is_empty() {
                            main_request_id = Some(req_id.to_string());
                        }
                        main_response_received = true;
                        if let Some(resp) = event.params.get("response") {
                            if let Some(url) = resp.get("url").and_then(Value::as_str) {
                                final_url = url.to_string();
                            }
                            response_status = resp
                                .get("status")
                                .and_then(Value::as_u64)
                                .and_then(|s| u16::try_from(s).ok());
                            let headers = resp.get("headers");
                            response_content_type = headers
                                .and_then(|h| get_header_case_insensitive(h, "content-type"))
                                .or_else(|| {
                                    resp.get("mimeType")
                                        .and_then(Value::as_str)
                                        .map(ToOwned::to_owned)
                                });
                            response_disposition_filename = headers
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
                    if main_request_id.as_deref() == Some(req_id) {
                        main_loading_finished = true;
                        if page_loaded && main_response_received && active_download_guid.is_none() {
                            return Ok(NavigationResult::InlineDocument {
                                request_id: req_id.to_string(),
                                content_type: response_content_type,
                                content_disposition_filename: response_disposition_filename,
                                final_url,
                                status: response_status,
                            });
                        }
                    }
                }
                "Network.loadingFailed" => {
                    let req_id = event
                        .params
                        .get("requestId")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if main_request_id.as_deref() == Some(req_id) {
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
                            if active_download_guid.is_none() {
                                let grace_deadline =
                                    tokio::time::Instant::now() + ABORTED_DOWNLOAD_GRACE;
                                if grace_deadline < deadline {
                                    deadline = grace_deadline;
                                }
                            }
                        } else if active_download_guid.is_none() {
                            bail!("network loading failed for '{}': {}", final_url, err_text);
                        }
                    }
                }
                "Page.loadEventFired" => {
                    page_loaded = true;
                    if main_response_received
                        && main_loading_finished
                        && active_download_guid.is_none()
                        && let Some(request_id) = main_request_id
                    {
                        return Ok(NavigationResult::InlineDocument {
                            request_id,
                            content_type: response_content_type,
                            content_disposition_filename: response_disposition_filename,
                            final_url,
                            status: response_status,
                        });
                    }
                    if main_response_received && active_download_guid.is_none() {
                        let short_deadline =
                            tokio::time::Instant::now() + Duration::from_millis(500);
                        if short_deadline < deadline {
                            deadline = short_deadline;
                        }
                    }
                }
                _ => {}
            }
        }
    }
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
            let mut map = self.profiles.write().unwrap_or_else(|e| e.into_inner());
            let entry = map.entry(profile.to_string()).or_default();
            entry.generation = Some(generation.to_string());

            match normalized.as_str() {
                "blocked" => {
                    entry.mode = "blocked".to_string();
                    entry.local_proxy_port = None;
                    entry.last_error = None;
                    Ok(ProxyApplyOutcome::AppliedImmediately {
                        apply_status: "blocked".to_string(),
                        apply_error: None,
                    })
                }
                "proxy" => {
                    if let Some(port) = local_proxy_port {
                        entry.mode = "proxy".to_string();
                        entry.local_proxy_port = Some(port);
                        entry.last_error = None;
                        Ok(ProxyApplyOutcome::AppliedImmediately {
                            apply_status: "applied".to_string(),
                            apply_error: None,
                        })
                    } else {
                        let err = "missing local loopback proxy port".to_string();
                        entry.mode = "proxy".to_string();
                        entry.local_proxy_port = None;
                        entry.last_error = Some(err.clone());
                        Ok(ProxyApplyOutcome::AppliedImmediately {
                            apply_status: "apply_failed".to_string(),
                            apply_error: Some(err),
                        })
                    }
                }
                "direct" => {
                    entry.mode = "direct".to_string();
                    entry.local_proxy_port = None;
                    entry.last_error = None;
                    Ok(ProxyApplyOutcome::AppliedImmediately {
                        apply_status: "applied".to_string(),
                        apply_error: None,
                    })
                }
                _ => {
                    let err = format!("unsupported proxy mode '{mode}'");
                    entry.mode = normalized;
                    entry.local_proxy_port = None;
                    entry.last_error = Some(err.clone());
                    Ok(ProxyApplyOutcome::AppliedImmediately {
                        apply_status: "apply_failed".to_string(),
                        apply_error: Some(err),
                    })
                }
            }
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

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
}

use crate::challenge::{ChallengeDetector, ChallengeInput, Verdict};
use crate::os;
use anyhow::{Context, Result, ensure};
use rand::TryRng as _;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;
use tokio::fs::OpenOptions;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, RwLock, Semaphore};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

pub const MAX_CHUNK_BYTES: usize = 4 * 1024 * 1024;
pub const DEFAULT_PREFIX_BYTES: usize = 8 * 1024;

const MAX_HTTP_HEAD_BYTES: usize = 16 * 1024;
const MAX_JSON_BODY_BYTES: usize = 16 * 1024;
const MAX_INGEST_CONNS: usize = 16;
const MAX_KEEP_ALIVE_REQS: usize = 512;
const STREAM_SLICE_BYTES: usize = 64 * 1024;
const READ_HEAD_TIMEOUT: Duration = Duration::from_secs(30);
const READ_BODY_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct IngestJobRegistration {
    pub job_id: String,
    pub lease_attempt: u64,
    pub endpoint: String,
    pub bearer_token: Zeroizing<String>,
    pub chunk_bytes: usize,
    pub token_expires_at_ms: u64,
}

impl std::fmt::Debug for IngestJobRegistration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestJobRegistration")
            .field("job_id", &self.job_id)
            .field("lease_attempt", &self.lease_attempt)
            .field("endpoint", &self.endpoint)
            .field("bearer_token", &"[redacted]")
            .field("chunk_bytes", &self.chunk_bytes)
            .field("token_expires_at_ms", &self.token_expires_at_ms)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct CommittedUpload {
    pub job_id: String,
    pub profile: String,
    pub staging_path: PathBuf,
    pub sha256_hex: String,
    pub size_bytes: u64,
    pub filename: Option<String>,
    pub content_type: Option<String>,
}

enum IngestJobState {
    Receiving,
    Committed(CommittedUpload),
    Aborted,
}

struct IngestJobInner {
    job_id: String,
    profile: String,
    lease_attempt: u64,
    max_bytes: u64,
    allow_html: bool,
    challenge_detector: Arc<ChallengeDetector>,
    bearer_token: Option<Zeroizing<String>>,
    token_expires_at_ms: u64,
    staging_path: PathBuf,
    expected_seq: u64,
    written_bytes: u64,
    prefix_buf: Vec<u8>,
    hasher: Sha256,
    file: Option<tokio::fs::File>,
    state: IngestJobState,
}

impl IngestJobInner {
    fn invalidate_and_abort(&mut self) {
        self.bearer_token = None;
        self.file = None;
        self.state = IngestJobState::Aborted;
        let _ = fs::remove_file(&self.staging_path);
    }

    fn verify_token(&self, provided: &str, now_ms: u64) -> bool {
        if !matches!(self.state, IngestJobState::Receiving) {
            return false;
        }
        if now_ms >= self.token_expires_at_ms {
            return false;
        }
        let Some(expected) = &self.bearer_token else {
            return false;
        };
        constant_time_token_eq(provided, expected.as_str())
    }
}

#[derive(Clone)]
pub struct IngestServer {
    port: u16,
    staging_dir: PathBuf,
    expected_origin: Arc<str>,
    jobs: Arc<RwLock<HashMap<String, Arc<Mutex<IngestJobInner>>>>>,
    cancel: CancellationToken,
}

impl IngestServer {
    pub async fn start(staging_dir: PathBuf, expected_extension_origin: String) -> Result<Self> {
        ensure!(
            !expected_extension_origin.trim().is_empty(),
            "expected_extension_origin must not be empty"
        );
        os::create_private_dir(&staging_dir)
            .with_context(|| format!("create ingest staging dir {}", staging_dir.display()))?;
        os::set_permissions(&staging_dir, 0o700)?;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("bind ephemeral loopback ingest server on 127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let jobs: Arc<RwLock<HashMap<String, Arc<Mutex<IngestJobInner>>>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let cancel = CancellationToken::new();
        let expected_origin: Arc<str> = Arc::from(expected_extension_origin);

        let task_jobs = Arc::clone(&jobs);
        let task_cancel = cancel.clone();
        let task_origin = Arc::clone(&expected_origin);
        let sem = Arc::new(Semaphore::new(MAX_INGEST_CONNS));

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = task_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _peer)) => {
                                let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else {
                                    drop(stream);
                                    continue;
                                };
                                let conn_jobs = Arc::clone(&task_jobs);
                                let conn_cancel = task_cancel.clone();
                                let conn_origin = Arc::clone(&task_origin);
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    handle_connection(stream, port, &conn_origin, conn_jobs, conn_cancel).await;
                                });
                            }
                            Err(_) => {
                                tokio::time::sleep(Duration::from_millis(25)).await;
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            port,
            staging_dir,
            expected_origin,
            jobs,
            cancel,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn staging_dir(&self) -> &std::path::Path {
        &self.staging_dir
    }

    pub fn expected_origin(&self) -> &str {
        &self.expected_origin
    }

    pub async fn register_job(
        &self,
        job_id: &str,
        profile: &str,
        max_bytes: u64,
        ttl: Duration,
    ) -> Result<IngestJobRegistration> {
        self.register_job_with_attempt(job_id, profile, 1, max_bytes, ttl)
            .await
    }

    pub async fn register_job_with_attempt(
        &self,
        job_id: &str,
        profile: &str,
        lease_attempt: u64,
        max_bytes: u64,
        ttl: Duration,
    ) -> Result<IngestJobRegistration> {
        self.register_job_with_options(
            job_id,
            profile,
            lease_attempt,
            max_bytes,
            ttl,
            false,
            Arc::new(ChallengeDetector::default_neutral()),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn register_job_with_options(
        &self,
        job_id: &str,
        profile: &str,
        lease_attempt: u64,
        max_bytes: u64,
        ttl: Duration,
        allow_html: bool,
        challenge_detector: Arc<ChallengeDetector>,
    ) -> Result<IngestJobRegistration> {
        validate_job_id(job_id)?;
        ensure!(max_bytes > 0, "max_bytes must be positive");
        ensure!(lease_attempt > 0, "lease_attempt must be positive");

        let token = generate_one_time_token()?;
        let token_expires_at_ms = now_unix_ms().saturating_add(ttl.as_millis() as u64);
        let staging_path = self.staging_dir.join(format!("{job_id}.part"));
        let _ = fs::remove_file(&staging_path);

        let inner = IngestJobInner {
            job_id: job_id.to_string(),
            profile: profile.to_string(),
            lease_attempt,
            max_bytes,
            allow_html,
            challenge_detector,
            bearer_token: Some(token.clone()),
            token_expires_at_ms,
            staging_path,
            expected_seq: 0,
            written_bytes: 0,
            prefix_buf: Vec::new(),
            hasher: Sha256::new(),
            file: None,
            state: IngestJobState::Receiving,
        };

        let previous = {
            let mut guard = self.jobs.write().await;
            guard.insert(job_id.to_string(), Arc::new(Mutex::new(inner)))
        };
        if let Some(prev) = previous {
            let mut prev_guard = prev.lock().await;
            prev_guard.invalidate_and_abort();
        }

        Ok(IngestJobRegistration {
            job_id: job_id.to_string(),
            lease_attempt,
            endpoint: format!("http://127.0.0.1:{}/v1/jobs/{job_id}", self.port),
            bearer_token: token,
            chunk_bytes: MAX_CHUNK_BYTES,
            token_expires_at_ms,
        })
    }

    pub async fn extend_job_ttl(&self, job_id: &str, new_expires_at_ms: u64) -> bool {
        let entry = {
            let guard = self.jobs.read().await;
            guard.get(job_id).cloned()
        };
        let Some(entry) = entry else {
            return false;
        };
        let mut inner = entry.lock().await;
        if !matches!(inner.state, IngestJobState::Receiving) {
            return false;
        }
        if new_expires_at_ms > inner.token_expires_at_ms {
            inner.token_expires_at_ms = new_expires_at_ms;
        }
        true
    }

    pub async fn extend_job_ttl_for_lease(
        &self,
        job_id: &str,
        lease_attempt: u64,
        new_expires_at_ms: u64,
    ) -> bool {
        let entry = {
            let guard = self.jobs.read().await;
            guard.get(job_id).cloned()
        };
        let Some(entry) = entry else {
            return false;
        };
        let mut inner = entry.lock().await;
        if inner.lease_attempt != lease_attempt || !matches!(inner.state, IngestJobState::Receiving)
        {
            return false;
        }
        if new_expires_at_ms > inner.token_expires_at_ms {
            inner.token_expires_at_ms = new_expires_at_ms;
        }
        true
    }

    pub async fn take_committed_for_profile(
        &self,
        job_id: &str,
        profile: &str,
    ) -> Option<CommittedUpload> {
        let mut guard = self.jobs.write().await;
        let entry = guard.get(job_id)?.clone();
        let mut inner = entry.lock().await;
        if inner.profile != profile || !matches!(inner.state, IngestJobState::Committed(_)) {
            return None;
        }
        guard.remove(job_id);
        match std::mem::replace(&mut inner.state, IngestJobState::Aborted) {
            IngestJobState::Committed(committed) => Some(committed),
            _ => unreachable!(),
        }
    }

    pub async fn take_committed_for_lease(
        &self,
        job_id: &str,
        profile: &str,
        lease_attempt: u64,
    ) -> Option<CommittedUpload> {
        let mut guard = self.jobs.write().await;
        let entry = guard.get(job_id)?.clone();
        let mut inner = entry.lock().await;
        if inner.profile != profile
            || inner.lease_attempt != lease_attempt
            || !matches!(inner.state, IngestJobState::Committed(_))
        {
            return None;
        }
        guard.remove(job_id);
        match std::mem::replace(&mut inner.state, IngestJobState::Aborted) {
            IngestJobState::Committed(committed) => Some(committed),
            _ => unreachable!(),
        }
    }

    pub async fn abort_job(&self, job_id: &str) {
        let entry = {
            let mut guard = self.jobs.write().await;
            guard.remove(job_id)
        };
        if let Some(entry) = entry {
            let mut inner = entry.lock().await;
            inner.invalidate_and_abort();
        }
    }

    pub async fn abort_job_for_lease(
        &self,
        job_id: &str,
        profile: &str,
        lease_attempt: u64,
    ) -> bool {
        let mut guard = self.jobs.write().await;
        let Some(entry) = guard.get(job_id).cloned() else {
            return false;
        };
        let mut inner = entry.lock().await;
        if inner.profile != profile || inner.lease_attempt != lease_attempt {
            return false;
        }
        inner.invalidate_and_abort();
        drop(inner);
        guard.remove(job_id);
        true
    }

    pub async fn shutdown(&self) {
        self.cancel.cancel();
        let entries: Vec<Arc<Mutex<IngestJobInner>>> = {
            let mut guard = self.jobs.write().await;
            guard.drain().map(|(_, v)| v).collect()
        };
        for entry in entries {
            let mut inner = entry.lock().await;
            inner.invalidate_and_abort();
        }
    }
}

fn validate_job_id(job_id: &str) -> Result<()> {
    ensure!(
        !job_id.is_empty()
            && job_id.len() <= 64
            && job_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "invalid ingest job_id: {job_id:?}"
    );
    Ok(())
}

fn generate_one_time_token() -> Result<Zeroizing<String>> {
    let mut raw = Zeroizing::new([0u8; 32]);
    rand::rngs::SysRng
        .try_fill_bytes(&mut *raw)
        .map_err(|e| anyhow::anyhow!("OS CSPRNG failed generating ingest token: {e}"))?;
    Ok(Zeroizing::new(hex::encode(*raw)))
}

pub fn constant_time_token_eq(provided: &str, expected: &str) -> bool {
    bool::from(provided.as_bytes().ct_eq(expected.as_bytes()))
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct ParsedRequestHead {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    duplicate_critical_header: bool,
}

enum Route {
    PutChunk { job_id: String, seq: u64 },
    Commit { job_id: String },
    Abort { job_id: String },
}

#[derive(Deserialize)]
struct CommitBody {
    total_bytes: u64,
    expected_content_length: Option<u64>,
    filename: Option<String>,
    content_type: Option<String>,
}

async fn handle_connection(
    mut stream: TcpStream,
    expected_port: u16,
    expected_origin: &str,
    jobs: Arc<RwLock<HashMap<String, Arc<Mutex<IngestJobInner>>>>>,
    cancel: CancellationToken,
) {
    let _ = stream.set_nodelay(true);
    let expected_host = format!("127.0.0.1:{expected_port}");
    let mut read_buf: Vec<u8> = Vec::with_capacity(4096);

    for _ in 0..MAX_KEEP_ALIVE_REQS {
        let head = tokio::select! {
            _ = cancel.cancelled() => return,
            res = tokio::time::timeout(READ_HEAD_TIMEOUT, read_request_head(&mut stream, &mut read_buf)) => res,
        };

        let parsed = match head {
            Ok(Ok(Some(req))) => req,
            Ok(Ok(None)) => return,
            Ok(Err(_)) => {
                write_response(
                    &mut stream,
                    "400 Bad Request",
                    None,
                    false,
                    Some(json!({"error": "bad_request"}).to_string()),
                )
                .await;
                return;
            }
            Err(_) => return,
        };

        if parsed.duplicate_critical_header {
            write_response(
                &mut stream,
                "400 Bad Request",
                None,
                false,
                Some(json!({"error": "duplicate_header"}).to_string()),
            )
            .await;
            return;
        }

        // Guard 1: Strict Host header check (DNS rebinding protection)
        if parsed.headers.get("host").map(String::as_str) != Some(expected_host.as_str()) {
            write_response(
                &mut stream,
                "403 Forbidden",
                None,
                false,
                Some(json!({"error": "invalid_host"}).to_string()),
            )
            .await;
            return;
        }

        // Guard 2: Strict Origin header check (configured MV3 extension origin, never `*`)
        if parsed.headers.get("origin").map(String::as_str) != Some(expected_origin) {
            write_response(
                &mut stream,
                "403 Forbidden",
                None,
                false,
                Some(json!({"error": "invalid_origin"}).to_string()),
            )
            .await;
            return;
        }

        // Guard 3: Strict Sec-Fetch-Site check (`none` or `same-origin` only)
        let fetch_site_ok = matches!(
            parsed
                .headers
                .get("sec-fetch-site")
                .map(|s| s.to_ascii_lowercase())
                .as_deref(),
            Some("none" | "same-origin")
        );
        if !fetch_site_ok {
            write_response(
                &mut stream,
                "403 Forbidden",
                None,
                false,
                Some(json!({"error": "invalid_sec_fetch_site"}).to_string()),
            )
            .await;
            return;
        }

        let client_wants_close = parsed
            .headers
            .get("connection")
            .is_some_and(|v| v.to_ascii_lowercase().contains("close"));
        let keep_alive = !client_wants_close;

        // Validated CORS preflight
        if parsed.method == "OPTIONS" {
            let cors_extra = format!(
                "Access-Control-Allow-Origin: {expected_origin}\r\n\
                 Access-Control-Allow-Methods: PUT, POST, OPTIONS\r\n\
                 Access-Control-Allow-Headers: Authorization, Content-Type, X-Chunk-Offset\r\n\
                 Access-Control-Allow-Private-Network: true\r\n\
                 Vary: Origin\r\n"
            );
            write_response_raw(&mut stream, "204 No Content", &cors_extra, keep_alive, None).await;
            if !keep_alive {
                return;
            }
            continue;
        }

        let Some(route) = parse_route(&parsed.method, &parsed.path) else {
            write_response(
                &mut stream,
                "404 Not Found",
                Some(expected_origin),
                false,
                Some(json!({"error": "not_found"}).to_string()),
            )
            .await;
            return;
        };

        let route_job_id = match &route {
            Route::PutChunk { job_id, .. } | Route::Commit { job_id } | Route::Abort { job_id } => {
                job_id.as_str()
            }
        };

        let Some(provided_token) = parsed
            .headers
            .get("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .filter(|t| !t.is_empty())
        else {
            write_response(
                &mut stream,
                "401 Unauthorized",
                Some(expected_origin),
                false,
                Some(json!({"error": "missing_bearer_token"}).to_string()),
            )
            .await;
            return;
        };

        let job_arc = {
            let guard = jobs.read().await;
            guard.get(route_job_id).cloned()
        };
        let Some(job_arc) = job_arc else {
            write_response(
                &mut stream,
                "401 Unauthorized",
                Some(expected_origin),
                false,
                Some(json!({"error": "unauthorized"}).to_string()),
            )
            .await;
            return;
        };

        if parsed.headers.contains_key("transfer-encoding") {
            write_response(
                &mut stream,
                "400 Bad Request",
                Some(expected_origin),
                false,
                Some(json!({"error": "transfer_encoding_not_supported"}).to_string()),
            )
            .await;
            return;
        }

        let continue_conn = match route {
            Route::PutChunk { seq, .. } => {
                handle_put_chunk(
                    &mut stream,
                    &mut read_buf,
                    &parsed.headers,
                    expected_origin,
                    provided_token,
                    seq,
                    &job_arc,
                    keep_alive,
                    &cancel,
                )
                .await
            }
            Route::Commit { .. } => {
                handle_commit(
                    &mut stream,
                    &mut read_buf,
                    &parsed.headers,
                    expected_origin,
                    provided_token,
                    &job_arc,
                    keep_alive,
                    &cancel,
                )
                .await
            }
            Route::Abort { .. } => {
                handle_abort(
                    &mut stream,
                    &mut read_buf,
                    &parsed.headers,
                    expected_origin,
                    provided_token,
                    &job_arc,
                    keep_alive,
                    &cancel,
                )
                .await
            }
        };

        if !continue_conn {
            return;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_put_chunk(
    stream: &mut TcpStream,
    read_buf: &mut Vec<u8>,
    headers: &HashMap<String, String>,
    expected_origin: &str,
    provided_token: &str,
    seq: u64,
    job_arc: &Arc<Mutex<IngestJobInner>>,
    keep_alive: bool,
    cancel: &CancellationToken,
) -> bool {
    let now_ms = now_unix_ms();
    {
        let job = job_arc.lock().await;
        if !job.verify_token(provided_token, now_ms) {
            write_response(
                stream,
                "401 Unauthorized",
                Some(expected_origin),
                false,
                Some(json!({"error": "unauthorized"}).to_string()),
            )
            .await;
            return false;
        }
    }

    let content_type = headers
        .get("content-type")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !content_type.starts_with("application/octet-stream") {
        write_response(
            stream,
            "415 Unsupported Media Type",
            Some(expected_origin),
            false,
            Some(json!({"error": "invalid_content_type"}).to_string()),
        )
        .await;
        return false;
    }

    let Some(content_length) = headers
        .get("content-length")
        .and_then(|v| v.parse::<u64>().ok())
    else {
        write_response(
            stream,
            "400 Bad Request",
            Some(expected_origin),
            false,
            Some(json!({"error": "missing_content_length"}).to_string()),
        )
        .await;
        return false;
    };

    if content_length == 0 {
        write_response(
            stream,
            "400 Bad Request",
            Some(expected_origin),
            false,
            Some(json!({"error": "empty_chunk"}).to_string()),
        )
        .await;
        return false;
    }
    if content_length > MAX_CHUNK_BYTES as u64 {
        write_response(
            stream,
            "413 Payload Too Large",
            Some(expected_origin),
            false,
            Some(json!({"error": "chunk_too_large"}).to_string()),
        )
        .await;
        return false;
    }

    let Some(chunk_offset) = headers
        .get("x-chunk-offset")
        .and_then(|v| v.parse::<u64>().ok())
    else {
        write_response(
            stream,
            "400 Bad Request",
            Some(expected_origin),
            false,
            Some(json!({"error": "missing_chunk_offset"}).to_string()),
        )
        .await;
        return false;
    };

    {
        let job = job_arc.lock().await;
        if !job.verify_token(provided_token, now_unix_ms()) {
            write_response(
                stream,
                "401 Unauthorized",
                Some(expected_origin),
                false,
                Some(json!({"error": "unauthorized"}).to_string()),
            )
            .await;
            return false;
        }

        if seq != job.expected_seq || chunk_offset != job.written_bytes {
            write_response(
                stream,
                "409 Conflict",
                Some(expected_origin),
                false,
                Some(
                    json!({
                        "error": "chunk_sequence_or_offset_mismatch",
                        "expected_seq": job.expected_seq,
                        "expected_offset": job.written_bytes,
                    })
                    .to_string(),
                ),
            )
            .await;
            return false;
        }

        if job
            .written_bytes
            .checked_add(content_length)
            .is_none_or(|total| total > job.max_bytes)
        {
            drop(job);
            let mut job = job_arc.lock().await;
            job.invalidate_and_abort();
            write_response(
                stream,
                "413 Payload Too Large",
                Some(expected_origin),
                false,
                Some(json!({"error": "payload_too_large"}).to_string()),
            )
            .await;
            return false;
        }
    }

    // Buffer the entire bounded (<= 4 MiB) chunk in RAM BEFORE touching `.part` or SHA-256 state.
    let chunk_len = content_length as usize;
    let mut chunk_buf = vec![0u8; chunk_len];
    let mut read_offset = 0usize;
    while read_offset < chunk_len {
        let end = (read_offset + STREAM_SLICE_BYTES).min(chunk_len);
        let read_res = tokio::select! {
            _ = cancel.cancelled() => return false,
            res = tokio::time::timeout(READ_BODY_TIMEOUT, read_exact_buffered(stream, read_buf, &mut chunk_buf[read_offset..end])) => res,
        };
        if !matches!(read_res, Ok(Ok(()))) {
            return false;
        }
        read_offset = end;
    }

    let mut job = job_arc.lock().await;
    if !job.verify_token(provided_token, now_unix_ms()) {
        write_response(
            stream,
            "401 Unauthorized",
            Some(expected_origin),
            false,
            Some(json!({"error": "unauthorized"}).to_string()),
        )
        .await;
        return false;
    }

    if seq != job.expected_seq || chunk_offset != job.written_bytes {
        write_response(
            stream,
            "409 Conflict",
            Some(expected_origin),
            false,
            Some(
                json!({
                    "error": "chunk_sequence_or_offset_mismatch",
                    "expected_seq": job.expected_seq,
                    "expected_offset": job.written_bytes,
                })
                .to_string(),
            ),
        )
        .await;
        return false;
    }

    if job
        .written_bytes
        .checked_add(content_length)
        .is_none_or(|total| total > job.max_bytes)
    {
        job.invalidate_and_abort();
        write_response(
            stream,
            "413 Payload Too Large",
            Some(expected_origin),
            false,
            Some(json!({"error": "payload_too_large"}).to_string()),
        )
        .await;
        return false;
    }

    // Enforce the ChallengeDetector prefix guard BEFORE opening or writing `.part` on disk.
    let prefix_limit = job.challenge_detector.body_prefix_bytes();
    if job.prefix_buf.len() < prefix_limit {
        let need = prefix_limit - job.prefix_buf.len();
        let take = need.min(chunk_buf.len());
        let mut check_prefix = Vec::with_capacity(job.prefix_buf.len() + take);
        check_prefix.extend_from_slice(&job.prefix_buf);
        check_prefix.extend_from_slice(&chunk_buf[..take]);
        let verdict = job.challenge_detector.classify(&ChallengeInput {
            prefix: &check_prefix,
            status: None,
            headers: &[],
            content_type: None,
            allow_html: job.allow_html,
            cookies: None,
        });
        if verdict != Verdict::Ok {
            let err_code = verdict.error_code().unwrap_or("challenge_or_html_payload");
            job.invalidate_and_abort();
            write_response(
                stream,
                "422 Unprocessable Entity",
                Some(expected_origin),
                false,
                Some(json!({"error": err_code}).to_string()),
            )
            .await;
            return false;
        }
        job.prefix_buf = check_prefix;
    }

    if job.file.is_none() {
        let mut options = OpenOptions::new();
        options.create(true).truncate(true).write(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = match options.open(&job.staging_path).await {
            Ok(f) => f,
            Err(_) => {
                job.invalidate_and_abort();
                write_response(
                    stream,
                    "500 Internal Server Error",
                    Some(expected_origin),
                    false,
                    Some(json!({"error": "staging_open_failed"}).to_string()),
                )
                .await;
                return false;
            }
        };
        let _ = os::set_permissions(&job.staging_path, 0o600);
        job.file = Some(file);
    }

    if let Some(f) = job.file.as_mut()
        && f.write_all(&chunk_buf).await.is_err()
    {
        job.invalidate_and_abort();
        write_response(
            stream,
            "500 Internal Server Error",
            Some(expected_origin),
            false,
            Some(json!({"error": "staging_write_failed"}).to_string()),
        )
        .await;
        return false;
    }
    job.hasher.update(&chunk_buf);
    job.written_bytes += content_length;
    job.expected_seq += 1;

    write_response(
        stream,
        "204 No Content",
        Some(expected_origin),
        keep_alive,
        None,
    )
    .await;
    keep_alive
}

#[allow(clippy::too_many_arguments)]
async fn handle_commit(
    stream: &mut TcpStream,
    read_buf: &mut Vec<u8>,
    headers: &HashMap<String, String>,
    expected_origin: &str,
    provided_token: &str,
    job_arc: &Arc<Mutex<IngestJobInner>>,
    keep_alive: bool,
    cancel: &CancellationToken,
) -> bool {
    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if content_length == 0 || content_length > MAX_JSON_BODY_BYTES {
        write_response(
            stream,
            "400 Bad Request",
            Some(expected_origin),
            false,
            Some(json!({"error": "invalid_commit_body_length"}).to_string()),
        )
        .await;
        return false;
    }

    {
        let job = job_arc.lock().await;
        if !job.verify_token(provided_token, now_unix_ms()) {
            write_response(
                stream,
                "401 Unauthorized",
                Some(expected_origin),
                false,
                Some(json!({"error": "unauthorized"}).to_string()),
            )
            .await;
            return false;
        }
    }

    let mut body = vec![0u8; content_length];
    let read_res = tokio::select! {
        _ = cancel.cancelled() => return false,
        res = tokio::time::timeout(READ_HEAD_TIMEOUT, read_exact_buffered(stream, read_buf, &mut body)) => res,
    };
    if !matches!(read_res, Ok(Ok(()))) {
        return false;
    }

    let Ok(commit_req) = serde_json::from_slice::<CommitBody>(&body) else {
        write_response(
            stream,
            "400 Bad Request",
            Some(expected_origin),
            false,
            Some(json!({"error": "invalid_commit_json"}).to_string()),
        )
        .await;
        return false;
    };

    let mut job = job_arc.lock().await;
    if !job.verify_token(provided_token, now_unix_ms()) {
        write_response(
            stream,
            "401 Unauthorized",
            Some(expected_origin),
            false,
            Some(json!({"error": "unauthorized"}).to_string()),
        )
        .await;
        return false;
    }

    if job.written_bytes == 0
        || job.written_bytes != commit_req.total_bytes
        || commit_req
            .expected_content_length
            .is_some_and(|expected| expected != job.written_bytes)
    {
        write_response(
            stream,
            "422 Unprocessable Entity",
            Some(expected_origin),
            false,
            Some(
                json!({
                    "error": "commit_length_mismatch",
                    "written_bytes": job.written_bytes,
                    "total_bytes": commit_req.total_bytes,
                })
                .to_string(),
            ),
        )
        .await;
        return false;
    }

    if let Some(mut file) = job.file.take()
        && (file.flush().await.is_err() || file.sync_data().await.is_err())
    {
        job.invalidate_and_abort();
        write_response(
            stream,
            "500 Internal Server Error",
            Some(expected_origin),
            false,
            Some(json!({"error": "staging_sync_failed"}).to_string()),
        )
        .await;
        return false;
    }

    let digest = job.hasher.clone().finalize();
    let sha256_hex = hex::encode(digest);
    let size_bytes = job.written_bytes;

    job.bearer_token = None;
    job.state = IngestJobState::Committed(CommittedUpload {
        job_id: job.job_id.clone(),
        profile: job.profile.clone(),
        staging_path: job.staging_path.clone(),
        sha256_hex: sha256_hex.clone(),
        size_bytes,
        filename: commit_req.filename,
        content_type: commit_req.content_type,
    });

    write_response(
        stream,
        "200 OK",
        Some(expected_origin),
        keep_alive,
        Some(json!({"sha256": sha256_hex, "bytes": size_bytes}).to_string()),
    )
    .await;
    keep_alive
}

#[allow(clippy::too_many_arguments)]
async fn handle_abort(
    stream: &mut TcpStream,
    read_buf: &mut Vec<u8>,
    headers: &HashMap<String, String>,
    expected_origin: &str,
    provided_token: &str,
    job_arc: &Arc<Mutex<IngestJobInner>>,
    keep_alive: bool,
    cancel: &CancellationToken,
) -> bool {
    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > MAX_JSON_BODY_BYTES {
        write_response(
            stream,
            "413 Payload Too Large",
            Some(expected_origin),
            false,
            Some(json!({"error": "abort_body_too_large"}).to_string()),
        )
        .await;
        return false;
    }

    {
        let job = job_arc.lock().await;
        if !job.verify_token(provided_token, now_unix_ms()) {
            write_response(
                stream,
                "401 Unauthorized",
                Some(expected_origin),
                false,
                Some(json!({"error": "unauthorized"}).to_string()),
            )
            .await;
            return false;
        }
    }

    if content_length > 0 {
        let mut body = vec![0u8; content_length];
        let read_res = tokio::select! {
            _ = cancel.cancelled() => return false,
            res = tokio::time::timeout(READ_HEAD_TIMEOUT, read_exact_buffered(stream, read_buf, &mut body)) => res,
        };
        if !matches!(read_res, Ok(Ok(()))) {
            return false;
        }
    }

    let mut job = job_arc.lock().await;
    if !job.verify_token(provided_token, now_unix_ms()) {
        write_response(
            stream,
            "401 Unauthorized",
            Some(expected_origin),
            false,
            Some(json!({"error": "unauthorized"}).to_string()),
        )
        .await;
        return false;
    }
    job.invalidate_and_abort();

    write_response(
        stream,
        "204 No Content",
        Some(expected_origin),
        keep_alive,
        None,
    )
    .await;
    keep_alive
}

fn parse_route(method: &str, path: &str) -> Option<Route> {
    let path_only = path.split('?').next()?;
    let rest = path_only.strip_prefix("/v1/jobs/")?;
    let mut parts = rest.split('/');
    let job_id = parts.next()?;
    if validate_job_id(job_id).is_err() {
        return None;
    }
    match (method, parts.next(), parts.next(), parts.next()) {
        ("PUT", Some("chunks"), Some(seq_str), None) => {
            let seq = seq_str.parse::<u64>().ok()?;
            Some(Route::PutChunk {
                job_id: job_id.to_string(),
                seq,
            })
        }
        ("POST", Some("commit"), None, None) => Some(Route::Commit {
            job_id: job_id.to_string(),
        }),
        ("POST", Some("abort"), None, None) => Some(Route::Abort {
            job_id: job_id.to_string(),
        }),
        _ => None,
    }
}

async fn read_request_head(
    stream: &mut TcpStream,
    read_buf: &mut Vec<u8>,
) -> Result<Option<ParsedRequestHead>> {
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = read_buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if read_buf.len() >= MAX_HTTP_HEAD_BYTES {
            anyhow::bail!("HTTP head exceeds limit");
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            if read_buf.is_empty() {
                return Ok(None);
            }
            anyhow::bail!("unexpected EOF reading HTTP head");
        }
        let take = n.min(MAX_HTTP_HEAD_BYTES - read_buf.len());
        read_buf.extend_from_slice(&tmp[..take]);
    };

    let head_bytes: Vec<u8> = read_buf.drain(..head_end).collect();
    let head_str = std::str::from_utf8(&head_bytes).context("non-UTF-8 HTTP head")?;
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next().context("missing request line")?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().context("missing HTTP method")?.to_string();
    let path = parts.next().context("missing HTTP path")?.to_string();
    let version = parts.next().context("missing HTTP version")?;
    ensure!(
        parts.next().is_none() && (version == "HTTP/1.1" || version == "HTTP/1.0"),
        "unsupported HTTP version or malformed request line"
    );

    let mut headers = HashMap::new();
    let mut duplicate_critical_header = false;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (k, v) = line.split_once(':').context("malformed HTTP header")?;
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().to_string();
        if matches!(
            key.as_str(),
            "host"
                | "origin"
                | "sec-fetch-site"
                | "authorization"
                | "content-length"
                | "x-chunk-offset"
                | "transfer-encoding"
        ) && headers.contains_key(&key)
        {
            duplicate_critical_header = true;
        }
        headers.insert(key, val);
    }

    Ok(Some(ParsedRequestHead {
        method,
        path,
        headers,
        duplicate_critical_header,
    }))
}

async fn read_exact_buffered(
    stream: &mut TcpStream,
    read_buf: &mut Vec<u8>,
    out: &mut [u8],
) -> Result<()> {
    let mut filled = 0;
    if !read_buf.is_empty() {
        let take = read_buf.len().min(out.len());
        out[..take].copy_from_slice(&read_buf[..take]);
        read_buf.drain(..take);
        filled = take;
    }
    if filled < out.len() {
        stream.read_exact(&mut out[filled..]).await?;
    }
    Ok(())
}

async fn write_response(
    stream: &mut TcpStream,
    status: &str,
    allow_origin: Option<&str>,
    keep_alive: bool,
    json_body: Option<String>,
) {
    let extra = match allow_origin {
        Some(origin) => format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"),
        None => String::new(),
    };
    write_response_raw(stream, status, &extra, keep_alive, json_body).await;
}

async fn write_response_raw(
    stream: &mut TcpStream,
    status: &str,
    extra_headers: &str,
    keep_alive: bool,
    json_body: Option<String>,
) {
    let conn_hdr = if keep_alive { "keep-alive" } else { "close" };
    let (content_type_hdr, body_bytes) = match json_body {
        Some(body) => ("Content-Type: application/json\r\n", body.into_bytes()),
        None => ("", Vec::new()),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\n\
         {extra_headers}\
         {content_type_hdr}\
         Cache-Control: no-store\r\n\
         Content-Length: {}\r\n\
         Connection: {conn_hdr}\r\n\r\n",
        body_bytes.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    if !body_bytes.is_empty() {
        let _ = stream.write_all(&body_bytes).await;
    }
    let _ = stream.flush().await;
    if !keep_alive {
        let _ = stream.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ChallengeMarker, ChallengeProfile};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    const TEST_ORIGIN: &str = "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    async fn send_raw(port: u16, req: &[u8]) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(req).await.unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    #[tokio::test]
    async fn rejects_bad_host_origin_sec_fetch_site_with_403_and_bad_token_with_401() {
        let dir = tempfile::tempdir().unwrap();
        let srv = IngestServer::start(dir.path().to_path_buf(), TEST_ORIGIN.to_string())
            .await
            .unwrap();
        let reg = srv
            .register_job("job-sec-1", "alpha", 1024 * 1024, Duration::from_secs(60))
            .await
            .unwrap();
        let port = srv.port();

        let bad_host = format!(
            "PUT /v1/jobs/job-sec-1/chunks/0 HTTP/1.1\r\n\
             Host: evil.attacker:{port}\r\n\
             Origin: {TEST_ORIGIN}\r\n\
             Sec-Fetch-Site: none\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/octet-stream\r\n\
             X-Chunk-Offset: 0\r\n\
             Content-Length: 4\r\n\
             Connection: close\r\n\r\nPK\x03\x04",
            reg.bearer_token.as_str()
        );
        let resp = send_raw(port, bad_host.as_bytes()).await;
        assert!(resp.starts_with("HTTP/1.1 403"), "got: {resp}");
        assert!(!resp.contains("Access-Control-Allow-Origin"));

        let bad_origin = format!(
            "PUT /v1/jobs/job-sec-1/chunks/0 HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: https://evil.example\r\n\
             Sec-Fetch-Site: none\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/octet-stream\r\n\
             X-Chunk-Offset: 0\r\n\
             Content-Length: 4\r\n\
             Connection: close\r\n\r\nPK\x03\x04",
            reg.bearer_token.as_str()
        );
        let resp = send_raw(port, bad_origin.as_bytes()).await;
        assert!(resp.starts_with("HTTP/1.1 403"), "got: {resp}");
        assert!(!resp.contains("Access-Control-Allow-Origin: *"));

        let cross_site = format!(
            "PUT /v1/jobs/job-sec-1/chunks/0 HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: {TEST_ORIGIN}\r\n\
             Sec-Fetch-Site: cross-site\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/octet-stream\r\n\
             X-Chunk-Offset: 0\r\n\
             Content-Length: 4\r\n\
             Connection: close\r\n\r\nPK\x03\x04",
            reg.bearer_token.as_str()
        );
        let resp = send_raw(port, cross_site.as_bytes()).await;
        assert!(resp.starts_with("HTTP/1.1 403"), "got: {resp}");

        let missing_sfs = format!(
            "PUT /v1/jobs/job-sec-1/chunks/0 HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: {TEST_ORIGIN}\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/octet-stream\r\n\
             X-Chunk-Offset: 0\r\n\
             Content-Length: 4\r\n\
             Connection: close\r\n\r\nPK\x03\x04",
            reg.bearer_token.as_str()
        );
        let resp = send_raw(port, missing_sfs.as_bytes()).await;
        assert!(resp.starts_with("HTTP/1.1 403"), "got: {resp}");

        let bad_token = format!(
            "PUT /v1/jobs/job-sec-1/chunks/0 HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: {TEST_ORIGIN}\r\n\
             Sec-Fetch-Site: same-origin\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/octet-stream\r\n\
             X-Chunk-Offset: 0\r\n\
             Content-Length: 4\r\n\
             Connection: close\r\n\r\nPK\x03\x04",
            "0".repeat(64)
        );
        let resp = send_raw(port, bad_token.as_bytes()).await;
        assert!(resp.starts_with("HTTP/1.1 401"), "got: {resp}");

        let expired = srv
            .register_job("job-expired", "alpha", 1024, Duration::from_millis(0))
            .await
            .unwrap();
        let expired_req = format!(
            "PUT /v1/jobs/job-expired/chunks/0 HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: {TEST_ORIGIN}\r\n\
             Sec-Fetch-Site: none\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/octet-stream\r\n\
             X-Chunk-Offset: 0\r\n\
             Content-Length: 4\r\n\
             Connection: close\r\n\r\nPK\x03\x04",
            expired.bearer_token.as_str()
        );
        let resp = send_raw(port, expired_req.as_bytes()).await;
        assert!(resp.starts_with("HTTP/1.1 401"), "got: {resp}");

        srv.shutdown().await;
    }

    #[tokio::test]
    async fn accepts_4mib_chunked_put_over_keep_alive_computes_sha256_and_invalidates_token_on_commit()
     {
        let dir = tempfile::tempdir().unwrap();
        let srv = IngestServer::start(dir.path().to_path_buf(), TEST_ORIGIN.to_string())
            .await
            .unwrap();
        let total = MAX_CHUNK_BYTES + 12345;
        let reg = srv
            .register_job(
                "job-4mib-1",
                "alpha",
                (total + 1024) as u64,
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        let port = srv.port();

        let mut chunk0 = vec![0x55u8; MAX_CHUNK_BYTES];
        chunk0[0..4].copy_from_slice(b"PK\x03\x04");
        let chunk1 = vec![0xAAu8; 12345];

        let mut expected_hasher = Sha256::new();
        expected_hasher.update(&chunk0);
        expected_hasher.update(&chunk1);
        let expected_sha = hex::encode(expected_hasher.finalize());

        let mut conn = TcpStream::connect(("127.0.0.1", port)).await.unwrap();

        let h0 = format!(
            "PUT /v1/jobs/job-4mib-1/chunks/0 HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: {TEST_ORIGIN}\r\n\
             Sec-Fetch-Site: none\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/octet-stream\r\n\
             X-Chunk-Offset: 0\r\n\
             Content-Length: {}\r\n\r\n",
            reg.bearer_token.as_str(),
            chunk0.len()
        );
        conn.write_all(h0.as_bytes()).await.unwrap();
        conn.write_all(&chunk0).await.unwrap();
        let mut resp_buf = [0u8; 512];
        let n = conn.read(&mut resp_buf).await.unwrap();
        let r0 = String::from_utf8_lossy(&resp_buf[..n]);
        assert!(r0.starts_with("HTTP/1.1 204"), "chunk 0 resp: {r0}");
        assert!(r0.contains(&format!("Access-Control-Allow-Origin: {TEST_ORIGIN}")));

        let h1 = format!(
            "PUT /v1/jobs/job-4mib-1/chunks/1 HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: {TEST_ORIGIN}\r\n\
             Sec-Fetch-Site: same-origin\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/octet-stream\r\n\
             X-Chunk-Offset: {}\r\n\
             Content-Length: {}\r\n\r\n",
            reg.bearer_token.as_str(),
            MAX_CHUNK_BYTES,
            chunk1.len()
        );
        conn.write_all(h1.as_bytes()).await.unwrap();
        conn.write_all(&chunk1).await.unwrap();
        let n = conn.read(&mut resp_buf).await.unwrap();
        let r1 = String::from_utf8_lossy(&resp_buf[..n]);
        assert!(r1.starts_with("HTTP/1.1 204"), "chunk 1 resp: {r1}");

        let commit_body = json!({
            "total_bytes": total,
            "expected_content_length": total,
            "filename": "archive_01.zip",
            "content_type": "application/zip"
        })
        .to_string();
        let hc = format!(
            "POST /v1/jobs/job-4mib-1/commit HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: {TEST_ORIGIN}\r\n\
             Sec-Fetch-Site: none\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n{commit_body}",
            reg.bearer_token.as_str(),
            commit_body.len()
        );
        conn.write_all(hc.as_bytes()).await.unwrap();
        let mut commit_raw = Vec::new();
        conn.read_to_end(&mut commit_raw).await.unwrap();
        let commit_text = String::from_utf8_lossy(&commit_raw);
        assert!(
            commit_text.starts_with("HTTP/1.1 200"),
            "commit resp: {commit_text}"
        );
        let body_part = commit_text.split("\r\n\r\n").nth(1).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(body_part).unwrap();
        assert_eq!(parsed["sha256"], expected_sha);
        assert_eq!(parsed["bytes"], total);

        let replay = format!(
            "POST /v1/jobs/job-4mib-1/abort HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: {TEST_ORIGIN}\r\n\
             Sec-Fetch-Site: none\r\n\
             Authorization: Bearer {}\r\n\
             Content-Length: 0\r\n\
             Connection: close\r\n\r\n",
            reg.bearer_token.as_str()
        );
        let replay_resp = send_raw(port, replay.as_bytes()).await;
        assert!(
            replay_resp.starts_with("HTTP/1.1 401"),
            "token replay must fail with 401, got: {replay_resp}"
        );

        let committed = srv
            .take_committed_for_profile("job-4mib-1", "alpha")
            .await
            .unwrap();
        assert_eq!(committed.sha256_hex, expected_sha);
        assert_eq!(committed.size_bytes, total as u64);
        assert_eq!(committed.filename.as_deref(), Some("archive_01.zip"));
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&committed.staging_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        srv.shutdown().await;
    }

    #[tokio::test]
    async fn rejects_oversized_chunk_and_max_bytes_with_413_and_challenge_html_with_422() {
        let dir = tempfile::tempdir().unwrap();
        let srv = IngestServer::start(dir.path().to_path_buf(), TEST_ORIGIN.to_string())
            .await
            .unwrap();
        let port = srv.port();

        let reg1 = srv
            .register_job(
                "job-big-chunk",
                "alpha",
                10 * 1024 * 1024,
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        let req_big = format!(
            "PUT /v1/jobs/job-big-chunk/chunks/0 HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: {TEST_ORIGIN}\r\n\
             Sec-Fetch-Site: none\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/octet-stream\r\n\
             X-Chunk-Offset: 0\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            reg1.bearer_token.as_str(),
            MAX_CHUNK_BYTES + 1
        );
        let resp = send_raw(port, req_big.as_bytes()).await;
        assert!(resp.starts_with("HTTP/1.1 413"), "got: {resp}");

        let reg2 = srv
            .register_job("job-max-bytes", "alpha", 16, Duration::from_secs(60))
            .await
            .unwrap();
        let req_over = format!(
            "PUT /v1/jobs/job-max-bytes/chunks/0 HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: {TEST_ORIGIN}\r\n\
             Sec-Fetch-Site: none\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/octet-stream\r\n\
             X-Chunk-Offset: 0\r\n\
             Content-Length: 32\r\n\
             Connection: close\r\n\r\n{}",
            reg2.bearer_token.as_str(),
            "A".repeat(32)
        );
        let resp = send_raw(port, req_over.as_bytes()).await;
        assert!(resp.starts_with("HTTP/1.1 413"), "got: {resp}");
        assert!(!dir.path().join("job-max-bytes.part").exists());

        let profile = ChallengeProfile {
            challenge_markers: vec![ChallengeMarker {
                marker_type: "substring_ci".to_string(),
                value: Some("verify you are human".to_string()),
                name: None,
                values: None,
            }],
            ..Default::default()
        };
        let detector = Arc::new(ChallengeDetector::from_profile(&profile).unwrap());
        let reg3 = srv
            .register_job_with_options(
                "job-challenge",
                "alpha",
                1,
                1024 * 1024,
                Duration::from_secs(60),
                false,
                detector,
            )
            .await
            .unwrap();
        let challenge_html = b"<!DOCTYPE html><html><body>Verify you are human</body></html>";
        let mut req_challenge = format!(
            "PUT /v1/jobs/job-challenge/chunks/0 HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: {TEST_ORIGIN}\r\n\
             Sec-Fetch-Site: none\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/octet-stream\r\n\
             X-Chunk-Offset: 0\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            reg3.bearer_token.as_str(),
            challenge_html.len()
        )
        .into_bytes();
        req_challenge.extend_from_slice(challenge_html);
        let resp = send_raw(port, &req_challenge).await;
        assert!(resp.starts_with("HTTP/1.1 422"), "got: {resp}");
        assert!(resp.contains("challenge_blocked"));
        assert!(!dir.path().join("job-challenge.part").exists());

        srv.shutdown().await;
    }

    #[tokio::test]
    async fn interrupted_put_chunk_leaves_staging_file_and_sha256_completely_uncorrupted() {
        let dir = tempfile::tempdir().unwrap();
        let srv = IngestServer::start(dir.path().to_path_buf(), TEST_ORIGIN.to_string())
            .await
            .unwrap();
        let reg = srv
            .register_job(
                "job-atomic-1",
                "alpha",
                1024 * 1024,
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        let port = srv.port();

        let mut chunk0 = vec![0x33u8; 4096];
        chunk0[0..4].copy_from_slice(b"PK\x03\x04");
        let chunk1 = vec![0x77u8; 4096];

        let mut expected_hasher = Sha256::new();
        expected_hasher.update(&chunk0);
        expected_hasher.update(&chunk1);
        let expected_sha = hex::encode(expected_hasher.finalize());

        let mut conn0 = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let h0 = format!(
            "PUT /v1/jobs/job-atomic-1/chunks/0 HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: {TEST_ORIGIN}\r\n\
             Sec-Fetch-Site: none\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/octet-stream\r\n\
             X-Chunk-Offset: 0\r\n\
             Content-Length: 4096\r\n\
             Connection: close\r\n\r\n",
            reg.bearer_token.as_str()
        );
        conn0.write_all(h0.as_bytes()).await.unwrap();
        conn0.write_all(&chunk0).await.unwrap();
        let mut r0 = String::new();
        conn0.read_to_string(&mut r0).await.unwrap();
        assert!(r0.starts_with("HTTP/1.1 204"), "chunk 0 resp: {r0}");

        {
            let mut truncated = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let h_trunc = format!(
                "PUT /v1/jobs/job-atomic-1/chunks/1 HTTP/1.1\r\n\
                 Host: 127.0.0.1:{port}\r\n\
                 Origin: {TEST_ORIGIN}\r\n\
                 Sec-Fetch-Site: none\r\n\
                 Authorization: Bearer {}\r\n\
                 Content-Type: application/octet-stream\r\n\
                 X-Chunk-Offset: 4096\r\n\
                 Content-Length: 4096\r\n\r\n",
                reg.bearer_token.as_str()
            );
            truncated.write_all(h_trunc.as_bytes()).await.unwrap();
            truncated.write_all(&vec![0xFFu8; 256]).await.unwrap();
            truncated.flush().await.unwrap();
            drop(truncated);
        }

        tokio::time::sleep(Duration::from_millis(50)).await;

        let part_bytes = fs::read(dir.path().join("job-atomic-1.part")).unwrap();
        assert_eq!(part_bytes.len(), 4096);
        assert_eq!(part_bytes, chunk0);

        let mut conn1 = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let h1 = format!(
            "PUT /v1/jobs/job-atomic-1/chunks/1 HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: {TEST_ORIGIN}\r\n\
             Sec-Fetch-Site: none\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/octet-stream\r\n\
             X-Chunk-Offset: 4096\r\n\
             Content-Length: 4096\r\n\r\n",
            reg.bearer_token.as_str()
        );
        conn1.write_all(h1.as_bytes()).await.unwrap();
        conn1.write_all(&chunk1).await.unwrap();
        let mut rbuf = [0u8; 512];
        let n1 = conn1.read(&mut rbuf).await.unwrap();
        assert!(String::from_utf8_lossy(&rbuf[..n1]).starts_with("HTTP/1.1 204"));

        let commit_body = json!({
            "total_bytes": 8192,
            "expected_content_length": 8192,
            "filename": "clean.zip",
            "content_type": "application/zip"
        })
        .to_string();
        let hc = format!(
            "POST /v1/jobs/job-atomic-1/commit HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: {TEST_ORIGIN}\r\n\
             Sec-Fetch-Site: none\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n{commit_body}",
            reg.bearer_token.as_str(),
            commit_body.len()
        );
        conn1.write_all(hc.as_bytes()).await.unwrap();
        let mut commit_raw = Vec::new();
        conn1.read_to_end(&mut commit_raw).await.unwrap();
        let commit_text = String::from_utf8_lossy(&commit_raw);
        assert!(
            commit_text.starts_with("HTTP/1.1 200"),
            "got: {commit_text}"
        );
        let body_part = commit_text.split("\r\n\r\n").nth(1).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(body_part).unwrap();
        assert_eq!(parsed["sha256"], expected_sha);
        assert_eq!(parsed["bytes"], 8192);

        let committed = srv
            .take_committed_for_profile("job-atomic-1", "alpha")
            .await
            .unwrap();
        assert_eq!(committed.sha256_hex, expected_sha);
        let final_disk = fs::read(&committed.staging_path).unwrap();
        assert_eq!(&final_disk[..4096], &chunk0[..]);
        assert_eq!(&final_disk[4096..], &chunk1[..]);

        srv.shutdown().await;
    }
}

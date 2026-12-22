use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, oneshot};

#[cfg_attr(unix, path = "cdp_pipe/unix.rs")]
#[cfg_attr(windows, path = "cdp_pipe/windows.rs")]
mod process;

use process::Process;

pub const DEFAULT_CDP_TIMEOUT: Duration = Duration::from_secs(30);
const EVENT_CHANNEL_CAPACITY: usize = 1024;
const WRITER_CHANNEL_CAPACITY: usize = 1024;
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(2);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(25);
const CHILD_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CdpPipeConfig {
    pub binary: PathBuf,
    pub user_data_dir: PathBuf,
    pub spki_hashes: Vec<String>,
    pub window_size: (u32, u32),
    pub extra_args: Vec<String>,
}

pub fn build_chromium_args(config: &CdpPipeConfig) -> Vec<String> {
    let mut args = vec![
        "--headless=new".to_string(),
        "--remote-debugging-pipe".to_string(),
        format!("--user-data-dir={}", config.user_data_dir.display()),
        format!(
            "--window-size={},{}",
            config.window_size.0, config.window_size.1
        ),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-dev-shm-usage".to_string(),
        "--disable-background-networking".to_string(),
        "--disable-features=WebUIOmniboxPopup,WebUIOmniboxAimPopup".to_string(),
    ];

    let spki_list: Vec<&str> = config
        .spki_hashes
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if !spki_list.is_empty() {
        args.push(format!(
            "--ignore-certificate-errors-spki-list={}",
            spki_list.join(",")
        ));
    }

    args.extend(config.extra_args.iter().cloned());
    args
}

struct ClientState {
    closed: AtomicBool,
    close_reason: Mutex<Option<String>>,
    writer_tx: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>,
    child: Mutex<Option<Process>>,
    shutdown_notify: Condvar,
}

impl ClientState {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn close_reason_or(&self, fallback: &str) -> String {
        self.close_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| fallback.to_string())
    }

    fn close_with_reason(&self, reason: &str) {
        let (waiters, effective_reason) = {
            let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            self.closed.store(true, Ordering::SeqCst);
            let mut reason_guard = self.close_reason.lock().unwrap_or_else(|e| e.into_inner());
            let effective = reason_guard
                .get_or_insert_with(|| reason.to_string())
                .clone();
            let drained: Vec<_> = map.drain().map(|(_, tx)| tx).collect();
            (drained, effective)
        };

        {
            let mut writer = self.writer_tx.lock().unwrap_or_else(|e| e.into_inner());
            *writer = None;
        }
        self.shutdown_notify.notify_all();

        for tx in waiters {
            let _ = tx.send(Err(anyhow!("{}", effective_reason)));
        }
    }
}

pub struct CdpPipeClient {
    next_id: AtomicU64,
    state: Arc<ClientState>,
    events_tx: broadcast::Sender<CdpEvent>,
    watcher_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    pid: u32,
}

impl CdpPipeClient {
    pub async fn spawn(config: CdpPipeConfig) -> Result<Self> {
        let (writer, reader, child) = process::spawn(config)?;
        let pid = child.id();
        Ok(Self::from_parts(writer, reader, Some(child), pid))
    }

    pub fn from_raw_pipes(writer: File, reader: File) -> Self {
        Self::from_parts(writer, reader, None, 0)
    }

    fn from_parts(writer: File, reader: File, child: Option<Process>, pid: u32) -> Self {
        let (writer_tx, mut writer_rx) = mpsc::channel::<Vec<u8>>(WRITER_CHANNEL_CAPACITY);
        let (events_tx, _) = broadcast::channel::<CdpEvent>(EVENT_CHANNEL_CAPACITY);
        let has_child = child.is_some();

        let state = Arc::new(ClientState {
            closed: AtomicBool::new(false),
            close_reason: Mutex::new(None),
            writer_tx: Mutex::new(Some(writer_tx)),
            pending: Mutex::new(HashMap::new()),
            child: Mutex::new(child),
            shutdown_notify: Condvar::new(),
        });

        let writer_state = Arc::clone(&state);
        std::thread::Builder::new()
            .name("cdp-pipe-writer".to_string())
            .spawn(move || {
                let mut file = writer;
                while let Some(frame) = writer_rx.blocking_recv() {
                    if file.write_all(&frame).is_err() || file.flush().is_err() {
                        writer_state.close_with_reason("CDP pipe write failed");
                        break;
                    }
                }
            })
            .expect("failed to spawn cdp-pipe-writer thread");

        let reader_state = Arc::clone(&state);
        let reader_events = events_tx.clone();
        std::thread::Builder::new()
            .name("cdp-pipe-reader".to_string())
            .spawn(move || {
                let mut buf_reader = BufReader::new(reader);
                let mut frame = Vec::with_capacity(4096);

                loop {
                    frame.clear();
                    match buf_reader.read_until(0u8, &mut frame) {
                        Ok(0) => break,
                        Ok(_) => {
                            if frame.last() == Some(&0u8) {
                                frame.pop();
                            }
                            if frame.is_empty() {
                                continue;
                            }
                            dispatch_incoming_frame(&frame, &reader_state, &reader_events);
                        }
                        Err(_) => break,
                    }
                }

                reader_state.close_with_reason("CDP pipe closed before response arrived");
            })
            .expect("failed to spawn cdp-pipe-reader thread");

        let watcher_thread = if has_child {
            let watcher_state = Arc::clone(&state);
            Some(
                std::thread::Builder::new()
                    .name("cdp-pipe-watcher".to_string())
                    .spawn(move || {
                        loop {
                            let mut guard = watcher_state
                                .child
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if watcher_state.is_closed() {
                                break;
                            }
                            match guard.as_mut().map(Process::is_running) {
                                Some(Ok(true)) => {
                                    let _ = watcher_state
                                        .shutdown_notify
                                        .wait_timeout(guard, CHILD_EXIT_POLL_INTERVAL);
                                }
                                Some(Ok(false)) => {
                                    *guard = None;
                                    drop(guard);
                                    watcher_state.close_with_reason("CDP browser process exited");
                                    break;
                                }
                                Some(Err(_)) | None => {
                                    *guard = None;
                                    drop(guard);
                                    watcher_state
                                        .close_with_reason("CDP browser process unavailable");
                                    break;
                                }
                            }
                        }
                    })
                    .expect("failed to spawn cdp-pipe-watcher thread"),
            )
        } else {
            None
        };

        Self {
            next_id: AtomicU64::new(1),
            state,
            events_tx,
            watcher_thread: Mutex::new(watcher_thread),
            pid,
        }
    }

    #[cfg(test)]
    fn pending_count(&self) -> usize {
        self.state
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub async fn send(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value> {
        self.send_with_timeout(method, params, session_id, DEFAULT_CDP_TIMEOUT)
            .await
    }

    pub async fn send_with_timeout(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> Result<Value> {
        if self.state.is_closed() {
            bail!("{}", self.state.close_reason_or("CDP pipe is closed"));
        }

        let tx = {
            let guard = self
                .state
                .writer_tx
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.clone()
        }
        .ok_or_else(|| {
            anyhow!(
                "{}",
                self.state.close_reason_or("CDP pipe writer is shut down")
            )
        })?;

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);

        let mut payload = Map::with_capacity(4);
        payload.insert("id".to_string(), Value::from(id));
        payload.insert("method".to_string(), Value::from(method));
        payload.insert("params".to_string(), params);
        if let Some(sid) = session_id {
            payload.insert("sessionId".to_string(), Value::from(sid));
        }

        let mut bytes = serde_json::to_vec(&Value::Object(payload))
            .context("failed to serialize CDP JSON-RPC command")?;
        bytes.push(0u8);

        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut map = self.state.pending.lock().unwrap_or_else(|e| e.into_inner());
            if self.state.is_closed() {
                bail!("{}", self.state.close_reason_or("CDP pipe is closed"));
            }
            map.insert(id, resp_tx);
        }

        if let Err(err) = tx.send(bytes).await {
            let mut map = self.state.pending.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&id);
            bail!("failed to enqueue CDP command '{}': {}", method, err);
        }

        match tokio::time::timeout(timeout, resp_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => bail!("CDP response channel closed for method '{}'", method),
            Err(_) => {
                let mut map = self.state.pending.lock().unwrap_or_else(|e| e.into_inner());
                map.remove(&id);
                bail!(
                    "CDP command '{}' (id={}) timed out after {:?}",
                    method,
                    id,
                    timeout
                );
            }
        }
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<CdpEvent> {
        self.events_tx.subscribe()
    }

    pub fn is_alive(&self) -> bool {
        if self.state.is_closed() {
            return false;
        }
        if self.pid == 0 {
            return true;
        }
        let mut child = self.state.child.lock().unwrap_or_else(|e| e.into_inner());
        match child.as_mut().map(Process::is_running) {
            Some(Ok(true)) => true,
            Some(Ok(false)) => {
                *child = None;
                drop(child);
                self.state.close_with_reason("CDP browser process exited");
                false
            }
            Some(Err(_)) => {
                *child = None;
                drop(child);
                self.state
                    .close_with_reason("CDP browser process unavailable");
                false
            }
            None => false,
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub async fn shutdown(&self) {
        let Some(mut child) = self.close_pipe() else {
            self.join_watcher();
            return;
        };
        if !matches!(child.is_running(), Ok(false)) {
            child.request_exit();
            let deadline = Instant::now() + SHUTDOWN_GRACE_PERIOD;
            while Instant::now() < deadline {
                if matches!(child.is_running(), Ok(false)) {
                    break;
                }
                tokio::time::sleep(SHUTDOWN_POLL_INTERVAL).await;
            }
            if !matches!(child.is_running(), Ok(false)) {
                child.terminate_and_wait();
            }
        }
        self.join_watcher();
    }

    fn close_pipe(&self) -> Option<Process> {
        self.state.close_with_reason("CDP client shut down");
        self.state
            .child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    fn join_watcher(&self) {
        let handle = self
            .watcher_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }

    fn shutdown_blocking(&self) {
        let Some(mut child) = self.close_pipe() else {
            self.join_watcher();
            return;
        };
        if !matches!(child.is_running(), Ok(false)) {
            child.request_exit();
            let deadline = Instant::now() + SHUTDOWN_GRACE_PERIOD;
            while Instant::now() < deadline {
                if matches!(child.is_running(), Ok(false)) {
                    break;
                }
                std::thread::sleep(SHUTDOWN_POLL_INTERVAL);
            }
            if !matches!(child.is_running(), Ok(false)) {
                child.terminate_and_wait();
            }
        }
        self.join_watcher();
    }
}

impl Drop for CdpPipeClient {
    fn drop(&mut self) {
        self.shutdown_blocking();
    }
}

fn dispatch_incoming_frame(
    frame: &[u8],
    state: &ClientState,
    events_tx: &broadcast::Sender<CdpEvent>,
) {
    let Ok(msg) = serde_json::from_slice::<Value>(frame) else {
        return;
    };

    if let Some(id) = msg.get("id").and_then(Value::as_u64) {
        let waiter = {
            let mut map = state.pending.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&id)
        };
        if let Some(tx) = waiter {
            let outcome = if let Some(err_val) = msg.get("error") {
                Err(anyhow!("CDP error (id={}): {}", id, err_val))
            } else {
                Ok(msg.get("result").cloned().unwrap_or(Value::Null))
            };
            let _ = tx.send(outcome);
        }
        return;
    }

    if let Some(method) = msg.get("method").and_then(Value::as_str) {
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let session_id = msg
            .get("sessionId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let _ = events_tx.send(CdpEvent {
            method: method.to_string(),
            params,
            session_id,
        });
    }
}

const PEM_BEGIN_CERT: &str = "-----BEGIN CERTIFICATE-----";
const PEM_END_CERT: &str = "-----END CERTIFICATE-----";

pub fn extract_spki_hashes_from_pem_file(path: &Path) -> Result<Vec<String>> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("failed to read PEM certificate file '{}'", path.display()))?;
    extract_spki_hashes_from_pem(&bytes)
}

pub fn extract_spki_hashes_from_pem(pem_bytes: &[u8]) -> Result<Vec<String>> {
    let text = std::str::from_utf8(pem_bytes).context("PEM data is not valid UTF-8")?;
    let mut hashes = Vec::new();
    let mut rest = text;

    while let Some(begin_idx) = rest.find(PEM_BEGIN_CERT) {
        let after_begin = &rest[begin_idx + PEM_BEGIN_CERT.len()..];
        let Some(end_idx) = after_begin.find(PEM_END_CERT) else {
            bail!("unterminated PEM CERTIFICATE block");
        };

        let body = &after_begin[..end_idx];
        let cleaned: String = body.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        let der = BASE64_STANDARD
            .decode(cleaned.as_bytes())
            .context("failed to base64-decode PEM CERTIFICATE block")?;

        let spki_raw = extract_spki_tlv_from_der(&der)?;
        let digest = Sha256::digest(spki_raw);
        hashes.push(BASE64_STANDARD.encode(digest));

        rest = &after_begin[end_idx + PEM_END_CERT.len()..];
    }

    if hashes.is_empty() {
        bail!("no PEM CERTIFICATE blocks found");
    }

    Ok(hashes)
}

struct DerTlv<'a> {
    tag: u8,
    raw: &'a [u8],
    value: &'a [u8],
}

fn read_der_tlv(input: &[u8]) -> Result<(DerTlv<'_>, &[u8])> {
    if input.is_empty() {
        bail!("unexpected end of ASN.1 DER input");
    }

    let tag = input[0];
    let mut pos = 1usize;

    if (tag & 0x1F) == 0x1F {
        loop {
            if pos >= input.len() {
                bail!("truncated ASN.1 DER high-tag-number");
            }
            let octet = input[pos];
            pos += 1;
            if (octet & 0x80) == 0 {
                break;
            }
        }
    }

    if pos >= input.len() {
        bail!("truncated ASN.1 DER length");
    }

    let first_len = input[pos];
    pos += 1;

    let value_len: usize = if first_len < 0x80 {
        first_len as usize
    } else if first_len == 0x80 {
        bail!("indefinite ASN.1 length is not valid in DER");
    } else {
        let num_octets = (first_len & 0x7F) as usize;
        if num_octets > std::mem::size_of::<usize>() {
            bail!(
                "ASN.1 DER length exceeds platform usize ({} octets)",
                num_octets
            );
        }
        if pos + num_octets > input.len() {
            bail!("truncated ASN.1 DER multi-byte length");
        }
        let mut len = 0usize;
        for &b in &input[pos..pos + num_octets] {
            len = (len << 8) | (b as usize);
        }
        pos += num_octets;
        len
    };

    let end = pos
        .checked_add(value_len)
        .ok_or_else(|| anyhow!("ASN.1 DER length overflow"))?;
    if end > input.len() {
        bail!(
            "ASN.1 DER element extends past buffer (need {}, have {})",
            end,
            input.len()
        );
    }

    let tlv = DerTlv {
        tag,
        raw: &input[..end],
        value: &input[pos..end],
    };
    Ok((tlv, &input[end..]))
}

fn extract_spki_tlv_from_der(der: &[u8]) -> Result<&[u8]> {
    let (cert_seq, trailing) = read_der_tlv(der)?;
    if cert_seq.tag != 0x30 {
        bail!(
            "expected outer Certificate SEQUENCE (0x30), got 0x{:02x}",
            cert_seq.tag
        );
    }
    if !trailing.is_empty() {
        bail!("unexpected trailing bytes after DER Certificate");
    }

    let (tbs_seq, _) = read_der_tlv(cert_seq.value)?;
    if tbs_seq.tag != 0x30 {
        bail!(
            "expected TBSCertificate SEQUENCE (0x30), got 0x{:02x}",
            tbs_seq.tag
        );
    }

    let mut cursor = tbs_seq.value;
    let (first, after_first) = read_der_tlv(cursor)?;
    cursor = after_first;

    if first.tag == 0xA0 {
        let (_serial, after_serial) = read_der_tlv(cursor)?;
        cursor = after_serial;
    }

    for _ in 0..4 {
        let (_, next) = read_der_tlv(cursor)?;
        cursor = next;
    }

    let (spki, _) = read_der_tlv(cursor)?;
    if spki.tag != 0x30 {
        bail!(
            "expected SubjectPublicKeyInfo SEQUENCE (0x30), got 0x{:02x}",
            spki.tag
        );
    }

    Ok(spki.raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn build_chromium_args_includes_required_flags_and_spki() {
        let cfg = CdpPipeConfig {
            binary: PathBuf::from("/usr/bin/chromium"),
            user_data_dir: PathBuf::from("/tmp/browsehub-profile"),
            spki_hashes: vec![
                "ArgiDAcHKNt3HZrFnlRSHE7drSGng7smz98ZwdsPrjc=".to_string(),
                "BEeqSxjEi56NsW6RgJKG3Sfv1qULqA0whOuecLqOHco=".to_string(),
            ],
            window_size: (1366, 768),
            extra_args: vec!["--proxy-server=http://127.0.0.1:8080".to_string()],
        };

        let args = build_chromium_args(&cfg);
        assert!(args.contains(&"--headless=new".to_string()));
        assert!(args.contains(&"--remote-debugging-pipe".to_string()));
        assert!(args.contains(&"--user-data-dir=/tmp/browsehub-profile".to_string()));
        assert!(args.contains(&"--window-size=1366,768".to_string()));
        assert!(args.contains(&"--no-first-run".to_string()));
        assert!(args.contains(&"--no-default-browser-check".to_string()));
        assert!(args.contains(&"--disable-dev-shm-usage".to_string()));
        assert!(args.contains(&"--disable-background-networking".to_string()));
        assert!(
            args.contains(&"--disable-features=WebUIOmniboxPopup,WebUIOmniboxAimPopup".to_string())
        );
        assert!(args.contains(
            &"--ignore-certificate-errors-spki-list=ArgiDAcHKNt3HZrFnlRSHE7drSGng7smz98ZwdsPrjc=,BEeqSxjEi56NsW6RgJKG3Sfv1qULqA0whOuecLqOHco="
                .to_string()
        ));
        assert!(args.contains(&"--proxy-server=http://127.0.0.1:8080".to_string()));
        assert!(!args.iter().any(|a| a.contains("AutomationControlled")));
    }

    #[test]
    fn build_chromium_args_omits_spki_when_empty() {
        let cfg = CdpPipeConfig {
            binary: PathBuf::from("/usr/bin/chromium"),
            user_data_dir: PathBuf::from("/tmp/p"),
            spki_hashes: vec![],
            window_size: (1280, 720),
            extra_args: vec![],
        };

        let args = build_chromium_args(&cfg);
        assert!(
            !args
                .iter()
                .any(|a| a.starts_with("--ignore-certificate-errors-spki-list="))
        );
    }

    #[tokio::test]
    async fn nul_framing_correlates_ids_session_ids_and_events() {
        let (c2b_read, c2b_write) = process::create_pipe().expect("c2b pipe");
        let (b2c_read, b2c_write) = process::create_pipe().expect("b2c pipe");

        let client = CdpPipeClient::from_raw_pipes(File::from(c2b_write), File::from(b2c_read));
        let mut events_rx = client.subscribe_events();

        let mock_thread = std::thread::spawn(move || {
            let mut reader = BufReader::new(File::from(c2b_read));
            let mut writer = File::from(b2c_write);
            let mut buf = Vec::new();

            let mut received = Vec::new();
            for _ in 0..2 {
                buf.clear();
                let n = reader.read_until(0u8, &mut buf).expect("read cmd");
                assert!(n > 0);
                assert_eq!(buf.pop(), Some(0u8));
                let val: Value = serde_json::from_slice(&buf).expect("valid json");
                received.push(val);
            }

            let mut ev = serde_json::to_vec(&json!({
                "method": "Page.loadEventFired",
                "params": { "timestamp": 123.45 },
                "sessionId": "sess-42"
            }))
            .unwrap();
            ev.push(0u8);
            writer.write_all(&ev).unwrap();

            for cmd in received.into_iter().rev() {
                let id = cmd["id"].as_u64().unwrap();
                let method = cmd["method"].as_str().unwrap();
                let sid = cmd.get("sessionId").cloned().unwrap_or(Value::Null);
                let mut resp = serde_json::to_vec(&json!({
                    "id": id,
                    "result": { "echoMethod": method, "echoSession": sid }
                }))
                .unwrap();
                resp.push(0u8);
                writer.write_all(&resp).unwrap();
            }
            writer.flush().unwrap();
        });

        assert!(client.is_alive());

        let (r1, r2) = tokio::join!(
            client.send("Target.getTargets", json!({}), None),
            client.send(
                "Runtime.evaluate",
                json!({"expression": "1+1"}),
                Some("sess-42")
            ),
        );

        let r1 = r1.expect("first command result");
        let r2 = r2.expect("second command result");
        assert_eq!(r1["echoMethod"], "Target.getTargets");
        assert_eq!(r1["echoSession"], Value::Null);
        assert_eq!(r2["echoMethod"], "Runtime.evaluate");
        assert_eq!(r2["echoSession"], "sess-42");

        let ev = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .expect("event timeout")
            .expect("event recv");
        assert_eq!(ev.method, "Page.loadEventFired");
        assert_eq!(ev.session_id.as_deref(), Some("sess-42"));
        assert_eq!(ev.params["timestamp"], 123.45);

        mock_thread.join().expect("mock thread");
        client.shutdown().await;
    }

    #[test]
    fn extract_spki_hashes_from_synthetic_v1_and_v3_der_certs() {
        fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
            let mut out = vec![tag];
            if content.len() < 0x80 {
                out.push(content.len() as u8);
            } else {
                let len_bytes = (content.len() as u32).to_be_bytes();
                let first_nz = len_bytes.iter().position(|&b| b != 0).unwrap_or(3);
                let slice = &len_bytes[first_nz..];
                out.push(0x80 | (slice.len() as u8));
                out.extend_from_slice(slice);
            }
            out.extend_from_slice(content);
            out
        }

        let spki = der_tlv(
            0x30,
            &[
                0x30, 0x05, 0x06, 0x03, 0x2A, 0x03, 0x04, 0x03, 0x02, 0x00, 0xAA,
            ],
        );
        let expected_hash = BASE64_STANDARD.encode(Sha256::digest(&spki));

        let mut tbs_v3_body = Vec::new();
        tbs_v3_body.extend_from_slice(&der_tlv(0xA0, &der_tlv(0x02, &[0x02])));
        tbs_v3_body.extend_from_slice(&der_tlv(0x02, &[0x01]));
        tbs_v3_body.extend_from_slice(&der_tlv(0x30, &[]));
        tbs_v3_body.extend_from_slice(&der_tlv(0x30, &[]));
        tbs_v3_body.extend_from_slice(&der_tlv(0x30, &[]));
        tbs_v3_body.extend_from_slice(&der_tlv(0x30, &[]));
        tbs_v3_body.extend_from_slice(&spki);

        let mut cert_v3_body = der_tlv(0x30, &tbs_v3_body);
        cert_v3_body.extend_from_slice(&der_tlv(0x30, &[]));
        cert_v3_body.extend_from_slice(&der_tlv(0x03, &[0x00]));
        let cert_v3 = der_tlv(0x30, &cert_v3_body);

        let mut tbs_v1_body = Vec::new();
        tbs_v1_body.extend_from_slice(&der_tlv(0x02, &[0x01]));
        tbs_v1_body.extend_from_slice(&der_tlv(0x30, &[]));
        tbs_v1_body.extend_from_slice(&der_tlv(0x30, &[]));
        tbs_v1_body.extend_from_slice(&der_tlv(0x30, &[]));
        tbs_v1_body.extend_from_slice(&der_tlv(0x30, &[]));
        tbs_v1_body.extend_from_slice(&spki);

        let mut cert_v1_body = der_tlv(0x30, &tbs_v1_body);
        cert_v1_body.extend_from_slice(&der_tlv(0x30, &[]));
        cert_v1_body.extend_from_slice(&der_tlv(0x03, &[0x00]));
        let cert_v1 = der_tlv(0x30, &cert_v1_body);

        let pem = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            BASE64_STANDARD.encode(&cert_v3),
            BASE64_STANDARD.encode(&cert_v1),
        );

        let hashes = extract_spki_hashes_from_pem(pem.as_bytes()).expect("extract spki");
        assert_eq!(hashes, vec![expected_hash.clone(), expected_hash]);
    }

    fn write_frame(writer: &mut File, value: &Value) {
        let mut bytes = serde_json::to_vec(value).expect("serialize frame");
        bytes.push(0u8);
        writer.write_all(&bytes).expect("write frame");
        writer.flush().expect("flush frame");
    }

    fn read_frame(reader: &mut BufReader<File>) -> Option<Value> {
        let mut buf = Vec::new();
        let n = reader.read_until(0u8, &mut buf).ok()?;
        if n == 0 {
            return None;
        }
        if buf.last() == Some(&0u8) {
            buf.pop();
        }
        serde_json::from_slice(&buf).ok()
    }

    #[test]
    #[ignore = "entry point for cross-platform CDP pipe exit fixture"]
    fn cdp_pipe_exit_fixture() {
        let mode = crate::env::args()
            .find_map(|arg| arg.strip_prefix("--fixture-mode=").map(str::to_owned))
            .unwrap_or_else(|| "exit_after_two".to_string());
        let Some((input, mut output)) = process::open_fixture_pipes() else {
            return;
        };
        let mut reader = BufReader::new(input);

        match mode.as_str() {
            "exit_after_two" => {
                let mut seen = Vec::new();
                for _ in 0..2 {
                    let Some(cmd) = read_frame(&mut reader) else {
                        return;
                    };
                    seen.push(cmd["id"].as_u64().unwrap_or(0));
                }
                write_frame(
                    &mut output,
                    &json!({"method": "Fixture.receivedTwo", "params": {"ids": seen}}),
                );
                // Exit without replying to the two commands (parent still holds a write-end clone).
                std::process::exit(0);
            }
            "hang_alive" => {
                let _ = read_frame(&mut reader);
                std::thread::sleep(Duration::from_secs(10));
            }
            "reply_and_exit" => {
                if let Some(cmd) = read_frame(&mut reader) {
                    let id = cmd["id"].as_u64().unwrap_or(0);
                    write_frame(
                        &mut output,
                        &json!({"id": id, "result": {"ok": true, "mode": "reply_and_exit"}}),
                    );
                }
                std::process::exit(0);
            }
            _ => {}
        }
    }

    #[tokio::test]
    async fn exited_child_with_held_pipe_fails_all_pending_before_timeout() {
        let (writer, reader, child, held_write) =
            process::spawn_pipe_fixture("exit_after_two").expect("spawn fixture");
        let pid = child.id();
        let client = Arc::new(CdpPipeClient::from_parts(writer, reader, Some(child), pid));
        let mut events_rx = client.subscribe_events();

        let c1 = Arc::clone(&client);
        let c2 = Arc::clone(&client);
        let t1 = tokio::spawn(async move {
            c1.send_with_timeout("Cmd.one", json!({}), None, Duration::from_secs(5))
                .await
        });
        let t2 = tokio::spawn(async move {
            c2.send_with_timeout("Cmd.two", json!({}), None, Duration::from_secs(5))
                .await
        });

        let ev = tokio::time::timeout(Duration::from_secs(3), events_rx.recv())
            .await
            .expect("fixture confirmation event timed out")
            .expect("event recv");
        assert_eq!(ev.method, "Fixture.receivedTwo");

        let started = Instant::now();
        let (r1, r2) = tokio::join!(t1, t2);
        let elapsed = started.elapsed();

        let e1 = r1.expect("join1").expect_err("cmd1 must fail on exit");
        let e2 = r2.expect("join2").expect_err("cmd2 must fail on exit");
        eprintln!("held-pipe exit detected in {elapsed:?}: cmd1={e1}; cmd2={e2}");

        assert!(
            elapsed < Duration::from_secs(1),
            "expected prompt failure before 5s timeout, got {elapsed:?}"
        );
        assert!(
            !e1.to_string().contains("timed out") && !e2.to_string().contains("timed out"),
            "errors should report process exit, not timeout: {e1} | {e2}"
        );
        assert_eq!(client.pending_count(), 0);
        assert!(!client.is_alive());

        // Drop the held write end only AFTER both pending commands already failed.
        drop(held_write);
        client.shutdown().await;
    }

    #[tokio::test]
    async fn eof_without_child_fails_pending_commands() {
        let (c2b_read, c2b_write) = process::create_pipe().expect("c2b pipe");
        let (b2c_read, b2c_write) = process::create_pipe().expect("b2c pipe");
        let client = CdpPipeClient::from_raw_pipes(File::from(c2b_write), File::from(b2c_read));

        let peer = std::thread::spawn(move || {
            let mut reader = BufReader::new(File::from(c2b_read));
            let _ = read_frame(&mut reader);
            drop(b2c_write);
        });

        let err = client
            .send_with_timeout("Target.getTargets", json!({}), None, Duration::from_secs(5))
            .await
            .expect_err("EOF must fail pending command");
        assert!(err.to_string().contains("closed"), "unexpected err: {err}");
        assert_eq!(client.pending_count(), 0);
        assert!(!client.is_alive());
        peer.join().expect("peer join");
        client.shutdown().await;
    }

    #[tokio::test]
    async fn live_unresponsive_child_hits_command_timeout() {
        let (writer, reader, child, _held_write) =
            process::spawn_pipe_fixture("hang_alive").expect("spawn fixture");
        let pid = child.id();
        let client = CdpPipeClient::from_parts(writer, reader, Some(child), pid);

        let err = client
            .send_with_timeout("Page.navigate", json!({}), None, Duration::from_millis(150))
            .await
            .expect_err("unresponsive live child must time out");
        assert!(
            err.to_string().contains("timed out"),
            "expected timeout error, got: {err}"
        );
        assert_eq!(client.pending_count(), 0);
        assert!(client.is_alive());

        client.shutdown().await;
        assert!(!client.is_alive());
    }

    #[tokio::test]
    async fn response_racing_with_process_exit_completes_cleanly() {
        let (writer, reader, child, _held_write) =
            process::spawn_pipe_fixture("reply_and_exit").expect("spawn fixture");
        let pid = child.id();
        let client = CdpPipeClient::from_parts(writer, reader, Some(child), pid);

        let res = client
            .send_with_timeout(
                "Browser.getVersion",
                json!({}),
                None,
                Duration::from_secs(3),
            )
            .await;
        match res {
            Ok(val) => assert_eq!(val["mode"], "reply_and_exit"),
            Err(err) => assert!(!err.to_string().contains("timed out"), "got: {err}"),
        }
        assert_eq!(client.pending_count(), 0);
        client.shutdown().await;
    }

    #[tokio::test]
    async fn repeated_shutdown_is_idempotent() {
        let (c2b_read, c2b_write) = process::create_pipe().expect("c2b pipe");
        let (b2c_read, b2c_write) = process::create_pipe().expect("b2c pipe");
        let client = CdpPipeClient::from_raw_pipes(File::from(c2b_write), File::from(b2c_read));

        client.shutdown().await;
        client.shutdown().await;
        assert!(!client.is_alive());
        assert_eq!(client.pending_count(), 0);
        drop(c2b_read);
        drop(b2c_write);
    }

    #[tokio::test]
    async fn recreated_client_ignores_responses_from_old_pipe() {
        let (old_c2b_read, old_c2b_write) = process::create_pipe().expect("old c2b");
        let (old_b2c_read, old_b2c_write) = process::create_pipe().expect("old b2c");
        let old_client =
            CdpPipeClient::from_raw_pipes(File::from(old_c2b_write), File::from(old_b2c_read));
        old_client.shutdown().await;
        let mut old_writer = File::from(old_b2c_write);
        drop(old_c2b_read);

        let (new_c2b_read, new_c2b_write) = process::create_pipe().expect("new c2b");
        let (new_b2c_read, new_b2c_write) = process::create_pipe().expect("new b2c");
        let new_client =
            CdpPipeClient::from_raw_pipes(File::from(new_c2b_write), File::from(new_b2c_read));

        let peer = std::thread::spawn(move || {
            let mut reader = BufReader::new(File::from(new_c2b_read));
            let cmd = read_frame(&mut reader).expect("new cmd");
            let id = cmd["id"].as_u64().expect("id");
            // Send a poisoned response with the same id on the OLD pipe first.
            write_frame(
                &mut old_writer,
                &json!({"id": id, "result": {"source": "old_pipe"}}),
            );
            std::thread::sleep(Duration::from_millis(50));
            let mut new_writer = File::from(new_b2c_write);
            write_frame(
                &mut new_writer,
                &json!({"id": id, "result": {"source": "new_pipe"}}),
            );
        });

        let result = new_client
            .send_with_timeout(
                "Browser.getVersion",
                json!({}),
                None,
                Duration::from_secs(2),
            )
            .await
            .expect("new client response");
        assert_eq!(result["source"], "new_pipe");
        peer.join().expect("peer");
        new_client.shutdown().await;
    }
}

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
use std::sync::{Arc, Mutex};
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

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>;

pub struct CdpPipeClient {
    next_id: AtomicU64,
    writer_tx: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    pending: PendingMap,
    events_tx: broadcast::Sender<CdpEvent>,
    pipe_alive: Arc<AtomicBool>,
    child: Mutex<Option<Process>>,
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
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let pipe_alive = Arc::new(AtomicBool::new(true));

        let writer_alive = Arc::clone(&pipe_alive);
        std::thread::Builder::new()
            .name("cdp-pipe-writer".to_string())
            .spawn(move || {
                let mut file = writer;
                while let Some(frame) = writer_rx.blocking_recv() {
                    if file.write_all(&frame).is_err() || file.flush().is_err() {
                        writer_alive.store(false, Ordering::SeqCst);
                        break;
                    }
                }
            })
            .expect("failed to spawn cdp-pipe-writer thread");

        let reader_pending = Arc::clone(&pending);
        let reader_events = events_tx.clone();
        let reader_alive = Arc::clone(&pipe_alive);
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
                            dispatch_incoming_frame(&frame, &reader_pending, &reader_events);
                        }
                        Err(_) => break,
                    }
                }

                reader_alive.store(false, Ordering::SeqCst);
                fail_all_pending(&reader_pending, "CDP pipe closed before response arrived");
            })
            .expect("failed to spawn cdp-pipe-reader thread");

        Self {
            next_id: AtomicU64::new(1),
            writer_tx: Mutex::new(Some(writer_tx)),
            pending,
            events_tx,
            pipe_alive,
            child: Mutex::new(child),
            pid,
        }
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
        if !self.pipe_alive.load(Ordering::SeqCst) {
            bail!("CDP pipe is closed");
        }

        let tx = {
            let guard = self.writer_tx.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        }
        .ok_or_else(|| anyhow!("CDP pipe writer is shut down"))?;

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
            let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(id, resp_tx);
        }

        if let Err(err) = tx.send(bytes).await {
            let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&id);
            bail!("failed to enqueue CDP command '{}': {}", method, err);
        }

        match tokio::time::timeout(timeout, resp_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => bail!("CDP response channel closed for method '{}'", method),
            Err(_) => {
                let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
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
        if !self.pipe_alive.load(Ordering::SeqCst) {
            return false;
        }
        if self.pid == 0 {
            return true;
        }
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        match child.as_mut().map(Process::is_running) {
            Some(Ok(true)) => true,
            Some(Err(_)) => false,
            _ => {
                *child = None;
                self.pipe_alive.store(false, Ordering::SeqCst);
                false
            }
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub async fn shutdown(&self) {
        let Some(mut child) = self.close_pipe() else {
            return;
        };
        if matches!(child.is_running(), Ok(false)) {
            return;
        }

        child.request_exit();
        let deadline = Instant::now() + SHUTDOWN_GRACE_PERIOD;
        while Instant::now() < deadline {
            if matches!(child.is_running(), Ok(false)) {
                return;
            }
            tokio::time::sleep(SHUTDOWN_POLL_INTERVAL).await;
        }
        child.terminate_and_wait();
    }

    fn close_pipe(&self) -> Option<Process> {
        self.pipe_alive.store(false, Ordering::SeqCst);
        {
            let mut writer = self.writer_tx.lock().unwrap_or_else(|e| e.into_inner());
            *writer = None;
        }
        self.child.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn shutdown_blocking(&self) {
        let Some(mut child) = self.close_pipe() else {
            return;
        };
        if matches!(child.is_running(), Ok(false)) {
            return;
        }

        child.request_exit();
        let deadline = Instant::now() + SHUTDOWN_GRACE_PERIOD;
        while Instant::now() < deadline {
            if matches!(child.is_running(), Ok(false)) {
                return;
            }
            std::thread::sleep(SHUTDOWN_POLL_INTERVAL);
        }
        child.terminate_and_wait();
    }
}

impl Drop for CdpPipeClient {
    fn drop(&mut self) {
        self.shutdown_blocking();
    }
}

fn dispatch_incoming_frame(
    frame: &[u8],
    pending: &PendingMap,
    events_tx: &broadcast::Sender<CdpEvent>,
) {
    let Ok(msg) = serde_json::from_slice::<Value>(frame) else {
        return;
    };

    if let Some(id) = msg.get("id").and_then(Value::as_u64) {
        let waiter = {
            let mut map = pending.lock().unwrap_or_else(|e| e.into_inner());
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

fn fail_all_pending(pending: &PendingMap, reason: &str) {
    let waiters: Vec<_> = {
        let mut map = pending.lock().unwrap_or_else(|e| e.into_inner());
        map.drain().map(|(_, tx)| tx).collect()
    };
    for tx in waiters {
        let _ = tx.send(Err(anyhow!("{}", reason)));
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
}

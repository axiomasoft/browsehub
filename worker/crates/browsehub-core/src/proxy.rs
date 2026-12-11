use crate::env;
use crate::protocol::{HEADER_PROXY_ERROR, HEADER_UPSTREAM_STATUS};
use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rustls::RootCertStore;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName};
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, Semaphore, mpsc};
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

pub const MAX_PROXY_CONNS: usize = 128;
const MAX_HTTP_HEAD_BYTES: usize = 65_536;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, PartialEq, Eq)]
pub struct UpstreamProxyConfig {
    pub generation: String,
    pub route_ref: Option<String>,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub credential_version: Option<i64>,
    pub proxy_auth_header: Option<Zeroizing<String>>,
}

impl std::fmt::Debug for UpstreamProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamProxyConfig")
            .field("generation", &self.generation)
            .field("route_ref", &self.route_ref)
            .field("scheme", &self.scheme)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("credential_version", &self.credential_version)
            .field(
                "proxy_auth_header",
                &self.proxy_auth_header.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

impl UpstreamProxyConfig {
    pub fn build_basic_auth(username: &str, password: &str) -> Result<Zeroizing<String>> {
        ensure!(
            !username.contains(['\r', '\n', '\0', ':']) && !password.contains(['\r', '\n', '\0']),
            "proxy credentials contain forbidden control characters"
        );
        let raw = Zeroizing::new(format!("{username}:{password}"));
        let encoded = Zeroizing::new(STANDARD.encode(raw.as_bytes()));
        Ok(Zeroizing::new(format!("Basic {}", encoded.as_str())))
    }

    fn decode_basic_auth(&self) -> Option<(Zeroizing<String>, Zeroizing<String>)> {
        let header = self.proxy_auth_header.as_ref()?;
        let b64 = header.strip_prefix("Basic ")?;
        let bytes = Zeroizing::new(STANDARD.decode(b64).ok()?);
        let decoded = Zeroizing::new(String::from_utf8(bytes.to_vec()).ok()?);
        let (user, pass) = decoded.split_once(':')?;
        Some((
            Zeroizing::new(user.to_string()),
            Zeroizing::new(pass.to_string()),
        ))
    }
}

#[derive(Debug, Clone)]
pub struct AuthFailureEvent {
    pub profile: String,
    pub generation: String,
    pub detail: String,
}

#[derive(Clone)]
struct ActiveUpstream {
    config: UpstreamProxyConfig,
    cancel: CancellationToken,
}

struct ProfileProxyHandle {
    port: u16,
    slot: Arc<RwLock<Option<ActiveUpstream>>>,
    listener_cancel: CancellationToken,
}

pub struct ProxyManager {
    profiles: HashMap<String, ProfileProxyHandle>,
    auth_tx: mpsc::UnboundedSender<AuthFailureEvent>,
    tls_connector: TlsConnector,
}

fn build_tls_connector(custom_ca_pem: Option<&[u8]>) -> Result<TlsConnector> {
    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    let env_pem = if custom_ca_pem.is_none() {
        env::var("UPSTREAM_PROXY_CA_PEM").and_then(|p| std::fs::read(p.trim()).ok())
    } else {
        None
    };

    if let Some(pem_bytes) = custom_ca_pem.or(env_pem.as_deref()) {
        let mut added = 0usize;
        for cert in CertificateDer::pem_slice_iter(pem_bytes) {
            let der = cert.context("invalid PEM certificate in upstream proxy CA bundle")?;
            roots
                .add(der)
                .context("failed to add custom CA certificate to RootCertStore")?;
            added += 1;
        }
        ensure!(
            added > 0,
            "custom upstream proxy CA PEM contained no certificates"
        );
    }

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("configure rustls protocol versions")?
        .with_root_certificates(roots)
        .with_no_client_auth();

    Ok(TlsConnector::from(Arc::new(tls_cfg)))
}

impl ProxyManager {
    pub fn new(auth_tx: mpsc::UnboundedSender<AuthFailureEvent>) -> Self {
        let tls_connector = build_tls_connector(None)
            .expect("ring TLS connector with webpki-roots must initialize");
        Self {
            profiles: HashMap::new(),
            auth_tx,
            tls_connector,
        }
    }

    pub fn new_with_custom_ca(
        auth_tx: mpsc::UnboundedSender<AuthFailureEvent>,
        custom_ca_pem: &[u8],
    ) -> Result<Self> {
        let tls_connector = build_tls_connector(Some(custom_ca_pem))?;
        Ok(Self {
            profiles: HashMap::new(),
            auth_tx,
            tls_connector,
        })
    }

    pub async fn ensure_profile(&mut self, profile: &str) -> Result<u16> {
        if let Some(handle) = self.profiles.get(profile) {
            return Ok(handle.port);
        }
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .with_context(|| format!("bind loopback proxy for profile '{profile}'"))?;
        let addr: SocketAddr = listener.local_addr()?;
        let port = addr.port();
        let slot = Arc::new(RwLock::new(None));
        let listener_cancel = CancellationToken::new();
        let conn_sem = Arc::new(Semaphore::new(MAX_PROXY_CONNS));

        let task_slot = Arc::clone(&slot);
        let task_cancel = listener_cancel.clone();
        let profile_name = profile.to_string();
        let auth_tx = self.auth_tx.clone();
        let tls_connector = self.tls_connector.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = task_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((mut stream, _peer)) => {
                                let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                                    tokio::spawn(async move {
                                        let hdr = format!("{HEADER_PROXY_ERROR}: max_connections_exceeded\r\n");
                                        write_simple_response(
                                            &mut stream,
                                            "HTTP/1.1 503 Service Unavailable",
                                            &hdr,
                                        )
                                        .await;
                                    });
                                    continue;
                                };
                                let conn_slot = Arc::clone(&task_slot);
                                let conn_profile = profile_name.clone();
                                let conn_auth_tx = auth_tx.clone();
                                let conn_listener_cancel = task_cancel.clone();
                                let conn_tls = tls_connector.clone();
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    handle_client(
                                        stream,
                                        conn_slot,
                                        conn_profile,
                                        conn_auth_tx,
                                        conn_listener_cancel,
                                        conn_tls,
                                    )
                                    .await;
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

        self.profiles.insert(
            profile.to_string(),
            ProfileProxyHandle {
                port,
                slot,
                listener_cancel,
            },
        );
        Ok(port)
    }

    pub async fn set_active(
        &mut self,
        profile: &str,
        config: UpstreamProxyConfig,
        force_cut: bool,
    ) -> Result<u16> {
        let port = self.ensure_profile(profile).await?;
        let handle = self
            .profiles
            .get(profile)
            .context("profile proxy handle missing after ensure")?;

        let prev = {
            let mut guard = handle.slot.write().await;
            if let Some(existing) = guard.as_ref()
                && !force_cut
                && existing.config == config
            {
                return Ok(port);
            }
            let new_active = ActiveUpstream {
                config,
                cancel: CancellationToken::new(),
            };
            guard.replace(new_active)
        };

        if let Some(old) = prev {
            old.cancel.cancel();
        }

        Ok(port)
    }

    pub async fn block_profile(&mut self, profile: &str) {
        if let Some(handle) = self.profiles.get(profile) {
            let prev = {
                let mut guard = handle.slot.write().await;
                guard.take()
            };
            if let Some(old) = prev {
                old.cancel.cancel();
            }
        }
    }

    pub async fn revoke_all(&mut self) {
        let keys: Vec<String> = self.profiles.keys().cloned().collect();
        for profile in keys {
            self.block_profile(&profile).await;
        }
    }

    pub async fn shutdown(&mut self) {
        self.revoke_all().await;
        for (_, handle) in self.profiles.drain() {
            handle.listener_cancel.cancel();
        }
    }
}

/// Strictly validates HTTP `CONNECT` authority targets (`host:port` or `[ipv6]:port`).
/// Rejects empty hosts, port 0, control chars / CRLF, spaces, and URL path/userinfo characters.
pub fn validate_connect_target(target: &str) -> Result<(&str, u16)> {
    ensure!(!target.is_empty(), "empty CONNECT target");
    ensure!(
        !target
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7F || matches!(b, b'/' | b'?' | b'#' | b'@' | b'\\')),
        "CONNECT target contains forbidden characters"
    );

    let (host, port_str) = if let Some(rest) = target.strip_prefix('[') {
        let (ipv6, port_part) = rest
            .split_once("]:")
            .context("invalid bracketed IPv6 CONNECT target")?;
        ensure!(
            ipv6.parse::<Ipv6Addr>().is_ok(),
            "invalid IPv6 address in CONNECT target"
        );
        (ipv6, port_part)
    } else {
        let (h, p) = target
            .rsplit_once(':')
            .context("CONNECT target must be host:port")?;
        ensure!(
            !h.contains(':'),
            "unbracketed colons not allowed in CONNECT host"
        );
        ensure!(
            !h.is_empty() && h.len() <= 253 && !h.starts_with('.') && !h.ends_with('.'),
            "invalid hostname length or dot placement"
        );
        for label in h.split('.') {
            ensure!(
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                "invalid hostname label in CONNECT target"
            );
        }
        (h, p)
    };

    ensure!(
        !port_str.is_empty() && port_str.bytes().all(|b| b.is_ascii_digit()),
        "CONNECT port must be numeric"
    );
    let port: u16 = port_str.parse().context("CONNECT port out of range")?;
    ensure!(port > 0, "CONNECT port must not be 0");

    if host.is_empty() {
        bail!("CONNECT host must not be empty");
    }

    Ok((host, port))
}

async fn write_simple_response(stream: &mut TcpStream, status_line: &str, extra_headers: &str) {
    let msg = format!(
        "{status_line}\r\n{extra_headers}Proxy-Connection: close\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    );
    let _ = stream.write_all(msg.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn handle_client(
    mut client: TcpStream,
    slot: Arc<RwLock<Option<ActiveUpstream>>>,
    profile: String,
    auth_tx: mpsc::UnboundedSender<AuthFailureEvent>,
    listener_cancel: CancellationToken,
    tls_connector: TlsConnector,
) {
    let _ = client.set_nodelay(true);
    let active = {
        let guard = slot.read().await;
        guard.clone()
    };
    let Some(active) = active else {
        // Closing a socket with unread request bytes can reset TCP and drop the 503 response.
        tokio::select! {
            _ = listener_cancel.cancelled() => {}
            request = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_http_head(&mut client)) => {
                if matches!(request, Ok(Ok(Some(_)))) {
                    write_simple_response(&mut client, "HTTP/1.1 503 Service Unavailable", "").await;
                }
            }
        }
        return;
    };

    let cancel = active.cancel;
    let config = active.config;

    let head_result = tokio::select! {
        _ = listener_cancel.cancelled() => return,
        _ = cancel.cancelled() => return,
        res = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_http_head(&mut client)) => res,
    };

    let Ok(Ok(Some((req_head, req_trailing)))) = head_result else {
        write_simple_response(&mut client, "HTTP/1.1 400 Bad Request", "").await;
        return;
    };

    let Some((method, target)) = parse_request_line(&req_head) else {
        write_simple_response(&mut client, "HTTP/1.1 400 Bad Request", "").await;
        return;
    };
    let is_connect = method.eq_ignore_ascii_case("CONNECT");
    if is_connect && validate_connect_target(target).is_err() {
        write_simple_response(&mut client, "HTTP/1.1 400 Bad Request", "").await;
        return;
    }

    let scheme_lower = config.scheme.to_ascii_lowercase();
    if !matches!(
        scheme_lower.as_str(),
        "http" | "https" | "socks5" | "socks5h"
    ) {
        write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", "").await;
        return;
    }

    let upstream_addr = (config.host.as_str(), config.port);
    let connect_res = tokio::select! {
        _ = listener_cancel.cancelled() => return,
        _ = cancel.cancelled() => return,
        res = tokio::time::timeout(HANDSHAKE_TIMEOUT, TcpStream::connect(upstream_addr)) => res,
    };

    let Ok(Ok(mut tcp_upstream)) = connect_res else {
        write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", "").await;
        return;
    };
    let _ = tcp_upstream.set_nodelay(true);

    if scheme_lower == "socks5" || scheme_lower == "socks5h" {
        forward_via_socks5(
            &mut client,
            &mut tcp_upstream,
            is_connect,
            target,
            &req_head,
            &req_trailing,
            &config,
            &profile,
            &auth_tx,
            &listener_cancel,
            &cancel,
        )
        .await;
    } else if scheme_lower == "https" {
        let Ok(server_name) = ServerName::try_from(config.host.clone()) else {
            write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", "").await;
            return;
        };
        let tls_res = tokio::select! {
            _ = listener_cancel.cancelled() => return,
            _ = cancel.cancelled() => return,
            res = tokio::time::timeout(HANDSHAKE_TIMEOUT, tls_connector.connect(server_name, tcp_upstream)) => res,
        };
        let Ok(Ok(mut tls_upstream)) = tls_res else {
            write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", "").await;
            return;
        };
        forward_via_upstream(
            &mut client,
            &mut tls_upstream,
            is_connect,
            target,
            &req_head,
            &req_trailing,
            &config,
            &profile,
            &auth_tx,
            &listener_cancel,
            &cancel,
        )
        .await;
    } else {
        forward_via_upstream(
            &mut client,
            &mut tcp_upstream,
            is_connect,
            target,
            &req_head,
            &req_trailing,
            &config,
            &profile,
            &auth_tx,
            &listener_cancel,
            &cancel,
        )
        .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn forward_via_upstream<S>(
    client: &mut TcpStream,
    upstream: &mut S,
    is_connect: bool,
    target: &str,
    req_head: &[u8],
    req_trailing: &[u8],
    config: &UpstreamProxyConfig,
    profile: &str,
    auth_tx: &mpsc::UnboundedSender<AuthFailureEvent>,
    listener_cancel: &CancellationToken,
    cancel: &CancellationToken,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if is_connect {
        let mut connect_req = format!(
            "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Connection: Keep-Alive\r\n"
        );
        if let Some(auth) = &config.proxy_auth_header {
            connect_req.push_str("Proxy-Authorization: ");
            connect_req.push_str(auth.as_str());
            connect_req.push_str("\r\n");
        }
        connect_req.push_str("\r\n");

        let send_res = tokio::select! {
            _ = listener_cancel.cancelled() => return,
            _ = cancel.cancelled() => return,
            res = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
                upstream.write_all(connect_req.as_bytes()).await?;
                upstream.flush().await
            }) => res,
        };
        if !matches!(send_res, Ok(Ok(()))) {
            write_simple_response(client, "HTTP/1.1 502 Bad Gateway", "").await;
            return;
        }

        let resp_res = tokio::select! {
            _ = listener_cancel.cancelled() => return,
            _ = cancel.cancelled() => return,
            res = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_http_head(upstream)) => res,
        };
        let Ok(Ok(Some((up_head, up_trailing)))) = resp_res else {
            write_simple_response(client, "HTTP/1.1 502 Bad Gateway", "").await;
            return;
        };

        let Some(status) = parse_response_status(&up_head) else {
            write_simple_response(client, "HTTP/1.1 502 Bad Gateway", "").await;
            return;
        };

        if status == 407 {
            let _ = auth_tx.send(AuthFailureEvent {
                profile: profile.to_string(),
                generation: config.generation.clone(),
                detail: "HTTP 407 upstream proxy authentication rejected".to_string(),
            });
            let extra = format!("{HEADER_PROXY_ERROR}: proxy_auth_failed\r\n");
            write_simple_response(client, "HTTP/1.1 502 Bad Gateway", &extra).await;
            return;
        }

        if !(200..300).contains(&status) {
            let reason_hint: String = String::from_utf8_lossy(&up_trailing)
                .chars()
                .filter(|c| !c.is_control())
                .take(120)
                .collect::<String>()
                .trim()
                .to_string();
            tracing::warn!(
                profile,
                upstream_host = %config.host,
                upstream_port = config.port,
                target,
                status,
                reason = %reason_hint,
                "upstream proxy rejected CONNECT"
            );
            let err_code = if status == 403 {
                "upstream_blocked_403"
            } else {
                "upstream_connect_rejected"
            };
            let extra = format!(
                "{HEADER_PROXY_ERROR}: {err_code}\r\n{HEADER_UPSTREAM_STATUS}: {status}\r\n"
            );
            write_simple_response(client, "HTTP/1.1 502 Bad Gateway", &extra).await;
            return;
        }

        if client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .is_err()
        {
            return;
        }
        if !req_trailing.is_empty()
            && (upstream.write_all(req_trailing).await.is_err() || upstream.flush().await.is_err())
        {
            return;
        }
        if !up_trailing.is_empty() && client.write_all(&up_trailing).await.is_err() {
            return;
        }

        tokio::select! {
            _ = listener_cancel.cancelled() => {}
            _ = cancel.cancelled() => {}
            _ = tokio::io::copy_bidirectional(client, upstream) => {}
        }
        return;
    }

    // Plain HTTP request forwarding
    let rebuilt = rebuild_plain_http_request(req_head, config.proxy_auth_header.as_ref());
    let send_res = tokio::select! {
        _ = listener_cancel.cancelled() => return,
        _ = cancel.cancelled() => return,
        res = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            upstream.write_all(&rebuilt).await?;
            if !req_trailing.is_empty() {
                upstream.write_all(req_trailing).await?;
            }
            upstream.flush().await
        }) => res,
    };
    if !matches!(send_res, Ok(Ok(()))) {
        write_simple_response(client, "HTTP/1.1 502 Bad Gateway", "").await;
        return;
    }

    let resp_res = tokio::select! {
        _ = listener_cancel.cancelled() => return,
        _ = cancel.cancelled() => return,
        res = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_http_head(upstream)) => res,
    };
    let Ok(Ok(Some((up_head, up_trailing)))) = resp_res else {
        write_simple_response(client, "HTTP/1.1 502 Bad Gateway", "").await;
        return;
    };

    if parse_response_status(&up_head) == Some(407) {
        let _ = auth_tx.send(AuthFailureEvent {
            profile: profile.to_string(),
            generation: config.generation.clone(),
            detail: "HTTP 407 upstream proxy authentication rejected".to_string(),
        });
        let extra = format!("{HEADER_PROXY_ERROR}: proxy_auth_failed\r\n");
        write_simple_response(client, "HTTP/1.1 502 Bad Gateway", &extra).await;
        return;
    }

    if client.write_all(&up_head).await.is_err() {
        return;
    }
    if !up_trailing.is_empty() && client.write_all(&up_trailing).await.is_err() {
        return;
    }

    tokio::select! {
        _ = listener_cancel.cancelled() => {}
        _ = cancel.cancelled() => {}
        _ = tokio::io::copy_bidirectional(client, upstream) => {}
    }
}

enum Socks5HandshakeError {
    AuthRejected,
    Rejected(u8),
    Failed,
}

#[allow(clippy::too_many_arguments)]
async fn forward_via_socks5<S>(
    client: &mut TcpStream,
    upstream: &mut S,
    is_connect: bool,
    target: &str,
    req_head: &[u8],
    req_trailing: &[u8],
    config: &UpstreamProxyConfig,
    profile: &str,
    auth_tx: &mpsc::UnboundedSender<AuthFailureEvent>,
    listener_cancel: &CancellationToken,
    cancel: &CancellationToken,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (dest_host, dest_port, origin_head) = if is_connect {
        let Some((host, port)) = parse_host_port(target) else {
            write_simple_response(client, "HTTP/1.1 400 Bad Request", "").await;
            return;
        };
        (host, port, None)
    } else {
        let Some((host, port, rebuilt)) = parse_http_target_and_origin_request(target, req_head)
        else {
            write_simple_response(client, "HTTP/1.1 400 Bad Request", "").await;
            return;
        };
        (host, port, Some(rebuilt))
    };

    let auth = config.decode_basic_auth();
    let hs_res = tokio::select! {
        _ = listener_cancel.cancelled() => return,
        _ = cancel.cancelled() => return,
        res = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            socks5_handshake(upstream, &dest_host, dest_port, auth.as_ref()),
        ) => res,
    };

    match hs_res {
        Ok(Ok(())) => {}
        Ok(Err(Socks5HandshakeError::AuthRejected)) => {
            let _ = auth_tx.send(AuthFailureEvent {
                profile: profile.to_string(),
                generation: config.generation.clone(),
                detail: "SOCKS5 upstream proxy authentication rejected".to_string(),
            });
            let extra = format!("{HEADER_PROXY_ERROR}: proxy_auth_failed\r\n");
            write_simple_response(client, "HTTP/1.1 502 Bad Gateway", &extra).await;
            return;
        }
        Ok(Err(Socks5HandshakeError::Rejected(code))) => {
            tracing::warn!(
                profile,
                upstream_host = %config.host,
                upstream_port = config.port,
                dest_host,
                dest_port,
                reply_code = code,
                "upstream socks5 proxy rejected CONNECT"
            );
            let extra = format!("{HEADER_PROXY_ERROR}: socks5_reply_0x{code:02x}\r\n");
            write_simple_response(client, "HTTP/1.1 502 Bad Gateway", &extra).await;
            return;
        }
        _ => {
            write_simple_response(client, "HTTP/1.1 502 Bad Gateway", "").await;
            return;
        }
    }

    if is_connect {
        if client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .is_err()
        {
            return;
        }
        if !req_trailing.is_empty()
            && (upstream.write_all(req_trailing).await.is_err() || upstream.flush().await.is_err())
        {
            return;
        }
    } else if let Some(rebuilt) = origin_head {
        if upstream.write_all(&rebuilt).await.is_err() {
            write_simple_response(client, "HTTP/1.1 502 Bad Gateway", "").await;
            return;
        }
        if !req_trailing.is_empty() && upstream.write_all(req_trailing).await.is_err() {
            return;
        }
        if upstream.flush().await.is_err() {
            return;
        }
    }

    tokio::select! {
        _ = listener_cancel.cancelled() => {}
        _ = cancel.cancelled() => {}
        _ = tokio::io::copy_bidirectional(client, upstream) => {}
    }
}

async fn socks5_handshake<S: AsyncRead + AsyncWrite + Unpin>(
    upstream: &mut S,
    dest_host: &str,
    dest_port: u16,
    auth: Option<&(Zeroizing<String>, Zeroizing<String>)>,
) -> std::result::Result<(), Socks5HandshakeError> {
    let greeting: &[u8] = if auth.is_some() {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    upstream
        .write_all(greeting)
        .await
        .map_err(|_| Socks5HandshakeError::Failed)?;
    upstream
        .flush()
        .await
        .map_err(|_| Socks5HandshakeError::Failed)?;

    let mut method_resp = [0u8; 2];
    upstream
        .read_exact(&mut method_resp)
        .await
        .map_err(|_| Socks5HandshakeError::Failed)?;
    if method_resp[0] != 0x05 {
        return Err(Socks5HandshakeError::Failed);
    }

    match method_resp[1] {
        0x00 => {}
        0x02 => {
            let Some((user, pass)) = auth else {
                return Err(Socks5HandshakeError::AuthRejected);
            };
            let u_bytes = user.as_bytes();
            let p_bytes = pass.as_bytes();
            if u_bytes.len() > 255 || p_bytes.len() > 255 {
                return Err(Socks5HandshakeError::AuthRejected);
            }
            let mut auth_req =
                Zeroizing::new(Vec::with_capacity(3 + u_bytes.len() + p_bytes.len()));
            auth_req.push(0x01);
            auth_req.push(u_bytes.len() as u8);
            auth_req.extend_from_slice(u_bytes);
            auth_req.push(p_bytes.len() as u8);
            auth_req.extend_from_slice(p_bytes);
            upstream
                .write_all(&auth_req)
                .await
                .map_err(|_| Socks5HandshakeError::Failed)?;
            upstream
                .flush()
                .await
                .map_err(|_| Socks5HandshakeError::Failed)?;

            let mut auth_resp = [0u8; 2];
            upstream
                .read_exact(&mut auth_resp)
                .await
                .map_err(|_| Socks5HandshakeError::Failed)?;
            if auth_resp[1] != 0x00 {
                return Err(Socks5HandshakeError::AuthRejected);
            }
        }
        0xFF => return Err(Socks5HandshakeError::AuthRejected),
        _ => return Err(Socks5HandshakeError::Failed),
    }

    // Remote DNS via ATYP=0x03 for hostnames so DNS never leaks locally.
    let mut req = Vec::with_capacity(7 + dest_host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(ip4) = dest_host.parse::<Ipv4Addr>() {
        req.push(0x01);
        req.extend_from_slice(&ip4.octets());
    } else if let Ok(ip6) = dest_host.parse::<Ipv6Addr>() {
        req.push(0x04);
        req.extend_from_slice(&ip6.octets());
    } else {
        let host_bytes = dest_host.as_bytes();
        if host_bytes.is_empty() || host_bytes.len() > 255 {
            return Err(Socks5HandshakeError::Failed);
        }
        req.push(0x03);
        req.push(host_bytes.len() as u8);
        req.extend_from_slice(host_bytes);
    }
    req.extend_from_slice(&dest_port.to_be_bytes());
    upstream
        .write_all(&req)
        .await
        .map_err(|_| Socks5HandshakeError::Failed)?;
    upstream
        .flush()
        .await
        .map_err(|_| Socks5HandshakeError::Failed)?;

    let mut head = [0u8; 4];
    upstream
        .read_exact(&mut head)
        .await
        .map_err(|_| Socks5HandshakeError::Failed)?;
    if head[0] != 0x05 {
        return Err(Socks5HandshakeError::Failed);
    }
    if head[1] != 0x00 {
        return Err(Socks5HandshakeError::Rejected(head[1]));
    }

    match head[3] {
        0x01 => {
            let mut rest = [0u8; 6];
            upstream
                .read_exact(&mut rest)
                .await
                .map_err(|_| Socks5HandshakeError::Failed)?;
        }
        0x04 => {
            let mut rest = [0u8; 18];
            upstream
                .read_exact(&mut rest)
                .await
                .map_err(|_| Socks5HandshakeError::Failed)?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            upstream
                .read_exact(&mut len)
                .await
                .map_err(|_| Socks5HandshakeError::Failed)?;
            let mut rest = vec![0u8; len[0] as usize + 2];
            upstream
                .read_exact(&mut rest)
                .await
                .map_err(|_| Socks5HandshakeError::Failed)?;
        }
        _ => return Err(Socks5HandshakeError::Failed),
    }

    Ok(())
}

fn parse_host_port(target: &str) -> Option<(String, u16)> {
    let trimmed = target.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (host, port_part) = rest.split_once("]:")?;
        let port: u16 = port_part.parse().ok()?;
        if host.is_empty() || port == 0 {
            return None;
        }
        return Some((host.to_string(), port));
    }
    let (host, port_part) = trimmed.rsplit_once(':')?;
    let port: u16 = port_part.parse().ok()?;
    if host.is_empty() || port == 0 {
        return None;
    }
    Some((host.to_string(), port))
}

fn parse_http_target_and_origin_request(
    target: &str,
    req_head: &[u8],
) -> Option<(String, u16, Vec<u8>)> {
    let url = reqwest::Url::parse(target).ok()?;
    if url.scheme() != "http" {
        return None;
    }
    let host = url.host_str()?.to_string();
    let port = url.port_or_known_default().unwrap_or(80);
    let mut origin_target = url.path().to_string();
    if origin_target.is_empty() {
        origin_target.push('/');
    }
    if let Some(q) = url.query() {
        origin_target.push('?');
        origin_target.push_str(q);
    }

    let text = String::from_utf8_lossy(req_head);
    let mut lines = text.split("\r\n");
    let first_line = lines.next()?;
    let mut parts = first_line.split_whitespace();
    let method = parts.next()?;
    let _old_target = parts.next()?;
    let version = parts.next()?;

    let mut out = format!("{method} {origin_target} {version}\r\n");
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, _)) = line.split_once(':')
            && (name.eq_ignore_ascii_case("proxy-connection")
                || name.eq_ignore_ascii_case("proxy-authorization"))
        {
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    Some((host, port, out.into_bytes()))
}

async fn read_http_head<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(pos) = find_double_crlf(&buf) {
            let head_end = pos + 4;
            let trailing = buf.split_off(head_end);
            return Ok(Some((buf, trailing)));
        }
        if buf.len() >= MAX_HTTP_HEAD_BYTES {
            return Ok(None);
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(None);
        }
        let take = n.min(MAX_HTTP_HEAD_BYTES - buf.len());
        buf.extend_from_slice(&tmp[..take]);
    }
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_request_line(head: &[u8]) -> Option<(&str, &str)> {
    let s = std::str::from_utf8(head).ok()?;
    let line = s.split("\r\n").next()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    let version = parts.next()?;
    if parts.next().is_some()
        || !version.starts_with("HTTP/")
        || target.contains(['\r', '\n', '\0'])
    {
        return None;
    }
    Some((method, target))
}

fn parse_response_status(head: &[u8]) -> Option<u16> {
    let s = std::str::from_utf8(head).ok()?;
    let line = s.split("\r\n").next()?;
    let mut parts = line.split_whitespace();
    let version = parts.next()?;
    if !version.starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse::<u16>().ok()
}

fn rebuild_plain_http_request(head: &[u8], auth: Option<&Zeroizing<String>>) -> Vec<u8> {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut out = String::with_capacity(head.len() + 128);
    out.push_str(request_line);
    out.push_str("\r\n");
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, _)) = line.split_once(':') {
            let trimmed = name.trim();
            if trimmed.eq_ignore_ascii_case("proxy-authorization")
                || trimmed.eq_ignore_ascii_case("proxy-connection")
                || trimmed.eq_ignore_ascii_case("connection")
            {
                continue;
            }
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    if let Some(auth_val) = auth {
        out.push_str("Proxy-Authorization: ");
        out.push_str(auth_val.as_str());
        out.push_str("\r\n");
    }
    out.push_str("Proxy-Connection: close\r\nConnection: close\r\n\r\n");
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls_pki_types::PrivateKeyDer;
    use std::time::Instant;
    use tokio_rustls::TlsAcceptor;

    async fn spawn_mock_upstream(
        expected_auth: &'static str,
        reject_with_407: bool,
        echo_addr: SocketAddr,
    ) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut conn, _)) = listener.accept().await {
                tokio::spawn(async move {
                    serve_mock_upstream_stream(
                        &mut conn,
                        expected_auth,
                        reject_with_407,
                        echo_addr,
                    )
                    .await;
                });
            }
        });
        addr
    }

    async fn serve_mock_upstream_stream<S: AsyncRead + AsyncWrite + Unpin>(
        conn: &mut S,
        expected_auth: &str,
        reject_with_407: bool,
        echo_addr: SocketAddr,
    ) {
        let Ok(Ok(Some((head, trailing)))) =
            tokio::time::timeout(Duration::from_secs(5), read_http_head(conn)).await
        else {
            return;
        };
        let head_str = String::from_utf8_lossy(&head);
        let has_valid_auth = head_str.lines().any(|line| {
            line.to_ascii_lowercase()
                .starts_with("proxy-authorization:")
                && line.contains(expected_auth)
        });
        if reject_with_407 || !has_valid_auth {
            let _ = conn
                .write_all(
                    b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"test\"\r\nContent-Length: 0\r\n\r\n",
                )
                .await;
            let _ = conn.flush().await;
            return;
        }
        if head_str.starts_with("CONNECT ") {
            let Ok(mut target) = TcpStream::connect(echo_addr).await else {
                return;
            };
            let _ = conn
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await;
            let _ = conn.flush().await;
            if !trailing.is_empty() {
                let _ = target.write_all(&trailing).await;
            }
            let _ = tokio::io::copy_bidirectional(conn, &mut target).await;
        } else {
            let body = b"plain-http-ok";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = conn.write_all(resp.as_bytes()).await;
            let _ = conn.write_all(body).await;
            let _ = conn.flush().await;
        }
    }

    async fn spawn_echo_server() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut conn, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = conn.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        if conn.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        addr
    }

    #[test]
    fn validates_connect_host_port_strictly() {
        assert_eq!(
            validate_connect_target("portal.example.test:443").unwrap(),
            ("portal.example.test", 443)
        );
        assert_eq!(
            validate_connect_target("127.0.0.1:8443").unwrap(),
            ("127.0.0.1", 8443)
        );
        assert_eq!(validate_connect_target("[::1]:443").unwrap(), ("::1", 443));

        for bad in [
            "",
            ":443",
            "portal.example.test",
            "portal.example.test:0",
            "portal.example.test:70000",
            "portal.example.test:-1",
            "portal.example.test:443/path",
            "user@portal.example.test:443",
            "portal.example.test:443\r\nEvil: 1",
            "bad host:443",
            ".leading.dot:443",
            "trailing.dot.:443",
            "double..dot:443",
            "-bad.label:443",
            "[not-ipv6]:443",
            "::1:443",
        ] {
            assert!(
                validate_connect_target(bad).is_err(),
                "expected invalid CONNECT target to fail: {bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn transparent_connect_tunnel_injects_auth_and_cuts_fast_on_revoke() {
        let echo_addr = spawn_echo_server().await;
        let expected_auth = "Basic dXNlcjE6c2VjcmV0";
        let upstream_addr = spawn_mock_upstream(expected_auth, false, echo_addr).await;

        let (auth_tx, _auth_rx) = mpsc::unbounded_channel();
        let mut manager = ProxyManager::new(auth_tx);
        let auth_hdr = UpstreamProxyConfig::build_basic_auth("user1", "secret").unwrap();
        let port = manager
            .set_active(
                "alpha",
                UpstreamProxyConfig {
                    generation: "b1:r1:e1:c1".to_string(),
                    route_ref: Some("r1".to_string()),
                    scheme: "http".to_string(),
                    host: "127.0.0.1".to_string(),
                    port: upstream_addr.port(),
                    credential_version: Some(1),
                    proxy_auth_header: Some(auth_hdr),
                },
                false,
            )
            .await
            .unwrap();

        let mut bad_client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        bad_client
            .write_all(b"CONNECT evil.host:0 HTTP/1.1\r\nHost: evil.host:0\r\n\r\n")
            .await
            .unwrap();
        let (bad_head, _) = read_http_head(&mut bad_client).await.unwrap().unwrap();
        assert_eq!(parse_response_status(&bad_head), Some(400));

        let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = format!(
            "CONNECT 127.0.0.1:{} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
            echo_addr.port(),
            echo_addr.port()
        );
        client.write_all(req.as_bytes()).await.unwrap();
        let (head, trailing) = read_http_head(&mut client).await.unwrap().unwrap();
        assert!(trailing.is_empty());
        assert_eq!(parse_response_status(&head), Some(200));

        client.write_all(b"HELLO_TUNNEL").await.unwrap();
        let mut reply = [0u8; 12];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"HELLO_TUNNEL");

        let started = Instant::now();
        manager.block_profile("alpha").await;
        let mut eof_buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(1), client.read(&mut eof_buf))
            .await
            .expect("tunnel should close immediately after block_profile")
            .unwrap();
        assert_eq!(n, 0);
        assert!(started.elapsed() < Duration::from_millis(100));

        let mut blocked_client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        blocked_client.write_all(req.as_bytes()).await.unwrap();
        let (blocked_head, _) = read_http_head(&mut blocked_client).await.unwrap().unwrap();
        assert_eq!(parse_response_status(&blocked_head), Some(503));

        manager.shutdown().await;
    }

    #[tokio::test]
    async fn intercepts_upstream_407_and_forwards_plain_http() {
        let echo_addr = spawn_echo_server().await;
        let auth_hdr = UpstreamProxyConfig::build_basic_auth("user1", "secret").unwrap();
        let ok_upstream = spawn_mock_upstream("Basic dXNlcjE6c2VjcmV0", false, echo_addr).await;

        let (auth_tx, mut auth_rx) = mpsc::unbounded_channel();
        let mut manager = ProxyManager::new(auth_tx);
        let port = manager
            .set_active(
                "beta",
                UpstreamProxyConfig {
                    generation: "b1:r1:e1:c1".to_string(),
                    route_ref: None,
                    scheme: "http".to_string(),
                    host: "127.0.0.1".to_string(),
                    port: ok_upstream.port(),
                    credential_version: Some(1),
                    proxy_auth_header: Some(auth_hdr.clone()),
                },
                false,
            )
            .await
            .unwrap();

        let mut plain = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        plain
            .write_all(b"GET http://example.test/ping HTTP/1.1\r\nHost: example.test\r\n\r\n")
            .await
            .unwrap();
        let mut resp = Vec::new();
        plain.read_to_end(&mut resp).await.unwrap();
        assert!(String::from_utf8_lossy(&resp).ends_with("plain-http-ok"));

        let rejecting_upstream =
            spawn_mock_upstream("Basic dXNlcjE6c2VjcmV0", true, echo_addr).await;
        manager
            .set_active(
                "beta",
                UpstreamProxyConfig {
                    generation: "b2:r1:e1:c1".to_string(),
                    route_ref: None,
                    scheme: "http".to_string(),
                    host: "127.0.0.1".to_string(),
                    port: rejecting_upstream.port(),
                    credential_version: Some(1),
                    proxy_auth_header: Some(auth_hdr),
                },
                true,
            )
            .await
            .unwrap();

        let mut c407 = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c407.write_all(b"CONNECT example.test:443 HTTP/1.1\r\nHost: example.test:443\r\n\r\n")
            .await
            .unwrap();
        let (head407, _) = read_http_head(&mut c407).await.unwrap().unwrap();
        assert_eq!(parse_response_status(&head407), Some(502));
        assert!(
            String::from_utf8_lossy(&head407)
                .contains("X-BrowseHub-Proxy-Error: proxy_auth_failed")
        );

        let evt = auth_rx.try_recv().unwrap();
        assert_eq!(evt.profile, "beta");
        assert_eq!(evt.generation, "b2:r1:e1:c1");

        manager.shutdown().await;
    }

    #[tokio::test]
    async fn tunnels_through_https_upstream_proxy_over_tokio_rustls() {
        let dir = tempfile::tempdir().unwrap();
        let ca_key = dir.path().join("ca.key");
        let ca_crt = dir.path().join("ca.crt");
        let leaf_key = dir.path().join("leaf.key");
        let leaf_csr = dir.path().join("leaf.csr");
        let leaf_crt = dir.path().join("leaf.crt");
        let ext_file = dir.path().join("leaf.ext");
        std::fs::write(
            &ext_file,
            "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectAltName=IP:127.0.0.1,DNS:localhost\n",
        )
        .unwrap();

        let ca_out = std::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=BrowseHub Test Root CA",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
                "-addext",
                "keyUsage=critical,keyCertSign,cRLSign",
                "-keyout",
            ])
            .arg(&ca_key)
            .arg("-out")
            .arg(&ca_crt)
            .output()
            .expect("openssl required for https upstream proxy test");
        assert!(
            ca_out.status.success(),
            "openssl ca failed: {}",
            String::from_utf8_lossy(&ca_out.stderr)
        );

        let csr_out = std::process::Command::new("openssl")
            .args([
                "req",
                "-new",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-subj",
                "/CN=127.0.0.1",
                "-keyout",
            ])
            .arg(&leaf_key)
            .arg("-out")
            .arg(&leaf_csr)
            .output()
            .unwrap();
        assert!(
            csr_out.status.success(),
            "openssl csr failed: {}",
            String::from_utf8_lossy(&csr_out.stderr)
        );

        let sign_out = std::process::Command::new("openssl")
            .args(["x509", "-req", "-days", "1", "-CAcreateserial", "-in"])
            .arg(&leaf_csr)
            .arg("-CA")
            .arg(&ca_crt)
            .arg("-CAkey")
            .arg(&ca_key)
            .arg("-extfile")
            .arg(&ext_file)
            .arg("-out")
            .arg(&leaf_crt)
            .output()
            .unwrap();
        assert!(
            sign_out.status.success(),
            "openssl sign failed: {}",
            String::from_utf8_lossy(&sign_out.stderr)
        );

        let ca_pem = std::fs::read(&ca_crt).unwrap();
        let cert_pem = std::fs::read(&leaf_crt).unwrap();
        let key_pem = std::fs::read(&leaf_key).unwrap();
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&cert_pem)
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        let key = PrivateKeyDer::from_pem_slice(&key_pem).unwrap();

        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_cfg));

        let echo_addr = spawn_echo_server().await;
        let tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls_addr = tls_listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = tls_listener.accept().await {
                let acc = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(mut tls_stream) = acc.accept(tcp).await {
                        serve_mock_upstream_stream(
                            &mut tls_stream,
                            "Basic dXNlcjE6c2VjcmV0",
                            false,
                            echo_addr,
                        )
                        .await;
                    }
                });
            }
        });

        let (auth_tx, _auth_rx) = mpsc::unbounded_channel();
        let mut manager = ProxyManager::new_with_custom_ca(auth_tx, &ca_pem).unwrap();
        let auth_hdr = UpstreamProxyConfig::build_basic_auth("user1", "secret").unwrap();
        let local_port = manager
            .set_active(
                "tls-prof",
                UpstreamProxyConfig {
                    generation: "b1:r1:e1:c1".to_string(),
                    route_ref: Some("r-tls".to_string()),
                    scheme: "https".to_string(),
                    host: "127.0.0.1".to_string(),
                    port: tls_addr.port(),
                    credential_version: Some(1),
                    proxy_auth_header: Some(auth_hdr),
                },
                false,
            )
            .await
            .unwrap();

        let mut client = TcpStream::connect(("127.0.0.1", local_port)).await.unwrap();
        let req = format!(
            "CONNECT 127.0.0.1:{} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
            echo_addr.port(),
            echo_addr.port()
        );
        client.write_all(req.as_bytes()).await.unwrap();
        let (head, _) = read_http_head(&mut client).await.unwrap().unwrap();
        assert_eq!(parse_response_status(&head), Some(200));
        client.write_all(b"HTTPS_PROXY_OK").await.unwrap();
        let mut reply = [0u8; 14];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"HTTPS_PROXY_OK");

        let mut plain = TcpStream::connect(("127.0.0.1", local_port)).await.unwrap();
        plain
            .write_all(b"GET http://example.test/tls HTTP/1.1\r\nHost: example.test\r\n\r\n")
            .await
            .unwrap();
        let mut resp = Vec::new();
        plain.read_to_end(&mut resp).await.unwrap();
        assert!(String::from_utf8_lossy(&resp).ends_with("plain-http-ok"));

        manager.shutdown().await;
    }

    #[tokio::test]
    async fn enforces_max_proxy_conns_semaphore_cap() {
        let echo_addr = spawn_echo_server().await;
        let auth_hdr = UpstreamProxyConfig::build_basic_auth("user1", "secret").unwrap();
        let upstream = spawn_mock_upstream("Basic dXNlcjE6c2VjcmV0", false, echo_addr).await;

        let (auth_tx, _auth_rx) = mpsc::unbounded_channel();
        let mut manager = ProxyManager::new(auth_tx);
        let local_port = manager
            .set_active(
                "cap-prof",
                UpstreamProxyConfig {
                    generation: "b1:r1:e1:c1".to_string(),
                    route_ref: None,
                    scheme: "http".to_string(),
                    host: "127.0.0.1".to_string(),
                    port: upstream.port(),
                    credential_version: Some(1),
                    proxy_auth_header: Some(auth_hdr),
                },
                false,
            )
            .await
            .unwrap();

        let mut held = Vec::with_capacity(MAX_PROXY_CONNS);
        for _ in 0..MAX_PROXY_CONNS {
            held.push(TcpStream::connect(("127.0.0.1", local_port)).await.unwrap());
        }
        tokio::time::sleep(Duration::from_millis(80)).await;

        let mut extra = TcpStream::connect(("127.0.0.1", local_port)).await.unwrap();
        let mut resp = String::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), extra.read_to_string(&mut resp))
            .await
            .unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 503"),
            "expected 503 when semaphore exhausted, got: {resp}"
        );
        assert!(resp.contains("max_connections_exceeded"));

        drop(held);
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn tunnels_connect_through_authenticated_socks5_upstream() {
        let socks_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socks_port = socks_listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (mut sock, _) = socks_listener.accept().await.unwrap();
            let mut greet = [0u8; 4];
            sock.read_exact(&mut greet).await.unwrap();
            assert_eq!(greet, [0x05, 0x02, 0x00, 0x02]);
            sock.write_all(&[0x05, 0x02]).await.unwrap();

            let mut auth_head = [0u8; 2];
            sock.read_exact(&mut auth_head).await.unwrap();
            assert_eq!(auth_head[0], 0x01);
            let mut u = vec![0u8; auth_head[1] as usize];
            sock.read_exact(&mut u).await.unwrap();
            let mut plen = [0u8; 1];
            sock.read_exact(&mut plen).await.unwrap();
            let mut p = vec![0u8; plen[0] as usize];
            sock.read_exact(&mut p).await.unwrap();
            assert_eq!(String::from_utf8(u).unwrap(), "socks_user");
            assert_eq!(String::from_utf8(p).unwrap(), "socks_pass");
            sock.write_all(&[0x01, 0x00]).await.unwrap();

            let mut cmd = [0u8; 5];
            sock.read_exact(&mut cmd).await.unwrap();
            assert_eq!(&cmd[..4], &[0x05, 0x01, 0x00, 0x03]);
            let mut domain = vec![0u8; cmd[4] as usize];
            sock.read_exact(&mut domain).await.unwrap();
            assert_eq!(String::from_utf8(domain).unwrap(), "portal.example.test");
            let mut dport = [0u8; 2];
            sock.read_exact(&mut dport).await.unwrap();
            assert_eq!(u16::from_be_bytes(dport), 443);

            sock.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                .await
                .unwrap();

            let mut payload = [0u8; 4];
            sock.read_exact(&mut payload).await.unwrap();
            assert_eq!(&payload, b"PING");
            sock.write_all(b"PONG").await.unwrap();
        });

        let (auth_tx, _auth_rx) = mpsc::unbounded_channel();
        let mut manager = ProxyManager::new(auth_tx);
        let auth_hdr = UpstreamProxyConfig::build_basic_auth("socks_user", "socks_pass").unwrap();
        let local_port = manager
            .set_active(
                "socks-prof",
                UpstreamProxyConfig {
                    generation: "b1:r1:e1:c1".to_string(),
                    route_ref: None,
                    scheme: "socks5".to_string(),
                    host: "127.0.0.1".to_string(),
                    port: socks_port,
                    credential_version: Some(1),
                    proxy_auth_header: Some(auth_hdr),
                },
                false,
            )
            .await
            .unwrap();

        let mut client = TcpStream::connect(("127.0.0.1", local_port)).await.unwrap();
        client
            .write_all(
                b"CONNECT portal.example.test:443 HTTP/1.1\r\nHost: portal.example.test:443\r\n\r\n",
            )
            .await
            .unwrap();
        let (head, _) = read_http_head(&mut client).await.unwrap().unwrap();
        assert_eq!(parse_response_status(&head), Some(200));

        client.write_all(b"PING").await.unwrap();
        let mut pong = [0u8; 4];
        client.read_exact(&mut pong).await.unwrap();
        assert_eq!(&pong, b"PONG");

        server.await.unwrap();
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn reports_upstream_403_block_in_diagnostic_headers() {
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = upstream_listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (mut sock, _) = upstream_listener.accept().await.unwrap();
            let _ = read_http_head(&mut sock).await.unwrap().unwrap();
            sock.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: 35\r\n\r\naccess to this resource is blocked\n",
            )
            .await
            .unwrap();
        });

        let (auth_tx, _auth_rx) = mpsc::unbounded_channel();
        let mut manager = ProxyManager::new(auth_tx);
        let local_port = manager
            .set_active(
                "blocked-prof",
                UpstreamProxyConfig {
                    generation: "b1:r1:e1:c1".to_string(),
                    route_ref: None,
                    scheme: "http".to_string(),
                    host: "127.0.0.1".to_string(),
                    port: upstream_port,
                    credential_version: None,
                    proxy_auth_header: None,
                },
                false,
            )
            .await
            .unwrap();

        let mut client = TcpStream::connect(("127.0.0.1", local_port)).await.unwrap();
        client
            .write_all(
                b"CONNECT portal.example.test:443 HTTP/1.1\r\nHost: portal.example.test:443\r\n\r\n",
            )
            .await
            .unwrap();
        let (head, _) = read_http_head(&mut client).await.unwrap().unwrap();
        let head_str = String::from_utf8_lossy(&head);
        assert_eq!(parse_response_status(&head), Some(502));
        assert!(head_str.contains("X-BrowseHub-Proxy-Error: upstream_blocked_403"));
        assert!(head_str.contains("X-BrowseHub-Upstream-Status: 403"));

        server.await.unwrap();
        manager.shutdown().await;
    }
}

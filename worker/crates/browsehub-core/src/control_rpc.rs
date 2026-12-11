use crate::protocol::{HEADER_PROTOCOL, PROTOCOL_VERSION, user_agent};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};
use zeroize::Zeroizing;

const MAX_REPLY_BYTES: usize = 4 * 1024 * 1024;
const RECONNECT_DELAY: Duration = Duration::from_secs(10);
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Connection {
    socket: Socket,
    channel: Option<String>,
}

#[derive(Default)]
struct PushState {
    subscribed: AtomicBool,
    wake: Notify,
}

impl PushState {
    fn disconnected(&self) {
        if self.subscribed.swap(false, Ordering::Relaxed) {
            self.wake.notify_one();
        }
    }
}

#[derive(Deserialize)]
pub struct ControlReply {
    status: u16,
    pub body: Value,
    pub retry_after: Option<u64>,
}

impl ControlReply {
    pub fn status(&self) -> StatusCode {
        StatusCode::from_u16(self.status).unwrap_or(StatusCode::BAD_GATEWAY)
    }
}

struct Call {
    method: String,
    data: Value,
    reply: oneshot::Sender<Result<ControlReply>>,
}

pub struct ControlRpc {
    namespace: String,
    calls: mpsc::Sender<Call>,
    task: JoinHandle<()>,
    push: Arc<PushState>,
}

impl ControlRpc {
    pub fn new(
        namespace: impl Into<String>,
        base_url: &str,
        token: Zeroizing<String>,
        deadline: Duration,
    ) -> Result<Self> {
        let namespace = namespace.into();
        ensure!(
            !namespace.trim().is_empty(),
            "RPC namespace must not be empty"
        );
        let url = websocket_url(base_url)?;
        let (calls, rx) = mpsc::channel(1);
        let push = Arc::new(PushState::default());
        let task = tokio::spawn(serve(
            namespace.clone(),
            rx,
            url,
            token,
            deadline,
            Arc::clone(&push),
        ));
        Ok(Self {
            namespace,
            calls,
            task,
            push,
        })
    }

    pub fn start(
        namespace: impl Into<String>,
        base_url: &str,
        token: Zeroizing<String>,
        deadline: Duration,
    ) -> Result<Self> {
        Self::new(namespace, base_url, token, deadline)
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub async fn call(&self, method: &str, data: Value) -> Result<ControlReply> {
        let (reply, result) = oneshot::channel();
        let qualified = if method.contains(':') {
            method.to_string()
        } else {
            format!("{}:{method}", self.namespace)
        };
        self.calls
            .send(Call {
                method: qualified,
                data,
                reply,
            })
            .await
            .context("control channel closed")?;
        result.await.context("control task stopped")?
    }

    pub fn push_active(&self) -> bool {
        self.push.subscribed.load(Ordering::Relaxed)
    }

    pub async fn wait_for_push(&self) {
        self.push.wake.notified().await;
    }
}

impl Drop for ControlRpc {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn websocket_url(base_url: &str) -> Result<Url> {
    let mut url = Url::parse(base_url).context("invalid Centrifugo base URL")?;
    ensure!(
        url.query().is_none() && url.fragment().is_none(),
        "Centrifugo base URL cannot have a query or fragment"
    );
    let scheme = match url.scheme() {
        "https" => "wss",
        "http" if matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) => "ws",
        _ => bail!("Centrifugo requires TLS outside loopback"),
    };
    url.set_scheme(scheme)
        .map_err(|_| anyhow::anyhow!("invalid Centrifugo scheme"))?;
    let path = format!("{}/connection/websocket", url.path().trim_end_matches('/'));
    url.set_path(&path);
    Ok(url)
}

async fn serve(
    namespace: String,
    mut calls: mpsc::Receiver<Call>,
    url: Url,
    token: Zeroizing<String>,
    deadline: Duration,
    push: Arc<PushState>,
) {
    let mut connection: Option<Connection> = None;
    let mut retry_at = Instant::now();
    let mut request_id = 1u64;
    let channel_prefix = format!("{namespace}:#");

    loop {
        let call = match &mut connection {
            Some(ws) => tokio::select! {
                call = calls.recv() => call,
                frame = ws.socket.next() => {
                    if !matches!(timeout(deadline, handle_frame(ws, frame, None, &push)).await, Ok(Ok(_))) {
                        connection = None;
                        push.disconnected();
                    }
                    continue;
                }
            },
            None => calls.recv().await,
        };
        let Some(call) = call else { return };
        if call.reply.is_closed() {
            continue;
        }
        request_id = request_id % u64::from(u32::MAX) + 1;

        let result = timeout(deadline, async {
            if connection.is_none() {
                ensure!(Instant::now() >= retry_at, "Centrifugo reconnect delayed");
                retry_at = Instant::now() + RECONNECT_DELAY;
                let connected = connect(&url, &token, &channel_prefix, &push).await?;
                push.subscribed
                    .store(connected.channel.is_some(), Ordering::Relaxed);
                connection = Some(connected);
            }
            let ws = connection.as_mut().context("missing Centrifugo socket")?;
            let reply = exchange(
                ws,
                request_id,
                json!({
                    "id": request_id, "rpc": {"method": call.method, "data": call.data},
                }),
                &push,
            )
            .await?;
            serde_json::from_value(reply["rpc"]["data"].clone())
                .context("invalid control RPC reply")
        })
        .await
        .context("Centrifugo request timed out")
        .flatten();
        if result.is_err() {
            connection = None;
            push.disconnected();
        }
        let _ = call.reply.send(result);
    }
}

async fn connect(
    url: &Url,
    token: &str,
    channel_prefix: &str,
    push: &PushState,
) -> Result<Connection> {
    let mut request = url.as_str().into_client_request()?;
    let authorization = Zeroizing::new(format!("Bearer {token}"));
    let mut header = authorization.parse::<reqwest::header::HeaderValue>()?;
    header.set_sensitive(true);
    let headers = request.headers_mut();
    headers.insert(reqwest::header::AUTHORIZATION, header);
    if let Ok(ua) = user_agent().parse() {
        headers.insert(reqwest::header::USER_AGENT, ua);
    }
    if let Ok(proto) = PROTOCOL_VERSION.parse() {
        headers.insert(HEADER_PROTOCOL, proto);
    }
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_REPLY_BYTES))
        .max_frame_size(Some(MAX_REPLY_BYTES));
    let (socket, _) = connect_async_with_config(request, Some(config), false)
        .await
        .map_err(|_| anyhow::anyhow!("Centrifugo WebSocket connection failed"))?;
    let mut connection = Connection {
        socket,
        channel: None,
    };
    let reply = exchange(&mut connection, 1, json!({"id": 1, "connect": {}}), push).await?;
    ensure!(
        reply["connect"]["client"].is_string(),
        "invalid Centrifugo connect reply"
    );
    connection.channel = reply["connect"]["subs"]
        .as_object()
        .and_then(|subscriptions| {
            subscriptions
                .keys()
                .find(|channel| {
                    channel
                        .strip_prefix(channel_prefix)
                        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
                })
                .cloned()
        });
    Ok(connection)
}

async fn exchange(
    connection: &mut Connection,
    id: u64,
    command: Value,
    push: &PushState,
) -> Result<Value> {
    connection
        .socket
        .send(Message::Text(command.to_string().into()))
        .await?;
    loop {
        let frame = connection.socket.next().await;
        if let Some(reply) = handle_frame(connection, frame, Some(id), push).await? {
            ensure!(
                reply.get("error").is_none(),
                "Centrifugo rejected the command"
            );
            return Ok(reply);
        }
    }
}

async fn handle_frame(
    connection: &mut Connection,
    frame: Option<Result<Message, tokio_tungstenite::tungstenite::Error>>,
    expected_id: Option<u64>,
    push: &PushState,
) -> Result<Option<Value>> {
    let mut reply = None;
    match frame.context("Centrifugo connection closed")?? {
        Message::Text(payload) => {
            for line in payload.lines().filter(|line| !line.trim().is_empty()) {
                let message: Value = serde_json::from_str(line)
                    .map_err(|_| anyhow::anyhow!("invalid Centrifugo frame"))?;
                if message.as_object().is_some_and(|fields| fields.is_empty()) {
                    connection.socket.send(Message::Text("{}".into())).await?;
                } else if message["push"].get("disconnect").is_some() {
                    bail!("Centrifugo disconnected the workstation");
                } else if let Some(expected_channel) = connection.channel.as_deref()
                    && message["push"]["channel"].as_str() == Some(expected_channel)
                {
                    if message["push"].get("unsubscribe").is_some() {
                        connection.channel = None;
                        push.disconnected();
                    } else if message["push"]["pub"]["data"]["type"] == "sync_required" {
                        push.wake.notify_one();
                    }
                } else if expected_id.is_some() && message["id"].as_u64() == expected_id {
                    reply = Some(message);
                }
            }
        }
        Message::Ping(_) => connection.socket.flush().await?,
        Message::Close(_) => bail!("Centrifugo connection closed"),
        _ => {}
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::handshake::server::{Request, Response},
    };

    #[test]
    fn websocket_url_uses_same_origin_and_requires_tls_outside_loopback() {
        assert_eq!(
            websocket_url("https://example.test/base").unwrap().as_str(),
            "wss://example.test/base/connection/websocket"
        );
        assert!(websocket_url("http://example.test").is_err());
        assert!(websocket_url("https://example.test/?endpoint=bad").is_err());
    }

    #[allow(clippy::result_large_err)]
    #[tokio::test]
    async fn reuses_connection_handles_pings_and_surfaces_lost_claim() {
        const CHANNEL: &str = "browsehub:#9fd6c8c0-fdc9-4de0-88c3-774ed365fe35";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (send_wakeup, ready) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_hdr_async(stream, |req: &Request, resp: Response| {
                assert_eq!(req.uri().path(), "/connection/websocket");
                assert_eq!(req.headers()["authorization"], "Bearer fixture-token");
                Ok(resp)
            })
            .await
            .unwrap();
            let connect = socket.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(connect.to_text().unwrap()).unwrap(),
                json!({"id": 1, "connect": {}})
            );
            socket
                .send(Message::Text(
                    json!({"id": 1, "connect": {"client": "fixture", "subs": {(CHANNEL): {}}}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();

            let config = socket.next().await.unwrap().unwrap();
            let config: Value = serde_json::from_str(config.to_text().unwrap()).unwrap();
            assert_eq!(config["rpc"]["method"], "browsehub:config");
            let response = json!({"id": config["id"], "rpc": {"data": {"status": 200, "body": {"profiles": []}}}});
            let unrelated = json!({"push": {"channel": "browsehub:#other-station", "pub": {"data": {"type": "sync_required"}}}});
            socket
                .send(Message::Text(
                    format!("{{}}\n{unrelated}\n{response}").into(),
                ))
                .await
                .unwrap();
            assert_eq!(
                socket.next().await.unwrap().unwrap().to_text().unwrap(),
                "{}"
            );
            ready.await.unwrap();
            let wakeup =
                json!({"push": {"channel": CHANNEL, "pub": {"data": {"type": "sync_required"}}}});
            socket
                .send(Message::Text(wakeup.to_string().into()))
                .await
                .unwrap();

            let reconcile = socket.next().await.unwrap().unwrap();
            let reconcile: Value = serde_json::from_str(reconcile.to_text().unwrap()).unwrap();
            assert_eq!(reconcile["rpc"]["method"], "browsehub:config");
            let unsubscribe = json!({"push": {"channel": CHANNEL, "unsubscribe": {"code": 0}}});
            let reconciled = json!({"id": reconcile["id"], "rpc": {"data": {"status": 200, "body": {"profiles": []}}}});
            socket
                .send(Message::Text(format!("{unsubscribe}\n{reconciled}").into()))
                .await
                .unwrap();

            let claim = socket.next().await.unwrap().unwrap();
            let claim: Value = serde_json::from_str(claim.to_text().unwrap()).unwrap();
            assert_ne!(config["id"], claim["id"]);
            assert_eq!(claim["rpc"]["method"], "browsehub:next");
            assert_eq!(claim["rpc"]["data"]["profile_name"], "test-profile");
            socket.close(None).await.unwrap();
            assert!(
                timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
        });
        let rpc = ControlRpc::new(
            "browsehub",
            &base,
            Zeroizing::new("fixture-token".into()),
            Duration::from_secs(2),
        )
        .unwrap();
        let config = rpc.call("config", json!({})).await.unwrap();
        assert_eq!(config.status(), StatusCode::OK);
        assert_eq!(config.body, json!({"profiles": []}));
        assert!(rpc.push_active());
        assert!(
            timeout(Duration::from_millis(50), rpc.wait_for_push())
                .await
                .is_err()
        );
        send_wakeup.send(()).unwrap();
        timeout(Duration::from_secs(2), rpc.wait_for_push())
            .await
            .unwrap();
        let reconciled = rpc.call("browsehub:config", json!({})).await.unwrap();
        assert_eq!(reconciled.status(), StatusCode::OK);
        assert!(!rpc.push_active());
        assert!(
            rpc.call("next", json!({"profile_name": "test-profile"}))
                .await
                .is_err()
        );
        assert!(!rpc.push_active());
        server.await.unwrap();
    }
}

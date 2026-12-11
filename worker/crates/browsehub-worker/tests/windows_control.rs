#![cfg(windows)]

use serde_json::{Value, json};
use std::{
    io::Write,
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::timeout,
};

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn worker(db: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_browsehub-worker"));
    command
        .arg("--db")
        .arg(db)
        .env_remove("BROWSEHUB_SYNC_TOKEN")
        .env_remove("BROWSEHUB_SYNC_CENTRIFUGO")
        .env_remove("BROWSEHUB_DAEMON_SOCK");
    command
}

#[tokio::test]
async fn daemon_uses_stored_token_and_serves_sessions_over_named_pipe() {
    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("worker.sqlite");
    let mut store = worker(&db)
        .arg("store-token")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(store.stdin.take().unwrap(), "{TOKEN}").unwrap();
    assert!(store.wait().unwrap().success());

    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let _daemon = Daemon(
        worker(&db)
            .args(["daemon", "--server", &url, "--interval-ms", "30000"])
            .spawn()
            .unwrap(),
    );
    timeout(Duration::from_secs(8), async {
        let (stream, _) = server.accept().await.unwrap();
        let mut connection = BufReader::new(stream);
        let mut request = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(connection.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            request.push_str(&line);
        }
        assert!(request.starts_with("GET /api/browsehub/v1/config HTTP/1.1"));
        let expected = format!("Bearer {TOKEN}");
        assert!(request.lines().any(|line| {
            line.split_once(':').is_some_and(|(header, value)| {
                header.eq_ignore_ascii_case("authorization") && value.trim() == expected
            })
        }));

        let payload = json!({
            "workstation": {
                "id": "944cdb44-b8be-45de-ab66-dc735266273a",
                "name": "ws-win",
                "enabled": true
            },
            "challenge_profiles": {},
            "profiles": [],
        });
        let body = payload.to_string();
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        connection.write_all(reply.as_bytes()).await.unwrap();
    })
    .await
    .unwrap();

    let sessions = worker(&db).arg("sessions").output().unwrap();
    assert!(sessions.status.success());
    let result: Value = serde_json::from_slice(&sessions.stdout).unwrap();
    assert_eq!(result["sessions"], json!([]));
}

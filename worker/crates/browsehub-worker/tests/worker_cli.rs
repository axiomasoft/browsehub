#![cfg(unix)]

use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

fn cli(db: &Path, args: &[&str], stdin_data: Option<&str>) -> Value {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_browsehub-worker"));
    cmd.arg("--db")
        .arg(db)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn().unwrap();
    if let Some(data) = stdin_data {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(data.as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "cli {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn cli_profile_and_proxy_desired_sync_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("worker.sqlite");

    let created = cli(&db, &["profile-create", "p01"], None);
    assert_eq!(created["profile"], "p01");

    let list = cli(&db, &["profiles"], None);
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["name"], "p01");

    let desired_payload = json!({
        "workstation_id": "ws-1",
        "profiles": [{
            "profile_name": "p01",
            "mode": "direct",
            "desired_generation": "b1:r0:e0:c0",
            "force_revoke": false
        }]
    })
    .to_string();
    let sync_res = cli(&db, &["proxy-desired-sync"], Some(&desired_payload));
    assert_eq!(sync_res["synced"][0]["profile"], "p01");
    assert_eq!(sync_res["synced"][0]["mode"], "direct");

    let status = cli(&db, &["proxy-status"], None);
    assert_eq!(status[0]["profile"], "p01");
    assert_eq!(status[0]["mode"], "direct");
    assert_eq!(status[0]["desired_generation"], "b1:r0:e0:c0");
}

#[tokio::test]
async fn daemon_once_fetches_browsehub_v1_config_with_protocol_header() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("worker.sqlite");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_url = format!("http://{addr}");

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut req_head = String::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.unwrap();
            if n == 0 || line == "\r\n" {
                break;
            }
            req_head.push_str(&line);
        }
        assert!(
            req_head.starts_with("GET /api/browsehub/v1/config HTTP/1.1"),
            "unexpected request line: {req_head}"
        );
        let has_proto = req_head.lines().any(|l| {
            l.split_once(':').is_some_and(|(k, v)| {
                k.eq_ignore_ascii_case("x-browsehub-protocol") && v.trim() == "1"
            })
        });
        assert!(has_proto, "missing X-BrowseHub-Protocol: 1 header");

        let body = json!({
            "workstation": {
                "id": "ws-test-1",
                "name": "ws-test",
                "enabled": true,
                "route_pool_key": null
            },
            "challenge_profiles": {},
            "profiles": []
        })
        .to_string();
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        reader
            .into_inner()
            .write_all(reply.as_bytes())
            .await
            .unwrap();
    });

    let db_clone = db.clone();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_browsehub-worker"))
            .arg("--db")
            .arg(&db_clone)
            .args([
                "daemon",
                "--server",
                &server_url,
                "--once",
                "--allow-insecure-http",
            ])
            .env(
                "BROWSEHUB_SYNC_TOKEN",
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            )
            .output()
            .unwrap()
    })
    .await
    .unwrap();

    server_task.await.unwrap();
    assert!(
        out.status.success(),
        "daemon --once failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

use crate::protocol::{HEADER_PROTOCOL, PROTOCOL_VERSION, user_agent};
use crate::upload_failure::{ApiErrorResponse, MAX_ERROR_BODY_BYTES};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt, stream};
use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{future::Future, path::Path, time::Duration};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, SeekFrom},
};

pub const PART_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_PARTS: u64 = 64;
const CONCURRENT_PARTS: usize = 6;
type UploadError = (Option<u16>, String);

pub struct Upload<'a> {
    pub endpoint: &'a str,
    pub authorization: &'a str,
    pub path: &'a Path,
    pub profile: &'a str,
    pub lease_attempt: u64,
    pub bytes: u64,
    pub part_size_bytes: u64,
    pub max_bytes: u64,
    pub sha256: &'a str,
    pub mode: &'a str,
    pub filename: Option<&'a str>,
    pub content_type: Option<&'a str>,
}

#[derive(Deserialize)]
struct Session {
    session_id: String,
    parts: Vec<Part>,
}

#[derive(Deserialize)]
struct Part {
    number: usize,
    bytes: usize,
    url: String,
    headers: PartHeaders,
}

#[derive(Deserialize)]
struct PartHeaders {
    #[serde(rename = "content-length")]
    content_length: String,
    #[serde(rename = "x-amz-checksum-sha256")]
    checksum: String,
    #[serde(rename = "x-amz-content-sha256")]
    payload: String,
}

impl Upload<'_> {
    fn effective_part_bytes(&self) -> usize {
        let raw = if self.part_size_bytes == 0 {
            PART_BYTES as u64
        } else {
            self.part_size_bytes
        };
        usize::try_from(raw).unwrap_or(PART_BYTES).max(1)
    }

    fn effective_max_bytes(&self) -> u64 {
        let configured_max = if self.max_bytes == 0 {
            MAX_BYTES
        } else {
            self.max_bytes
        };
        let parts_ceiling = (self.effective_part_bytes() as u64).saturating_mul(MAX_PARTS);
        configured_max.min(parts_ceiling)
    }

    /// `Ok(None)` allows streaming HTTP upload fallback when multipart is disabled or oversized.
    pub async fn send(&self, client: &Client) -> Result<Option<Value>, UploadError> {
        if self.bytes > self.effective_max_bytes() {
            return Ok(None);
        }
        if self.bytes == 0 {
            return Err((Some(413), "multipart_invalid_size".to_string()));
        }
        let checksums = self.checksums().await?;
        let (status, body) = post(
            client,
            &format!("{}/start", self.endpoint),
            self.authorization,
            &json!({
                "profile_name": self.profile,
                "lease_attempt": self.lease_attempt,
                "size_bytes": self.bytes,
                "sha256": self.sha256,
                "part_sha256": checksums,
                "transfer_mode": self.mode,
                "filename": self.filename,
                "content_type": self.content_type,
            }),
        )
        .await?;

        if status == StatusCode::NOT_FOUND {
            let api_err = ApiErrorResponse::from_http_parts(status.as_u16(), &body);
            if api_err.code.as_deref() == Some("multipart_disabled") {
                return Ok(None);
            }
            return Err(api_error_tuple(api_err, "multipart_start_not_found"));
        }
        successful(status, &body, "multipart_start_failed")?;
        let session: Session =
            serde_json::from_slice(&body).map_err(|_| error("multipart_invalid_session"))?;
        if session.parts.len() != checksums.len()
            || uuid::Uuid::parse_str(&session.session_id).is_err()
        {
            return Err(error("multipart_invalid_part_count"));
        }

        stream::iter(session.parts.into_iter().zip(checksums).enumerate())
            .map(|(index, (part, checksum))| self.send_part(client, index, part, checksum))
            .buffer_unordered(CONCURRENT_PARTS)
            .try_for_each(|()| async { Ok(()) })
            .await?;

        let (status, body) = post(
            client,
            &format!("{}/complete", self.endpoint),
            self.authorization,
            &json!({
                "session_id": session.session_id,
                "profile_name": self.profile,
                "lease_attempt": self.lease_attempt,
            }),
        )
        .await?;
        successful(status, &body, "multipart_complete_failed")?;
        let receipt: Value =
            serde_json::from_slice(&body).map_err(|_| error("multipart_invalid_receipt"))?;
        if receipt["size_bytes"].as_u64() != Some(self.bytes)
            || receipt["sha256"].as_str() != Some(self.sha256)
        {
            return Err(error("multipart_invalid_receipt"));
        }

        Ok(Some(receipt))
    }

    async fn checksums(&self) -> Result<Vec<String>, UploadError> {
        let part_bytes = self.effective_part_bytes();
        let mut file = File::open(self.path)
            .await
            .map_err(|_| error("multipart_file_open_failed"))?;
        let initial_buf = (part_bytes as u64).min(self.bytes) as usize;
        let mut buffer = vec![0; initial_buf];
        let mut remaining = self.bytes;
        let mut checksums = Vec::new();
        while remaining != 0 {
            let length = (part_bytes as u64).min(remaining) as usize;
            let chunk = &mut buffer[..length];
            file.read_exact(chunk)
                .await
                .map_err(|_| error("multipart_file_read_failed"))?;
            checksums.push(STANDARD.encode(Sha256::digest(chunk)));
            remaining -= length as u64;
        }
        Ok(checksums)
    }

    async fn send_part(
        &self,
        client: &Client,
        index: usize,
        part: Part,
        checksum: String,
    ) -> Result<(), UploadError> {
        let part_bytes = self.effective_part_bytes() as u64;
        let offset = (index as u64).saturating_mul(part_bytes);
        if offset >= self.bytes {
            return Err(error("multipart_invalid_signed_part"));
        }
        let length = (self.bytes - offset).min(part_bytes) as usize;
        let url = Url::parse(&part.url).map_err(|_| error("multipart_invalid_url"))?;
        let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if !(url.scheme() == "https" || loopback && url.scheme() == "http")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || part.number != index + 1
            || part.bytes != length
            || part.headers.content_length != length.to_string()
            || part.headers.checksum != checksum
            || part.headers.payload != "UNSIGNED-PAYLOAD"
        {
            return Err(error("multipart_invalid_signed_part"));
        }

        let mut file = File::open(self.path)
            .await
            .map_err(|_| error("multipart_file_open_failed"))?;
        file.seek(SeekFrom::Start(offset))
            .await
            .map_err(|_| error("multipart_file_seek_failed"))?;
        let mut chunk = vec![0; length];
        file.read_exact(&mut chunk)
            .await
            .map_err(|_| error("multipart_file_read_failed"))?;
        if STANDARD.encode(Sha256::digest(&chunk)) != checksum {
            return Err(error("multipart_file_changed"));
        }
        let bytes = Bytes::from(chunk);
        let (status, ()) = retry(|| {
            let request = client
                .put(url.clone())
                .header(reqwest::header::CONTENT_LENGTH, length)
                .header("x-amz-checksum-sha256", &part.headers.checksum)
                .header("x-amz-content-sha256", &part.headers.payload)
                .body(bytes.clone());
            async move { Ok((request.send().await?.status(), ())) }
        })
        .await?;
        // S3 status codes pertain to the presigned part request, not the control-plane lease.
        if !status.is_success() {
            return Err(error("multipart_part_failed"));
        }

        Ok(())
    }
}

async fn post(
    client: &Client,
    url: &str,
    auth: &str,
    data: &Value,
) -> Result<(StatusCode, Bytes), UploadError> {
    let ua = user_agent();
    retry(|| {
        let request = client
            .post(url)
            .header(reqwest::header::AUTHORIZATION, auth)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, &ua)
            .header(HEADER_PROTOCOL, PROTOCOL_VERSION)
            .json(data);
        async move {
            let response = request.send().await?;
            let status = response.status();
            let mut body = response.bytes().await?;
            if !status.is_success() && body.len() > MAX_ERROR_BODY_BYTES {
                body.truncate(MAX_ERROR_BODY_BYTES);
            }
            Ok((status, body))
        }
    })
    .await
}

fn api_error_tuple(api_err: ApiErrorResponse, fallback: &str) -> UploadError {
    if let Some(code) = api_err.code {
        return (api_err.status, code);
    }
    let hint = if api_err.detail.is_empty() {
        fallback.to_string()
    } else {
        api_err.detail
    };
    (api_err.status, hint)
}

fn successful(status: StatusCode, body: &[u8], reason: &str) -> Result<(), UploadError> {
    if status.is_success() {
        return Ok(());
    }

    let api_err = ApiErrorResponse::from_http_parts(status.as_u16(), body);
    Err(api_error_tuple(api_err, reason))
}

async fn retry<T, F>(request: impl Fn() -> F) -> Result<(StatusCode, T), UploadError>
where
    F: Future<Output = reqwest::Result<(StatusCode, T)>>,
{
    let mut retries = [Duration::from_millis(200), Duration::from_secs(1)].into_iter();
    loop {
        let delay = retries.next();
        match request().await {
            Ok(response) if delay.is_none() || !transient(response.0) => {
                return Ok(response);
            }
            Err(_) if delay.is_none() => return Err(error("multipart_transport_failed")),
            _ => {}
        }
        tokio::time::sleep(delay.expect("remaining retry")).await;
    }
}

fn transient(status: StatusCode) -> bool {
    status.is_server_error()
        || matches!(
            status,
            StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
        )
}

fn error(reason: &str) -> UploadError {
    (None, reason.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    #[tokio::test]
    async fn direct_upload_retries_the_failed_part_and_incomplete_receipt() {
        let payload = b"fixture-document";
        let checksum = STANDARD.encode(Sha256::digest(payload));
        let sha = hex::encode(Sha256::digest(payload));
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), payload).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let endpoint =
            format!("{base}/api/browsehub/v1/tasks/5e6837f1-dc90-48fa-bdfe-54de638e5c4c/multipart");
        let test_sha = sha.clone();
        let server = tokio::spawn(async move {
            for (index, operation) in ["start", "part", "part", "complete", "complete"]
                .into_iter()
                .enumerate()
            {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                let expected = match operation {
                    "part" => "PUT /s3/part?partNumber=1 HTTP/1.1\r\n".to_string(),
                    _ => format!(
                        "POST /api/browsehub/v1/tasks/5e6837f1-dc90-48fa-bdfe-54de638e5c4c/multipart/{operation} HTTP/1.1\r\n"
                    ),
                };
                assert_eq!(line, expected);
                let mut headers = reqwest::header::HeaderMap::new();
                loop {
                    line.clear();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    headers.insert(
                        reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                        value.trim().parse().unwrap(),
                    );
                }
                let length: usize = headers["content-length"].to_str().unwrap().parse().unwrap();
                let mut bytes = vec![0; length];
                socket.read_exact(&mut bytes).await.unwrap();
                let status = if index == 1 {
                    "503 Service Unavailable"
                } else {
                    "200 OK"
                };
                let response = match operation {
                    "start" => {
                        assert_eq!(headers["authorization"], "Bearer fixture");
                        assert_eq!(headers["x-browsehub-protocol"], "1");
                        let init: Value = serde_json::from_slice(&bytes).unwrap();
                        assert_eq!(init["part_sha256"][0], checksum);
                        json!({
                            "session_id": "5e6837f1-dc90-48fa-bdfe-54de638e5c4c",
                            "parts": [{"number": 1, "bytes": payload.len(), "url": format!("{base}/s3/part?partNumber=1"),
                                "headers": {"content-length": payload.len().to_string(), "x-amz-checksum-sha256": checksum, "x-amz-content-sha256": "UNSIGNED-PAYLOAD"}}],
                        })
                    }
                    "part" => {
                        assert!(!headers.contains_key("authorization"));
                        assert_eq!(headers["x-amz-checksum-sha256"], checksum);
                        assert_eq!(bytes, payload);
                        json!(null)
                    }
                    "complete" => {
                        assert_eq!(headers["authorization"], "Bearer fixture");
                        let body: Value = serde_json::from_slice(&bytes).unwrap();
                        assert_eq!(body["session_id"], "5e6837f1-dc90-48fa-bdfe-54de638e5c4c");
                        assert_eq!(body["lease_attempt"], 7);
                        json!({"size_bytes": payload.len(), "sha256": test_sha})
                    }
                    _ => unreachable!(),
                }.to_string();
                let body = if index == 3 {
                    &response[..5]
                } else {
                    &response
                };
                socket.get_mut().write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", response.len()).as_bytes()).await.unwrap();
            }
        });
        let upload = Upload {
            endpoint: &endpoint,
            authorization: "Bearer fixture",
            path: file.path(),
            profile: "test-profile",
            lease_attempt: 7,
            bytes: payload.len() as u64,
            part_size_bytes: PART_BYTES as u64,
            max_bytes: MAX_BYTES,
            sha256: &sha,
            mode: "browser_fetch",
            filename: None,
            content_type: None,
        };
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        assert!(upload.send(&client).await.unwrap().is_some());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn preserves_structured_error_codes_for_all_409_and_422_conflicts_without_fallback() {
        let payload = b"fixture-document";
        let sha = hex::encode(Sha256::digest(payload));
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), payload).unwrap();
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();

        for (status_line, code, expected_status) in [
            ("409 Conflict", "lease_superseded", 409u16),
            ("409 Conflict", "upload_in_progress", 409u16),
            ("409 Conflict", "multipart_conflict", 409u16),
            ("422 Unprocessable Entity", "invalid_lease_attempt", 422u16),
            ("404 Not Found", "multipart_not_found", 404u16),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let endpoint = format!(
                "{base}/api/browsehub/v1/tasks/5e6837f1-dc90-48fa-bdfe-54de638e5c4c/multipart"
            );
            let response_body = json!({"error": "Localized error text", "code": code}).to_string();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                let mut content_length = 0usize;
                loop {
                    line.clear();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, val)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        content_length = val.trim().parse().unwrap();
                    }
                }
                let mut buf = vec![0; content_length];
                socket.read_exact(&mut buf).await.unwrap();
                socket
                    .get_mut()
                    .write_all(
                        format!(
                            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                            response_body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            });

            let upload = Upload {
                endpoint: &endpoint,
                authorization: "Bearer fixture",
                path: file.path(),
                profile: "test-profile",
                lease_attempt: 7,
                bytes: payload.len() as u64,
                part_size_bytes: PART_BYTES as u64,
                max_bytes: MAX_BYTES,
                sha256: &sha,
                mode: "browser_fetch",
                filename: None,
                content_type: None,
            };
            let err = upload.send(&client).await.unwrap_err();
            assert_eq!(err, (Some(expected_status), code.to_string()));
            server.await.unwrap();
        }
    }
}

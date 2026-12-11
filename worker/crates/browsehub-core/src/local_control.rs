use crate::env;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

pub const MAX_LINE_BYTES: u64 = 65_536;

pub fn endpoint(db: &Path, configured: Option<PathBuf>) -> PathBuf {
    configured
        .or_else(|| {
            env::var("DAEMON_SOCK")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        })
        .unwrap_or_else(|| db.with_extension("sync.sock"))
}

pub async fn query(db: &Path, request: &Value, deadline: Duration) -> Result<Value> {
    query_at(&endpoint(db, None), request, deadline).await
}

pub async fn query_at(path: &Path, request: &Value, deadline: Duration) -> Result<Value> {
    #[cfg(unix)]
    let unavailable = "sync.sock is unavailable; start `browsehub-worker daemon`";
    #[cfg(windows)]
    let unavailable = "Windows named pipe is unavailable; start `browsehub-worker daemon`";
    let mut stream = tokio::time::timeout(deadline, platform::connect(path))
        .await
        .context("timed out connecting to browsehub-worker daemon")?
        .context(unavailable)?;
    let payload = request.to_string() + "\n";
    tokio::time::timeout(Duration::from_secs(2), stream.write_all(payload.as_bytes()))
        .await
        .context("timed out writing to daemon control endpoint")??;
    let mut reader = BufReader::new(stream).take(MAX_LINE_BYTES + 1);
    let mut line = String::new();
    let n = tokio::time::timeout(deadline, reader.read_line(&mut line))
        .await
        .context("timed out reading from daemon control endpoint")??;
    ensure!(
        n != 0 && n as u64 <= MAX_LINE_BYTES,
        "daemon returned an empty or oversized response"
    );
    serde_json::from_str(&line).context("invalid JSON response from daemon")
}

pub use platform::{Listener, ServerStream};

#[cfg(unix)]
mod platform {
    use super::*;
    use crate::os;
    use std::{fs, io};
    use tokio::net::{UnixListener, UnixStream};

    pub type ServerStream = UnixStream;

    pub struct Listener {
        path: PathBuf,
        listener: UnixListener,
        uid: u32,
    }

    impl Listener {
        pub fn bind(path: &Path) -> Result<Self> {
            if let Some(parent) = path.parent() {
                os::create_private_dir(parent)?;
            }
            if path.exists() {
                fs::remove_file(path)?;
            }
            let listener = UnixListener::bind(path)
                .with_context(|| format!("bind daemon Unix socket at {}", path.display()))?;
            let server = Self {
                path: path.to_path_buf(),
                listener,
                uid: unsafe { libc::geteuid() },
            };
            os::set_permissions(path, 0o600)?;
            Ok(server)
        }

        pub async fn accept(&mut self) -> io::Result<ServerStream> {
            let (stream, _) = self.listener.accept().await?;
            if stream.peer_cred()?.uid() != self.uid {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            Ok(stream)
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    pub async fn connect(path: &Path) -> io::Result<UnixStream> {
        UnixStream::connect(path).await
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use crate::os::windows::{PrivateAcl, process_sid, user_sid};
    use sha2::{Digest, Sha256};
    use std::{
        io,
        os::windows::{ffi::OsStrExt, io::AsRawHandle},
    };
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use windows_sys::Win32::{
        Foundation::ERROR_PIPE_BUSY,
        Storage::FileSystem::{SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT},
        System::Pipes::GetNamedPipeServerProcessId,
    };

    pub type ServerStream = NamedPipeServer;

    pub struct Listener {
        name: String,
        sid: String,
        next: Option<NamedPipeServer>,
    }

    fn pipe_prefix() -> String {
        env::var("PIPE_PREFIX")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "BrowseHub".to_string())
    }

    fn pipe_name(path: &Path, sid: &str) -> io::Result<String> {
        let path = std::path::absolute(path)?;
        let canonical = path
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
            .and_then(|parent| path.file_name().map(|name| parent.join(name)))
            .unwrap_or(path);
        let mut hash = Sha256::new();
        hash.update(sid.as_bytes());
        for unit in canonical.as_os_str().encode_wide() {
            hash.update(unit.to_le_bytes());
        }
        let prefix = pipe_prefix();
        Ok(format!(
            r"\\.\pipe\{prefix}-{}",
            hex::encode(hash.finalize())
        ))
    }

    fn create(name: &str, sid: &str, first: bool) -> io::Result<NamedPipeServer> {
        let acl = PrivateAcl::new(sid, false)?;
        let mut attributes = acl.attributes();
        // SECURITY_ATTRIBUTES and its descriptor live until CreateNamedPipeW returns.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(
                    name,
                    std::ptr::from_mut(&mut attributes).cast(),
                )
        }
    }

    impl Listener {
        pub fn bind(path: &Path) -> Result<Self> {
            let sid = user_sid()?;
            let name = pipe_name(path, &sid)?;
            let server = create(&name, &sid, true)
                .context("failed to create Windows named pipe for daemon")?;
            Ok(Self {
                name,
                sid,
                next: Some(server),
            })
        }

        pub async fn accept(&mut self) -> io::Result<ServerStream> {
            if self.next.is_none() {
                self.next = Some(create(&self.name, &self.sid, true)?);
            }
            self.next.as_ref().unwrap().connect().await?;
            let connected = self.next.take().unwrap();
            // Keep at least one listening pipe instance open at all times.
            self.next = Some(create(&self.name, &self.sid, false)?);
            Ok(connected)
        }
    }

    pub async fn connect(path: &Path) -> io::Result<NamedPipeClient> {
        let sid = user_sid()?;
        let name = pipe_name(path, &sid)?;
        loop {
            match ClientOptions::new()
                .security_qos_flags(SECURITY_IDENTIFICATION | SECURITY_SQOS_PRESENT)
                .open(&name)
            {
                Ok(pipe) => {
                    let mut pid = 0;
                    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if process_sid(pid)? != sid {
                        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
                    }
                    return Ok(pipe);
                }
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    tokio::time::sleep(Duration::from_millis(25)).await
                }
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn local_endpoint_round_trips_one_json_message() {
        let directory = tempfile::tempdir().unwrap();
        let endpoint = directory.path().join("agent.sock");
        let mut listener = Listener::bind(&endpoint).unwrap();
        let server = tokio::spawn(async move {
            let mut stream = BufReader::new(listener.accept().await.unwrap());
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap(),
                json!({"ping": true})
            );
            stream
                .get_mut()
                .write_all(b"{\"ok\":true}\n")
                .await
                .unwrap();
            // Wait for client to read response before closing server handle.
            assert_eq!(stream.read_line(&mut line).await.unwrap_or_default(), 0);
        });
        let result = query_at(&endpoint, &json!({"ping": true}), Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(result, json!({"ok": true}));
        server.await.unwrap();
    }
}

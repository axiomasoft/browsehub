pub mod challenge;
pub mod control_rpc;
pub mod driver;
pub mod env;
pub mod ingest;
pub mod local_control;
pub mod multipart_upload;
pub mod os;
pub mod profiles;
pub mod protocol;
pub mod proxy;
#[cfg(feature = "session-broker")]
pub mod session_broker;
pub mod state_db;
pub mod upload_failure;

use std::path::PathBuf;

pub fn resolve_asset(relative: &str) -> PathBuf {
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for candidate in [dir.join(relative), dir.join("..").join("..").join(relative)] {
            if candidate.exists() {
                return std::fs::canonicalize(&candidate)
                    .or_else(|_| std::path::absolute(&candidate))
                    .unwrap_or(candidate);
            }
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative)
}

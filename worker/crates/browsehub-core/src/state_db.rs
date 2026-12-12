use crate::env;
use anyhow::{Context, Result};
use sqlx::sqlite::{SqliteConnectOptions, SqliteSynchronous};
use sqlx::{Connection, Row, SqliteConnection};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS bh_local_profiles (
    name TEXT PRIMARY KEY,
    session TEXT,
    seen INTEGER,
    extension_version TEXT
);
CREATE TABLE IF NOT EXISTS bh_local_profile_proxies (
    profile TEXT PRIMARY KEY,
    workstation_id TEXT,
    route_ref TEXT,
    desired_generation TEXT,
    applied_generation TEXT,
    apply_status TEXT NOT NULL DEFAULT 'pending_sync',
    apply_error TEXT,
    mode TEXT NOT NULL DEFAULT 'blocked',
    scheme TEXT,
    host TEXT,
    port INTEGER,
    credential_version INTEGER,
    force_revoke INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER,
    applied_at INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS bh_local_profile_proxies_active_route
    ON bh_local_profile_proxies(route_ref) WHERE mode='proxy' AND route_ref IS NOT NULL;
CREATE TABLE IF NOT EXISTS bh_local_tasks (
    job_id TEXT PRIMARY KEY,
    profile TEXT NOT NULL,
    source_url TEXT NOT NULL,
    status TEXT NOT NULL,
    staging_path TEXT,
    sha256 TEXT,
    size_bytes INTEGER,
    filename TEXT,
    content_type TEXT,
    transport_tier TEXT,
    updated_at INTEGER
);
";

pub fn default_db_path() -> Result<PathBuf> {
    let state = env::state_dir().context("resolve BrowseHub state directory")?;
    Ok(state.join("worker.sqlite"))
}

pub async fn connect(path: &Path, create_if_missing: bool) -> Result<SqliteConnection> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(create_if_missing)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(10))
        .synchronous(SqliteSynchronous::Full);
    SqliteConnection::connect_with(&options)
        .await
        .with_context(|| format!("open SQLite state DB {}", path.display()))
}

pub async fn init_schema(db: &mut SqliteConnection) -> Result<()> {
    let legacy = env::var("LEGACY_STATE_DB")
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| !p.as_os_str().is_empty());
    init_schema_with_legacy(db, legacy.as_deref()).await
}

pub async fn init_schema_with_legacy(
    db: &mut SqliteConnection,
    legacy_db_path: Option<&Path>,
) -> Result<()> {
    sqlx::raw_sql(SCHEMA).execute(&mut *db).await?;

    let version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&mut *db)
        .await?;
    if version >= 1 {
        return Ok(());
    }

    if let Some(legacy_path) = legacy_db_path
        && legacy_path.is_file()
    {
        import_legacy_sqlite(db, legacy_path).await?;
    }

    sqlx::query("PRAGMA user_version = 1")
        .execute(&mut *db)
        .await?;
    Ok(())
}

async fn legacy_table_exists(db: &mut SqliteConnection, table: &str) -> Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM legacy.sqlite_master WHERE type='table' AND name=?)",
    )
    .bind(table)
    .fetch_one(&mut *db)
    .await?;
    Ok(exists)
}

/// SQLite URI for opening `path` read-only. A URI path must be percent-encoded (a bare `?`, `#` or
/// `%` in a directory name would otherwise end or corrupt it) and Windows paths need forward
/// slashes with a leading `/` before the drive letter; `canonicalize` returns the verbatim
/// `\\?\C:\...` form there, which SQLite cannot open after a bare `file:` prefix.
fn readonly_sqlite_uri(path: &str, windows: bool) -> String {
    let mut path = path.to_owned();
    if windows {
        path = path.replace('\\', "/");
        if let Some(unc) = path.strip_prefix("//?/UNC/") {
            path = format!("//{unc}");
        } else if let Some(verbatim) = path.strip_prefix("//?/") {
            path = verbatim.to_owned();
        }
        if path.as_bytes().get(1) == Some(&b':') {
            path.insert(0, '/');
        }
    }
    let mut uri = String::from("file:");
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => {
                uri.push(char::from(byte));
            }
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri.push_str("?mode=ro");
    uri
}

async fn import_legacy_sqlite(db: &mut SqliteConnection, legacy_path: &Path) -> Result<()> {
    let abs = std::fs::canonicalize(legacy_path).unwrap_or_else(|_| legacy_path.to_path_buf());
    let path_str = abs
        .to_str()
        .context("legacy SQLite path must be valid UTF-8")?;
    let uri = readonly_sqlite_uri(path_str, cfg!(windows));

    sqlx::query("ATTACH DATABASE ? AS legacy")
        .bind(&uri)
        .execute(&mut *db)
        .await
        .with_context(|| format!("attach legacy SQLite DB {}", legacy_path.display()))?;

    let import_res = async {
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;

        if legacy_table_exists(&mut tx, "desktop_profiles").await? {
            let cols = sqlx::query("PRAGMA legacy.table_info(desktop_profiles)")
                .fetch_all(&mut *tx)
                .await?;
            let has_ext_ver = cols.iter().any(|row| {
                row.try_get::<String, _>("name").ok().as_deref() == Some("extension_version")
            });

            let sql = if has_ext_ver {
                "INSERT OR IGNORE INTO bh_local_profiles(name, session, seen, extension_version)
                 SELECT name, session, seen, extension_version FROM legacy.desktop_profiles"
            } else {
                "INSERT OR IGNORE INTO bh_local_profiles(name, session, seen, extension_version)
                 SELECT name, session, seen, NULL FROM legacy.desktop_profiles"
            };
            sqlx::query(sql).execute(&mut *tx).await?;
        }

        if legacy_table_exists(&mut tx, "desktop_profile_proxies").await? {
            sqlx::query(
                "INSERT OR IGNORE INTO bh_local_profile_proxies(
                    profile, workstation_id, route_ref, desired_generation, applied_generation,
                    apply_status, apply_error, mode, scheme, host, port, credential_version,
                    force_revoke, updated_at, applied_at
                 )
                 SELECT profile, workstation_id, route_id, desired_generation, applied_generation,
                        apply_status, apply_error, mode, scheme, host, port, credential_version,
                        force_revoke, updated_at, applied_at
                 FROM legacy.desktop_profile_proxies",
            )
            .execute(&mut *tx)
            .await?;
        }

        if legacy_table_exists(&mut tx, "desktop_download_tasks").await? {
            sqlx::query(
                "INSERT OR IGNORE INTO bh_local_tasks(
                    job_id, profile, source_url, status, staging_path, sha256,
                    size_bytes, filename, content_type, transport_tier, updated_at
                 )
                 SELECT job_id, profile, source_url, status, staging_path, sha256,
                        size_bytes, filename, content_type, transport_tier, updated_at
                 FROM legacy.desktop_download_tasks
                 WHERE status NOT IN ('consumed', 'failed', 'completed', 'cancelled')",
            )
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;

    let detach_res = sqlx::query("DETACH DATABASE legacy")
        .execute(&mut *db)
        .await;
    import_res?;
    detach_res?;

    tracing::info!(legacy_path = %legacy_path.display(), "imported legacy worker SQLite state");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readonly_uri_is_percent_encoded_and_windows_safe() {
        assert_eq!(
            readonly_sqlite_uri("/tmp/a b/c?d#e%f.sqlite", false),
            "file:/tmp/a%20b/c%3Fd%23e%25f.sqlite?mode=ro"
        );
        // A backslash is an ordinary file name character on Unix.
        assert_eq!(
            readonly_sqlite_uri("/tmp/a\\b", false),
            "file:/tmp/a%5Cb?mode=ro"
        );
        assert_eq!(
            readonly_sqlite_uri(r"\\?\C:\Users\Me\legacy.sqlite", true),
            "file:/C:/Users/Me/legacy.sqlite?mode=ro"
        );
        assert_eq!(
            readonly_sqlite_uri(r"C:\Users\Me\legacy.sqlite", true),
            "file:/C:/Users/Me/legacy.sqlite?mode=ro"
        );
        assert_eq!(
            readonly_sqlite_uri(r"\\?\UNC\srv\share\l.sqlite", true),
            "file://srv/share/l.sqlite?mode=ro"
        );
    }
    use sha2::{Digest, Sha256};

    #[tokio::test]
    async fn initializes_clean_schema_and_imports_legacy_db_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("legacy.sqlite");
        let new_path = dir.path().join("worker.sqlite");

        // Create a legacy DB without `extension_version` plus ignored tables.
        {
            let mut legacy = connect(&legacy_path, true).await.unwrap();
            sqlx::raw_sql(
                "CREATE TABLE desktop_events (seq INTEGER PRIMARY KEY, work TEXT, revision INTEGER, kind TEXT, payload TEXT, delivered INTEGER);
                 CREATE TABLE desktop_result_files (work TEXT PRIMARY KEY, revision INTEGER);
                 CREATE TABLE desktop_capture_provenance (work TEXT NOT NULL, revision INTEGER NOT NULL, route_id TEXT, applied_generation TEXT, PRIMARY KEY(work, revision));
                 CREATE TABLE desktop_profiles (name TEXT PRIMARY KEY, session TEXT, seen INTEGER);
                 CREATE TABLE desktop_profile_proxies (
                    profile TEXT PRIMARY KEY, workstation_id TEXT, route_id TEXT,
                    desired_generation TEXT, applied_generation TEXT, apply_status TEXT NOT NULL,
                    apply_error TEXT, mode TEXT NOT NULL, scheme TEXT, host TEXT, port INTEGER,
                    credential_version INTEGER, force_revoke INTEGER NOT NULL, updated_at INTEGER, applied_at INTEGER
                 );
                 CREATE TABLE desktop_download_tasks (
                    job_id TEXT PRIMARY KEY, profile TEXT NOT NULL, source_url TEXT NOT NULL,
                    status TEXT NOT NULL, staging_path TEXT, sha256 TEXT, size_bytes INTEGER,
                    filename TEXT, content_type TEXT, transport_tier TEXT, updated_at INTEGER
                 );
                 INSERT INTO desktop_profiles(name, session, seen) VALUES('p01', '123:abc', 1700000000);
                 INSERT INTO desktop_profile_proxies VALUES(
                    'p01', 'ws-1', 'route-1', 'b1:r1:e1:c1', 'b1:r1:e1:c1', 'applied',
                    NULL, 'proxy', 'http', '127.0.0.1', 3128, 1, 0, 100, 100
                 );
                 INSERT INTO desktop_download_tasks VALUES('job-active', 'p01', 'https://example.test/a.pdf', 'staging', '/tmp/a', NULL, NULL, NULL, NULL, 'session_broker', 100);
                 INSERT INTO desktop_download_tasks VALUES('job-done', 'p01', 'https://example.test/b.pdf', 'consumed', NULL, NULL, NULL, NULL, NULL, 'session_broker', 90);
                 INSERT INTO desktop_events VALUES(1, 'w1', 1, 'started', '{}', 0);",
            )
            .execute(&mut legacy)
            .await
            .unwrap();
            legacy.close().await.unwrap();
        }

        let legacy_hash_before = Sha256::digest(std::fs::read(&legacy_path).unwrap());

        let mut db = connect(&new_path, true).await.unwrap();
        init_schema_with_legacy(&mut db, Some(&legacy_path))
            .await
            .unwrap();

        let legacy_hash_after = Sha256::digest(std::fs::read(&legacy_path).unwrap());
        assert_eq!(legacy_hash_before, legacy_hash_after);

        let user_ver: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert_eq!(user_ver, 1);

        let prof_count: i64 = sqlx::query_scalar("SELECT count(*) FROM bh_local_profiles")
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert_eq!(prof_count, 1);

        let route_ref: Option<String> = sqlx::query_scalar(
            "SELECT route_ref FROM bh_local_profile_proxies WHERE profile='p01'",
        )
        .fetch_one(&mut db)
        .await
        .unwrap();
        assert_eq!(route_ref.as_deref(), Some("route-1"));

        let active_jobs: Vec<String> =
            sqlx::query_scalar("SELECT job_id FROM bh_local_tasks ORDER BY job_id")
                .fetch_all(&mut db)
                .await
                .unwrap();
        assert_eq!(active_jobs, vec!["job-active".to_string()]);

        // Legacy tables must not exist in worker.sqlite.
        let legacy_tbls: i64 =
            sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE name LIKE 'desktop_%'")
                .fetch_one(&mut db)
                .await
                .unwrap();
        assert_eq!(legacy_tbls, 0);
    }
}

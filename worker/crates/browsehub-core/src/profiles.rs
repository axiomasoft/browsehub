use crate::{env, local_control, os, resolve_asset};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sqlx::{Connection, Row, SqliteConnection};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_EXTENSION_ID: &str = "dppclpdomednagohpngppiegpldkpofa";
pub const DEFAULT_NATIVE_HOST_NAME: &str = "org.axiomasoft.browsehub";
#[cfg(unix)]
pub const DEFAULT_MANAGED_POLICY_PATH: &str =
    "/etc/opt/yandex/browser/policies/managed/browsehub-extension.json";

#[derive(Debug, Clone)]
pub struct ProfileConfig {
    pub extension_id: String,
    pub extension_origin: String,
    pub native_host_name: String,
    pub native_host_aliases: Vec<String>,
    pub managed_policy_path: PathBuf,
    pub expected_extension_version: Option<String>,
    pub extension_dir: Option<PathBuf>,
}

impl Default for ProfileConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

impl ProfileConfig {
    pub fn from_env() -> Self {
        let extension_id = env::var("EXTENSION_ID")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_EXTENSION_ID.to_string());
        let extension_origin = env::var("EXTENSION_ORIGIN")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("chrome-extension://{extension_id}/"));
        let native_host_name = env::var("NATIVE_HOST_NAME")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_NATIVE_HOST_NAME.to_string());
        let native_host_aliases = env::list("NATIVE_HOST_ALIASES");

        #[cfg(unix)]
        let default_policy = PathBuf::from(DEFAULT_MANAGED_POLICY_PATH);
        #[cfg(windows)]
        let default_policy = PathBuf::from(r"HKLM\SOFTWARE\Policies\YandexBrowser");

        let managed_policy_path = env::var("MANAGED_POLICY_PATH")
            .map(|s| PathBuf::from(s.trim()))
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(default_policy);

        let expected_extension_version = env::var("EXTENSION_VERSION")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let extension_dir = env::var("EXTENSION_DIR")
            .map(|s| PathBuf::from(s.trim()))
            .filter(|p| !p.as_os_str().is_empty());

        Self {
            extension_id,
            extension_origin,
            native_host_name,
            native_host_aliases,
            managed_policy_path,
            expected_extension_version,
            extension_dir,
        }
    }

    pub fn all_native_host_names(&self) -> Vec<&str> {
        let mut names = vec![self.native_host_name.as_str()];
        for alias in &self.native_host_aliases {
            let trimmed = alias.trim();
            if !trimmed.is_empty() && !names.contains(&trimmed) {
                names.push(trimmed);
            }
        }
        names
    }

    pub fn resolved_extension_dir(&self) -> PathBuf {
        self.extension_dir
            .clone()
            .unwrap_or_else(|| resolve_asset("extension"))
    }

    pub fn expected_extension_version(&self) -> String {
        if let Some(ver) = &self.expected_extension_version {
            return ver.clone();
        }
        let manifest_path = self.resolved_extension_dir().join("manifest.json");
        if let Ok(raw) = fs::read_to_string(&manifest_path)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Some(ver) = val["version"].as_str()
            && !ver.trim().is_empty()
        {
            return ver.trim().to_string();
        }
        env!("CARGO_PKG_VERSION").to_string()
    }
}

pub fn expected_extension_version() -> String {
    ProfileConfig::from_env().expected_extension_version()
}

async fn ensure_extension_version_column(db: &mut SqliteConnection) {
    let _ = sqlx::query("ALTER TABLE bh_local_profiles ADD COLUMN extension_version TEXT")
        .execute(&mut *db)
        .await;
}

#[derive(Debug, Clone)]
pub struct ManagedPolicyCheck {
    pub path: PathBuf,
    pub installed: bool,
    pub valid: bool,
    pub extension_updates_enabled: bool,
    pub issues: Vec<String>,
}

impl ManagedPolicyCheck {
    pub fn warning_summary(&self) -> Option<String> {
        #[cfg(unix)]
        let instructions = "Install the managed policy via `install-yandex-policy.sh`";
        #[cfg(windows)]
        let instructions = "Check Yandex Browser group policies and browser://policy";
        if self.valid {
            None
        } else if !self.installed {
            Some(format!(
                "Managed extension policy is not installed ({}). {instructions}",
                self.path.display()
            ))
        } else {
            Some(format!(
                "Managed extension policy ({}) is invalid: {}. {instructions}",
                self.path.display(),
                self.issues.join("; ")
            ))
        }
    }
}

#[cfg(unix)]
pub fn inspect_managed_policy(policy_path: &Path) -> ManagedPolicyCheck {
    inspect_managed_policy_with_config(policy_path, &ProfileConfig::from_env())
}

#[cfg(unix)]
pub fn inspect_managed_policy_with_config(
    policy_path: &Path,
    cfg: &ProfileConfig,
) -> ManagedPolicyCheck {
    if !policy_path.is_file() {
        return ManagedPolicyCheck {
            path: policy_path.to_path_buf(),
            installed: false,
            valid: false,
            extension_updates_enabled: false,
            issues: vec![format!("policy file not found ({})", policy_path.display())],
        };
    }

    let raw = match fs::read_to_string(policy_path) {
        Ok(content) => content,
        Err(err) => {
            return ManagedPolicyCheck {
                path: policy_path.to_path_buf(),
                installed: true,
                valid: false,
                extension_updates_enabled: false,
                issues: vec![format!(
                    "cannot read policy file {} ({err}); expected mode 0644",
                    policy_path.display()
                )],
            };
        }
    };

    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            return ManagedPolicyCheck {
                path: policy_path.to_path_buf(),
                installed: true,
                valid: false,
                extension_updates_enabled: false,
                issues: vec![format!("invalid policy JSON ({err})")],
            };
        }
    };

    inspect_policy_values(policy_path, &parsed, cfg)
}

fn inspect_policy_values(
    policy_path: &Path,
    parsed: &Value,
    cfg: &ProfileConfig,
) -> ManagedPolicyCheck {
    let mut issues = Vec::new();
    let expected_prefix = format!("{};", cfg.extension_id);
    let has_forcelist = parsed["ExtensionInstallForcelist"]
        .as_array()
        .is_some_and(|arr| {
            arr.iter().filter_map(Value::as_str).any(|entry| {
                entry.starts_with(&expected_prefix) && entry.len() > expected_prefix.len()
            })
        });
    let has_allowlist = parsed["ExtensionInstallAllowlist"]
        .as_array()
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|id| id == cfg.extension_id)
        });
    if !has_forcelist && !has_allowlist {
        issues.push(format!(
            "ExtensionInstallForcelist/ExtensionInstallAllowlist is missing extension ID {}",
            cfg.extension_id
        ));
    }

    let has_native_allow = parsed["NativeMessagingAllowlist"]
        .as_array()
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|v| v == cfg.native_host_name)
        });
    if !has_native_allow {
        issues.push(format!(
            "NativeMessagingAllowlist is missing host '{}'",
            cfg.native_host_name
        ));
    }

    if parsed["WebRtcIPHandling"].as_str() != Some("disable_non_proxied_udp") {
        issues.push("WebRtcIPHandling must be 'disable_non_proxied_udp'".to_string());
    }
    if parsed["QuicAllowed"].as_bool() != Some(false) {
        issues.push("QuicAllowed must be false".to_string());
    }
    if parsed["DnsOverHttpsMode"].as_str() != Some("off") {
        issues.push("DnsOverHttpsMode must be 'off'".to_string());
    }

    ManagedPolicyCheck {
        path: policy_path.to_path_buf(),
        installed: true,
        valid: issues.is_empty(),
        extension_updates_enabled: has_forcelist && issues.is_empty(),
        issues,
    }
}

#[cfg(unix)]
pub fn inspect_default_managed_policy() -> ManagedPolicyCheck {
    let cfg = ProfileConfig::from_env();
    inspect_managed_policy_with_config(&cfg.managed_policy_path, &cfg)
}

#[cfg(windows)]
pub fn inspect_default_managed_policy() -> ManagedPolicyCheck {
    let cfg = ProfileConfig::from_env();
    inspect_managed_policy_with_config(&cfg.managed_policy_path, &cfg)
}

#[cfg(windows)]
pub fn inspect_managed_policy_with_config(
    policy_path: &Path,
    cfg: &ProfileConfig,
) -> ManagedPolicyCheck {
    match os::windows::managed_policy_values() {
        Ok(values) => inspect_policy_values(policy_path, &values, cfg),
        Err(error) => ManagedPolicyCheck {
            path: policy_path.to_path_buf(),
            installed: error.kind() != std::io::ErrorKind::NotFound,
            valid: false,
            extension_updates_enabled: false,
            issues: vec![format!(
                "failed to read Windows managed policy registry ({error})"
            )],
        },
    }
}

#[cfg(unix)]
fn inspect_profile_native_host(db_path: &Path, name: &str, cfg: &ProfileConfig) -> Vec<String> {
    let mut problems = Vec::new();
    let root = profile_root(db_path, name);
    let launcher = root.join("native-host");
    match fs::metadata(&launcher) {
        Ok(meta) => {
            if meta.permissions().mode() & 0o100 == 0 {
                problems.push(format!(
                    "profile '{name}': {} is not executable (+x); recreate via `profile-create {name}`",
                    launcher.display()
                ));
            }
        }
        Err(_) => {
            problems.push(format!(
                "profile '{name}': missing {}; run `profile-create {name}`",
                launcher.display()
            ));
        }
    }

    for host_name in cfg.all_native_host_names() {
        let host_manifest = root
            .join("data/NativeMessagingHosts")
            .join(format!("{host_name}.json"));
        match fs::read_to_string(&host_manifest) {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(v) => {
                    let origin_ok = v["allowed_origins"].as_array().is_some_and(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .any(|o| o == cfg.extension_origin)
                    });
                    if !origin_ok {
                        problems.push(format!(
                            "profile '{name}': {} is missing origin {}; run `profile-create {name}`",
                            host_manifest.display(),
                            cfg.extension_origin
                        ));
                    }
                }
                Err(err) => {
                    problems.push(format!(
                        "profile '{name}': corrupt {} ({err}); run `profile-create {name}`",
                        host_manifest.display()
                    ));
                }
            },
            Err(_) => {
                problems.push(format!(
                    "profile '{name}': missing {}; run `profile-create {name}`",
                    host_manifest.display()
                ));
            }
        }
    }
    problems
}

#[cfg(windows)]
fn inspect_profile_native_host(_db_path: &Path, name: &str, cfg: &ProfileConfig) -> Vec<String> {
    let mut problems = Vec::new();
    let Ok(exe) = env::current_exe() else {
        problems.push(format!(
            "profile '{name}': cannot resolve current executable"
        ));
        return problems;
    };
    let Ok(state) = os::windows::state_dir() else {
        problems.push(format!("profile '{name}': cannot resolve state directory"));
        return problems;
    };

    for host_name in cfg.all_native_host_names() {
        let path = state.join(format!("{host_name}.json"));
        let expected = native_manifest(host_name, &exe, &cfg.extension_origin);
        let ok = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .is_some_and(|actual| {
                actual == expected && os::windows::native_host_registered_named(host_name, &path)
            });
        if !ok {
            problems.push(format!(
                "profile '{name}': Native Messaging Host '{host_name}' is not registered for the current user; run `profile-create {name}`"
            ));
        }
    }
    problems
}

#[cfg(unix)]
fn process_is_live(pid: &str) -> bool {
    let stat_path = Path::new("/proc").join(pid).join("stat");
    let Ok(stat) = fs::read_to_string(&stat_path) else {
        return false;
    };
    let Some(end) = stat.rfind(')') else {
        return false;
    };
    let state = stat.as_bytes().get(end + 2).copied();
    !matches!(state, Some(b'Z' | b'X' | b'x'))
}

#[cfg(windows)]
fn process_is_live(pid: &str) -> bool {
    pid.parse()
        .is_ok_and(|pid| os::windows::process_start(pid).is_ok())
}

fn session_alive(session: Option<&str>, seen: Option<i64>, now: i64) -> bool {
    let Some(session) = session else {
        return false;
    };
    let Some(seen) = seen else {
        return false;
    };
    if seen < now - 90 {
        return false;
    }
    if let Some((pid, _)) = session.split_once(':')
        && !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
    {
        return process_is_live(pid);
    }
    true
}

pub fn profile_root(db: &Path, name: &str) -> PathBuf {
    db.with_extension("profiles").join(name)
}

fn valid_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 48
            && name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'),
        "use a profile name with 1-48 lowercase ASCII letters, digits, or hyphens"
    );
    Ok(())
}

pub async fn registered(db: &mut SqliteConnection, name: &str) -> Result<()> {
    valid_name(name)?;
    let found: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM bh_local_profiles WHERE name=?)")
            .bind(name)
            .fetch_one(db)
            .await?;
    ensure!(found, "unknown profile: {name}");
    Ok(())
}

pub fn install_file(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let dir = path.parent().context("missing parent directory")?;
    os::create_private_dir(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    os::set_permissions(tmp.path(), mode)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    os::sync_directory(dir)?;
    Ok(())
}

#[cfg(unix)]
fn quote(path: &Path) -> Result<String> {
    Ok(format!(
        "'{}'",
        path.to_str()
            .context("non-UTF-8 path")?
            .replace('\'', "'\\''")
    ))
}

#[cfg(unix)]
fn singleton_lock_alive(data_dir: &Path) -> bool {
    let lock_path = data_dir.join("SingletonLock");
    if fs::symlink_metadata(&lock_path).is_err() {
        return false;
    }
    if let Ok(target) = fs::read_link(&lock_path)
        && let Some(raw) = target.to_str()
        && let Some((_, pid)) = raw.rsplit_once('-')
        && !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
    {
        return process_is_live(pid);
    }
    true
}

#[cfg(windows)]
fn singleton_lock_alive(data_dir: &Path) -> bool {
    // Chromium holds lockfile without FILE_SHARE_WRITE while owning the profile.
    match fs::OpenOptions::new()
        .write(true)
        .open(data_dir.join("lockfile"))
    {
        Ok(_) => false,
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Removes stale Chromium Singleton* files only after verifying no live browser holds SingletonLock.
#[cfg(unix)]
pub fn cleanup_stale_singleton_locks(data_dir: &Path) -> usize {
    if singleton_lock_alive(data_dir) {
        return 0;
    }
    let mut removed = 0_usize;
    for name in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
        let p = data_dir.join(name);
        if fs::symlink_metadata(&p).is_ok() && fs::remove_file(&p).is_ok() {
            removed += 1;
        }
    }
    removed
}

pub async fn is_profile_running(
    db: &mut SqliteConnection,
    path: &Path,
    name: &str,
) -> Result<bool> {
    valid_name(name)?;
    let root = profile_root(path, name);
    if singleton_lock_alive(&root.join("data")) {
        return Ok(true);
    }
    let row =
        sqlx::query("SELECT session, seen, unixepoch() AS now FROM bh_local_profiles WHERE name=?")
            .bind(name)
            .fetch_optional(db)
            .await?;
    Ok(match row {
        Some(r) => session_alive(
            r.try_get::<Option<&str>, _>("session")?,
            r.try_get::<Option<i64>, _>("seen")?,
            r.try_get::<i64, _>("now")?,
        ),
        None => false,
    })
}

fn ensure_nested_object<'a>(
    map: &'a mut serde_json::Map<String, Value>,
    path: &[&str],
    profile_name: &str,
) -> Result<&'a mut serde_json::Map<String, Value>> {
    let mut current = map;
    for &key in path {
        let entry = current.entry(key.to_string()).or_insert_with(|| json!({}));
        if entry.is_null() {
            *entry = json!({});
        }
        ensure!(
            entry.is_object(),
            "refusing to overwrite non-object '{key}' section in Preferences for profile '{profile_name}'"
        );
        current = entry
            .as_object_mut()
            .context("expected JSON object in Preferences")?;
    }
    Ok(current)
}

pub fn ensure_profile_download_preferences(path: &Path, name: &str) -> Result<()> {
    valid_name(name)?;
    let root = profile_root(path, name);
    let data_dir = root.join("data");
    ensure!(
        !singleton_lock_alive(&data_dir),
        "refusing to modify Preferences while profile '{name}' browser is running"
    );
    os::create_private_dir(&data_dir)?;
    let downloads_dir = root.join("downloads");
    os::create_private_dir(&downloads_dir)?;
    os::set_permissions(&downloads_dir, 0o700)?;

    let prefs_path = root.join("data/Default/Preferences");
    let mut prefs_map = match fs::read(&prefs_path) {
        Ok(bytes) => {
            let parsed: Value = serde_json::from_slice(&bytes).with_context(|| {
                format!("refusing to overwrite invalid Preferences JSON for profile '{name}'")
            })?;
            match parsed {
                Value::Object(map) => map,
                _ => {
                    bail!("refusing to overwrite non-object Preferences JSON for profile '{name}'")
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(err) => {
            return Err(err).with_context(|| {
                format!("refusing to overwrite unreadable Preferences for profile '{name}'")
            });
        }
    };
    let before = Value::Object(prefs_map.clone());

    let dl_obj = ensure_nested_object(&mut prefs_map, &["download"], name)?;
    dl_obj.insert("default_directory".to_string(), json!(downloads_dir));
    dl_obj.insert("prompt_for_download".to_string(), json!(false));

    // Disable noisy UI prompts without clobbering unrelated sections.
    let content_settings = ensure_nested_object(
        &mut prefs_map,
        &["profile", "default_content_setting_values"],
        name,
    )?;
    content_settings.insert("notifications".to_string(), json!(2));
    content_settings.insert("popups".to_string(), json!(2));
    content_settings.insert("geolocation".to_string(), json!(2));
    content_settings.insert("media_stream_mic".to_string(), json!(2));
    content_settings.insert("media_stream_camera".to_string(), json!(2));

    let browser_obj = ensure_nested_object(&mut prefs_map, &["browser"], name)?;
    browser_obj.insert("check_default_browser".to_string(), json!(false));

    let translate_obj = ensure_nested_object(&mut prefs_map, &["translate"], name)?;
    translate_obj.insert("enabled".to_string(), json!(false));

    let net_obj = ensure_nested_object(&mut prefs_map, &["net"], name)?;
    net_obj.insert("network_prediction_options".to_string(), json!(2));

    let bg_obj = ensure_nested_object(&mut prefs_map, &["background_mode"], name)?;
    bg_obj.insert("enabled".to_string(), json!(false));

    // Suppress crash-recovery dialogs after an unexpected process exit.
    let profile_obj = ensure_nested_object(&mut prefs_map, &["profile"], name)?;
    profile_obj.insert("exit_type".to_string(), json!("Normal"));
    profile_obj.insert("exited_cleanly".to_string(), json!(true));

    let after = Value::Object(prefs_map);
    if !prefs_path.exists() || before != after {
        install_file(&prefs_path, &serde_json::to_vec_pretty(&after)?, 0o600)?;
    }
    Ok(())
}

pub fn is_profile_tier2_download_dir_effective(path: &Path, name: &str) -> bool {
    if valid_name(name).is_err() {
        return false;
    }
    let root = profile_root(path, name);
    let expected_dir = root.join("downloads");
    let prefs_path = root.join("data/Default/Preferences");
    let Ok(bytes) = fs::read(&prefs_path) else {
        return false;
    };
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    let Some(dl) = map.get("download").and_then(Value::as_object) else {
        return false;
    };
    if dl.get("prompt_for_download").and_then(Value::as_bool) != Some(false) {
        return false;
    }
    let Some(configured) = dl.get("default_directory").and_then(Value::as_str) else {
        return false;
    };
    if configured == expected_dir.to_string_lossy() {
        return true;
    }
    match (
        fs::canonicalize(configured),
        fs::canonicalize(&expected_dir),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

pub async fn create(db: &mut SqliteConnection, path: &Path, name: &str) -> Result<Value> {
    create_with_config(db, path, name, &ProfileConfig::from_env()).await
}

pub async fn create_with_config(
    db: &mut SqliteConnection,
    path: &Path,
    name: &str,
    cfg: &ProfileConfig,
) -> Result<Value> {
    valid_name(name)?;
    let root = profile_root(path, name);
    #[cfg(unix)]
    {
        let launcher = root.join("native-host");
        let script = format!(
            "#!/bin/sh\nexec {} --db {} native-host '{}' \"$1\"\n",
            quote(&env::current_exe()?)?,
            quote(path)?,
            name,
        );
        install_file(&launcher, script.as_bytes(), 0o700)?;
        for host_name in cfg.all_native_host_names() {
            let manifest = native_manifest(host_name, &launcher, &cfg.extension_origin);
            let config = root
                .join("data/NativeMessagingHosts")
                .join(format!("{host_name}.json"));
            install_file(&config, &serde_json::to_vec_pretty(&manifest)?, 0o600)?;
        }
    }
    #[cfg(windows)]
    {
        let exe = env::current_exe()?;
        let state = os::windows::state_dir()?;
        for host_name in cfg.all_native_host_names() {
            let config = state.join(format!("{host_name}.json"));
            let manifest = native_manifest(host_name, &exe, &cfg.extension_origin);
            install_file(&config, &serde_json::to_vec_pretty(&manifest)?, 0o600)?;
            os::windows::register_native_host_named(host_name, &config)?;
        }
    }
    ensure_profile_download_preferences(path, name)?;
    // Register profile as launchable ONLY after filesystem/Preferences setup is complete.
    sqlx::query("INSERT INTO bh_local_profiles(name) VALUES(?) ON CONFLICT(name) DO NOTHING")
        .bind(name)
        .execute(db)
        .await?;
    Ok(json!({
        "profile": name,
        "directory": root.join("data"),
        "extension": cfg.resolved_extension_dir(),
    }))
}

fn native_manifest(host_name: &str, launcher: &Path, extension_origin: &str) -> Value {
    json!({
        "name": host_name,
        "description": "BrowseHub worker native messaging host",
        "type": "stdio",
        "path": launcher,
        "allowed_origins": [extension_origin]
    })
}

pub async fn is_managed_proxy_profile(db: &mut SqliteConnection, name: &str) -> Result<bool> {
    let managed: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM bh_local_profile_proxies WHERE profile=?)")
            .bind(name)
            .fetch_one(db)
            .await?;
    Ok(managed)
}

pub fn build_launch_args(
    db: &Path,
    name: &str,
    managed: bool,
    local_proxy: std::result::Result<Option<u16>, String>,
    extension_updates_enabled: bool,
) -> Result<Vec<String>> {
    let root = profile_root(db, name);
    let mut args = vec![
        format!("--user-data-dir={}", root.join("data").display()),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-component-update".to_string(),
        "--disable-sync".to_string(),
        "--metrics-recording-only".to_string(),
        "--disable-breakpad".to_string(),
        "--disable-domain-reliability".to_string(),
        "--no-pings".to_string(),
        "--disable-notifications".to_string(),
        "--mute-audio".to_string(),
        "--disable-gpu".to_string(),
        "--disable-dev-shm-usage".to_string(),
        "--disable-features=Translate,OptimizationHints,MediaRouter,DialMediaRouteProvider,InterestFeedContentSuggestions,AudioServiceOutOfProcess".to_string(),
        "--disk-cache-size=33554432".to_string(),
        "--media-cache-size=8388608".to_string(),
        "--window-size=1280,800".to_string(),
    ];
    if !extension_updates_enabled {
        args.push("--disable-background-networking".to_string());
    }
    match local_proxy {
        Ok(Some(port)) => {
            args.push(format!("--proxy-server=http://127.0.0.1:{port}"));
            args.push("--proxy-bypass-list=127.0.0.1;localhost".to_string());
            args.push("--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1".to_string());
        }
        Ok(None) if managed => {
            bail!(
                "fail-closed: managed profile '{name}' has no active local proxy port in daemon; refusing direct browser launch"
            );
        }
        Err(err) if managed => {
            bail!(
                "fail-closed: daemon proxy unavailable for managed profile '{name}' ({err}); refusing direct browser launch"
            );
        }
        Ok(None) | Err(_) => {}
    }
    args.push("about:blank".to_string());
    Ok(args)
}

#[cfg(unix)]
pub async fn launch(db: &Path, name: &str, browser: &Path, managed: bool) -> Result<()> {
    ensure_profile_download_preferences(db, name)?;
    let policy = inspect_default_managed_policy();
    if let Some(warn) = policy.warning_summary() {
        tracing::warn!("{warn}");
    }
    let root = profile_root(db, name);
    let args = build_launch_args(
        db,
        name,
        managed,
        fetch_local_proxy_port(db, name).await,
        policy.extension_updates_enabled,
    )?;
    let mut cmd = Command::new(browser);
    cmd.env("XDG_CONFIG_HOME", &root).args(args);
    Err(cmd.exec().into())
}

#[cfg(windows)]
pub async fn launch(db: &Path, name: &str, _browser: &Path, _managed: bool) -> Result<()> {
    request_profile_start(db, Some(name), false).await?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct BrowserProcessInfo {
    pub pid: u32,
    pub started_at: Option<i64>,
}

fn pid_file_path(db: &Path, name: &str) -> PathBuf {
    profile_root(db, name).join("browser.pid")
}

#[cfg(unix)]
fn pid_matches_profile(pid: u32, data_dir: &Path) -> bool {
    let pid_str = pid.to_string();
    if !process_is_live(&pid_str) {
        return false;
    }
    let cmdline_path = Path::new("/proc").join(&pid_str).join("cmdline");
    let Ok(raw) = fs::read(&cmdline_path) else {
        return false;
    };
    let needle = data_dir.to_string_lossy();
    String::from_utf8_lossy(&raw).contains(needle.as_ref())
}

#[cfg(unix)]
fn parse_singleton_lock_pid(lock_path: &Path) -> Option<u32> {
    let target = fs::read_link(lock_path).ok()?;
    let text = target.to_string_lossy();
    let (_, pid_part) = text.rsplit_once('-')?;
    let pid: u32 = pid_part.parse().ok()?;
    if pid == 0 {
        return None;
    }
    if process_is_live(&pid.to_string()) {
        Some(pid)
    } else {
        None
    }
}

#[cfg(unix)]
pub fn detect_running_browser(db: &Path, name: &str) -> Option<BrowserProcessInfo> {
    if valid_name(name).is_err() {
        return None;
    }
    let root = profile_root(db, name);
    let data_dir = root.join("data");
    let pid_path = pid_file_path(db, name);
    if let Ok(raw) = fs::read_to_string(&pid_path)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(pid) = val["pid"].as_u64().and_then(|v| u32::try_from(v).ok())
        && pid_matches_profile(pid, &data_dir)
    {
        return Some(BrowserProcessInfo {
            pid,
            started_at: val["started_at"].as_i64(),
        });
    }
    let lock_path = data_dir.join("SingletonLock");
    if let Some(pid) = parse_singleton_lock_pid(&lock_path) {
        return Some(BrowserProcessInfo {
            pid,
            started_at: None,
        });
    }
    None
}

pub fn count_running_profiles(db: &Path) -> usize {
    let base = db.with_extension("profiles");
    let Ok(entries) = fs::read_dir(&base) else {
        return 0;
    };
    let mut running = 0_usize;
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if detect_running_browser(db, &name).is_some() {
            running += 1;
        }
    }
    running
}

#[cfg(windows)]
pub fn detect_running_browser(db: &Path, name: &str) -> Option<BrowserProcessInfo> {
    valid_name(name).ok()?;
    let raw = fs::read(pid_file_path(db, name)).ok()?;
    let value: Value = serde_json::from_slice(&raw).ok()?;
    let pid = u32::try_from(value["pid"].as_u64()?).ok()?;
    let recorded_start = value["process_start"].as_u64()?;
    if os::windows::process_start(pid).ok()? != recorded_start {
        return None;
    }
    Some(BrowserProcessInfo {
        pid,
        started_at: value["started_at"].as_i64(),
    })
}

pub fn spawn_detached_profile(
    db: &Path,
    name: &str,
    browser: &Path,
    managed: bool,
    local_proxy: std::result::Result<Option<u16>, String>,
    max_open: usize,
) -> Result<Value> {
    valid_name(name)?;
    if let Some(info) = detect_running_browser(db, name) {
        return Ok(json!({
            "profile": name,
            "status": "already_running",
            "pid": info.pid,
            "started_at": info.started_at,
        }));
    }

    let currently_running = count_running_profiles(db);
    ensure!(
        currently_running < max_open,
        "max open profiles limit reached (running={currently_running}, max_open={max_open}); stop an unused profile via `profile-stop`"
    );
    ensure!(
        browser.is_file(),
        "browser executable not found: {}",
        browser.display()
    );

    ensure_profile_download_preferences(db, name)?;
    let root = profile_root(db, name);
    #[cfg(unix)]
    cleanup_stale_singleton_locks(&root.join("data"));
    let policy = inspect_default_managed_policy();
    let policy_warning = policy.warning_summary();
    if let Some(warn) = &policy_warning {
        tracing::warn!("{warn}");
    }

    let local_port = local_proxy.as_ref().ok().copied().flatten();
    let args = build_launch_args(
        db,
        name,
        managed,
        local_proxy,
        policy.extension_updates_enabled,
    )?;
    let log_path = root.join("browser.log");
    let log_file = os::private_open(fs::OpenOptions::new().create(true).append(true), &log_path)
        .with_context(|| format!("failed to open browser log {}", log_path.display()))?;
    #[cfg(unix)]
    let pid = {
        let log_err = log_file.try_clone()?;
        let mut cmd = Command::new(browser);
        cmd.env("XDG_CONFIG_HOME", &root)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err));
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn()
            .with_context(|| format!("failed to spawn browser for profile '{name}'"))?
            .id()
    };
    #[cfg(windows)]
    let pid =
        os::windows::spawn_browser(db, name, browser, &args, &log_file).with_context(|| {
            format!("failed to spawn browser for profile '{name}' in Windows Job Object")
        })?;
    let started_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let pid_payload = json!({
        "profile": name,
        "pid": pid,
        "started_at": started_at,
        "local_proxy_port": local_port,
    });
    #[cfg(windows)]
    let pid_payload = {
        let mut value = pid_payload;
        match os::windows::process_start(pid) {
            Ok(started) => value["process_start"] = json!(started),
            Err(error) => {
                let _ = os::windows::stop_browser(pid);
                return Err(error.into());
            }
        }
        value
    };
    let installed = install_file(
        &pid_file_path(db, name),
        &serde_json::to_vec_pretty(&pid_payload)?,
        0o600,
    );
    #[cfg(windows)]
    if installed.is_err() {
        let _ = os::windows::stop_browser(pid);
    }
    installed?;

    Ok(json!({
        "profile": name,
        "status": "started",
        "pid": pid,
        "started_at": started_at,
        "local_proxy_port": local_port,
        "log": log_path,
        "policy_warning": policy_warning,
    }))
}

#[cfg(unix)]
pub fn stop_profile_process(db: &Path, name: &str) -> Result<Value> {
    valid_name(name)?;
    let pid_path = pid_file_path(db, name);
    let Some(info) = detect_running_browser(db, name) else {
        let _ = fs::remove_file(&pid_path);
        cleanup_stale_singleton_locks(&profile_root(db, name).join("data"));
        return Ok(json!({
            "profile": name,
            "status": "already_stopped",
            "pid": Value::Null,
        }));
    };

    let pid_i32 = i32::try_from(info.pid).context("invalid browser pid")?;
    unsafe {
        let _ = libc::kill(-pid_i32, libc::SIGTERM);
        let _ = libc::kill(pid_i32, libc::SIGTERM);
    }

    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if detect_running_browser(db, name).is_none() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    if detect_running_browser(db, name).is_some() {
        unsafe {
            let _ = libc::kill(-pid_i32, libc::SIGKILL);
            let _ = libc::kill(pid_i32, libc::SIGKILL);
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    let _ = fs::remove_file(&pid_path);
    cleanup_stale_singleton_locks(&profile_root(db, name).join("data"));

    Ok(json!({
        "profile": name,
        "status": "stopped",
        "pid": info.pid,
    }))
}

#[cfg(windows)]
pub fn stop_profile_process(db: &Path, name: &str) -> Result<Value> {
    valid_name(name)?;
    let process = detect_running_browser(db, name);
    if let Some(info) = &process {
        os::windows::stop_browser(info.pid)?;
    }
    let _ = fs::remove_file(pid_file_path(db, name));
    let status = if process.is_some() {
        "stopped"
    } else {
        "already_stopped"
    };
    Ok(json!({"profile": name, "status": status, "pid": process.map(|info| info.pid)}))
}

pub async fn request_profile_start(db_path: &Path, name: Option<&str>, all: bool) -> Result<Value> {
    if let Some(n) = name {
        valid_name(n)?;
    }
    ensure!(all || name.is_some(), "specify a profile name or --all");
    let req = if all {
        json!({"profile_start_all": true})
    } else {
        json!({"profile_start": name.unwrap_or_default()})
    };
    query_daemon(db_path, &req, Duration::from_secs(20))
        .await
        .map_err(|e| anyhow::anyhow!(e))
}

pub async fn request_profile_stop(db_path: &Path, name: Option<&str>, all: bool) -> Result<Value> {
    if let Some(n) = name {
        valid_name(n)?;
    }
    ensure!(all || name.is_some(), "specify a profile name or --all");
    let req = if all {
        json!({"profile_stop_all": true})
    } else {
        json!({"profile_stop": name.unwrap_or_default()})
    };
    query_daemon(db_path, &req, Duration::from_secs(20))
        .await
        .map_err(|e| anyhow::anyhow!(e))
}

pub async fn request_sessions(db_path: &Path) -> Result<Value> {
    query_daemon(
        db_path,
        &json!({"sessions_list": true}),
        Duration::from_secs(5),
    )
    .await
    .map_err(|e| anyhow::anyhow!(e))
}

pub async fn is_connected(db: &mut SqliteConnection, name: &str) -> Result<bool> {
    let row =
        sqlx::query("SELECT session, seen, unixepoch() AS now FROM bh_local_profiles WHERE name=?")
            .bind(name)
            .fetch_one(db)
            .await?;
    Ok(session_alive(
        row.try_get::<Option<&str>, _>("session")?,
        row.try_get::<Option<i64>, _>("seen")?,
        row.try_get::<i64, _>("now")?,
    ))
}

pub async fn list(db: &mut SqliteConnection, db_path: &Path) -> Result<Value> {
    list_with_config(db, db_path, &ProfileConfig::from_env()).await
}

pub async fn list_with_config(
    db: &mut SqliteConnection,
    db_path: &Path,
    cfg: &ProfileConfig,
) -> Result<Value> {
    ensure_extension_version_column(db).await;
    let expected_ver = cfg.expected_extension_version();
    let rows = sqlx::query(
        "SELECT name, session, seen, extension_version, unixepoch() AS now FROM bh_local_profiles ORDER BY name",
    )
    .fetch_all(db)
    .await?;
    let mut items = Vec::new();
    for row in rows {
        let name: String = row.try_get("name")?;
        let session = row.try_get::<Option<&str>, _>("session")?;
        let seen = row.try_get::<Option<i64>, _>("seen")?;
        let ext_ver = row.try_get::<Option<String>, _>("extension_version")?;
        let now = row.try_get::<i64, _>("now")?;
        let proc_info = detect_running_browser(db_path, &name);
        let up_to_date = ext_ver.as_deref().map(|v| v == expected_ver);
        items.push(json!({
            "name": name,
            "connected": session_alive(session, seen, now),
            "lastSeen": seen,
            "running": proc_info.is_some(),
            "pid": proc_info.as_ref().map(|p| p.pid),
            "startedAt": proc_info.as_ref().and_then(|p| p.started_at),
            "extensionVersion": ext_ver,
            "expectedExtensionVersion": expected_ver,
            "extensionUpToDate": up_to_date,
        }));
    }
    Ok(json!(items))
}

pub fn parse_gen_tuple(gen_str: Option<&str>) -> Option<(i64, i64, i64, i64)> {
    let mut parts = gen_str?.split(':');
    let b = parts.next()?.strip_prefix('b')?.parse::<i64>().ok()?;
    let mut r = 0_i64;
    let mut e = 0_i64;
    let mut c = 0_i64;
    for part in parts {
        if let Some(v) = part.strip_prefix('r')
            && let Ok(n) = v.parse::<i64>()
        {
            r = n;
        } else if let Some(v) = part.strip_prefix('e')
            && let Ok(n) = v.parse::<i64>()
        {
            e = n;
        } else if let Some(v) = part.strip_prefix('c')
            && let Ok(n) = v.parse::<i64>()
        {
            c = n;
        }
    }
    Some((b, r, e, c))
}

pub fn compare_generations(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    let ta = parse_gen_tuple(Some(a))?;
    let tb = parse_gen_tuple(Some(b))?;
    Some(ta.cmp(&tb))
}

pub fn is_blocked_generation(gen_str: &str) -> bool {
    gen_str.rsplit(':').next().is_some_and(|suffix| {
        matches!(
            suffix,
            "disabled"
                | "removed_from_profile"
                | "endpoint_retired"
                | "unbound"
                | "route_missing"
                | "direct_forbidden"
                | "unsupported_protocol"
                | "unhealthy"
                | "secret_unavailable"
                | "secret_missing"
                | "route_blocked"
                | "binding_deleted"
                | "workstation_unauthorized"
                | "sync_agent_unavailable"
        )
    })
}

fn validate_no_secrets(payload: &Value) -> Result<()> {
    ensure!(
        payload.get("username").is_none()
            && payload.get("password").is_none()
            && payload["proxy"].get("username").is_none()
            && payload["proxy"].get("password").is_none(),
        "secrets must never be stored in SQLite"
    );
    Ok(())
}

async fn upsert_proxy_desired_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    payload: &Value,
    default_workstation_id: Option<&str>,
) -> Result<Value> {
    let profile = payload["profile_name"]
        .as_str()
        .or_else(|| payload["profile"].as_str())
        .context("missing profile")?;
    valid_name(profile)?;
    validate_no_secrets(payload)?;
    let mode = payload["mode"].as_str().unwrap_or("blocked");
    ensure!(
        matches!(mode, "proxy" | "direct" | "blocked"),
        "invalid proxy mode {mode:?} for profile '{profile}'"
    );
    let desired = payload["desired_generation"]
        .as_str()
        .or_else(|| payload["generation"].as_str())
        .with_context(|| format!("missing generation for profile '{profile}'"))?;
    let workstation_id = payload["workstation_id"]
        .as_str()
        .or(default_workstation_id);
    let route_ref = payload["route_ref"]
        .as_str()
        .or_else(|| payload["route_id"].as_str());
    let scheme = payload["scheme"].as_str();
    let host = payload["host"].as_str();
    let port = payload["port"].as_i64();
    let credential_version = payload["credential_version"].as_i64();
    let force_revoke = i64::from(payload["force_revoke"].as_bool().unwrap_or(false));
    let apply_error = payload["block_reason"].as_str();

    // Enforce strict 1:1 exclusivity: one active proxy route cannot be assigned to two profiles.
    if mode == "proxy"
        && let Some(rref) = route_ref
    {
        let conflict: Option<String> = sqlx::query_scalar(
            "SELECT profile FROM bh_local_profile_proxies WHERE route_ref=? AND profile!=? AND mode='proxy' LIMIT 1",
        )
        .bind(rref)
        .bind(profile)
        .fetch_optional(&mut **tx)
        .await?;
        ensure!(
            conflict.is_none(),
            "route_ref {rref} already assigned to profile '{}' (one proxy cannot run in two browser profiles)",
            conflict.unwrap_or_default()
        );
    }

    sqlx::query(
        "INSERT INTO bh_local_profile_proxies(
            profile, workstation_id, route_ref, desired_generation, apply_status, apply_error,
            mode, scheme, host, port, credential_version, force_revoke, updated_at
         ) VALUES(?,?,?,?, 'pending_sync', ?, ?,?,?,?,?,?, unixepoch())
         ON CONFLICT(profile) DO UPDATE SET
            workstation_id=excluded.workstation_id,
            route_ref=excluded.route_ref,
            desired_generation=excluded.desired_generation,
            apply_status=CASE
                WHEN bh_local_profile_proxies.applied_generation = excluded.desired_generation
                     AND bh_local_profile_proxies.apply_status IN ('applied','blocked','proxy_auth_failed','proxy_conflict','apply_failed')
                THEN bh_local_profile_proxies.apply_status
                ELSE 'pending_sync'
            END,
            apply_error=CASE
                WHEN bh_local_profile_proxies.applied_generation = excluded.desired_generation
                     AND bh_local_profile_proxies.apply_status IN ('applied','blocked','proxy_auth_failed','proxy_conflict','apply_failed')
                THEN bh_local_profile_proxies.apply_error
                ELSE excluded.apply_error
            END,
            mode=excluded.mode,
            scheme=excluded.scheme,
            host=excluded.host,
            port=excluded.port,
            credential_version=excluded.credential_version,
            force_revoke=excluded.force_revoke,
            updated_at=unixepoch()",
    )
    .bind(profile)
    .bind(workstation_id)
    .bind(route_ref)
    .bind(desired)
    .bind(apply_error)
    .bind(mode)
    .bind(scheme)
    .bind(host)
    .bind(port)
    .bind(credential_version)
    .bind(force_revoke)
    .execute(&mut **tx)
    .await?;

    Ok(json!({"profile": profile, "desired_generation": desired, "mode": mode}))
}

pub async fn set_proxy_desired(db: &mut SqliteConnection, payload: Value) -> Result<Value> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let res = upsert_proxy_desired_in_tx(&mut tx, &payload, None).await?;
    tx.commit().await?;
    Ok(res)
}

pub async fn set_proxy_desired_sync(db: &mut SqliteConnection, payload: Value) -> Result<Value> {
    let workstation_id = payload["workstation_id"].as_str();
    let revoke_all = payload["revoke_all"].as_bool().unwrap_or(false);
    let prune_missing = payload["prune_missing"].as_bool().unwrap_or(false);
    let block_reason = payload["block_reason"]
        .as_str()
        .unwrap_or("binding_deleted");

    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    if revoke_all {
        let rows = sqlx::query(
            "SELECT profile, desired_generation, mode, force_revoke, apply_error FROM bh_local_profile_proxies",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut revoked = Vec::new();
        for row in rows {
            let prof: String = row.try_get("profile")?;
            let prev_gen: Option<String> = row.try_get("desired_generation")?;
            let mode: String = row.try_get("mode")?;
            let force_revoke: i64 = row.try_get("force_revoke")?;
            let apply_error: Option<String> = row.try_get("apply_error")?;
            if mode == "blocked"
                && force_revoke == 1
                && apply_error.as_deref() == Some(block_reason)
            {
                revoked.push(prof);
                continue;
            }
            let next_rev = parse_gen_tuple(prev_gen.as_deref())
                .map(|(b, _, _, _)| b + 1)
                .unwrap_or(1);
            let next_gen = format!("b{next_rev}:{block_reason}");
            sqlx::query(
                "UPDATE bh_local_profile_proxies
                 SET desired_generation=?, mode='blocked', route_ref=NULL, scheme=NULL, host=NULL, port=NULL,
                     credential_version=NULL, force_revoke=1, apply_status='pending_sync',
                     apply_error=?, updated_at=unixepoch()
                 WHERE profile=?",
            )
            .bind(&next_gen)
            .bind(block_reason)
            .bind(&prof)
            .execute(&mut *tx)
            .await?;
            revoked.push(prof);
        }
        tx.commit().await?;
        return Ok(json!({"revoked": revoked, "synced": []}));
    }

    let items = payload["profiles"]
        .as_array()
        .context("profiles array is required")?;

    let mut seen_routes: HashMap<&str, &str> = HashMap::new();
    let mut incoming_profiles: HashSet<&str> = HashSet::new();
    for item in items {
        validate_no_secrets(item)?;
        let prof = item["profile_name"]
            .as_str()
            .or_else(|| item["profile"].as_str())
            .context("missing profile")?;
        valid_name(prof)?;
        incoming_profiles.insert(prof);
        let mode = item["mode"].as_str().unwrap_or("blocked");
        ensure!(
            matches!(mode, "proxy" | "direct" | "blocked"),
            "invalid proxy mode {mode:?} for profile '{prof}'"
        );
        if mode == "proxy"
            && let Some(rref) = item["route_ref"]
                .as_str()
                .or_else(|| item["route_id"].as_str())
            && let Some(prev) = seen_routes.insert(rref, prof)
        {
            bail!("route_ref {rref} duplicated in sync batch for profiles '{prev}' and '{prof}'");
        }
    }

    // Release active route slots before updating so route swaps (A <-> B) cannot violate
    // the 1:1 unique partial index mid-batch.
    for prof in &incoming_profiles {
        sqlx::query(
            "UPDATE bh_local_profile_proxies SET mode='blocked', route_ref=NULL WHERE profile=?",
        )
        .bind(*prof)
        .execute(&mut *tx)
        .await?;
    }

    let mut pruned = Vec::new();
    if prune_missing {
        let existing_rows = sqlx::query(
            "SELECT profile, desired_generation, mode, force_revoke, apply_error FROM bh_local_profile_proxies",
        )
        .fetch_all(&mut *tx)
        .await?;
        let suffix = format!(":{block_reason}");
        for row in existing_rows {
            let prof: String = row.try_get("profile")?;
            if incoming_profiles.contains(prof.as_str()) {
                continue;
            }
            let prev_gen: Option<String> = row.try_get("desired_generation")?;
            let mode: String = row.try_get("mode")?;
            let force_revoke: i64 = row.try_get("force_revoke")?;
            let apply_error: Option<String> = row.try_get("apply_error")?;
            if mode == "blocked"
                && force_revoke == 1
                && apply_error.as_deref() == Some(block_reason)
                && prev_gen.as_deref().is_some_and(|g| g.ends_with(&suffix))
            {
                pruned.push(prof);
                continue;
            }
            let next_rev = parse_gen_tuple(prev_gen.as_deref())
                .map(|(b, _, _, _)| b + 1)
                .unwrap_or(1);
            let next_gen = format!("b{next_rev}:{block_reason}");
            sqlx::query(
                "UPDATE bh_local_profile_proxies
                 SET desired_generation=?, mode='blocked', route_ref=NULL, scheme=NULL, host=NULL, port=NULL,
                     credential_version=NULL, force_revoke=1,
                     apply_status=CASE WHEN apply_status='blocked' AND applied_generation=? THEN 'blocked' ELSE 'pending_sync' END,
                     apply_error=?, updated_at=unixepoch()
                 WHERE profile=?",
            )
            .bind(&next_gen)
            .bind(&next_gen)
            .bind(block_reason)
            .bind(&prof)
            .execute(&mut *tx)
            .await?;
            pruned.push(prof);
        }
    }

    let mut synced = Vec::with_capacity(items.len());
    for item in items {
        synced.push(upsert_proxy_desired_in_tx(&mut tx, item, workstation_id).await?);
    }

    tx.commit().await?;
    Ok(json!({"synced": synced, "pruned": pruned}))
}

pub async fn proxy_status(db: &mut SqliteConnection) -> Result<Value> {
    let rows = sqlx::query(
        "SELECT p.profile, p.workstation_id, p.route_ref, p.desired_generation, p.applied_generation,
                p.apply_status, p.apply_error, p.mode, p.scheme, p.host, p.port, p.credential_version,
                p.force_revoke, p.updated_at, p.applied_at,
                d.session, d.seen, unixepoch() AS now
         FROM bh_local_profile_proxies p
         LEFT JOIN bh_local_profiles d ON d.name = p.profile
         ORDER BY p.profile",
    )
    .fetch_all(db)
    .await?;
    let mut items = Vec::new();
    for row in rows {
        let session = row.try_get::<Option<&str>, _>("session")?;
        let seen = row.try_get::<Option<i64>, _>("seen")?;
        let now = row.try_get::<i64, _>("now")?;
        let connected = session_alive(session, seen, now);
        let desired_gen = row.try_get::<Option<String>, _>("desired_generation")?;
        let applied_gen = row.try_get::<Option<String>, _>("applied_generation")?;
        let apply_status = row.try_get::<String, _>("apply_status")?;
        let mode = row.try_get::<String, _>("mode")?;
        let expected_status = if matches!(mode.as_str(), "proxy" | "direct") {
            "applied"
        } else {
            "blocked"
        };
        let in_sync = connected
            && desired_gen.is_some()
            && applied_gen == desired_gen
            && apply_status == expected_status;
        items.push(json!({
            "profile": row.try_get::<String, _>("profile")?,
            "workstation_id": row.try_get::<Option<String>, _>("workstation_id")?,
            "route_ref": row.try_get::<Option<String>, _>("route_ref")?,
            "desired_generation": desired_gen,
            "applied_generation": applied_gen,
            "apply_status": apply_status,
            "apply_error": row.try_get::<Option<String>, _>("apply_error")?,
            "mode": mode,
            "scheme": row.try_get::<Option<String>, _>("scheme")?,
            "host": row.try_get::<Option<String>, _>("host")?,
            "port": row.try_get::<Option<i64>, _>("port")?,
            "credential_version": row.try_get::<Option<i64>, _>("credential_version")?,
            "force_revoke": row.try_get::<i64, _>("force_revoke")? != 0,
            "updated_at": row.try_get::<Option<i64>, _>("updated_at")?,
            "applied_at": row.try_get::<Option<i64>, _>("applied_at")?,
            "connected": connected,
            "lastSeen": seen,
            "in_sync": in_sync,
        }));
    }
    Ok(json!(items))
}

async fn ping_sync_agent(db_path: &Path) -> Result<(), String> {
    let val = query_daemon(db_path, &json!({"ping": true}), Duration::from_millis(500)).await?;
    if val["ok"] != true || val["daemon"] != "rust" {
        return Err("invalid browsehub-worker daemon response".to_string());
    }
    Ok(())
}

async fn fetch_local_proxy_port(db_path: &Path, name: &str) -> Result<Option<u16>, String> {
    let val = query_daemon(
        db_path,
        &json!({"local_proxy": name}),
        Duration::from_millis(300),
    )
    .await?;
    Ok(val["port"]
        .as_u64()
        .and_then(|port| u16::try_from(port).ok()))
}

pub async fn doctor(db: &mut SqliteConnection, db_path: &Path, browser: &Path) -> Result<Value> {
    doctor_with_config(db, db_path, browser, &ProfileConfig::from_env()).await
}

pub async fn doctor_with_config(
    db: &mut SqliteConnection,
    db_path: &Path,
    browser: &Path,
    cfg: &ProfileConfig,
) -> Result<Value> {
    let mut issues = Vec::new();
    let mut warnings = Vec::new();

    let browser_ok = browser.is_file();
    if !browser_ok {
        issues.push(format!(
            "Browser executable not found at {}",
            browser.display()
        ));
    }

    let policy = inspect_managed_policy_with_config(&cfg.managed_policy_path, cfg);
    let policy_ok = policy.installed;
    let policy_valid = policy.valid;
    if let Some(msg) = policy.warning_summary() {
        warnings.push(msg);
    }

    let sync_ping = ping_sync_agent(db_path).await;
    let sync_agent_ok = sync_ping.is_ok();
    if let Err(err) = sync_ping {
        issues.push(format!("browsehub-worker daemon is not responding: {err}"));
    }

    let profiles = list_with_config(db, db_path, cfg).await?;
    let profile_items = profiles.as_array().cloned().unwrap_or_default();
    let total_profiles = profile_items.len();
    let running_profiles = profile_items
        .iter()
        .filter(|p| p["running"].as_bool().unwrap_or(false))
        .count();
    let connected_map: HashMap<String, bool> = profile_items
        .iter()
        .filter_map(|p| {
            Some((
                p["name"].as_str()?.to_string(),
                p["connected"].as_bool().unwrap_or(false),
            ))
        })
        .collect();
    let expected_ext_version = cfg.expected_extension_version();
    let mut extension_versions_ok = true;
    for p in &profile_items {
        let name = p["name"].as_str().unwrap_or("unknown");
        if let Some(actual) = p["extensionVersion"].as_str()
            && actual != expected_ext_version
        {
            extension_versions_ok = false;
            warnings.push(format!(
                "profile '{name}': extension version mismatch (installed v{actual}, expected v{expected_ext_version})"
            ));
        }
    }
    let connected_profiles = connected_map.values().filter(|v| **v).count();
    let mut native_host_issues = Vec::new();
    for name in connected_map.keys() {
        native_host_issues.extend(inspect_profile_native_host(db_path, name, cfg));
    }
    let profile_native_hosts_ok = native_host_issues.is_empty();
    for msg in &native_host_issues {
        issues.push(msg.clone());
    }
    if total_profiles == 0 {
        issues.push(
            "No browser profiles created yet (sync with server or run `profile-create`)."
                .to_string(),
        );
    } else if connected_profiles == 0 {
        issues.push("No browser profiles are connected via the extension.".to_string());
    }

    let proxies = proxy_status(db).await?;
    let proxy_items = proxies.as_array().cloned().unwrap_or_default();
    let mut synced_proxies = 0_usize;
    let mut ready_profiles = 0_usize;
    let mut profile_issues = Vec::new();
    for p in &proxy_items {
        let name = p["profile"].as_str().unwrap_or("unknown");
        let route_ref = p["route_ref"].as_str().unwrap_or("none");
        let mode = p["mode"].as_str().unwrap_or("blocked");
        let status = p["apply_status"].as_str().unwrap_or("unknown");
        let apply_err = p["apply_error"].as_str().unwrap_or("");
        let connected = connected_map.get(name).copied().unwrap_or(false);
        let gen_match = p["desired_generation"].is_string()
            && p["applied_generation"] == p["desired_generation"];
        let is_synced = matches!(mode, "proxy" | "direct") && status == "applied" && gen_match;
        if is_synced {
            synced_proxies += 1;
        }
        if is_synced && connected {
            ready_profiles += 1;
        } else {
            let reason = if !connected {
                format!(
                    "profile '{name}' (route={route_ref}): browser closed or extension disconnected (status={status})"
                )
            } else if status == "proxy_auth_failed" {
                format!(
                    "profile '{name}' (route={route_ref}): upstream proxy HTTP 407 auth failed ({apply_err})"
                )
            } else if status == "proxy_conflict" {
                format!(
                    "profile '{name}' (route={route_ref}): proxy configuration conflict ({apply_err})"
                )
            } else if mode == "blocked" || status == "blocked" {
                format!("profile '{name}' (route={route_ref}): fail-closed blocked ({apply_err})")
            } else {
                format!(
                    "profile '{name}' (route={route_ref}): proxy out of sync (status={status}, desired={:?}, applied={:?})",
                    p["desired_generation"].as_str(),
                    p["applied_generation"].as_str()
                )
            };
            profile_issues.push(reason.clone());
            warnings.push(reason);
        }
    }

    if proxy_items.is_empty() {
        issues.push("Proxy sync with control server has not completed yet (bh_local_profile_proxies is empty).".to_string());
    } else if ready_profiles == 0 {
        issues.push("No connected profile has a confirmed up-to-date proxy binding.".to_string());
    }

    let ready = browser_ok && sync_agent_ok && profile_native_hosts_ok && ready_profiles > 0;
    Ok(json!({
        "ready": ready,
        "checks": {
            "browser_installed": browser_ok,
            "managed_policy_installed": policy_ok,
            "managed_policy_valid": policy_valid,
            "managed_policy_issues": policy.issues,
            "expected_extension_version": expected_ext_version,
            "extension_versions_ok": extension_versions_ok,
            "profile_native_hosts_ok": profile_native_hosts_ok,
            "sync_agent_running": sync_agent_ok,
            "profiles_total": total_profiles,
            "profiles_running": running_profiles,
            "profiles_connected": connected_profiles,
            "profiles_ready": ready_profiles,
            "proxies_managed": proxy_items.len(),
            "proxies_synced": synced_proxies,
        },
        "issues": issues,
        "warnings": warnings,
        "profile_issues": profile_issues,
    }))
}

async fn query_daemon(db_path: &Path, req: &Value, timeout: Duration) -> Result<Value, String> {
    local_control::query(db_path, req, timeout)
        .await
        .map_err(|error| format!("{error:#}"))
}

async fn fetch_live_proxy_from_agent(
    db_path: &Path,
    name: &str,
) -> std::result::Result<Option<Value>, String> {
    let val = query_daemon(
        db_path,
        &json!({"profile": name}),
        Duration::from_millis(500),
    )
    .await?;
    if val.is_null() {
        return Ok(None);
    }
    if !val.is_object() {
        return Err("invalid proxy configuration payload from daemon".to_string());
    }
    Ok(Some(val))
}

async fn fetch_download_poll_from_daemon(
    db_path: &Path,
    name: &str,
    allow_job: bool,
) -> (Value, Vec<i64>) {
    match query_daemon(
        db_path,
        &json!({"download_poll": name, "allow_job": allow_job}),
        Duration::from_millis(500),
    )
    .await
    {
        Ok(val) if val.is_object() => {
            let job = val.get("downloadJob").cloned().unwrap_or(Value::Null);
            let cleanups = val
                .get("cleanupDownloadIds")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default();
            (job, cleanups)
        }
        _ => (Value::Null, Vec::new()),
    }
}

fn read_message(input: &mut impl Read) -> Result<Option<Value>> {
    let mut len = [0; 4];
    if input.read(&mut len[..1])? == 0 {
        return Ok(None);
    }
    input.read_exact(&mut len[1..])?;
    let size = u32::from_ne_bytes(len) as usize;
    ensure!(
        (1..=8 * 1024 * 1024).contains(&size),
        "invalid native message length: {size} bytes (expected 1..=8388608)"
    );
    let mut bytes = vec![0; size];
    input.read_exact(&mut bytes)?;
    Ok(Some(serde_json::from_slice(&bytes)?))
}

async fn handle(
    db: &mut SqliteConnection,
    path: &Path,
    name: &str,
    msg: &Value,
    cfg: &ProfileConfig,
) -> Result<Value> {
    match msg["method"].as_str() {
        Some("status") => {
            let proxy_row = sqlx::query(
                "SELECT route_ref, desired_generation, applied_generation, apply_status, apply_error, mode, force_revoke
                 FROM bh_local_profile_proxies WHERE profile=?",
            )
            .bind(name)
            .fetch_optional(&mut *db)
            .await?;

            let has_active_in_progress = msg["hasActiveTask"].as_bool().unwrap_or(false);

            let mut desired_proxy = Value::Null;
            let mut proxy_info = json!({"status": "unmanaged"});
            let mut allow_work = true;

            if let Some(pr) = proxy_row {
                let desired_gen: Option<String> = pr.try_get("desired_generation")?;
                let applied_gen: Option<String> = pr.try_get("applied_generation")?;
                let mut status_str: String = pr.try_get("apply_status")?;
                let mut error_str: Option<String> = pr.try_get("apply_error")?;
                let mode_str: String = pr.try_get("mode")?;
                let force_revoke = pr.try_get::<i64, _>("force_revoke")? != 0;

                let ext_has_active_proxy = msg["hasActiveProxy"].as_bool();
                let ext_applied_gen = msg["appliedGeneration"].as_str();
                let ext_active_port = msg["activeProxyPort"].as_u64();
                let daemon_port_changed = mode_str == "proxy"
                    && status_str == "applied"
                    && applied_gen == desired_gen
                    && ext_active_port.is_some()
                    && matches!(fetch_local_proxy_port(path, name).await,
                        Ok(Some(daemon_p)) if Some(u64::from(daemon_p)) != ext_active_port);
                let needs_ram_rehydrate = mode_str == "proxy"
                    && status_str == "applied"
                    && applied_gen == desired_gen
                    && desired_gen.is_some()
                    && (daemon_port_changed
                        || ext_has_active_proxy == Some(false)
                        || (ext_has_active_proxy.is_some()
                            && ext_applied_gen != desired_gen.as_deref()));

                let same_gen_terminal_failure = applied_gen == desired_gen
                    && matches!(
                        status_str.as_str(),
                        "proxy_auth_failed" | "proxy_conflict" | "apply_failed"
                    );

                let target_status = if matches!(mode_str.as_str(), "proxy" | "direct") {
                    "applied"
                } else {
                    "blocked"
                };

                let needs_apply = desired_gen.is_some()
                    && (needs_ram_rehydrate
                        || (!same_gen_terminal_failure
                            && (applied_gen != desired_gen || status_str != target_status)));

                let leaving_blocked =
                    matches!(mode_str.as_str(), "proxy" | "direct") && status_str == "blocked";

                if needs_apply {
                    if has_active_in_progress
                        && !force_revoke
                        && !needs_ram_rehydrate
                        && applied_gen.is_some()
                        && status_str != "blocked"
                    {
                        sqlx::query("UPDATE bh_local_profile_proxies SET apply_status='pending_drain', updated_at=unixepoch() WHERE profile=?")
                            .bind(name)
                            .execute(&mut *db)
                            .await?;
                        status_str = "pending_drain".to_string();
                    } else {
                        match fetch_live_proxy_from_agent(path, name).await {
                            Ok(Some(mut live)) => {
                                let live_gen_matches = desired_gen.is_some()
                                    && live["generation"].as_str() == desired_gen.as_deref();
                                if live_gen_matches {
                                    if (needs_ram_rehydrate || leaving_blocked)
                                        && let Some(obj) = live.as_object_mut()
                                    {
                                        obj.insert("force_reapply".to_string(), json!(true));
                                    }
                                    desired_proxy = live;
                                } else if mode_str == "blocked" {
                                    desired_proxy = json!({
                                        "generation": desired_gen,
                                        "mode": "blocked",
                                        "block_reason": error_str.clone().unwrap_or_else(|| "route_blocked".to_string()),
                                        "force_revoke": true
                                    });
                                } else {
                                    error_str = Some(format!(
                                        "daemon returned stale proxy generation for profile '{name}' (expected {:?}, got {:?})",
                                        desired_gen.as_deref(),
                                        live["generation"].as_str()
                                    ));
                                }
                            }
                            Ok(None) => {
                                if mode_str == "blocked" {
                                    desired_proxy = json!({
                                        "generation": desired_gen,
                                        "mode": "blocked",
                                        "block_reason": error_str.clone().unwrap_or_else(|| "route_blocked".to_string()),
                                        "force_revoke": true
                                    });
                                } else if error_str.is_none() {
                                    error_str = Some(format!(
                                        "profile '{name}' is not in daemon memory; waiting for next sync cycle"
                                    ));
                                }
                            }
                            Err(sock_err) => {
                                if mode_str == "blocked" {
                                    desired_proxy = json!({
                                        "generation": desired_gen,
                                        "mode": "blocked",
                                        "block_reason": error_str.clone().unwrap_or_else(|| "route_blocked".to_string()),
                                        "force_revoke": true
                                    });
                                } else {
                                    desired_proxy = json!({
                                        "generation": "transient:sync_agent_unavailable",
                                        "mode": "blocked",
                                        "block_reason": "sync_agent_unavailable",
                                        "force_revoke": true,
                                        "force_reapply": true
                                    });
                                    error_str = Some(sock_err);
                                }
                            }
                        }
                    }
                }

                allow_work = (matches!(mode_str.as_str(), "proxy" | "direct")
                    && status_str == "applied"
                    && applied_gen == desired_gen
                    && !needs_ram_rehydrate)
                    || (status_str == "pending_drain" && has_active_in_progress && !force_revoke);

                proxy_info = json!({
                    "route_ref": pr.try_get::<Option<String>, _>("route_ref")?,
                    "desired_generation": desired_gen,
                    "applied_generation": applied_gen,
                    "status": status_str,
                    "error": error_str,
                    "mode": mode_str,
                });
            }

            let (download_job, cleanup_download_ids) =
                fetch_download_poll_from_daemon(path, name, allow_work).await;
            let expected_ver = cfg.expected_extension_version();
            let reported_ver = msg["extensionVersion"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if let Some(ref ver) = reported_ver {
                ensure_extension_version_column(db).await;
                let _ =
                    sqlx::query("UPDATE bh_local_profiles SET extension_version=? WHERE name=?")
                        .bind(ver)
                        .bind(name)
                        .execute(&mut *db)
                        .await;
            }
            let ver_up_to_date = reported_ver.as_deref().map(|v| v == expected_ver);
            let policy = inspect_managed_policy_with_config(&cfg.managed_policy_path, cfg);
            Ok(json!({
                "profile": name,
                "downloadJob": download_job,
                "cleanupDownloadIds": cleanup_download_ids,
                "proxy": proxy_info,
                "desiredProxy": desired_proxy,
                "managedPolicy": {
                    "ok": policy.valid,
                    "installed": policy.installed,
                    "warning": policy.warning_summary(),
                },
                "extensionVersionCheck": {
                    "expected": expected_ver,
                    "actual": reported_ver,
                    "upToDate": ver_up_to_date,
                }
            }))
        }
        Some("proxy_ack") => {
            let raw_status = msg["status"]
                .as_str()
                .with_context(|| format!("missing status in proxy_ack for profile '{name}'"))?;
            let incoming_gen = msg["generation"].as_str();
            let is_transient = incoming_gen.is_some_and(|g| g.starts_with("transient:"));
            let err_str: Option<String> = msg["error"].as_str().map(|s| {
                if s.chars().count() > 255 {
                    s.chars().take(255).collect()
                } else {
                    s.to_string()
                }
            });
            let current = sqlx::query(
                "SELECT desired_generation, applied_generation, apply_status FROM bh_local_profile_proxies WHERE profile=?",
            )
            .bind(name)
            .fetch_optional(&mut *db)
            .await?;

            let desired_gen = match &current {
                Some(row) => row.try_get::<Option<String>, _>("desired_generation")?,
                None => None,
            };
            let matches_blocked_desired = incoming_gen.is_some()
                && desired_gen.as_deref().is_some_and(is_blocked_generation)
                && incoming_gen == desired_gen.as_deref();
            let status_str = if raw_status == "revoked"
                && (matches_blocked_desired
                    || (is_transient && incoming_gen.is_some_and(is_blocked_generation)))
            {
                "blocked"
            } else {
                raw_status
            };
            ensure!(
                matches!(
                    status_str,
                    "applied" | "blocked" | "proxy_auth_failed" | "proxy_conflict" | "apply_failed"
                ),
                "invalid proxy_ack status {raw_status:?} for profile '{name}'"
            );

            if is_transient {
                let prev_gen: Option<String> = match &current {
                    Some(row) => row.try_get("applied_generation")?,
                    None => None,
                };
                sqlx::query(
                    "UPDATE bh_local_profile_proxies
                     SET apply_status = ?,
                         apply_error = ?,
                         updated_at = unixepoch()
                     WHERE profile = ?",
                )
                .bind(status_str)
                .bind(err_str.as_deref())
                .bind(name)
                .execute(&mut *db)
                .await?;
                return Ok(json!({
                    "stale": false,
                    "transient": true,
                    "applied_generation": prev_gen,
                    "status": status_str
                }));
            }

            if let Some(row) = current {
                let prev_gen: Option<String> = row.try_get("applied_generation")?;
                if !matches_blocked_desired {
                    if let Some(dg) = desired_gen.as_deref()
                        && is_blocked_generation(dg)
                        && status_str == "applied"
                    {
                        return Ok(json!({
                            "stale": true,
                            "applied_generation": prev_gen,
                            "status": row.try_get::<String, _>("apply_status")?,
                        }));
                    }
                    if let (Some(inc), Some(prev)) = (
                        parse_gen_tuple(incoming_gen),
                        parse_gen_tuple(prev_gen.as_deref()),
                    ) && inc < prev
                    {
                        return Ok(json!({"stale": true, "applied_generation": prev_gen}));
                    }
                }
            }

            sqlx::query(
                "UPDATE bh_local_profile_proxies
                 SET applied_generation = COALESCE(?, applied_generation),
                     apply_status = ?,
                     apply_error = ?,
                     applied_at = CASE WHEN ? IN ('applied','blocked') THEN unixepoch() ELSE applied_at END,
                     updated_at = unixepoch()
                 WHERE profile = ?",
            )
            .bind(incoming_gen)
            .bind(status_str)
            .bind(err_str.as_deref())
            .bind(status_str)
            .bind(name)
            .execute(&mut *db)
            .await?;
            Ok(json!({"stale": false, "applied_generation": incoming_gen, "status": status_str}))
        }
        Some("session_cookies") => {
            let mut forwarded = msg.clone();
            if let Some(obj) = forwarded.as_object_mut() {
                obj.insert("profile".to_string(), json!(name));
                obj.remove("id");
            }
            query_daemon(
                path,
                &json!({"session_cookies": forwarded}),
                Duration::from_secs(5),
            )
            .await
            .map_err(|e| anyhow::anyhow!(e))
        }
        Some(
            method @ ("download_headers"
            | "download_progress"
            | "download_need_challenge"
            | "download_done"
            | "download_tier2_complete"
            | "download_failed"),
        ) => {
            let job_id = msg["job_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .with_context(|| format!("missing job_id in {method} for profile '{name}'"))?;
            let mut forwarded = msg.clone();
            if let Some(obj) = forwarded.as_object_mut() {
                obj.insert("profile".to_string(), json!(name));
                obj.insert("job_id".to_string(), json!(job_id));
                obj.remove("id");
            }
            let timeout = Duration::from_secs(10);
            query_daemon(path, &json!({"download_event": forwarded}), timeout)
                .await
                .map_err(|e| anyhow::anyhow!(e))
        }
        other => bail!("unknown native-host operation {other:?} on profile '{name}'"),
    }
}

pub async fn serve(db: &mut SqliteConnection, path: &Path, name: &str, origin: &str) -> Result<()> {
    serve_with_config(db, path, name, origin, &ProfileConfig::from_env()).await
}

pub async fn serve_with_config(
    db: &mut SqliteConnection,
    path: &Path,
    name: &str,
    origin: &str,
    cfg: &ProfileConfig,
) -> Result<()> {
    ensure!(
        origin == cfg.extension_origin,
        "unexpected extension origin {origin:?} for profile '{name}'"
    );
    registered(db, name).await?;
    let token: String = sqlx::query_scalar("SELECT hex(randomblob(16))")
        .fetch_one(&mut *db)
        .await?;
    let session = format!("{}:{token}", std::process::id());
    sqlx::query("UPDATE bh_local_profiles SET session=?,seen=unixepoch() WHERE name=?")
        .bind(&session)
        .bind(name)
        .execute(&mut *db)
        .await?;
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    let mut last_seen_update: Option<Instant> = Some(Instant::now());
    let result: Result<()> = async {
        while let Some(msg) = read_message(&mut input)? {
            let should_bump_seen =
                last_seen_update.is_none_or(|t| t.elapsed() >= Duration::from_secs(10));
            if should_bump_seen {
                let alive = sqlx::query(
                    "UPDATE bh_local_profiles SET seen=unixepoch() WHERE name=? AND session=?",
                )
                .bind(name)
                .bind(&session)
                .execute(&mut *db)
                .await?;
                ensure!(
                    alive.rows_affected() == 1,
                    "native-host connection for profile '{name}' was replaced by a newer browser session"
                );
                last_seen_update = Some(Instant::now());
            } else {
                let owns_session: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM bh_local_profiles WHERE name=? AND session=?)",
                )
                .bind(name)
                .bind(&session)
                .fetch_one(&mut *db)
                .await?;
                ensure!(
                    owns_session,
                    "native-host connection for profile '{name}' was replaced by a newer browser session"
                );
            }
            let reply = match handle(db, path, name, &msg, cfg).await {
                Ok(data) => json!({"id": msg["id"], "data": data}),
                Err(error) => json!({"id": msg["id"], "error": error.to_string()}),
            };
            let bytes = serde_json::to_vec(&reply)?;
            ensure!(
                bytes.len() <= 1024 * 1024,
                "native-host response too large ({} bytes > 1048576) on profile '{name}'",
                bytes.len()
            );
            output.write_all(&(bytes.len() as u32).to_ne_bytes())?;
            output.write_all(&bytes)?;
            output.flush()?;
        }
        Ok(())
    }
    .await;
    sqlx::query("UPDATE bh_local_profiles SET session=NULL WHERE name=? AND session=?")
        .bind(name)
        .bind(&session)
        .execute(db)
        .await?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_generation_suffixes_match_the_control_plane() {
        // Suffixes WorkstationSyncService::isBlockedGeneration() emits; a missing one here would
        // let a blocked profile be treated as applied for the same tuple.
        for suffix in [
            "disabled",
            "removed_from_profile",
            "endpoint_retired",
            "unbound",
            "route_missing",
            "direct_forbidden",
            "unsupported_protocol",
            "unhealthy",
            "secret_unavailable",
            "secret_missing",
            "route_blocked",
        ] {
            assert!(
                is_blocked_generation(&format!("b3:r2:e1:c4:{suffix}")),
                "{suffix} must be a blocked generation"
            );
        }
        assert!(!is_blocked_generation("b3:r2:e1:c4"));
        assert!(!is_blocked_generation("b3:r2:direct"));
        assert!(!is_blocked_generation("b3:direct"));
    }

    #[test]
    fn reconciles_tier2_download_preferences_without_clobbering_unrelated_or_safebrowsing_keys() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("worker.sqlite");
        let root = profile_root(&db, "pxm-1");
        let prefs_path = root.join("data/Default/Preferences");
        fs::create_dir_all(prefs_path.parent().unwrap()).unwrap();
        let existing = json!({
            "browser": {
                "show_home_button": true,
                "custom_flag": "keep-me"
            },
            "download": {
                "default_directory": "/home/user/Downloads",
                "prompt_for_download": true,
                "extensions_to_open": "pdf"
            },
            "safebrowsing": {
                "enabled": true,
                "enhanced": true
            },
            "profile": {
                "name": "Operator Profile"
            }
        });
        fs::write(&prefs_path, serde_json::to_vec_pretty(&existing).unwrap()).unwrap();

        ensure_profile_download_preferences(&db, "pxm-1").unwrap();

        let updated: Value = serde_json::from_slice(&fs::read(&prefs_path).unwrap()).unwrap();
        let expected_dl_dir = root.join("downloads");
        assert_eq!(
            updated["download"]["default_directory"],
            json!(expected_dl_dir)
        );
        assert_eq!(updated["download"]["prompt_for_download"], json!(false));
        assert_eq!(updated["download"]["extensions_to_open"], json!("pdf"));
        assert_eq!(updated["safebrowsing"]["enabled"], json!(true));
        assert_eq!(updated["safebrowsing"]["enhanced"], json!(true));
        assert_eq!(updated["browser"]["show_home_button"], json!(true));
        assert_eq!(updated["browser"]["custom_flag"], json!("keep-me"));
        assert_eq!(updated["browser"]["check_default_browser"], json!(false));
        assert_eq!(updated["profile"]["name"], json!("Operator Profile"));
        assert_eq!(
            updated["profile"]["default_content_setting_values"]["notifications"],
            json!(2)
        );
        assert_eq!(
            updated["profile"]["default_content_setting_values"]["popups"],
            json!(2)
        );
        assert_eq!(updated["translate"]["enabled"], json!(false));
        assert_eq!(updated["net"]["network_prediction_options"], json!(2));
        assert_eq!(updated["background_mode"]["enabled"], json!(false));
        assert!(is_profile_tier2_download_dir_effective(&db, "pxm-1"));
    }

    #[test]
    fn build_launch_args_includes_optimization_flags_without_headless_or_automation() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("worker.sqlite");
        let args = build_launch_args(&db, "pxm-opt", true, Ok(Some(18080)), false).unwrap();

        for required in [
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-networking",
            "--disable-component-update",
            "--disable-sync",
            "--disable-notifications",
            "--mute-audio",
            "--disable-gpu",
            "--disable-dev-shm-usage",
            "--disk-cache-size=33554432",
            "--media-cache-size=8388608",
            "--proxy-server=http://127.0.0.1:18080",
            "about:blank",
        ] {
            assert!(
                args.iter().any(|a| a == required),
                "missing expected launch flag: {required}"
            );
        }
        for forbidden in ["--headless", "--enable-automation", "--disable-extensions"] {
            assert!(
                !args.iter().any(|a| a.starts_with(forbidden)),
                "forbidden launch flag present: {forbidden}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn preferences_reconciliation_fails_closed_without_overwriting_corrupt_json_or_running_profile()
    {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("worker.sqlite");
        let root = profile_root(&db, "pxm-2");
        let prefs_path = root.join("data/Default/Preferences");
        fs::create_dir_all(prefs_path.parent().unwrap()).unwrap();

        let corrupt = b"{not valid json!!!";
        fs::write(&prefs_path, corrupt).unwrap();
        assert!(ensure_profile_download_preferences(&db, "pxm-2").is_err());
        assert_eq!(fs::read(&prefs_path).unwrap(), corrupt);
        assert!(!is_profile_tier2_download_dir_effective(&db, "pxm-2"));

        fs::write(&prefs_path, b"[1,2,3]").unwrap();
        assert!(ensure_profile_download_preferences(&db, "pxm-2").is_err());
        assert_eq!(fs::read(&prefs_path).unwrap(), b"[1,2,3]");

        let valid_old = json!({"download": {"default_directory": "/tmp/other"}});
        let valid_bytes = serde_json::to_vec_pretty(&valid_old).unwrap();
        fs::write(&prefs_path, &valid_bytes).unwrap();
        let lock_path = root.join("data/SingletonLock");
        std::os::unix::fs::symlink(format!("localhost-{}", std::process::id()), &lock_path)
            .unwrap();
        assert!(ensure_profile_download_preferences(&db, "pxm-2").is_err());
        assert_eq!(fs::read(&prefs_path).unwrap(), valid_bytes);
        assert!(!is_profile_tier2_download_dir_effective(&db, "pxm-2"));
    }

    #[cfg(unix)]
    #[test]
    fn inspect_managed_policy_validates_missing_invalid_and_valid_files() {
        let dir = tempfile::tempdir().unwrap();
        let policy_path = dir.path().join("browsehub-extension.json");
        let cfg = ProfileConfig::from_env();

        let missing = inspect_managed_policy_with_config(&policy_path, &cfg);
        assert!(!missing.installed);
        assert!(!missing.valid);
        assert!(missing.warning_summary().is_some());

        fs::write(&policy_path, "{invalid json").unwrap();
        let broken = inspect_managed_policy_with_config(&policy_path, &cfg);
        assert!(broken.installed);
        assert!(!broken.valid);
        assert!(
            broken
                .issues
                .iter()
                .any(|i| i.contains("invalid policy JSON"))
        );

        let wrong_id = json!({
            "ExtensionInstallForcelist": ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa;https://example.test/updates.xml"],
            "NativeMessagingAllowlist": [cfg.native_host_name],
            "WebRtcIPHandling": "disable_non_proxied_udp",
            "QuicAllowed": false,
            "DnsOverHttpsMode": "off"
        });
        fs::write(&policy_path, serde_json::to_vec_pretty(&wrong_id).unwrap()).unwrap();
        let mismatch = inspect_managed_policy_with_config(&policy_path, &cfg);
        assert!(mismatch.installed);
        assert!(!mismatch.valid);
        assert!(
            mismatch
                .issues
                .iter()
                .any(|i| i.contains(&cfg.extension_id))
        );

        let valid_policy = json!({
            "ExtensionInstallForcelist": [format!("{};https://example.test/updates.xml", cfg.extension_id)],
            "NativeMessagingAllowlist": [cfg.native_host_name],
            "WebRtcIPHandling": "disable_non_proxied_udp",
            "QuicAllowed": false,
            "DnsOverHttpsMode": "off"
        });
        fs::write(
            &policy_path,
            serde_json::to_vec_pretty(&valid_policy).unwrap(),
        )
        .unwrap();
        let ok = inspect_managed_policy_with_config(&policy_path, &cfg);
        assert!(ok.installed);
        assert!(ok.valid);
        assert!(ok.extension_updates_enabled);
        assert!(ok.issues.is_empty());
        assert!(ok.warning_summary().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn detached_profile_supervisor_enforces_singleton_and_max_open_limit() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("worker.sqlite");
        let fake_browser = dir.path().join("fake-browser.sh");
        fs::write(&fake_browser, "#!/bin/sh\nsleep 30\n").unwrap();
        fs::set_permissions(&fake_browser, fs::Permissions::from_mode(0o755)).unwrap();

        let started = spawn_detached_profile(&db, "p-1", &fake_browser, false, Ok(None), 1)
            .expect("first start should succeed");
        assert_eq!(started["status"], "started");
        let pid = started["pid"].as_u64().unwrap() as u32;
        assert!(detect_running_browser(&db, "p-1").is_some());

        let again = spawn_detached_profile(&db, "p-1", &fake_browser, false, Ok(None), 1)
            .expect("second start should return already_running");
        assert_eq!(again["status"], "already_running");
        assert_eq!(again["pid"].as_u64().unwrap() as u32, pid);

        let limit_err = spawn_detached_profile(&db, "p-2", &fake_browser, false, Ok(None), 1);
        assert!(limit_err.is_err());

        let stopped = stop_profile_process(&db, "p-1").expect("stop should succeed");
        assert_eq!(stopped["status"], "stopped");
        assert!(detect_running_browser(&db, "p-1").is_none());

        let stopped_again = stop_profile_process(&db, "p-1").expect("second stop should succeed");
        assert_eq!(stopped_again["status"], "already_stopped");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_registers_primary_and_alias_native_host_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("worker.sqlite");
        let mut db = crate::state_db::connect(&db_path, true).await.unwrap();
        crate::state_db::init_schema_with_legacy(&mut db, None)
            .await
            .unwrap();

        let cfg = ProfileConfig {
            extension_id: "dppclpdomednagohpngppiegpldkpofa".to_string(),
            extension_origin: "chrome-extension://dppclpdomednagohpngppiegpldkpofa/".to_string(),
            native_host_name: "org.axiomasoft.browsehub".to_string(),
            native_host_aliases: vec!["org.legacy.alias".to_string()],
            managed_policy_path: dir.path().join("policy.json"),
            expected_extension_version: Some("1.3.0".to_string()),
            extension_dir: Some(dir.path().join("ext")),
        };

        create_with_config(&mut db, &db_path, "prof-1", &cfg)
            .await
            .unwrap();

        let root = profile_root(&db_path, "prof-1");
        assert!(
            root.join("data/NativeMessagingHosts/org.axiomasoft.browsehub.json")
                .is_file()
        );
        assert!(
            root.join("data/NativeMessagingHosts/org.legacy.alias.json")
                .is_file()
        );
        assert!(inspect_profile_native_host(&db_path, "prof-1", &cfg).is_empty());
    }

    #[test]
    fn parses_and_compares_structured_generations() {
        assert_eq!(
            compare_generations("b14:r3:e2:c3", "b14:r3:e2:c2"),
            Some(std::cmp::Ordering::Greater)
        );
        assert_eq!(
            compare_generations("b9:r10:e1:c1", "b10:r1:e1:c1"),
            Some(std::cmp::Ordering::Less)
        );
        assert_eq!(
            compare_generations("b2:r1:e1:c1:reason_a", "b2:r1:e1:c1:reason_b"),
            Some(std::cmp::Ordering::Equal)
        );
    }
}

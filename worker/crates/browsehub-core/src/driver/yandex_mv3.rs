use anyhow::Result;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use super::{
    BoxFuture, BrowserDriver, DriverDownloadOutcome, DriverDownloadRequest, DriverKind,
    DriverProfileContext, DriverProfileHealth, ProxyApplyOutcome,
};
use crate::profiles::{self, ProfileConfig};

/// Concrete `BrowserDriver` wrapping Yandex Browser + MV3 extension + Native Messaging.
pub struct YandexMv3Driver {
    browser_bin: PathBuf,
    profile_config: ProfileConfig,
}

impl YandexMv3Driver {
    pub fn new(browser_bin: PathBuf) -> Self {
        Self::with_config(browser_bin, ProfileConfig::from_env())
    }

    pub fn with_config(browser_bin: PathBuf, profile_config: ProfileConfig) -> Self {
        Self {
            browser_bin,
            profile_config,
        }
    }

    pub fn browser_bin(&self) -> &Path {
        &self.browser_bin
    }
}

impl BrowserDriver for YandexMv3Driver {
    fn kind(&self) -> DriverKind {
        DriverKind::YandexMv3
    }

    fn requires_mv3_extension(&self) -> bool {
        true
    }

    fn provision_profile<'a>(
        &'a self,
        ctx: &'a DriverProfileContext,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            let db_path = ctx.db_path.clone();
            let profile = ctx.profile.clone();
            tokio::task::spawn_blocking(move || {
                profiles::ensure_profile_download_preferences(&db_path, &profile)?;
                Ok(json!({
                    "driver": DriverKind::YandexMv3.as_str(),
                    "profile": profile,
                    "provisioned": true,
                }))
            })
            .await?
        })
    }

    fn start_profile<'a>(
        &'a self,
        ctx: &'a DriverProfileContext,
        local_proxy: std::result::Result<Option<u16>, String>,
        max_open: usize,
    ) -> BoxFuture<'a, Result<Value>> {
        let browser_bin = self.browser_bin.clone();
        Box::pin(async move {
            let db_path = ctx.db_path.clone();
            let profile = ctx.profile.clone();
            let managed = ctx.managed;
            tokio::task::spawn_blocking(move || {
                profiles::spawn_detached_profile(
                    &db_path,
                    &profile,
                    &browser_bin,
                    managed,
                    local_proxy,
                    max_open,
                )
            })
            .await?
        })
    }

    fn stop_profile<'a>(
        &'a self,
        db_path: &'a Path,
        profile: &'a str,
    ) -> BoxFuture<'a, Result<Value>> {
        let db_path = db_path.to_path_buf();
        let profile = profile.to_string();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || profiles::stop_profile_process(&db_path, &profile))
                .await?
        })
    }

    fn inspect_profile<'a>(
        &'a self,
        db_path: &'a Path,
        profile: &'a str,
    ) -> BoxFuture<'a, DriverProfileHealth> {
        let running_info = profiles::detect_running_browser(db_path, profile);
        Box::pin(async move {
            DriverProfileHealth {
                driver_kind: DriverKind::YandexMv3,
                running: running_info.is_some(),
                // True extension connectivity is tracked in SQLite `bh_local_profiles`.
                connected: running_info.is_some(),
                pid: running_info.as_ref().map(|info| info.pid),
                detail: None,
            }
        })
    }

    fn apply_proxy_state<'a>(
        &'a self,
        _profile: &'a str,
        _generation: &'a str,
        _mode: &'a str,
        _local_proxy_port: Option<u16>,
    ) -> BoxFuture<'a, Result<ProxyApplyOutcome>> {
        Box::pin(async move { Ok(ProxyApplyOutcome::DeferredToExtension) })
    }

    fn execute_download<'a>(
        &'a self,
        _req: DriverDownloadRequest,
    ) -> BoxFuture<'a, Result<DriverDownloadOutcome>> {
        Box::pin(async move { Ok(DriverDownloadOutcome::DeferredToExtension) })
    }

    fn doctor_checks<'a>(&'a self, _db_path: &'a Path) -> BoxFuture<'a, Value> {
        let browser = self.browser_bin.clone();
        let cfg = self.profile_config.clone();
        Box::pin(async move {
            let policy =
                profiles::inspect_managed_policy_with_config(&cfg.managed_policy_path, &cfg);
            json!({
                "driver": DriverKind::YandexMv3.as_str(),
                "browser_path": browser,
                "browser_exists": browser.is_file(),
                "managed_policy_valid": policy.valid,
                "managed_policy_warning": policy.warning_summary(),
            })
        })
    }
}

mod daemon;

use anyhow::{Context, Result, bail, ensure};
use browsehub_core::{driver, env, os, profiles, state_db};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use sqlx::Connection;
use std::{io::Read, path::PathBuf};

#[derive(Parser)]
#[command(name = "browsehub-worker", version)]
struct Cli {
    /// Path to the worker SQLite state database in a private local directory.
    #[arg(long)]
    db: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

fn default_browser() -> PathBuf {
    #[cfg(unix)]
    return PathBuf::from("/usr/bin/yandex-browser");
    #[cfg(windows)]
    {
        let paths = ["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"]
            .into_iter()
            .filter_map(env::platform_dir)
            .map(|dir| dir.join("Yandex/YandexBrowser/Application/browser.exe"));
        paths
            .into_iter()
            .find(|path| path.is_file())
            .unwrap_or_else(|| {
                PathBuf::from(r"C:\Program Files\Yandex\YandexBrowser\Application\browser.exe")
            })
    }
}

#[derive(Subcommand)]
enum Command {
    /// Create an isolated browser user-data directory and register its native host.
    ProfileCreate { name: String },
    /// Open the dedicated profile in the regular desktop browser (foreground, interactive).
    ProfileOpen {
        name: String,
        #[arg(long, default_value_os_t = default_browser())]
        browser: PathBuf,
    },
    /// Start a managed browser profile via the running daemon (detached, idempotent singleton).
    ProfileStart {
        name: Option<String>,
        #[arg(long, default_value_t = false)]
        all: bool,
    },
    /// Stop a managed browser profile via the running daemon.
    ProfileStop {
        name: Option<String>,
        #[arg(long, default_value_t = false)]
        all: bool,
    },
    /// Report which registered profiles have a live extension connection.
    Profiles,
    /// Record non-secret desired proxy metadata for a profile (JSON on stdin).
    ProxyDesired,
    /// Atomically synchronize non-secret desired proxy metadata for all profiles of a workstation (JSON on stdin).
    ProxyDesiredSync,
    /// Show desired vs applied proxy state for all managed profiles.
    ProxyStatus,
    /// Show RAM-only Session-Broker metadata (active session cookies per profile, no secret values).
    Sessions,
    /// Check workstation readiness (browser, policy, profiles, extension connection, proxy sync).
    Doctor {
        #[arg(long, default_value_os_t = default_browser())]
        browser: PathBuf,
        #[arg(long)]
        driver: Option<String>,
        #[arg(long)]
        chromium_bin: Option<PathBuf>,
    },
    #[command(hide = true)]
    NativeHost { name: String, origin: String },
    /// Save the workstation token from stdin into current-user Windows DPAPI storage.
    #[cfg(windows)]
    StoreToken,
    /// Run the unified Rust sync daemon and per-profile transparent local HTTP CONNECT proxy.
    Daemon {
        #[arg(long)]
        server: Option<String>,
        #[arg(long, default_value = "BROWSEHUB_SYNC_TOKEN")]
        token_env: String,
        #[arg(long, default_value_t = 3000)]
        interval_ms: u64,
        #[arg(long, default_value_t = 10000)]
        fetch_timeout_ms: u64,
        #[arg(long)]
        bypass: Vec<String>,
        #[arg(long, default_value_t = false)]
        allow_insecure_http: bool,
        #[arg(long)]
        socket: Option<PathBuf>,
        #[arg(long, default_value_t = false)]
        once: bool,
        #[arg(long, default_value_os_t = default_browser())]
        browser: PathBuf,
        #[arg(long)]
        driver: Option<String>,
        #[arg(long)]
        chromium_bin: Option<PathBuf>,
        #[arg(long, default_value_t = 10)]
        max_open_profiles: usize,
    },
}

fn input() -> Result<Value> {
    const LIMIT: u64 = 8 * 1024 * 1024;
    let mut bytes = Vec::new();
    std::io::stdin().take(LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= LIMIT, "JSON exceeds 8 MiB");
    let value: Value = serde_json::from_slice(&bytes).context("expected JSON on stdin")?;
    ensure!(value.is_object(), "expected a JSON object");
    Ok(value)
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .try_init();

    #[cfg(windows)]
    let native_origin = {
        let mut positional = env::args_os()
            .skip(1)
            .filter(|arg| !arg.to_string_lossy().starts_with("--parent-window="));
        positional.next().filter(|origin| {
            positional.next().is_none()
                && origin.to_string_lossy().starts_with("chrome-extension://")
        })
    };
    #[cfg(windows)]
    let cli = if let Some(origin) = native_origin {
        let db = env::var("NATIVE_DB")
            .context("browser must be launched via browsehub-worker daemon")?;
        let profile = env::var("NATIVE_PROFILE")
            .context("browser is not bound to a browsehub-worker profile")?;
        Cli {
            db: Some(PathBuf::from(db)),
            command: Command::NativeHost {
                name: profile,
                origin: origin
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("invalid extension origin"))?,
            },
        }
    } else {
        Cli::parse()
    };
    #[cfg(unix)]
    let cli = Cli::parse();

    let path = match cli.db {
        Some(path) => std::path::absolute(path)?,
        None => {
            let db_path = state_db::default_db_path()?;
            if let Some(parent) = db_path.parent() {
                os::create_private_dir(parent)?;
            }
            db_path
        }
    };

    #[cfg(windows)]
    if matches!(cli.command, Command::StoreToken) {
        let mut token = zeroize::Zeroizing::new(String::new());
        std::io::stdin().take(4097).read_to_string(&mut token)?;
        let ciphertext = os::windows::protect_token(token.trim().as_bytes())?;
        profiles::install_file(&path.with_extension("sync-token.dpapi"), &ciphertext, 0o600)?;
        println!("Workstation token saved for the current Windows user");
        return Ok(());
    }

    if let Command::Daemon {
        server,
        token_env,
        interval_ms,
        fetch_timeout_ms,
        bypass,
        allow_insecure_http,
        socket,
        once,
        browser,
        driver,
        chromium_bin,
        max_open_profiles,
    } = cli.command
    {
        let server_url = server
            .or_else(|| env::var("SYNC_URL"))
            .filter(|s| !s.trim().is_empty())
            .context("Set --server or BROWSEHUB_SYNC_URL environment variable.")?;
        #[cfg(unix)]
        let token = daemon::read_token_from_env(&token_env)?;
        #[cfg(windows)]
        let token = if token_env == "BROWSEHUB_SYNC_TOKEN" && env::var("SYNC_TOKEN").is_none() {
            let token_path = path.with_extension("sync-token.dpapi");
            os::windows::load_and_migrate_token(&token_path).context(
                "store the workstation token via store-token or set BROWSEHUB_SYNC_TOKEN",
            )?
        } else {
            daemon::read_token_from_env(&token_env)?
        };
        let default_driver = match driver {
            Some(raw) => raw.parse::<driver::DriverKind>()?,
            None => driver::DriverKind::from_env_or_default(),
        };
        return daemon::run(daemon::DaemonOptions {
            db_path: path,
            server_url,
            token,
            interval_ms,
            fetch_timeout_ms,
            bypass_list: bypass,
            allow_insecure_http,
            socket_path: socket,
            once,
            browser,
            default_driver,
            chromium_bin,
            max_open_profiles,
            centrifugo: env::bool_flag("SYNC_CENTRIFUGO"),
            s3_multipart: env::bool_flag("SYNC_S3_MULTIPART"),
        })
        .await;
    }

    let registering = matches!(
        cli.command,
        Command::ProfileCreate { .. }
            | Command::Profiles
            | Command::ProxyDesired
            | Command::ProxyDesiredSync
            | Command::ProxyStatus
            | Command::Doctor { .. }
    );
    if matches!(cli.command, Command::ProfileOpen { .. }) && !path.exists() {
        bail!(
            "Local DB not found: {}. Create a profile with `profile-create <name>` or start `browsehub-worker daemon` first.",
            path.display()
        );
    }

    let mut db = state_db::connect(&path, registering).await?;
    if registering || matches!(cli.command, Command::NativeHost { .. }) {
        state_db::init_schema(&mut db).await?;
    }

    let result = match cli.command {
        Command::ProfileCreate { name } => profiles::create(&mut db, &path, &name).await?,
        Command::Profiles => profiles::list(&mut db, &path).await?,
        Command::ProfileStart { name, all } => {
            if let Some(ref n) = name {
                profiles::registered(&mut db, n).await?;
            }
            profiles::request_profile_start(&path, name.as_deref(), all).await?
        }
        Command::ProfileStop { name, all } => {
            if let Some(ref n) = name {
                profiles::registered(&mut db, n).await?;
            }
            profiles::request_profile_stop(&path, name.as_deref(), all).await?
        }
        Command::ProxyDesired => profiles::set_proxy_desired(&mut db, input()?).await?,
        Command::ProxyDesiredSync => profiles::set_proxy_desired_sync(&mut db, input()?).await?,
        Command::ProxyStatus => profiles::proxy_status(&mut db).await?,
        Command::Sessions => profiles::request_sessions(&path).await?,
        Command::Doctor {
            browser,
            driver,
            chromium_bin,
        } => {
            let mut report = profiles::doctor(&mut db, &path, &browser).await?;
            let selected_driver = match driver {
                Some(raw) => Some(raw.parse::<driver::DriverKind>()?),
                None => None,
            };
            let yandex_drv = driver::yandex_mv3::YandexMv3Driver::new(browser.clone());
            let yandex_diag = driver::BrowserDriver::doctor_checks(&yandex_drv, &path).await;
            let cdp_diag = {
                let mut cdp_cfg = driver::chromium_cdp::ChromiumCdpConfig::for_db_path(&path);
                if let Some(bin) = chromium_bin {
                    cdp_cfg.binary = Some(bin);
                }
                let cdp_drv = driver::chromium_cdp::ChromiumCdpDriver::new(cdp_cfg);
                driver::BrowserDriver::doctor_checks(&cdp_drv, &path).await
            };

            if let Some(obj) = report.as_object_mut() {
                obj.insert(
                    "default_driver".to_string(),
                    json!(
                        selected_driver
                            .unwrap_or_else(driver::DriverKind::from_env_or_default)
                            .as_str()
                    ),
                );
                obj.insert(
                    "drivers".to_string(),
                    json!({
                        "yandex_mv3": yandex_diag,
                        "chromium_cdp": cdp_diag,
                    }),
                );
                if selected_driver == Some(driver::DriverKind::ChromiumCdp) {
                    let cdp_ok = obj["drivers"]["chromium_cdp"]["binary_exists"]
                        .as_bool()
                        .unwrap_or(false);
                    let sync_ok = obj.get("checks").is_some_and(|checks| {
                        checks["sync_agent_running"].as_bool() == Some(true)
                            && checks["maintenance_hold"].as_bool() == Some(false)
                    });
                    obj.insert("ready".to_string(), json!(cdp_ok && sync_ok));
                }
            }
            let ready = report["ready"].as_bool().unwrap_or(false);
            println!("{report}");
            if !ready {
                std::process::exit(1);
            }
            return Ok(());
        }
        Command::ProfileOpen { name, browser } => {
            profiles::registered(&mut db, &name).await?;
            if profiles::is_connected(&mut db, &name).await? {
                println!("{}", json!({"profile": name, "connected": true}));
                return Ok(());
            }
            let managed = profiles::is_managed_proxy_profile(&mut db, &name).await?;
            db.close().await?;
            return profiles::launch(&path, &name, &browser, managed)
                .await
                .context("launch browser");
        }
        Command::NativeHost { name, origin } => {
            daemon::harden_process();
            return profiles::serve(&mut db, &path, &name, &origin).await;
        }
        Command::Daemon { .. } => unreachable!(),
        #[cfg(windows)]
        Command::StoreToken => unreachable!(),
    };
    println!("{result}");
    Ok(())
}

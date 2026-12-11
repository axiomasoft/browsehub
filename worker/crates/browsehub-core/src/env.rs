use std::collections::HashSet;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// Abstraction over process environment variables for embedding and unit tests.
pub trait EnvSource: Send + Sync {
    fn get(&self, key: &str) -> Option<String>;
}

struct ProcessEnvSource;

impl EnvSource for ProcessEnvSource {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

static ENV_SOURCE: OnceLock<Box<dyn EnvSource>> = OnceLock::new();
static WARNED_KEYS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

/// Installs a custom global environment source (can only be called once before first read).
pub fn set_source(src: Box<dyn EnvSource>) -> Result<(), Box<dyn EnvSource>> {
    ENV_SOURCE.set(src)
}

fn active_source() -> &'static dyn EnvSource {
    ENV_SOURCE
        .get_or_init(|| Box::new(ProcessEnvSource))
        .as_ref()
}

fn is_valid_compat_prefix(prefix: &str) -> bool {
    let bytes = prefix.as_bytes();
    (2..=16).contains(&bytes.len())
        && bytes[0].is_ascii_uppercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn warn_deprecated_once(legacy_key: &str, canonical_key: &str) {
    let set = WARNED_KEYS.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(mut guard) = set.lock()
        && guard.insert(legacy_key.to_string())
    {
        tracing::warn!(
            legacy_key,
            canonical_key,
            "deprecated env prefix used; migrate to BROWSEHUB_*"
        );
    }
}

fn resolve_var_with(source: &dyn EnvSource, suffix: &str) -> Option<String> {
    let canonical = format!("BROWSEHUB_{suffix}");
    if let Some(val) = source.get(&canonical) {
        return Some(val);
    }

    if let Some(prefix) = source.get("BROWSEHUB_COMPAT_ENV_PREFIX")
        && is_valid_compat_prefix(prefix.trim())
    {
        let prefix = prefix.trim();
        let legacy_key = format!("{prefix}_{suffix}");
        if let Some(val) = source.get(&legacy_key) {
            warn_deprecated_once(&legacy_key, &canonical);
            return Some(val);
        }
    }

    None
}

/// Reads `BROWSEHUB_{suffix}`; falls back to `{BROWSEHUB_COMPAT_ENV_PREFIX}_{suffix}` if configured.
pub fn var(suffix: &str) -> Option<String> {
    resolve_var_with(active_source(), suffix)
}

/// Reads an unprefixed OS variable from the active environment source.
pub fn var_raw(key: &str) -> Option<String> {
    active_source().get(key)
}

/// Reads an unprefixed OS variable as `OsString`.
pub fn raw_os(key: &str) -> Option<OsString> {
    if let Some(custom) = ENV_SOURCE.get() {
        return custom.get(key).map(OsString::from);
    }
    std::env::var_os(key)
}

/// Resolves an OS platform directory variable (e.g. `LOCALAPPDATA`, `XDG_STATE_HOME`, `HOME`).
pub fn platform_dir(key: &str) -> Option<PathBuf> {
    raw_os(key)
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

/// Returns the default private state directory for BrowseHub worker artifacts.
pub fn state_dir() -> io::Result<PathBuf> {
    if let Some(explicit) = var("STATE_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_absolute() {
                return Ok(path);
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "BROWSEHUB_STATE_DIR must be an absolute path",
            ));
        }
    }

    #[cfg(unix)]
    {
        let base = platform_dir("XDG_STATE_HOME")
            .filter(|p| p.is_absolute())
            .or_else(|| platform_dir("HOME").map(|h| h.join(".local/state")))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "no default state directory (neither XDG_STATE_HOME nor HOME is set)",
                )
            })?;
        Ok(base.join("browsehub"))
    }

    #[cfg(windows)]
    {
        platform_dir("LOCALAPPDATA")
            .filter(|p| p.is_absolute())
            .map(|p| p.join("browsehub"))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA is not set"))
    }
}

/// Returns the system temporary directory.
pub fn temp_dir() -> PathBuf {
    std::env::temp_dir()
}

/// Reads a comma-separated list from `BROWSEHUB_{suffix}`.
pub fn list(suffix: &str) -> Vec<String> {
    var(suffix)
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Reads a boolean flag from `BROWSEHUB_{suffix}` (`1`, `true`, `yes`).
pub fn bool_flag(suffix: &str) -> bool {
    var(suffix).is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

/// Returns the path of the current executable.
pub fn current_exe() -> io::Result<PathBuf> {
    std::env::current_exe()
}

/// Returns the process CLI arguments as `OsString` iterator.
pub fn args_os() -> std::env::ArgsOs {
    std::env::args_os()
}

/// Returns the process CLI arguments as `String` iterator.
pub fn args() -> std::env::Args {
    std::env::args()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct MapEnv(HashMap<String, String>);

    impl EnvSource for MapEnv {
        fn get(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
    }

    #[test]
    fn resolves_canonical_and_compat_prefix_variables() {
        let mut vars = HashMap::new();
        vars.insert(
            "BROWSEHUB_SYNC_URL".to_string(),
            "https://canonical.example".to_string(),
        );
        vars.insert(
            "LEGACY_SYNC_URL".to_string(),
            "https://legacy.example".to_string(),
        );
        vars.insert("LEGACY_SYNC_TOKEN".to_string(), "tok123".to_string());
        vars.insert(
            "BROWSEHUB_COMPAT_ENV_PREFIX".to_string(),
            "LEGACY".to_string(),
        );
        let env = MapEnv(vars);

        assert_eq!(
            resolve_var_with(&env, "SYNC_URL").as_deref(),
            Some("https://canonical.example")
        );
        assert_eq!(
            resolve_var_with(&env, "SYNC_TOKEN").as_deref(),
            Some("tok123")
        );
        assert_eq!(resolve_var_with(&env, "MISSING"), None);
    }

    #[test]
    fn rejects_invalid_compat_prefixes() {
        for bad in [
            "",
            "A",
            "lowercase",
            "1DIGIT",
            "HAS_UNDERSCORE",
            "TOO_LONG_PREFIX_12345",
        ] {
            assert!(!is_valid_compat_prefix(bad), "should reject {bad:?}");
            let mut vars = HashMap::new();
            vars.insert("BROWSEHUB_COMPAT_ENV_PREFIX".to_string(), bad.to_string());
            vars.insert(format!("{bad}_SYNC_URL"), "https://bad.example".to_string());
            assert_eq!(resolve_var_with(&MapEnv(vars), "SYNC_URL"), None);
        }

        for good in ["AB", "LEGACY", "MYAPP2", "P123456789012345"] {
            assert!(is_valid_compat_prefix(good), "should accept {good:?}");
        }
    }
}

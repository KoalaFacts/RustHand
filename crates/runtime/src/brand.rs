//! Names this port uses where upstream says "freehand", and the data directory they lead to (D1).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// The upstream version this port reproduces.
pub const UPSTREAM_VERSION: &str = "0.1.4";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The command a person types.
pub const COMMAND: &str = "rusthand";
/// Overrides the data directory.
pub const HOME_ENV: &str = "RUSTHAND_HOME";
/// Names the session directory, for the headless runtime and for the commands it runs.
pub const SESSION_ENV: &str = "RUSTHAND_SESSION";
/// Upstream's name for the same thing; commands get both, so scripts written for upstream keep working.
pub const UPSTREAM_SESSION_ENV: &str = "FREEHAND_SESSION";

/// Sent with every request: some gateways refuse a client library's default name.
pub fn user_agent() -> String {
    format!("{COMMAND}/{VERSION}")
}

/// The person's home directory, or the current directory when the system names none.
pub fn user_home() -> PathBuf {
    std::env::home_dir().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| PathBuf::from("."))
}

/// `$RUSTHAND_HOME` (default `~/.rusthand`), kept private to its owner like `~/.ssh`.
///
/// Everything under it is written with default permissions, so on Unix the directory itself (0700) is what keeps
/// other local accounts out; it is tightened the first time a process uses it. On Windows a directory under the
/// user profile already inherits an access list that excludes other accounts.
pub fn home() -> PathBuf {
    let path = match std::env::var_os(HOME_ENV) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => user_home().join(".rusthand"),
    };
    static SEEN: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let mut seen = SEEN.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if seen.insert(path.clone()) {
        let _ = std::fs::create_dir_all(&path);
        make_private(&path);
    }
    path
}

/// Restrict a directory to its owner where the platform uses permission bits. Problems are ignored, as upstream does.
pub fn make_private(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(dir) {
            if meta.permissions().mode() & 0o077 != 0 {
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_wide_directory_is_tightened() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        make_private(dir.path());
        assert_eq!(std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777, 0o700);
    }
}

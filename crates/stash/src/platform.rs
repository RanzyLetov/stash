use stash_core::Paths;
use stash_core::backend::{CancelToken, ClipboardBackend};
use std::error::Error;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

#[cfg(not(feature = "backend-wayland"))]
compile_error!(
    "at least one clipboard backend feature must be enabled (for example, backend-wayland)"
);

pub struct LinuxPlatform;

impl stash_app::Platform for LinuxPlatform {
    fn paths(&self) -> Paths {
        paths()
    }

    fn backend(&self) -> Box<dyn ClipboardBackend> {
        backend()
    }

    fn install_signal_cancel(&self, token: Arc<dyn CancelToken>) -> Result<(), Box<dyn Error>> {
        install_signal_cancel(token)
    }
}

/// Returns the user's cache directory following the XDG Base Directory spec:
/// `$XDG_CACHE_HOME` if set to an absolute path, otherwise `$HOME/.cache`.
/// Falls back to the system temporary directory if neither is available.
fn cache_dir() -> PathBuf {
    cache_dir_from(
        std::env::var_os("XDG_CACHE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
        &std::env::temp_dir(),
    )
}

fn cache_dir_from(
    xdg_cache_home: Option<&OsStr>,
    home: Option<&OsStr>,
    fallback: &Path,
) -> PathBuf {
    if let Some(xdg) = xdg_cache_home.filter(|v| !v.is_empty()) {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            return path;
        }
    }

    if let Some(home) = home.filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".cache");
    }

    fallback.to_path_buf()
}

/// Resolves the database and image directory on Linux.
fn paths() -> Paths {
    let base = cache_dir().join("stash");
    Paths {
        db: base.join("clipboard.redb"),
        images_dir: base.join("images"),
    }
}

fn backend() -> Box<dyn ClipboardBackend> {
    #[cfg(feature = "backend-wayland")]
    {
        Box::new(stash_wayland::WaylandBackend::new())
    }
    #[cfg(not(feature = "backend-wayland"))]
    {
        unreachable!("no clipboard backend feature enabled")
    }
}

/// Installs SIGINT/SIGTERM handlers that cancel the running clipboard watch.
fn install_signal_cancel(token: Arc<dyn CancelToken>) -> Result<(), Box<dyn Error>> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    use signal_hook::iterator::Signals;

    let mut signals = Signals::new([SIGINT, SIGTERM])
        .map_err(|e| format!("failed to install signal handler: {e}"))?;
    thread::spawn(move || {
        if signals.forever().next().is_some() {
            token.cancel();
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_dir_prefers_absolute_xdg_cache_home() {
        let path = cache_dir_from(
            Some(OsStr::new("/tmp/custom-cache")),
            Some(OsStr::new("/home/alice")),
            Path::new("/tmp"),
        );
        assert_eq!(path, PathBuf::from("/tmp/custom-cache"));
    }

    #[test]
    fn cache_dir_ignores_relative_xdg_and_uses_home() {
        let path = cache_dir_from(
            Some(OsStr::new("relative/cache")),
            Some(OsStr::new("/home/alice")),
            Path::new("/tmp"),
        );
        assert_eq!(path, PathBuf::from("/home/alice/.cache"));
    }

    #[test]
    fn cache_dir_falls_back_to_temp_dir() {
        let path = cache_dir_from(None, None, Path::new("/tmp"));
        assert_eq!(path, PathBuf::from("/tmp"));
    }
}

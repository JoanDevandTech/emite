//! Gemelo de lo que `logging.rs` sólo tiene en macOS.

use std::path::PathBuf;

/// Carpeta del registro (`MIDULIVE_LOG_DIR` la cambia). En Windows queda en
/// `%LOCALAPPDATA%\Emite\logs`.
pub(super) fn log_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("MIDULIVE_LOG_DIR") {
        return Some(PathBuf::from(dir));
    }
    Some(dirs::data_local_dir()?.join("Emite").join("logs"))
}

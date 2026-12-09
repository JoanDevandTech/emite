//! Gemelo de lo que `recorder.rs` sólo tiene en macOS.

use super::MIN_FREE_BYTES;
use std::path::Path;

/// Como en macOS: sin saber cuánto queda (sin backend todavía), se sigue grabando.
pub(super) fn check_free_space(dir: &Path) -> std::io::Result<()> {
    let Some(free) = platform::process::free_disk_bytes(dir) else { return Ok(()) };
    if free < MIN_FREE_BYTES {
        let gb = free as f64 / 1e9;
        return Err(std::io::Error::other(trf!(
            "Queda poco espacio en el disco ({gb:.1} GB): grabación cerrada",
            "Low disk space ({gb:.1} GB): recording closed"
        )));
    }
    Ok(())
}

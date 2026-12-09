//! Gemelo de lo que `recorder.rs` sólo tiene en macOS.

use std::path::Path;

/// Como en macOS cuando no se sabe cuánto queda: se sigue grabando. Sin backend
/// todavía, la grabación no vigila el espacio libre.
pub(super) fn check_free_space(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

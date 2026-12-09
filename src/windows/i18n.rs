//! Gemelo de lo que `i18n.rs` sólo tiene en macOS.

use super::prefers_english;

/// Aún no se leen los idiomas del sistema: como si no hubiera ninguno de los
/// dos, inglés.
pub(super) fn system_prefers_english() -> bool {
    prefers_english(std::iter::empty())
}

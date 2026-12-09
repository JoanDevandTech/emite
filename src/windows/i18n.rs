//! Gemelo de lo que `i18n.rs` sólo tiene en macOS.

use super::prefers_english;

/// Primer idioma preferido del sistema entre español e inglés. Si no hay
/// ninguno de los dos (o aún no se pueden leer), inglés.
pub(super) fn system_prefers_english() -> bool {
    let languages = platform::process::preferred_languages();
    prefers_english(languages.iter().map(String::as_str))
}

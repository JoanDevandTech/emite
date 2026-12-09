//! Gemelo de lo que `selftest.rs` sólo tiene en macOS.

/// Guardaría un frame como PNG. Sin codificador de imagen todavía: lo dice y sigue.
pub(super) fn save_png(frame: Option<crate::engine::sys::PixelBuffer>, path: &str) {
    if frame.is_none() {
        eprintln!("sin frame para {path}");
        return;
    }
    eprintln!("no se pudo guardar {path}: sin codificador PNG en esta plataforma");
}

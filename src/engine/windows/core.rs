//! Gemelo de lo que `core.rs` sólo tiene en macOS.

/// Sin backend todavía no se pide al sistema que no entre en reposo ni que
/// mantenga la pantalla encendida: sólo se recuerda qué se pidió.
pub(super) struct LiveActivity {
    pub(super) keeps_display: bool,
}

impl LiveActivity {
    pub(super) fn start(keep_display: bool) -> Self {
        Self { keeps_display: keep_display }
    }
}

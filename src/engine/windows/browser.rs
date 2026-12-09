//! Gemelo de `browser` fuera de macOS: aún no hay motor web, así que la
//! fuente de navegador se queda sin imagen.

use super::capture::FrameSlot;
use crate::config::BrowserSource;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Sesión de captura de una página que no se abre.
pub struct BrowserCapture {
    _private: (),
}

impl BrowserCapture {
    pub fn start(_source: &BrowserSource, _slot: Arc<FrameSlot>, _active: Arc<AtomicBool>) -> Self {
        // Sin la URL: las de los overlays llevan su clave y el registro no debe guardarla.
        log::warn!("Las fuentes de navegador aún no están disponibles en este sistema");
        Self { _private: () }
    }
}

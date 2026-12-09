//! Gemelo de `segment` fuera de macOS: aún no hay segmentación de personas.
//! `output` nunca recibe frames y el compositor usa la cámara tal cual.

use super::capture::{FrameSlot, MaskedSlot};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub struct Segmenter {
    pub output: Arc<MaskedSlot>,
    /// Calidad «rápida» (menos CPU) en vez de «equilibrada».
    pub fast: bool,
}

impl Segmenter {
    pub fn start(_input: Arc<FrameSlot>, fast: bool, _active: Arc<AtomicBool>) -> Self {
        log::warn!("Quitar el fondo de la cámara aún no está disponible en este sistema");
        Self { output: Arc::new(MaskedSlot::default()), fast }
    }
}

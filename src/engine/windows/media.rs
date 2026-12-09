//! Gemelo de `media` fuera de macOS: aún no hay decodificador de vídeo, así
//! que la fuente de vídeo se queda sin imagen ni sonido.

use super::audio::AudioInput;
use super::capture::FrameSlot;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Ajustes que cambian sin reiniciar la reproducción.
pub struct VideoControl {
    pub audio: Arc<AudioInput>,
    pub looping: AtomicBool,
}

impl Default for VideoControl {
    fn default() -> Self {
        Self { audio: Arc::new(AudioInput::default()), looping: AtomicBool::new(true) }
    }
}

/// Reproductor que no reproduce nada.
pub struct VideoPlayer {
    _private: (),
}

impl VideoPlayer {
    pub fn start(path: &str, _slot: Arc<FrameSlot>, _control: Arc<VideoControl>, _active: Arc<AtomicBool>, _fps: u32) -> Self {
        if !path.is_empty() {
            log::warn!("No se puede reproducir el vídeo {path}: aún no hay decodificador en este sistema");
        }
        Self { _private: () }
    }
}

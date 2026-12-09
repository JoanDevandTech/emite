//! Gemelo de `video_encoder` fuera de macOS: aún no hay codificador de vídeo.
//! Crearlo devuelve un error, que la emisión y la grabación ya muestran.

use super::flv::MediaPacket;
use super::sys::PixelBuffer;
use crate::config::{EncoderKind, H264Profile, RateControl};
use anyhow::{Result, bail};
use std::convert::Infallible;
use std::sync::Arc;

// Sin backend nadie lee los campos; los usará el de esta plataforma.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct VideoEncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub keyframe_sec: u32,
    pub kind: EncoderKind,
    pub profile: H264Profile,
    pub rate_control: RateControl,
    /// `true` en directo (baja latencia); `false` en grabación local (más margen de calidad).
    pub real_time: bool,
    /// Calidad constante (0.0..=1.0) en VideoToolbox: cuando se indica, reemplaza
    /// CBR/ABR para mantener un QP bajo constante incluso en pantallas estáticas.
    pub quality: Option<f32>,
}

pub type PacketSink = Box<dyn Fn(MediaPacket) + Send + Sync>;

/// Para qué hace falta un keyframe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyframeNeed {
    /// Un destino o una grabación empieza (o se resincroniza): en el siguiente frame.
    Now,
    /// Un destino descartó frames por congestión. Basta el siguiente GOP: un
    /// keyframe forzado lo pagarían en calidad todos los destinos del codificador.
    Recovery,
}

/// Pide un keyframe en la pista indicada (`None`: todas).
pub type KeyframeRequester = Arc<dyn Fn(Option<u8>, KeyframeNeed) + Send + Sync>;

/// Momento del lienzo de un frame. Los GOP se cuentan en ticks del lienzo,
/// así todas las calidades de un lienzo ponen el keyframe en el mismo frame
/// (Twitch Enhanced las corta a la vez para cambiar de calidad).
// Sin backend nadie lee los campos; los usará el de esta plataforma.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub struct FrameTick {
    /// Tick del lienzo desde que empezó la codificación.
    pub index: u64,
    /// Ticks por segundo del lienzo.
    pub fps: u32,
    /// Un GOP sólo empieza en ticks múltiplos de este valor: los que reciben
    /// todos los codificadores del lienzo (mcm de sus divisores).
    pub align: u64,
}

/// Reloj de keyframes compartido por las calidades de una conexión. Sin
/// codificador no hay nada que decidir.
pub struct KeyframeClock {
    _private: (),
}

impl KeyframeClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { _private: () })
    }
}

/// No se puede construir: `new` siempre falla, así que sus métodos no llegan
/// a ejecutarse (el `match` vacío lo comprueba el compilador).
pub struct VideoEncoder {
    never: Infallible,
}

impl VideoEncoder {
    pub fn new(cfg: &VideoEncoderConfig, sink: PacketSink) -> Result<Self> {
        Self::new_track(cfg, 0, (cfg.width, cfg.height), sink)
    }

    pub fn new_track(cfg: &VideoEncoderConfig, track: u8, input_size: (u32, u32), sink: PacketSink) -> Result<Self> {
        Self::new_in_group(cfg, track, input_size, sink, KeyframeClock::new())
    }

    pub fn new_in_group(
        cfg: &VideoEncoderConfig,
        _track: u8,
        _input_size: (u32, u32),
        _sink: PacketSink,
        _keyframes: Arc<KeyframeClock>,
    ) -> Result<Self> {
        bail!(
            "{}",
            trf!(
                "No se pudo crear el codificador {}: aún no hay codificador de vídeo en este sistema",
                "Could not create the {} encoder: there is no video encoder on this system yet",
                cfg.kind.label()
            )
        )
    }

    pub fn hardware(&self) -> Option<bool> {
        match self.never {}
    }

    pub fn bitrate_kbps(&self) -> u32 {
        match self.never {}
    }

    pub fn set_bitrate(&self, _kbps: u32) -> bool {
        match self.never {}
    }

    pub fn request(&self, _need: KeyframeNeed) {
        match self.never {}
    }

    #[cfg(test)]
    pub fn encode(&self, _frame: &PixelBuffer, _pts_ms: u64, _duration_ms: u64) -> bool {
        match self.never {}
    }

    pub fn encode_at(&self, _frame: &PixelBuffer, _pts_ms: u64, _duration_ms: u64, _tick: FrameTick) -> bool {
        match self.never {}
    }

    pub fn frames_encoded(&self) -> u64 {
        match self.never {}
    }

    pub fn frames_failed(&self) -> u64 {
        match self.never {}
    }
}

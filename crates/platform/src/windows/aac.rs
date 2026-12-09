//! Gemelo de `aac` fuera de macOS: todavía no hay codificador AAC, así que
//! `new` falla y quien lo llama informa de que no se puede codificar audio.

/// Código de error de `new` (como `kAudio_UnimplementedError` de AudioToolbox).
const UNIMPLEMENTED: i32 = -4;

/// Codifica bloques de PCM float32 intercalado en paquetes AAC-LC crudos.
pub struct AacEncoder {
    // Sin backend no se llega a construir.
    _private: (),
}

impl AacEncoder {
    /// Misma validación que en macOS; con parámetros válidos devuelve
    /// `UNIMPLEMENTED` porque aún no hay codificador en esta plataforma.
    pub fn new(
        sample_rate: u32,
        output_rate: u32,
        channels: u32,
        frames_per_packet: u32,
        _bitrate_bps: u32,
    ) -> Result<Self, i32> {
        if !(8_000..=384_000).contains(&sample_rate)
            || !(8_000..=96_000).contains(&output_rate)
            || !(1..=8).contains(&channels)
            || !(1..=4096).contains(&frames_per_packet)
        {
            return Err(-50); // paramErr
        }
        Err(UNIMPLEMENTED)
    }

    /// Frames de retardo del codificador.
    pub fn leading_frames(&self) -> u32 {
        0
    }

    /// Codifica exactamente un bloque. Sin codificador no sale ningún paquete.
    pub fn encode(&mut self, _pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
        Err(UNIMPLEMENTED)
    }

    /// Descarta lo que retiene el codificador (tras una discontinuidad).
    pub fn reset(&mut self) {}
}

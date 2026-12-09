//! Gemelo de `segment` en Windows: quitar el fondo de la cámara sin croma con el
//! modelo de personas de MediaPipe en Windows ML (en la GPU), que calcula una
//! máscara para cada frame nuevo; se suaviza en el tiempo donde la imagen está
//! quieta. Sólo hay hilo (y consumo) mientras alguna fuente visible lo pide.
//!
//! Adaptado del port a Windows de DesiList753
//! (<https://github.com/DesiList753/midulive>, `src/engine/windows/segment.rs`).

use super::capture::{FrameSlot, MaskedSlot};
use super::sys::PixelBuffer;
use platform::segment::PersonSegmenter;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub struct Segmenter {
    pub output: Arc<MaskedSlot>,
    /// Calidad «rápida» (menos CPU) en vez de «equilibrada». En Windows hay un
    /// solo modelo, ligero, así que da igual.
    pub fast: bool,
    stop: Arc<AtomicBool>,
}

impl Segmenter {
    /// `active`: si alguien usa los frames. Mientras no (ventana oculta y sin
    /// emisión ni grabación) no se calcula la máscara, que es lo caro.
    pub fn start(input: Arc<FrameSlot>, fast: bool, active: Arc<AtomicBool>) -> Self {
        let output = Arc::new(MaskedSlot::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (out, flag) = (output.clone(), stop.clone());
        if let Err(e) = std::thread::Builder::new().name("midulive-segment".into()).spawn(move || {
            platform::process::set_thread_qos(platform::process::ThreadQos::UserInitiated);
            run(input, out, flag, active)
        }) {
            log::warn!("No se pudo iniciar la segmentación: {e}");
        }
        Self { output, fast, stop }
    }
}

impl Drop for Segmenter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn run(input: Arc<FrameSlot>, output: Arc<MaskedSlot>, stop: Arc<AtomicBool>, active: Arc<AtomicBool>) {
    // Se crea y se usa sólo en este hilo. Si este Windows no tiene un Windows ML
    // que entienda el modelo, la cámara se sigue viendo entera.
    let mut segmenter = match PersonSegmenter::new() {
        Ok(segmenter) => segmenter,
        Err(e) => {
            log::warn!("Este Windows no puede quitar el fondo de la cámara (hace falta Windows 11 al día): {e}");
            return;
        }
    };
    log::info!("Quitar el fondo: Windows ML en la {}", if segmenter.on_gpu() { "GPU" } else { "CPU" });
    let mut matte = Matte::default();
    let mut generation = 0u64;
    let mut warned = false;
    while !stop.load(Ordering::Relaxed) {
        let Some((frame, next)) = input.wait_newer(generation, Duration::from_millis(200)) else { continue };
        generation = next;
        if !active.load(Ordering::Relaxed) {
            continue;
        }
        match person_of(&mut segmenter, &mut matte, &frame) {
            Ok(mask) => output.publish_with_background(frame, mask, segmenter.blurred_background()),
            Err(error) => {
                if !warned {
                    warned = true;
                    log::warn!("No se pudo recortar a la persona: {error}");
                }
            }
        }
    }
}

/// La máscara suavizada de la persona en `frame`, para el compositor.
fn person_of(segmenter: &mut PersonSegmenter, matte: &mut Matte, frame: &PixelBuffer) -> Result<PixelBuffer, String> {
    let (mask, luma) = segmenter.segment(frame)?;
    let mask = matte.update(mask, luma);
    segmenter.mask_buffer(mask).ok_or_else(|| "no se pudo preparar la máscara".into())
}

/// Peso de la máscara nueva donde la imagen está quieta: el modelo duda frame a
/// frame en lo ambiguo (el micro, un objeto con cara) y eso se ve como parpadeo.
const STILL_WEIGHT: f32 = 0.2;
/// Diferencia de luma (0-255) que se considera ruido del sensor…
const LUMA_NOISE: f32 = 6.0;
/// …y a partir de la que es movimiento real: ahí manda la máscara nueva, sin estela.
const LUMA_MOTION: f32 = 30.0;

/// Suavizado temporal de la máscara, a su resolución (256×144).
#[derive(Default)]
struct Matte {
    /// Máscara suavizada (0..1).
    value: Vec<f32>,
    /// Luma del frame anterior, en la rejilla de la máscara.
    luma: Vec<u8>,
    /// `value` en 8 bits.
    bytes: Vec<u8>,
}

impl Matte {
    /// Mezcla la máscara nueva (0..1) con la acumulada según cuánto cambia la
    /// imagen y la devuelve en 8 bits.
    fn update(&mut self, mask: &[f32], luma: &[u8]) -> &[u8] {
        if self.value.len() != mask.len() || self.luma.len() != luma.len() {
            // Primer frame (o cambio de tamaño): sin historia que suavizar.
            self.value = mask.iter().map(|m| m.clamp(0.0, 1.0)).collect();
            self.luma = luma.to_vec();
        } else {
            smooth(&mut self.value, &mut self.luma, mask, luma);
        }
        self.bytes.clear();
        self.bytes.extend(self.value.iter().map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8));
        &self.bytes
    }
}

/// Mezcla la máscara nueva con la acumulada: mucho donde la imagen está quieta
/// (quita el parpadeo) y nada donde se mueve (sin estela).
fn smooth(value: &mut [f32], prev_luma: &mut [u8], mask: &[f32], luma: &[u8]) {
    for (((value, prev), &mask), &luma) in value.iter_mut().zip(prev_luma.iter_mut()).zip(mask).zip(luma) {
        let delta = luma.abs_diff(*prev) as f32;
        *prev = luma;
        let motion = ((delta - LUMA_NOISE) / (LUMA_MOTION - LUMA_NOISE)).clamp(0.0, 1.0);
        let weight = STILL_WEIGHT + (1.0 - STILL_WEIGHT) * motion;
        *value += (mask.clamp(0.0, 1.0) - *value) * weight;
    }
}

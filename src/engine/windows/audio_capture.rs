//! Micrófono y audio del sistema con WASAPI (`platform::wasapi`): llevan los
//! paquetes a su `AudioInput` con la marca de tiempo del dispositivo y
//! vigilan que el dispositivo siga siendo el adecuado.

use super::audio::{AudioInput, SAMPLE_RATE};
use parking_lot::Mutex;
use platform::wasapi::{self, Capture, Packet, Source};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Margen para absorber variaciones en la entrega (como en macOS).
const CAPTURE_PLAYOUT: Duration = Duration::from_millis(50);
/// Tras un intento fallido de abrir el micro, cuándo se reintenta.
const REOPEN_AFTER: Duration = Duration::from_secs(3);
/// Sin muestras durante este tiempo, la captura se da por colgada y se reabre.
const STALLED_AFTER: Duration = Duration::from_secs(3);

/// Instante en que debe sonar la primera muestra de un paquete: cuando se
/// capturó más el margen, pero nunca antes de que haya llegado entero.
fn presentation(packet: &Packet<'_>) -> Instant {
    let now = Instant::now();
    let duration = Duration::from_secs_f64(packet.frames as f64 / f64::from(packet.rate.max(1)));
    let arrival = now.checked_sub(duration).unwrap_or(now);
    match packet.age {
        Some(age) => (now.checked_sub(age).unwrap_or(now) + CAPTURE_PLAYOUT).max(arrival),
        None => arrival + CAPTURE_PLAYOUT,
    }
}

/// Lleva un paquete (float32 intercalado, frecuencia del dispositivo) al mezclador.
fn push(input: &AudioInput, packet: &Packet<'_>) {
    let at = presentation(packet);
    let (data, ch) = (packet.samples, packet.channels);
    if ch == 0 {
        return;
    }
    if packet.rate == SAMPLE_RATE {
        input.push_interleaved(data, ch, Some(at));
    } else {
        let right = ch.min(2) - 1;
        input.push_resampled(packet.frames, packet.rate, Some(at), |i| [data[i * ch], data[i * ch + right]]);
    }
}

/// El micrófono que hay que abrir: el pedido si está conectado y, si no, el
/// predeterminado del sistema.
fn connected_microphone(wanted: Option<&str>) -> Option<String> {
    wanted.filter(|id| wasapi::is_active(id)).map(str::to_string).or_else(|| wasapi::default_device_id(true))
}

// ---------- Micrófono ----------

pub struct Microphone {
    running: Arc<Mutex<Option<Capture>>>,
    cancelled: Arc<AtomicBool>,
    /// Último paquete recibido (`sys::now_ns`).
    seen: Arc<AtomicU64>,
    /// Cuándo terminó el intento de abrirlo, saliera bien o no (0: aún no).
    settled: Arc<AtomicU64>,
    /// Identificador pedido; `None` = predeterminado del sistema.
    wanted: Option<String>,
}

impl Microphone {
    pub fn start(device_id: Option<&str>, input: Arc<AudioInput>) -> Self {
        let running = Arc::new(Mutex::new(None));
        let cancelled = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(AtomicU64::new(0));
        let settled = Arc::new(AtomicU64::new(0));
        let wanted = device_id.map(str::to_string);
        let (running2, cancelled2, seen2, settled2, wanted2) =
            (running.clone(), cancelled.clone(), seen.clone(), settled.clone(), wanted.clone());
        // Abrir el dispositivo bloquea un momento: fuera del hilo que llama.
        platform::process::spawn_detached("midulive-mic-open", move || {
            // Si el pedido no está, el predeterminado (y se cambia al pedido cuando vuelva).
            let device = wanted2.as_deref().filter(|id| wasapi::is_active(id)).map(str::to_string);
            let (cancelled3, seen3) = (cancelled2.clone(), seen2.clone());
            let opened = Capture::start(Source::Microphone(device), move |packet| {
                if cancelled3.load(Ordering::Relaxed) {
                    return;
                }
                seen3.store(super::sys::now_ns(), Ordering::Relaxed);
                push(&input, &packet);
            });
            seen2.store(super::sys::now_ns(), Ordering::Relaxed);
            settled2.store(super::sys::now_ns(), Ordering::Relaxed);
            match opened {
                Ok(capture) => {
                    log::info!("Captura de micrófono iniciada («{}»)", capture.device_name());
                    let mut guard = running2.lock();
                    if !cancelled2.load(Ordering::Relaxed) {
                        *guard = Some(capture);
                    }
                }
                Err(e) => log::warn!("No se pudo abrir el micrófono: {e}"),
            }
        });
        Self { running, cancelled, seen, settled, wanted }
    }

    /// Como `AvCapture::needs_restart` en macOS: no se pudo abrir y ya hay un
    /// micro, el abierto se desconectó o dejó de entregar, el pedido no estaba
    /// al arrancar y ya está conectado, o cambió el predeterminado del sistema
    /// (esto último sólo con `follow_default`).
    pub fn needs_restart(&self, follow_default: bool) -> bool {
        let now = super::sys::now_ns();
        let guard = self.running.lock();
        let Some(running) = guard.as_ref() else {
            let settled = self.settled.load(Ordering::Relaxed);
            return settled != 0
                && now.saturating_sub(settled) >= REOPEN_AFTER.as_nanos() as u64
                && connected_microphone(self.wanted.as_deref()).is_some();
        };
        if running.failed() || !wasapi::is_active(running.device_id()) {
            return true;
        }
        if now.saturating_sub(self.seen.load(Ordering::Relaxed)) >= STALLED_AFTER.as_nanos() as u64 {
            return true;
        }
        let switch = connected_microphone(self.wanted.as_deref()).is_some_and(|id| id != running.device_id());
        switch && (self.wanted.is_some() || follow_default)
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(capture) = self.running.lock().take() {
            // Pararla espera a su hilo: en segundo plano.
            platform::process::spawn_detached("midulive-mic-stop", move || drop(capture));
        }
    }
}

// ---------- Audio del sistema ----------

/// Lo que suena en la salida por defecto (loopback). Sigue a la salida por
/// defecto cuando cambia y reabre la captura si el dispositivo desaparece.
pub struct SystemAudio {
    cancelled: Arc<AtomicBool>,
}

impl SystemAudio {
    pub fn start(input: Arc<AudioInput>) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled2 = cancelled.clone();
        platform::process::spawn_detached("midulive-system-audio", move || {
            let wait = |time: Duration| {
                let until = Instant::now() + time;
                while Instant::now() < until && !cancelled2.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                }
            };
            let mut warned = false;
            while !cancelled2.load(Ordering::Relaxed) {
                let (input2, cancelled3) = (input.clone(), cancelled2.clone());
                let capture = Capture::start(Source::Loopback, move |packet| {
                    if !cancelled3.load(Ordering::Relaxed) {
                        push(&input2, &packet);
                    }
                });
                let capture = match capture {
                    Ok(capture) => capture,
                    Err(e) => {
                        if !std::mem::replace(&mut warned, true) {
                            log::warn!("No se pudo capturar el audio del sistema ({e}); se reintentará");
                        }
                        wait(Duration::from_secs(3));
                        continue;
                    }
                };
                warned = false;
                log::info!("Captura del audio del sistema iniciada («{}»)", capture.device_name());
                let mut checked = Instant::now();
                while !cancelled2.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                    if capture.failed() {
                        log::warn!("La captura del audio del sistema se detuvo; se vuelve a abrir");
                        break;
                    }
                    // La salida por defecto cambió (auriculares, otra tarjeta): se sigue a la nueva.
                    if checked.elapsed() >= Duration::from_secs(1) {
                        checked = Instant::now();
                        if wasapi::default_device_id(false).is_some_and(|id| id != capture.device_id()) {
                            log::info!("Cambió la salida de audio por defecto; se captura la nueva");
                            break;
                        }
                    }
                }
                drop(capture);
                wait(Duration::from_millis(500));
            }
        });
        Self { cancelled }
    }
}

impl Drop for SystemAudio {
    fn drop(&mut self) {
        // El hilo la suelta en ≤100 ms.
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

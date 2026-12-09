//! Cámara en Windows con Media Foundation (`platform::mfcam`): un hilo por
//! captura lee los fotogramas y los entrega al `FrameSlot` a su hora, como el
//! `AvCapture` de macOS (formato elegido igual, parada tras un rato sin nadie
//! que use los frames y reapertura si se desconecta o se cuelga).

use super::DeviceInfo;
use crate::engine::capture::FrameSlot;
use crate::engine::sys;
use platform::mfcam::{self, Camera};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Margen de presentación, el mismo que en macOS (`devices::CAPTURE_PLAYOUT`).
const CAPTURE_PLAYOUT: Duration = Duration::from_millis(50);
/// Tras un intento fallido de abrir la cámara, cuándo se reintenta.
const REOPEN_AFTER: Duration = Duration::from_secs(3);
/// Sin muestras durante este tiempo, la captura se da por colgada y se reabre.
const STALLED_AFTER: Duration = Duration::from_secs(3);
/// Tiempo seguido sin nadie que use los frames tras el que se cierra la cámara
/// (y se apaga su piloto). Al volver a usarse se abre de nuevo.
const CAMERA_IDLE_STOP: Duration = Duration::from_secs(30);

pub fn list_cameras() -> Vec<DeviceInfo> {
    mfcam::devices().into_iter().map(|d| DeviceInfo { id: d.id, name: d.name }).collect()
}

/// ¿Está conectada la cámara `wanted` (o alguna, si no se pidió ninguna)?
fn connected(wanted: Option<&str>) -> bool {
    let devices = mfcam::devices();
    match wanted {
        Some(id) => devices.iter().any(|d| d.id.eq_ignore_ascii_case(id)),
        None => !devices.is_empty(),
    }
}

#[derive(Default)]
struct State {
    /// Última muestra recibida (`sys::now_ns`).
    seen: AtomicU64,
    /// Cuándo terminó el último intento de abrirla, saliera bien o no (0: aún no).
    settled: AtomicU64,
    /// Abierta (o cerrada a propósito por `paused`).
    running: AtomicBool,
    /// Cerrada a propósito porque nadie usa sus frames.
    paused: AtomicBool,
    /// Falló o se desconectó con la captura en marcha.
    failed: AtomicBool,
}

pub struct CameraCapture {
    cancelled: Arc<AtomicBool>,
    state: Arc<State>,
    /// Enlace simbólico pedido; None = la primera cámara.
    wanted: Option<String>,
}

impl CameraCapture {
    /// `canvas`: alto y fps del lienzo, para elegir el formato de la cámara.
    /// `active`: si alguien usa los frames (ver `CAMERA_IDLE_STOP`).
    pub fn start(device_id: &str, slot: Arc<FrameSlot>, canvas: (u32, u32), active: Arc<AtomicBool>) -> Self {
        let wanted = Some(device_id.to_string()).filter(|s| !s.is_empty());
        let cancelled = Arc::new(AtomicBool::new(false));
        let state = Arc::new(State::default());
        let (id, stop, shared) = (wanted.clone(), cancelled.clone(), state.clone());
        // La lectura bloquea hasta cada fotograma: en su propio hilo.
        platform::process::spawn_detached("midulive-camera", move || {
            platform::process::set_thread_qos(platform::process::ThreadQos::UserInitiated);
            run(id.as_deref(), &slot, canvas, &active, &stop, &shared);
        });
        Self { cancelled, state, wanted }
    }

    /// Hay que reabrir la captura: se desconectó o falló, dejó de entregar
    /// muestras, o no se pudo abrir y ya está conectada. Una cámara concreta
    /// nunca se sustituye por otra: sólo cuenta que vuelva la suya.
    pub fn needs_restart(&self) -> bool {
        let state = &self.state;
        if state.failed.load(Ordering::Relaxed) {
            return true;
        }
        let now = sys::now_ns();
        if state.running.load(Ordering::Relaxed) {
            let silent = now.saturating_sub(state.seen.load(Ordering::Relaxed));
            return !state.paused.load(Ordering::Relaxed) && silent >= STALLED_AFTER.as_nanos() as u64;
        }
        let settled = state.settled.load(Ordering::Relaxed);
        settled != 0 && now.saturating_sub(settled) >= REOPEN_AFTER.as_nanos() as u64 && connected(self.wanted.as_deref())
    }
}

impl Drop for CameraCapture {
    fn drop(&mut self) {
        // El hilo cierra la cámara tras el fotograma que esté esperando.
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

/// Cuándo presentar un fotograma capturado hace `age`.
fn presentation(age: Option<Duration>) -> Instant {
    let now = Instant::now();
    let captured = match age {
        Some(age) if age < Duration::from_secs(5) => now.checked_sub(age).unwrap_or(now),
        _ => now,
    };
    (captured + CAPTURE_PLAYOUT).max(now)
}

fn run(id: Option<&str>, slot: &FrameSlot, canvas: (u32, u32), active: &AtomicBool, cancelled: &AtomicBool, state: &State) {
    let now = sys::now_ns;
    while !cancelled.load(Ordering::Relaxed) {
        let mut camera = match Camera::open(id, canvas.0, canvas.1) {
            Ok(camera) => camera,
            Err(e) => {
                log::warn!("No se pudo abrir la cámara {}: {e}", id.unwrap_or("predeterminada"));
                state.running.store(false, Ordering::Relaxed);
                state.settled.store(now(), Ordering::Relaxed);
                return;
            }
        };
        log::info!("Captura de cámara iniciada: {}", camera.description());
        state.seen.store(now(), Ordering::Relaxed);
        state.settled.store(now(), Ordering::Relaxed);
        state.running.store(true, Ordering::Relaxed);
        state.paused.store(false, Ordering::Relaxed);
        let mut idle_since = None::<Instant>;
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            let in_use = active.load(Ordering::Relaxed);
            if in_use {
                idle_since = None;
            } else if idle_since.get_or_insert_with(Instant::now).elapsed() >= CAMERA_IDLE_STOP {
                break;
            }
            // Sin nadie que use los frames se siguen leyendo (la cámara sigue
            // lista para volver al instante), pero no se copian.
            match camera.read(in_use) {
                Ok(Some(frame)) => {
                    // Lo que llegue mientras se cierra ya no cuenta (si no, se
                    // mezclaría con la captura que la sustituye).
                    if cancelled.load(Ordering::Relaxed) {
                        return;
                    }
                    state.seen.store(now(), Ordering::Relaxed);
                    if let Some(image) = frame.image {
                        slot.schedule(presentation(frame.age), image);
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    if !cancelled.load(Ordering::Relaxed) {
                        log::warn!("{} dejó de funcionar: {e}", camera.device().name);
                        state.running.store(false, Ordering::Relaxed);
                        state.failed.store(true, Ordering::Relaxed);
                    }
                    return;
                }
            }
        }
        state.paused.store(true, Ordering::Relaxed);
        drop(camera);
        log::info!("Cámara detenida: nadie usa sus frames");
        while !active.load(Ordering::Relaxed) {
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        log::info!("Cámara reanudada");
    }
}

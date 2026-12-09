//! Gemelo de `devices` fuera de macOS: captura de pantallas y ventanas con
//! Windows.Graphics.Capture. Cámaras, micrófonos y audio del sistema aún no
//! entregan nada: la fuente se queda sin imagen o sin sonido en vez de fallar.

use super::audio::AudioInput;
use super::capture::FrameSlot;
use super::sys::PixelBuffer;
use crate::config::VideoSettings;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

// ---------- Permisos ----------

/// Windows no pide permiso para capturar la pantalla.
pub fn screen_permission() -> bool {
    true
}

pub fn request_screen_permission() -> bool {
    true
}

// ---------- Enumeración ----------

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    /// El número de la pantalla (`\\.\DISPLAY1` → 1).
    pub id: u32,
    /// Ruta del dispositivo del monitor: no cambia aunque cambie el número.
    pub uuid: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShareableContent {
    pub displays: Vec<DisplayInfo>,
    pub windows: Vec<WindowInfo>,
}

pub fn list_shareable() -> ShareableContent {
    let displays = platform::wgc::monitors()
        .into_iter()
        .map(|m| DisplayInfo { id: m.number, uuid: m.uuid, width: m.width, height: m.height })
        .collect();
    let windows = platform::wgc::windows()
        .into_iter()
        .filter(|w| w.width >= 120 && w.height >= 80)
        .map(|w| WindowInfo { id: w.id as u32, title: w.title, app: w.app, width: w.width, height: w.height })
        .collect();
    ShareableContent { displays, windows }
}

/// Nombre de cada pantalla («DELL U2723QE»…) por su número.
pub fn display_names() -> HashMap<u32, String> {
    platform::wgc::monitors().into_iter().filter(|m| !m.name.is_empty()).map(|m| (m.number, m.name)).collect()
}

/// Pantalla principal.
pub fn main_display_id() -> u32 {
    platform::wgc::monitors().into_iter().find(|m| m.primary).map_or(0, |m| m.number)
}

/// Pantallas conectadas: la interfaz las sigue para rehacer las capturas cuando cambian.
pub fn active_displays() -> Vec<u32> {
    platform::wgc::monitors().into_iter().map(|m| m.number).collect()
}

/// Identificador estable de una pantalla (vacío si no se sabe).
pub fn display_uuid(id: u32) -> String {
    platform::wgc::monitors().into_iter().find(|m| m.number == id).map(|m| m.uuid).unwrap_or_default()
}
pub fn list_cameras() -> Vec<DeviceInfo> {
    Vec::new()
}

pub fn list_microphones() -> Vec<DeviceInfo> {
    Vec::new()
}

pub fn default_microphone() -> Option<DeviceInfo> {
    None
}

/// Nombre aproximado de un dispositivo que no está conectado, sacado de su
/// identificador. Los que se saben leer son los uniqueID de CoreAudio: aquí, ninguno.
pub fn name_from_unique_id(_id: &str) -> Option<String> {
    None
}

// ---------- Captura de pantalla / ventana / audio del sistema ----------

// Sin backend nadie lee los campos; los usará el de esta plataforma.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub enum ScreenTarget {
    Display { display: super::capture::DisplayRef, cursor: bool },
    Window(u32),
    /// Sólo audio del sistema (vídeo mínimo descartado).
    SystemAudio,
}

/// Captura de una pantalla o ventana con Windows.Graphics.Capture. Si el origen
/// aún no existe (pantalla apagada, ventana cerrada) se reintenta hasta que
/// aparezca o se suelte la captura; si la captura se pierde, se vuelve a abrir.
pub struct ScreenCapture {
    cancelled: Arc<AtomicBool>,
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl ScreenCapture {
    pub fn start(
        target: ScreenTarget,
        slot: Option<Arc<FrameSlot>>,
        _audio: Option<Arc<AudioInput>>,
        _video: &VideoSettings,
        _active: Option<Arc<AtomicBool>>,
    ) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (Some(slot), false) = (slot, matches!(target, ScreenTarget::SystemAudio)) else {
            log::warn!("La captura de {target:?} aún no está disponible en este sistema");
            return Self { cancelled };
        };
        let stop = cancelled.clone();
        let spawned = std::thread::Builder::new().name("midulive-capture".into()).spawn(move || {
            let mut warned = false;
            while !stop.load(Ordering::Relaxed) {
                match open(&target, slot.clone()) {
                    Ok(capture) => {
                        warned = false;
                        log::info!("Captura de {target:?} abierta");
                        // Se mantiene viva mientras no se cancele y el origen siga existiendo.
                        while !stop.load(Ordering::Relaxed) && still_there(&target) {
                            std::thread::sleep(Duration::from_millis(250));
                        }
                        drop(capture);
                    }
                    Err(e) => {
                        if !warned {
                            warned = true;
                            log::warn!("No se pudo abrir la captura de {target:?}: {e}; se reintenta");
                        }
                        std::thread::sleep(Duration::from_secs(2));
                    }
                }
            }
        });
        if let Err(e) = spawned {
            log::error!("No se pudo crear el hilo de captura: {e}");
        }
        Self { cancelled }
    }
}

fn wgc_target(target: &ScreenTarget) -> Option<(platform::wgc::Target, bool)> {
    match target {
        ScreenTarget::Display { display, cursor } => {
            let monitors = platform::wgc::monitors();
            let number = display.resolve(monitors.iter().map(|m| m.number), display_uuid)?;
            let monitor = monitors.into_iter().find(|m| m.number == number)?;
            Some((platform::wgc::Target::Monitor(monitor.id), *cursor))
        }
        ScreenTarget::Window(id) => Some((platform::wgc::Target::Window(u64::from(*id)), true)),
        ScreenTarget::SystemAudio => None,
    }
}

fn open(target: &ScreenTarget, slot: Arc<FrameSlot>) -> Result<platform::wgc::Capture, String> {
    let gpu = platform::d3d::Gpu::shared().ok_or("no hay GPU con Direct3D 11")?;
    let (wgc, cursor) = wgc_target(target).ok_or("el origen no está conectado")?;
    let sink: platform::wgc::FrameSink = Box::new(move |texture, _time| {
        slot.publish(PixelBuffer::from_texture(texture, platform::cv::ColorMatrix::Bt709));
    });
    platform::wgc::Capture::start(&gpu, &wgc, cursor, sink)
}

/// ¿Sigue existiendo el origen? (Una pantalla desconectada o una ventana cerrada.)
fn still_there(target: &ScreenTarget) -> bool {
    match target {
        ScreenTarget::Window(id) => platform::wgc::windows().iter().any(|w| w.id == u64::from(*id)),
        _ => wgc_target(target).is_some(),
    }
}
// ---------- Cámara y micrófono ----------

/// Cámara o micrófono sin backend: no entrega muestras.
pub struct AvCapture {
    video: bool,
}

impl AvCapture {
    pub fn camera(_device_id: &str, _slot: Arc<FrameSlot>, _canvas: (u32, u32), _active: Arc<AtomicBool>) -> Self {
        log::warn!("La captura de cámara aún no está disponible en este sistema");
        Self { video: true }
    }

    pub fn microphone(_device_id: Option<&str>, _input: Arc<AudioInput>) -> Self {
        log::warn!("La captura de micrófono aún no está disponible en este sistema");
        Self { video: false }
    }

    /// Nunca: reabrirla daría lo mismo y llenaría el registro.
    pub fn needs_restart(&self, _follow_default: bool) -> bool {
        false
    }

    pub fn is_camera(&self) -> bool {
        self.video
    }
}

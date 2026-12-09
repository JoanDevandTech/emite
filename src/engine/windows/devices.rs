//! Gemelo de `devices` fuera de macOS: pantallas y ventanas con
//! Windows.Graphics.Capture; micrófono y audio del sistema con WASAPI (ver
//! `audio_capture`); cámara con Media Foundation (ver `camera`).

#[path = "camera.rs"]
mod camera;

use super::audio::AudioInput;
use super::audio_capture::{Microphone, SystemAudio};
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
    camera::list_cameras()
}

fn to_info(device: platform::wasapi::Device) -> DeviceInfo {
    DeviceInfo { id: device.id, name: device.name }
}

pub fn list_microphones() -> Vec<DeviceInfo> {
    platform::wasapi::list_devices(true).into_iter().map(to_info).collect()
}

/// Micrófono que usa el sistema por defecto (Configuración → Sonido → Entrada).
pub fn default_microphone() -> Option<DeviceInfo> {
    platform::wasapi::default_device(true).map(to_info)
}

/// Nombre de un dispositivo que no está conectado: Windows lo recuerda por su
/// identificador de endpoint.
pub fn name_from_unique_id(id: &str) -> Option<String> {
    platform::wasapi::device_name(id)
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
/// Con `ScreenTarget::SystemAudio`, el audio del sistema (ver `audio_capture`).
pub struct ScreenCapture {
    cancelled: Arc<AtomicBool>,
    _system_audio: Option<SystemAudio>,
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
        audio: Option<Arc<AudioInput>>,
        _video: &VideoSettings,
        _active: Option<Arc<AtomicBool>>,
    ) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        if let (ScreenTarget::SystemAudio, Some(audio)) = (&target, audio) {
            return Self { cancelled, _system_audio: Some(SystemAudio::start(audio)) };
        }
        let (Some(slot), false) = (slot, matches!(target, ScreenTarget::SystemAudio)) else {
            log::warn!("La captura de {target:?} aún no está disponible en este sistema");
            return Self { cancelled, _system_audio: None };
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
        Self { cancelled, _system_audio: None }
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

/// Cámara (ver `camera`) o micrófono (WASAPI).
pub struct AvCapture {
    video: bool,
    mic: Option<Microphone>,
    camera: Option<camera::CameraCapture>,
}

impl AvCapture {
    /// `canvas`: alto y fps del lienzo; `active`: si alguien usa los frames.
    pub fn camera(device_id: &str, slot: Arc<FrameSlot>, canvas: (u32, u32), active: Arc<AtomicBool>) -> Self {
        Self { video: true, mic: None, camera: Some(camera::CameraCapture::start(device_id, slot, canvas, active)) }
    }

    /// `device_id`: identificador de endpoint de WASAPI; `None` = predeterminado.
    pub fn microphone(device_id: Option<&str>, input: Arc<AudioInput>) -> Self {
        Self { video: false, mic: Some(Microphone::start(device_id, input)), camera: None }
    }

    /// Hay que reabrir el micrófono (ver `Microphone::needs_restart`) o la cámara
    /// (ver `CameraCapture::needs_restart`).
    pub fn needs_restart(&self, follow_default: bool) -> bool {
        self.mic.as_ref().is_some_and(|mic| mic.needs_restart(follow_default))
            || self.camera.as_ref().is_some_and(camera::CameraCapture::needs_restart)
    }

    pub fn is_camera(&self) -> bool {
        self.video
    }
}

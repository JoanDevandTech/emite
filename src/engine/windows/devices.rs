//! Gemelo de `devices` fuera de macOS. Micrófono y audio del sistema con
//! WASAPI (ver `audio_capture`); aún no hay captura de pantalla ni cámara: no
//! se listan y no entregan nada, así que la fuente se queda sin imagen en vez de fallar.

use super::audio::AudioInput;
use super::audio_capture::{Microphone, SystemAudio};
use super::capture::FrameSlot;
use crate::config::VideoSettings;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

// ---------- Permisos ----------

/// Sin captura no hay permiso que pedir.
pub fn screen_permission() -> bool {
    true
}

pub fn request_screen_permission() -> bool {
    true
}

// ---------- Enumeración ----------

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    /// Vacío si macOS no lo da.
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
    ShareableContent::default()
}

pub fn display_names() -> HashMap<u32, String> {
    HashMap::new()
}

/// Sin pantallas que enumerar no hay principal: 0 no coincide con ninguna.
pub fn main_display_id() -> u32 {
    0
}

/// Pantallas conectadas, como `platform::cg::active_displays` en macOS: la
/// interfaz las sigue para rehacer las capturas cuando cambian.
pub fn active_displays() -> Vec<u32> {
    Vec::new()
}

/// Identificador estable de una pantalla (vacío si no se sabe), como
/// `platform::cg::display_uuid` en macOS.
pub fn display_uuid(_id: u32) -> String {
    String::new()
}

pub fn list_cameras() -> Vec<DeviceInfo> {
    Vec::new()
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

/// Captura de pantalla o ventana que no entrega nada (la fuente se queda sin
/// imagen); el audio del sistema sí llega (ver `audio_capture::SystemAudio`).
pub struct ScreenCapture {
    _system_audio: Option<SystemAudio>,
}

impl ScreenCapture {
    pub fn start(
        target: ScreenTarget,
        _slot: Option<Arc<FrameSlot>>,
        audio: Option<Arc<AudioInput>>,
        _video: &VideoSettings,
        _active: Option<Arc<AtomicBool>>,
    ) -> Self {
        if let (ScreenTarget::SystemAudio, Some(audio)) = (&target, audio) {
            return Self { _system_audio: Some(SystemAudio::start(audio)) };
        }
        log::warn!("La captura de {target:?} aún no está disponible en este sistema");
        Self { _system_audio: None }
    }
}

// ---------- Cámara y micrófono ----------

/// Cámara (sin backend todavía: no entrega imagen) o micrófono (WASAPI).
pub struct AvCapture {
    video: bool,
    mic: Option<Microphone>,
}

impl AvCapture {
    pub fn camera(_device_id: &str, _slot: Arc<FrameSlot>, _canvas: (u32, u32), _active: Arc<AtomicBool>) -> Self {
        log::warn!("La captura de cámara aún no está disponible en este sistema");
        Self { video: true, mic: None }
    }

    /// `device_id`: identificador de endpoint de WASAPI; `None` = predeterminado.
    pub fn microphone(device_id: Option<&str>, input: Arc<AudioInput>) -> Self {
        Self { video: false, mic: Some(Microphone::start(device_id, input)) }
    }

    /// Hay que reabrir el micrófono (ver `Microphone::needs_restart`). La cámara,
    /// sin backend, nunca: reabrirla daría lo mismo y llenaría el registro.
    pub fn needs_restart(&self, follow_default: bool) -> bool {
        self.mic.as_ref().is_some_and(|mic| mic.needs_restart(follow_default))
    }

    pub fn is_camera(&self) -> bool {
        self.video
    }
}

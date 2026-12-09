//! Gemelo de `devices` fuera de macOS: aún no hay captura de pantalla ni
//! micrófono. No se listan dispositivos y las capturas no entregan nada,
//! así que la fuente se queda sin imagen o sin sonido en vez de fallar.
//! La cámara va con Media Foundation (ver `camera`).

#[path = "camera.rs"]
mod camera;

use super::audio::AudioInput;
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
    camera::list_cameras()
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

/// Captura que no entrega nada: la fuente se queda sin imagen ni sonido.
pub struct ScreenCapture {
    _private: (),
}

impl ScreenCapture {
    pub fn start(
        target: ScreenTarget,
        _slot: Option<Arc<FrameSlot>>,
        _audio: Option<Arc<AudioInput>>,
        _video: &VideoSettings,
        _active: Option<Arc<AtomicBool>>,
    ) -> Self {
        log::warn!("La captura de {target:?} aún no está disponible en este sistema");
        Self { _private: () }
    }
}

// ---------- Cámara y micrófono ----------

/// Cámara (ver `camera`) o micrófono sin backend, que no entrega muestras.
pub struct AvCapture {
    video: bool,
    camera: Option<camera::CameraCapture>,
}

impl AvCapture {
    /// `canvas`: alto y fps del lienzo; `active`: si alguien usa los frames.
    pub fn camera(device_id: &str, slot: Arc<FrameSlot>, canvas: (u32, u32), active: Arc<AtomicBool>) -> Self {
        Self { video: true, camera: Some(camera::CameraCapture::start(device_id, slot, canvas, active)) }
    }

    pub fn microphone(_device_id: Option<&str>, _input: Arc<AudioInput>) -> Self {
        log::warn!("La captura de micrófono aún no está disponible en este sistema");
        Self { video: false, camera: None }
    }

    /// La cámara, según `CameraCapture::needs_restart`. El micrófono nunca:
    /// reabrirlo daría lo mismo y llenaría el registro.
    pub fn needs_restart(&self, _follow_default: bool) -> bool {
        self.camera.as_ref().is_some_and(camera::CameraCapture::needs_restart)
    }

    pub fn is_camera(&self) -> bool {
        self.video
    }
}

// Fuera de macOS, parte de estos módulos sólo la leen backends que aún no existen.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod audio;
#[cfg(windows)]
#[path = "windows/audio_capture.rs"]
mod audio_capture;
#[cfg(target_os = "macos")]
pub mod browser;
#[cfg(not(target_os = "macos"))]
#[path = "windows/browser.rs"]
pub mod browser;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod capture;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod compositor;
pub mod core;
#[cfg(target_os = "macos")]
pub mod devices;
#[cfg(not(target_os = "macos"))]
#[path = "windows/devices.rs"]
pub mod devices;
pub mod enhanced;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod flv;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod gpu;
#[cfg(target_os = "macos")]
pub mod media;
#[cfg(not(target_os = "macos"))]
#[path = "windows/media.rs"]
pub mod media;
// Fuera de macOS, el `objc2::rc::autoreleasepool` del código compartido sólo ejecuta el cierre.
#[cfg(not(target_os = "macos"))]
#[path = "windows/objc2.rs"]
pub mod objc2;
pub mod output;
pub mod recorder;
pub mod rtmp;
#[cfg(target_os = "macos")]
pub mod segment;
#[cfg(not(target_os = "macos"))]
#[path = "windows/segment.rs"]
pub mod segment;
pub mod sys;
#[cfg(target_os = "macos")]
pub mod video_encoder;
#[cfg(not(target_os = "macos"))]
#[path = "windows/video_encoder.rs"]
pub mod video_encoder;
pub mod voice;

pub use self::core::{DestStats, Engine, FrameHealth, Stats};
pub use self::output::DestState;

use self::audio::AudioInput;
use self::capture::{CaptureKey, FrameSlot};
use crate::config::VideoSettings;
use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub(super) fn frame_timings_enabled() -> bool {
    std::env::var_os("MIDULIVE_FRAME_TIMINGS").is_some_and(|v| v == "1")
}

/// Arranca la captura de vídeo para `key`. La sesión se detiene al soltar el valor devuelto.
/// `control` sólo se usa con vídeos: su audio y si se repite. `consuming` indica
/// si alguien usa los frames (las páginas web no se capturan si no).
pub fn start_capture(
    key: &CaptureKey,
    slot: Arc<FrameSlot>,
    video: &VideoSettings,
    control: Option<Arc<media::VideoControl>>,
    consuming: &Arc<AtomicBool>,
) -> Arc<dyn Any + Send + Sync> {
    use devices::{AvCapture, ScreenCapture, ScreenTarget};
    match key {
        CaptureKey::Display { display, cursor } => {
            let target = ScreenTarget::Display { display: display.clone(), cursor: *cursor };
            Arc::new(ScreenCapture::start(target, Some(slot), None, video, Some(consuming.clone())))
        }
        CaptureKey::Window(id) => {
            let target = ScreenTarget::Window(*id);
            Arc::new(ScreenCapture::start(target, Some(slot), None, video, Some(consuming.clone())))
        }
        CaptureKey::Camera(device) => {
            Arc::new(AvCapture::camera(device, slot, (video.height.min(video.width), video.fps), consuming.clone()))
        }
        CaptureKey::Video(path) => {
            Arc::new(media::VideoPlayer::start(path, slot, control.unwrap_or_default(), consuming.clone(), video.fps))
        }
        CaptureKey::Browser(source) => Arc::new(browser::BrowserCapture::start(source, slot, consuming.clone())),
    }
}

pub fn start_mic(device: Option<&str>, input: Arc<AudioInput>) -> Option<Arc<dyn Any + Send + Sync>> {
    Some(Arc::new(devices::AvCapture::microphone(device, input)))
}

pub fn start_system_audio(input: Arc<AudioInput>) -> Option<Arc<dyn Any + Send + Sync>> {
    let video = VideoSettings::default();
    Some(Arc::new(devices::ScreenCapture::start(devices::ScreenTarget::SystemAudio, None, Some(input), &video, None)))
}

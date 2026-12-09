//! Cámaras con Media Foundation: enumeración (`MFEnumDeviceSources`) y lectura
//! síncrona de fotogramas con `IMFSourceReader`.
//!
//! El formato de la cámara se elige como en macOS (`capture::lock_camera_format`):
//! con los fps del lienzo (o los más altos por debajo), el más pequeño que llegue
//! a su alto o, si ninguno llega, el más grande. La imagen sale en NV12 (el
//! lector inserta el decodificador de MJPG o el conversor de YUY2 si hace falta)
//! y se copia a un `PixelBuffer` de la CPU.

use std::ptr::null_mut;
use std::time::Duration;

use windows::Win32::Media::KernelStreaming::{
    IKsControl, KSIDENTIFIER, KSIDENTIFIER_0, KSIDENTIFIER_0_0, KSPROPERTY_CAMERACONTROL_AUTO_EXPOSURE_PRIORITY,
    KSPROPERTY_CAMERACONTROL_FLAGS_MANUAL, KSPROPERTY_CAMERACONTROL_S, KSPROPERTY_TYPE_GET, KSPROPERTY_TYPE_SET,
    PROPSETID_VIDCAP_CAMERACONTROL,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::Interface;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, HSTRING, PWSTR};

use crate::cv::PixelBuffer;
use crate::mfplay::{VideoLayout, attr_pair, ensure_mta, err, negotiate_video};

/// Una cámara conectada.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// Enlace simbólico del dispositivo: estable mientras siga en el mismo puerto.
    pub id: String,
    pub name: String,
}

fn string(attributes: &IMFAttributes, key: &GUID) -> Option<String> {
    let (mut p, mut len) = (PWSTR::null(), 0u32);
    // SAFETY: la cadena la reserva Media Foundation y se libera aquí una vez leída.
    unsafe {
        attributes.GetAllocatedString(key, &mut p, &mut len).ok()?;
        let value = p.to_string().ok();
        CoTaskMemFree(Some(p.0.cast_const().cast()));
        value
    }
}

fn video_capture_attributes(symbolic_link: Option<&str>) -> Result<IMFAttributes, String> {
    // SAFETY: atributos recién creados; la cadena vive durante la llamada.
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 2).map_err(|e| err(e, "MFCreateAttributes"))?;
        let attributes = attributes.ok_or("MFCreateAttributes sin atributos")?;
        attributes
            .SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)
            .map_err(|e| err(e, "SetGUID"))?;
        if let Some(link) = symbolic_link {
            attributes
                .SetString(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, &HSTRING::from(link))
                .map_err(|e| err(e, "SetString"))?;
        }
        Ok(attributes)
    }
}

/// Prefijo del id de las cámaras que sólo existen en DirectShow (ver `dshow`).
const DSHOW: &str = "dshow:";

/// Cámaras conectadas, en el orden del sistema, y después las que sólo ofrece
/// DirectShow (cámaras virtuales como NVIDIA Broadcast u OBS).
pub fn devices() -> Vec<Device> {
    let mut all = mf_devices();
    let virtual_cameras: Vec<Device> = crate::dshow::names()
        .into_iter()
        .filter(|name| !all.iter().any(|d| d.name.eq_ignore_ascii_case(name)))
        .map(|name| Device { id: format!("{DSHOW}{name}"), name })
        .collect();
    all.extend(virtual_cameras);
    all
}

fn mf_devices() -> Vec<Device> {
    ensure_mta();
    let Ok(attributes) = video_capture_attributes(None) else { return Vec::new() };
    let (mut list, mut count): (*mut Option<IMFActivate>, u32) = (null_mut(), 0);
    // SAFETY: el array devuelto tiene `count` elementos; cada uno se toma una vez
    // y el array se libera con CoTaskMemFree.
    unsafe {
        if MFEnumDeviceSources(&attributes, &mut list, &mut count).is_err() || list.is_null() {
            return Vec::new();
        }
        let all: Vec<IMFActivate> = (0..count as usize).filter_map(|i| list.add(i).read()).collect();
        CoTaskMemFree(Some(list.cast_const().cast()));
        all.iter()
            .filter_map(|activate| {
                let id = string(activate, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)?;
                let name = string(activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME).unwrap_or_else(|| id.clone());
                Some(Device { id, name })
            })
            .collect()
    }
}

/// Un formato que ofrece la cámara.
struct Mode {
    media_type: IMFMediaType,
    width: u32,
    height: u32,
    rate: f64,
    subtype: GUID,
}

impl Mode {
    /// Preferencia entre formatos del mismo tamaño: lo que menos cuesta pasar a NV12.
    fn cost(&self) -> u8 {
        match self.subtype {
            s if s == MFVideoFormat_NV12 => 0,
            s if s == MFVideoFormat_YUY2 => 1,
            s if s == MFVideoFormat_MJPG => 2,
            _ => 3,
        }
    }

    fn subtype_name(&self) -> String {
        let fourcc = self.subtype.data1.to_le_bytes();
        if fourcc.iter().all(u8::is_ascii_alphanumeric) {
            String::from_utf8_lossy(&fourcc).into_owned()
        } else {
            format!("{:?}", self.subtype)
        }
    }
}

/// Frecuencia que se considera la del lienzo (como en macOS).
fn rate_matches(rate: f64, fps: f64) -> bool {
    (rate - fps).abs() < 0.1
}

/// Elige el formato como en macOS. `None`: se deja el que traiga la cámara.
fn choose(modes: &[Mode], canvas_height: u32, canvas_fps: f64) -> Option<&Mode> {
    let fps = if modes.iter().any(|m| rate_matches(m.rate, canvas_fps)) {
        canvas_fps
    } else {
        // Los más altos por debajo de los del lienzo (p. ej. 30 en un lienzo a 60).
        let below = modes.iter().map(|m| m.rate).filter(|r| *r < canvas_fps && *r >= 1.0).fold(0.0, f64::max);
        if below <= 0.0 {
            return None;
        }
        below
    };
    let mut best: Option<&Mode> = None;
    for mode in modes.iter().filter(|m| rate_matches(m.rate, fps)) {
        let better = match best {
            None => true,
            Some(b) => {
                let (reaches, best_reaches) = (mode.height >= canvas_height, b.height >= canvas_height);
                match (reaches, best_reaches) {
                    (true, false) => true,
                    (false, true) => false,
                    _ if mode.height != b.height => (mode.height < b.height) == reaches,
                    _ => (mode.cost(), std::cmp::Reverse(mode.width)) < (b.cost(), std::cmp::Reverse(b.width)),
                }
            }
        };
        if better {
            best = Some(mode);
        }
    }
    best
}

/// Una cámara abierta. Se cierra (y se apaga su piloto) al soltarla.
pub struct Camera {
    backend: Backend,
    device: Device,
    description: String,
}

enum Backend {
    MediaFoundation(Reader),
    DirectShow(crate::dshow::Capture),
}

/// Lector de Media Foundation de una cámara.
struct Reader {
    reader: IMFSourceReader,
    source: IMFMediaSource,
    layout: VideoLayout,
    /// Prioridad de autoexposición que tenía la cámara, para devolvérsela al cerrar.
    exposure_priority: Option<i32>,
}

/// Prioridad de autoexposición de UVC: con 1 la cámara alarga la exposición y
/// baja los fps con poca luz (a 15 o menos); con 0 mantiene los del formato.
/// Es el equivalente a fijar la duración del fotograma en macOS.
fn exposure_priority(source: &IMFMediaSource, set: Option<i32>) -> Option<i32> {
    let control = source.cast::<IKsControl>().ok()?;
    let mut data = KSPROPERTY_CAMERACONTROL_S {
        Property: KSIDENTIFIER {
            Anonymous: KSIDENTIFIER_0 {
                Anonymous: KSIDENTIFIER_0_0 {
                    Set: PROPSETID_VIDCAP_CAMERACONTROL,
                    Id: KSPROPERTY_CAMERACONTROL_AUTO_EXPOSURE_PRIORITY.0 as u32,
                    Flags: if set.is_some() { KSPROPERTY_TYPE_SET } else { KSPROPERTY_TYPE_GET },
                },
            },
        },
        Value: set.unwrap_or(0),
        Flags: KSPROPERTY_CAMERACONTROL_FLAGS_MANUAL as u32,
        Capabilities: 0,
    };
    let size = size_of::<KSPROPERTY_CAMERACONTROL_S>() as u32;
    let mut returned = 0u32;
    let pointer: *mut KSPROPERTY_CAMERACONTROL_S = &mut data;
    // SAFETY: la propiedad y los datos son la misma estructura, del tamaño que se
    // declara, y viven durante la llamada (así lo pide `KSPROPERTY_CAMERACONTROL_S`).
    unsafe { control.KsProperty(pointer.cast::<KSIDENTIFIER>(), size, pointer.cast(), size, &mut returned) }.ok()?;
    Some(data.Value)
}

/// Un fotograma de la cámara.
pub struct Frame {
    /// La imagen, si se pidió copiarla.
    pub image: Option<PixelBuffer>,
    /// Cuánto hace que se capturó, si la cámara lo dice.
    pub age: Option<Duration>,
}

impl Camera {
    /// Abre `id` (o la primera cámara si es `None`) con el formato que mejor
    /// encaja con un lienzo de `canvas_height` líneas a `fps`.
    pub fn open(id: Option<&str>, canvas_height: u32, fps: u32) -> Result<Camera, String> {
        ensure_mta();
        let all = devices();
        let device = match id {
            Some(id) => all.into_iter().find(|d| d.id.eq_ignore_ascii_case(id)).ok_or("la cámara no está conectada")?,
            None => all.into_iter().next().ok_or("no hay ninguna cámara")?,
        };
        if device.id.starts_with(DSHOW) {
            let capture = crate::dshow::Capture::open(&device.name, canvas_height, fps)?;
            let description = capture.description().to_string();
            return Ok(Camera { backend: Backend::DirectShow(capture), device, description });
        }
        let attributes = video_capture_attributes(Some(&device.id))?;
        // SAFETY: llamadas FFI sobre objetos recién creados, en el orden que pide
        // Media Foundation: fuente, formato nativo y lector.
        unsafe {
            let source = MFCreateDeviceSource(&attributes).map_err(|e| err(e, "No se pudo abrir la cámara"))?;
            let opened = Self::configure(&source, &device, canvas_height, fps);
            if opened.is_err() {
                let _ = source.Shutdown();
            }
            let (reader, layout, description) = opened?;
            // Fps constantes aunque haya poca luz (si la cámara deja elegir).
            let exposure_priority = exposure_priority(&source, None)
                .filter(|&previous| previous != 0 && exposure_priority(&source, Some(0)).is_some());
            if exposure_priority.is_some() {
                log::info!("{}: fps fijos aunque haya poca luz", device.name);
            }
            let reader = Reader { reader, source, layout, exposure_priority };
            Ok(Camera { backend: Backend::MediaFoundation(reader), device, description })
        }
    }

    unsafe fn configure(
        source: &IMFMediaSource,
        device: &Device,
        canvas_height: u32,
        fps: u32,
    ) -> Result<(IMFSourceReader, VideoLayout, String), String> {
        // SAFETY: ver `open`.
        unsafe {
            let presentation = source.CreatePresentationDescriptor().map_err(|e| err(e, "CreatePresentationDescriptor"))?;
            let (mut selected, mut stream) = (Default::default(), None);
            presentation.GetStreamDescriptorByIndex(0, &mut selected, &mut stream).map_err(|e| err(e, "flujo"))?;
            let handler = stream.ok_or("la cámara no tiene flujo de vídeo")?.GetMediaTypeHandler().map_err(|e| err(e, "formatos"))?;
            let count = handler.GetMediaTypeCount().unwrap_or(0);
            let modes: Vec<Mode> = (0..count)
                .filter_map(|i| {
                    let media_type = handler.GetMediaTypeByIndex(i).ok()?;
                    let (width, height) = attr_pair(&media_type, &MF_MT_FRAME_SIZE)?;
                    let (num, den) = attr_pair(&media_type, &MF_MT_FRAME_RATE).unwrap_or((0, 1));
                    let rate = if den > 0 { f64::from(num) / f64::from(den) } else { 0.0 };
                    let subtype = media_type.GetGUID(&MF_MT_SUBTYPE).ok()?;
                    Some(Mode { media_type, width, height, rate, subtype })
                })
                .collect();
            let canvas_fps = f64::from(fps.max(1));
            let mut description = format!("{}: formato por defecto", device.name);
            match choose(&modes, canvas_height, canvas_fps) {
                Some(mode) => match handler.SetCurrentMediaType(&mode.media_type) {
                    Ok(()) => {
                        description = format!(
                            "{}: {}×{} {} a {:.0} fps (lienzo de {canvas_height} líneas a {canvas_fps})",
                            device.name,
                            mode.width,
                            mode.height,
                            mode.subtype_name(),
                            mode.rate
                        );
                    }
                    Err(e) => log::warn!("{}: no se pudo fijar su formato: {}", device.name, e.message()),
                },
                None => log::info!("{}: no da {canvas_fps} fps; se usa su formato por defecto", device.name),
            }
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1).map_err(|e| err(e, "MFCreateAttributes"))?;
            let attributes = attributes.ok_or("MFCreateAttributes sin atributos")?;
            // Conversión de MJPG o YUY2 a NV12 dentro del lector.
            let _ = attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1);
            let reader =
                MFCreateSourceReaderFromMediaSource(source, &attributes).map_err(|e| err(e, "MFCreateSourceReaderFromMediaSource"))?;
            let layout = negotiate_video(&reader, false)?;
            Ok((reader, layout, description))
        }
    }

    pub fn device(&self) -> &Device {
        &self.device
    }

    /// Formato elegido, para el registro.
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Espera al siguiente fotograma (bloquea hasta que llega). Copia la imagen
    /// sólo si `copy`. `Ok(None)`: no llegó muestra (un hueco del flujo). `Err`:
    /// la cámara falló o se desconectó.
    pub fn read(&mut self, copy: bool) -> Result<Option<Frame>, String> {
        match &mut self.backend {
            Backend::MediaFoundation(reader) => reader.read(copy),
            // DirectShow no da la hora de captura: se presenta al llegar.
            Backend::DirectShow(capture) => Ok(capture.read(copy)?.map(|image| Frame { image, age: None })),
        }
    }
}

impl Reader {
    fn read(&mut self, copy: bool) -> Result<Option<Frame>, String> {
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let (mut flags, mut sample) = (0u32, None);
        // SAFETY: lector válido; los punteros de salida viven durante la llamada.
        unsafe { self.reader.ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample)) }
            .map_err(|e| err(e, "ReadSample"))?;
        let flags = flags as i32;
        if flags & MF_SOURCE_READERF_ERROR.0 != 0 {
            return Err("la cámara avisó de un error".into());
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 != 0 {
            return Err("la cámara dejó de entregar imagen".into());
        }
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 != 0 {
            // SAFETY: lector válido.
            let current = unsafe { self.reader.GetCurrentMediaType(stream) }.map_err(|e| err(e, "GetCurrentMediaType"))?;
            self.layout = VideoLayout::of(&current, false).ok_or("la cámara cambió a un formato no admitido")?;
        }
        let Some(sample) = sample else { return Ok(None) };
        // La hora de las muestras de captura va en el reloj del sistema de Media
        // Foundation (el QPC en unidades de 100 ns): la edad es la diferencia.
        // SAFETY: consulta sobre una muestra válida y lectura del reloj.
        let (captured, now) = unsafe { (sample.GetSampleTime().ok(), MFGetSystemTime()) };
        let age = captured
            .and_then(|at| now.checked_sub(at))
            .and_then(|units| u64::try_from(units).ok())
            .map(|units| Duration::from_nanos(units.saturating_mul(100)));
        let image = if copy { self.layout.copy(&sample) } else { None };
        Ok(Some(Frame { image, age }))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        // El ajuste queda en la cámara: se devuelve el que tenía para otras apps.
        if let Some(previous) = self.exposure_priority {
            let _ = exposure_priority(&self.source, Some(previous));
        }
        // SAFETY: apagado de una fuente válida (soltar el lector la apagaría igual).
        unsafe {
            let _ = self.source.Shutdown();
        }
    }
}

//! Lectura de archivos de vídeo con Media Foundation (`IMFSourceReader`): el
//! gemelo de `av::Asset`/`av::Reader` de macOS.
//!
//! La imagen sale en NV12 (o BGRA si el decodificador no da otra cosa) copiada
//! a un `PixelBuffer` de la CPU sólo cuando alguien la pide (`VideoSample::image`):
//! los fotogramas que se saltan no se copian. Se decodifica por hardware (DXVA)
//! con un dispositivo D3D11 propio si la GPU lo admite; si no, por software. El
//! audio sale en PCM float32 intercalado a la frecuencia y canales pedidos (el
//! lector remuestrea: un AAC a 44,1 kHz sale a 48 kHz).
//!
//! Medido en la máquina de pruebas (H.264 1080p): por hardware, copiar cada
//! imagen a la CPU espera unos 7 ms a la GPU (casi sin gastar CPU); por software
//! la copia es de 1 ms pero decodificar ocupa núcleos. Cuando `cv` tenga
//! buffers de GPU, la textura decodificada podrá pasar sin copiarse.
//!
//! Aquí viven también los ayudantes que comparte la cámara (`mfcam`): COM en el
//! hilo y la copia de una muestra de vídeo a un `PixelBuffer`.

use std::cell::{Cell, RefCell};
use std::ptr::null_mut;
use std::rc::Rc;
use std::time::Duration;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
    ID3D11Multithread,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Variant::{VT_I8, VT_UI8};
use windows::core::{GUID, HSTRING, Interface};

use crate::cv::{
    BufferPool, ColorMatrix, PixelBuffer, kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};

/// Unidades de 100 ns por segundo (las de los tiempos de Media Foundation).
const UNITS: f64 = 10_000_000.0;

/// COM en modo MTA en el hilo actual (una vez por hilo; se cierra al acabar el
/// hilo) y Media Foundation arrancado. Si el hilo ya era STA se queda así:
/// Media Foundation funciona igual.
pub(crate) fn ensure_mta() {
    struct Apartment(bool);
    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: equilibra el `CoInitializeEx` que tuvo éxito en este mismo hilo.
                unsafe { CoUninitialize() };
            }
        }
    }
    thread_local! {
        // SAFETY: inicializa COM en el hilo actual; se equilibra al terminar el hilo.
        static APARTMENT: Apartment = Apartment(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok());
    }
    APARTMENT.with(|_| {});
    crate::mft::startup();
}

pub(crate) fn err(e: windows::core::Error, what: &str) -> String {
    format!("{what}: {}", e.message())
}

/// Par de `u32` empaquetado en un `UINT64` de un atributo (tamaño, fps…).
pub(crate) fn attr_pair(attributes: &IMFAttributes, key: &GUID) -> Option<(u32, u32)> {
    // SAFETY: lectura de un atributo de un objeto válido.
    let value = unsafe { attributes.GetUINT64(key) }.ok()?;
    Some(((value >> 32) as u32, value as u32))
}

pub(crate) fn attr_u32(attributes: &IMFAttributes, key: &GUID) -> Option<u32> {
    // SAFETY: lectura de un atributo de un objeto válido.
    unsafe { attributes.GetUINT32(key) }.ok()
}

/// Tipo de vídeo parcial (sólo el subtipo): el lector completa el resto.
pub(crate) fn video_subtype(subtype: &GUID) -> windows::core::Result<IMFMediaType> {
    // SAFETY: tipo recién creado.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        Ok(t)
    }
}

/// Pide la imagen en NV12 y, si no se puede, en BGRA. Devuelve cómo copiarla.
pub(crate) fn negotiate_video(reader: &IMFSourceReader, hd_is_bt709: bool) -> Result<VideoLayout, String> {
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mut last = String::from("sin formato de salida");
    for subtype in [MFVideoFormat_NV12, MFVideoFormat_RGB32] {
        // SAFETY: lector válido; el tipo vive durante la llamada.
        match video_subtype(&subtype).and_then(|t| unsafe { reader.SetCurrentMediaType(stream, None, &t) }) {
            Ok(()) => {
                // SAFETY: lector válido con el tipo recién fijado.
                let current = unsafe { reader.GetCurrentMediaType(stream) }.map_err(|e| err(e, "GetCurrentMediaType"))?;
                return VideoLayout::of(&current, hd_is_bt709).ok_or_else(|| "formato de vídeo no admitido".to_string());
            }
            Err(e) => last = err(e, "SetCurrentMediaType"),
        }
    }
    Err(last)
}

/// Cómo pasar las muestras de un tipo de vídeo concreto a `PixelBuffer`.
pub(crate) struct VideoLayout {
    /// Formato (FourCC de CoreVideo) de los buffers que salen.
    format: u32,
    /// RGB32 trae el cuarto byte indefinido: se escribe opaco.
    opaque: bool,
    /// Alto de la superficie decodificada (p. ej. 1088 en un vídeo de 1080).
    coded_height: usize,
    /// Rectángulo visible: origen y tamaño.
    offset: (usize, usize),
    size: (usize, usize),
    /// Paso por defecto, para búferes que no son 2D.
    stride: isize,
    pool: BufferPool,
}

impl VideoLayout {
    /// `hd_is_bt709`: sin matriz declarada, BT.709 a partir de 720 líneas
    /// (vídeos); si no, BT.601 (cámaras UVC).
    pub(crate) fn of(t: &IMFMediaType, hd_is_bt709: bool) -> Option<Self> {
        // SAFETY: lecturas de atributos de un tipo válido.
        let subtype = unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.ok()?;
        let (width, height) = attr_pair(t, &MF_MT_FRAME_SIZE)?;
        let (width, height) = (width as usize, height as usize);
        let nv12 = subtype == MFVideoFormat_NV12;
        let (format, opaque, bytes) = if nv12 {
            let full = attr_u32(t, &MF_MT_VIDEO_NOMINAL_RANGE) == Some(MFNominalRange_0_255.0 as u32);
            let format =
                if full { kCVPixelFormatType_420YpCbCr8BiPlanarFullRange } else { kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange };
            (format, false, 1)
        } else if subtype == MFVideoFormat_RGB32 {
            (kCVPixelFormatType_32BGRA, true, 4)
        } else if subtype == MFVideoFormat_ARGB32 {
            (kCVPixelFormatType_32BGRA, false, 4)
        } else {
            return None;
        };
        let (mut offset, mut size) = ((0, 0), (width, height));
        let mut area = MFVideoArea::default();
        // SAFETY: el blob se copia dentro de `area`, que tiene el tamaño que se declara.
        let got = unsafe {
            let bytes = std::slice::from_raw_parts_mut((&mut area as *mut MFVideoArea).cast::<u8>(), size_of::<MFVideoArea>());
            t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None).is_ok()
        };
        if got {
            let x = usize::try_from(area.OffsetX.value).unwrap_or(0).min(width);
            let y = usize::try_from(area.OffsetY.value).unwrap_or(0).min(height);
            let w = usize::try_from(area.Area.cx).unwrap_or(0).min(width - x);
            let h = usize::try_from(area.Area.cy).unwrap_or(0).min(height - y);
            if w > 0 && h > 0 {
                // El croma de NV12 va por parejas de píxeles: origen par.
                offset = if nv12 { (x & !1, y & !1) } else { (x, y) };
                size = (w, h);
            }
        }
        let stride = attr_u32(t, &MF_MT_DEFAULT_STRIDE).map_or((width * bytes) as isize, |s| s as i32 as isize);
        let matrix = match attr_u32(t, &MF_MT_YUV_MATRIX) {
            Some(m) if m == MFVideoTransferMatrix_BT601.0 as u32 => ColorMatrix::Bt601,
            Some(m) if m == MFVideoTransferMatrix_BT709.0 as u32 => ColorMatrix::Bt709,
            _ if hd_is_bt709 && size.1 >= 720 => ColorMatrix::Bt709,
            _ => ColorMatrix::Bt601,
        };
        let pool = BufferPool::new(size.0 as u32, size.1 as u32, format, matrix)?;
        Some(Self { format, opaque, coded_height: height, offset, size, stride, pool })
    }

    /// Copia la imagen de `sample` a un buffer nuevo.
    pub(crate) fn copy(&self, sample: &IMFSample) -> Option<PixelBuffer> {
        // SAFETY: la memoria bloqueada vive hasta el `Unlock` correspondiente, que
        // se hace después de la copia; `fill` sólo lee dentro del trozo que declara
        // el propio búfer (`Lock2DSize` o la longitud actual de `Lock`).
        unsafe {
            let buffer = if sample.GetBufferCount().ok()? == 1 {
                sample.GetBufferByIndex(0).ok()?
            } else {
                sample.ConvertToContiguousBuffer().ok()?
            };
            if let Ok(two_d) = buffer.cast::<IMF2DBuffer2>() {
                let (mut scan0, mut pitch, mut start, mut len) = (null_mut(), 0i32, null_mut(), 0u32);
                if two_d.Lock2DSize(MF2DBuffer_LockFlags_Read, &mut scan0, &mut pitch, &mut start, &mut len).is_ok() {
                    let out = (!start.is_null()).then(|| {
                        let data = std::slice::from_raw_parts(start.cast_const(), len as usize);
                        let first = (scan0 as usize).wrapping_sub(start as usize) as isize;
                        self.fill(data, first, pitch as isize)
                    });
                    let _ = two_d.Unlock2D();
                    return out.flatten();
                }
            }
            let (mut p, mut len) = (null_mut(), 0u32);
            buffer.Lock(&mut p, None, Some(&mut len)).ok()?;
            let out = (!p.is_null()).then(|| {
                let data = std::slice::from_raw_parts(p.cast_const(), len as usize);
                // Paso negativo: imagen de abajo arriba, la primera fila está al final.
                let first = if self.stride < 0 { (self.coded_height as isize - 1) * -self.stride } else { 0 };
                self.fill(data, first, self.stride)
            });
            let _ = buffer.Unlock();
            out.flatten()
        }
    }

    /// Copia desde `data`, cuya fila 0 empieza en `first` y avanza `pitch` bytes
    /// por fila (negativo si la imagen va de abajo arriba).
    fn fill(&self, data: &[u8], first: isize, pitch: isize) -> Option<PixelBuffer> {
        let row = |base: isize, y: usize, from: usize, len: usize| -> Option<&[u8]> {
            let at = base.checked_add(pitch.checked_mul(isize::try_from(y).ok()?)?)?.checked_add(isize::try_from(from).ok()?)?;
            let at = usize::try_from(at).ok()?;
            data.get(at..at.checked_add(len)?)
        };
        let ((x, y), (w, h)) = (self.offset, self.size);
        let mut out = self.pool.next_mut()?;
        {
            let mut lock = out.lock()?;
            if self.format == kCVPixelFormatType_32BGRA {
                let plane = lock.plane_mut(0)?;
                for line in 0..h {
                    let at = line * plane.stride;
                    let dst = plane.data.get_mut(at..at + w * 4)?;
                    dst.copy_from_slice(row(first, y + line, x * 4, w * 4)?);
                    if self.opaque {
                        dst.chunks_exact_mut(4).for_each(|px| px[3] = 255);
                    }
                }
            } else {
                {
                    let plane = lock.plane_mut(0)?;
                    for line in 0..h {
                        let at = line * plane.stride;
                        plane.data.get_mut(at..at + w)?.copy_from_slice(row(first, y + line, x, w)?);
                    }
                }
                // El plano CbCr sigue al de luma con el mismo paso.
                let chroma = first.checked_add(pitch.checked_mul(isize::try_from(self.coded_height).ok()?)?)?;
                let plane = lock.plane_mut(1)?;
                let bytes = plane.width * 2;
                for line in 0..plane.height {
                    let at = line * plane.stride;
                    plane.data.get_mut(at..at + bytes)?.copy_from_slice(row(chroma, y / 2 + line, x, bytes)?);
                }
            }
        }
        Some(out.into_shared())
    }
}

/// Lee `PROPVARIANT` como entero de 64 bits (con o sin signo) y lo libera.
fn propvariant_u64(mut value: PROPVARIANT) -> Option<u64> {
    // SAFETY: se lee el campo que indica el discriminante y luego se libera
    // la variante, que es nuestra.
    unsafe {
        let inner = &value.Anonymous.Anonymous;
        let out = match inner.vt {
            VT_UI8 => Some(inner.Anonymous.uhVal),
            VT_I8 => u64::try_from(inner.Anonymous.hVal).ok(),
            _ => None,
        };
        let _ = PropVariantClear(&mut value);
        out
    }
}

/// Dispositivo D3D11 propio para decodificar por hardware, si la GPU lo admite.
fn hardware_manager() -> Option<IMFDXGIDeviceManager> {
    // SAFETY: creación de objetos nuevos; el dispositivo se protege para usarse
    // desde los hilos de Media Foundation, como exige el gestor DXGI.
    unsafe {
        let mut device = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .ok()?;
        let device: ID3D11Device = device?;
        let _ = device.cast::<ID3D11Multithread>().ok()?.SetMultithreadProtected(true);
        let (mut token, mut manager) = (0u32, None);
        MFCreateDXGIDeviceManager(&mut token, &mut manager).ok()?;
        let manager = manager?;
        manager.ResetDevice(&device, token).ok()?;
        Some(manager)
    }
}

fn open_reader(path: &str, hardware: Option<&IMFDXGIDeviceManager>) -> Result<IMFSourceReader, String> {
    // SAFETY: atributos recién creados y ruta que vive durante la llamada.
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 3).map_err(|e| err(e, "MFCreateAttributes"))?;
        let attributes = attributes.ok_or("MFCreateAttributes sin atributos")?;
        // Conversión de color y de tamaño dentro del lector (a NV12 o BGRA).
        let _ = attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1);
        if let Some(manager) = hardware {
            let _ = attributes.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, manager);
            let _ = attributes.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
        }
        MFCreateSourceReaderFromURL(&HSTRING::from(path), &attributes).map_err(|e| err(e, &format!("No se pudo abrir {path}")))
    }
}

/// Un archivo de vídeo: duración y pistas. Cada pasada abre su propio lector.
pub struct Asset {
    path: String,
    duration: f64,
    has_audio: bool,
    /// Gestor DXGI para decodificar por hardware (se crea al primer lector).
    hardware: RefCell<Option<Option<IMFDXGIDeviceManager>>>,
}

impl Asset {
    /// Nunca falla: un archivo ilegible queda sin duración ni pistas y el error
    /// sale al pedir un lector.
    pub fn open(path: &str) -> Asset {
        ensure_mta();
        let (mut duration, mut has_audio) = (0.0, false);
        if let Ok(reader) = open_reader(path, None) {
            // SAFETY: consultas sobre un lector válido.
            unsafe {
                let source = MF_SOURCE_READER_MEDIASOURCE.0 as u32;
                if let Some(units) = reader.GetPresentationAttribute(source, &MF_PD_DURATION).ok().and_then(propvariant_u64) {
                    duration = units as f64 / UNITS;
                }
                has_audio = reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, 0).is_ok();
            }
        }
        Asset { path: path.to_string(), duration, has_audio, hardware: RefCell::new(None) }
    }

    /// Segundos (0 si no se sabe).
    pub fn duration_secs(&self) -> f64 {
        self.duration
    }

    pub fn has_audio(&self) -> bool {
        self.has_audio
    }

    /// Lector desde `start` (posición en el archivo), con imagen sólo si
    /// `with_video`, y el audio (si hay) en PCM float32 intercalado a `rate` Hz
    /// con `channels` canales.
    pub fn reader(&self, start: Duration, with_video: bool, rate: u32, channels: u32) -> Result<Reader, String> {
        ensure_mta();
        let hardware = if with_video { self.hardware.borrow_mut().get_or_insert_with(hardware_manager).clone() } else { None };
        let mut opened = Reader::open(&self.path, hardware.as_ref(), start, with_video, self.has_audio, rate, channels);
        if opened.is_err() && hardware.is_some() {
            // Sin decodificador por hardware para este archivo: por software.
            *self.hardware.borrow_mut() = Some(None);
            opened = Reader::open(&self.path, None, start, with_video, self.has_audio, rate, channels);
        }
        opened
    }
}

/// Una pasada por el archivo.
pub struct Reader {
    reader: IMFSourceReader,
    video: RefCell<Option<Rc<VideoLayout>>>,
    audio: bool,
    channels: usize,
    video_done: Cell<bool>,
    audio_done: Cell<bool>,
    error: RefCell<Option<String>>,
}

/// Fotograma decodificado; la imagen se copia sólo si se pide.
pub struct VideoSample {
    sample: IMFSample,
    pts: f64,
    layout: Rc<VideoLayout>,
}

impl VideoSample {
    /// Segundos de presentación (posición en el archivo).
    pub fn pts_secs(&self) -> f64 {
        self.pts
    }

    pub fn image(&self) -> Option<PixelBuffer> {
        self.layout.copy(&self.sample)
    }
}

/// Bloque de audio decodificado.
pub struct AudioSample {
    sample: IMFSample,
    pts: f64,
    channels: usize,
}

impl AudioSample {
    pub fn pts_secs(&self) -> f64 {
        self.pts
    }

    /// Fotogramas de audio (muestras por canal).
    pub fn sample_count(&self) -> usize {
        // SAFETY: consulta sobre una muestra válida.
        let bytes = unsafe { self.sample.GetTotalLength() }.unwrap_or(0) as usize;
        bytes / (4 * self.channels.max(1))
    }

    /// PCM float32 intercalado en `data` (se reutiliza su memoria).
    pub fn copy_f32(&self, data: &mut Vec<f32>) {
        data.clear();
        // SAFETY: la memoria bloqueada se lee dentro de la longitud que declara el
        // búfer y antes del `Unlock`.
        unsafe {
            let Ok(buffer) = self.sample.ConvertToContiguousBuffer() else { return };
            let (mut p, mut len) = (null_mut(), 0u32);
            if buffer.Lock(&mut p, None, Some(&mut len)).is_err() {
                return;
            }
            if !p.is_null() {
                let bytes = std::slice::from_raw_parts(p.cast_const(), len as usize);
                data.extend(bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
            }
            let _ = buffer.Unlock();
        }
    }
}

impl Reader {
    fn open(
        path: &str,
        hardware: Option<&IMFDXGIDeviceManager>,
        start: Duration,
        with_video: bool,
        has_audio: bool,
        rate: u32,
        channels: u32,
    ) -> Result<Reader, String> {
        let reader = open_reader(path, hardware)?;
        let (video_stream, audio_stream) =
            (MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32);
        // SAFETY: configuración de un lector válido con tipos recién creados.
        unsafe {
            let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
            let video = if with_video && reader.SetStreamSelection(video_stream, true).is_ok() {
                Some(Rc::new(negotiate_video(&reader, true)?))
            } else {
                None
            };
            let audio = has_audio && reader.SetStreamSelection(audio_stream, true).is_ok() && {
                let t = MFCreateMediaType().map_err(|e| err(e, "MFCreateMediaType"))?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(|e| err(e, "tipo"))?;
                t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float).map_err(|e| err(e, "tipo"))?;
                t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate).map_err(|e| err(e, "tipo"))?;
                t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels).map_err(|e| err(e, "tipo"))?;
                t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32).map_err(|e| err(e, "tipo"))?;
                t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4 * channels).map_err(|e| err(e, "tipo"))?;
                t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 4 * channels * rate).map_err(|e| err(e, "tipo"))?;
                match reader.SetCurrentMediaType(audio_stream, None, &t) {
                    Ok(()) => true,
                    Err(e) => {
                        // Sin audio antes que sin vídeo.
                        log::warn!("{path}: el audio no se puede convertir a {rate} Hz: {}", e.message());
                        let _ = reader.SetStreamSelection(audio_stream, false);
                        false
                    }
                }
            };
            if video.is_none() && !audio {
                return Err(format!("{path}: nada que reproducir"));
            }
            if !start.is_zero() {
                let mut position = PROPVARIANT::default();
                (*position.Anonymous.Anonymous).vt = VT_I8;
                (*position.Anonymous.Anonymous).Anonymous.hVal = (start.as_nanos() / 100).min(i64::MAX as u128) as i64;
                reader.SetCurrentPosition(&GUID::zeroed(), &position).map_err(|e| err(e, "SetCurrentPosition"))?;
            }
            Ok(Reader {
                reader,
                video: RefCell::new(video),
                audio,
                channels: channels as usize,
                video_done: Cell::new(!with_video),
                audio_done: Cell::new(!audio),
                error: RefCell::new(None),
            })
        }
    }

    pub fn has_audio(&self) -> bool {
        self.audio
    }

    /// Siguiente muestra de `stream` (`None` al acabar o si falla; el error
    /// queda para `finish`).
    fn read(&self, stream: MF_SOURCE_READER_CONSTANTS, done: &Cell<bool>) -> Option<(IMFSample, f64)> {
        while !done.get() {
            let (mut flags, mut time, mut sample) = (0u32, 0i64, None);
            // SAFETY: lector válido; los punteros de salida viven durante la llamada.
            let read = unsafe {
                self.reader.ReadSample(stream.0 as u32, 0, None, Some(&mut flags), Some(&mut time), Some(&mut sample))
            };
            let flags = MF_SOURCE_READER_FLAG(flags as i32);
            if let Err(e) = read {
                self.error.borrow_mut().get_or_insert(err(e, "ReadSample"));
                done.set(true);
                return None;
            }
            if flags.0 & MF_SOURCE_READERF_ERROR.0 != 0 {
                self.error.borrow_mut().get_or_insert_with(|| "el lector avisó de un error".to_string());
                done.set(true);
                return None;
            }
            if flags.0 & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 != 0 && stream == MF_SOURCE_READER_FIRST_VIDEO_STREAM {
                // SAFETY: lector válido.
                let current = unsafe { self.reader.GetCurrentMediaType(stream.0 as u32) };
                match current.ok().and_then(|t| VideoLayout::of(&t, true)) {
                    Some(layout) => *self.video.borrow_mut() = Some(Rc::new(layout)),
                    None => {
                        self.error.borrow_mut().get_or_insert_with(|| "el vídeo cambió a un formato no admitido".to_string());
                        done.set(true);
                        return None;
                    }
                }
            }
            if let Some(sample) = sample {
                return Some((sample, time.max(0) as f64 / UNITS));
            }
            if flags.0 & MF_SOURCE_READERF_ENDOFSTREAM.0 != 0 {
                done.set(true);
            }
        }
        None
    }

    pub fn next_video(&self) -> Option<VideoSample> {
        let (sample, pts) = self.read(MF_SOURCE_READER_FIRST_VIDEO_STREAM, &self.video_done)?;
        let layout = self.video.borrow().clone()?;
        Some(VideoSample { sample, pts, layout })
    }

    pub fn next_audio(&self) -> Option<AudioSample> {
        let (sample, pts) = self.read(MF_SOURCE_READER_FIRST_AUDIO_STREAM, &self.audio_done)?;
        Some(AudioSample { sample, pts, channels: self.channels })
    }

    /// El error que cortó la pasada, si lo hubo.
    pub fn finish(&self) -> Option<String> {
        self.error.borrow_mut().take()
    }
}

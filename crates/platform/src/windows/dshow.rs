//! Cámaras de DirectShow que Media Foundation no lista: las cámaras virtuales
//! como NVIDIA Broadcast u OBS Virtual Camera. Se enumeran con `ICreateDevEnum`
//! y se capturan con un grafo cámara → Sample Grabber (RGB32) → Null Renderer;
//! cada imagen llega por `ISampleGrabberCB::BufferCB` y se copia a un
//! `PixelBuffer` BGRA en el hilo que lee.
//!
//! El crate `windows` no trae las interfaces de DirectShow: se declaran aquí,
//! sólo con los métodos que se usan y en el orden de su vtable (los anteriores
//! a los que se usan van como relleno).

// Los métodos llevan el nombre de COM.
#![allow(non_snake_case)]

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::Duration;

use windows::Win32::Foundation::S_OK;
use windows::Win32::Media::MediaFoundation::{
    AM_MEDIA_TYPE, CLSID_CaptureGraphBuilder2, CLSID_FilterGraph, CLSID_SystemDeviceEnum, CLSID_VideoInputDeviceCategory,
    FORMAT_VideoInfo, MEDIASUBTYPE_RGB32, MEDIATYPE_Video, PIN_CATEGORY_CAPTURE, VIDEOINFOHEADER,
};
use windows::Win32::System::Com::StructuredStorage::IPropertyBag;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IEnumMoniker, IMoniker};
use windows::Win32::System::Variant::{VARIANT, VT_BSTR, VariantClear};
use windows_core::{BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, implement, interface, w};

use crate::cv::{BufferPool, ColorMatrix, PixelBuffer, kCVPixelFormatType_32BGRA};
use crate::mfplay::{ensure_mta, err};

const CLSID_SAMPLE_GRABBER: GUID = GUID::from_u128(0xc1f400a0_3f08_11d3_9f0b_006008039e37);
const CLSID_NULL_RENDERER: GUID = GUID::from_u128(0xc1f400a4_3f08_11d3_9f0b_006008039e37);

#[interface("29840822-5b84-11d0-bd3b-00a0c911ce86")]
unsafe trait ICreateDevEnum: IUnknown {
    fn CreateClassEnumerator(&self, class: *const GUID, monikers: *mut *mut c_void, flags: u32) -> HRESULT;
}

#[interface("56a86895-0ad4-11ce-b03a-0020af0ba770")]
unsafe trait IBaseFilter: IUnknown {}

#[interface("56a868a9-0ad4-11ce-b03a-0020af0ba770")]
unsafe trait IGraphBuilder: IUnknown {
    fn AddFilter(&self, filter: *mut c_void, name: PCWSTR) -> HRESULT;
}

#[interface("93e5a4e0-2d50-11d2-abfa-00a0c9c6e38d")]
unsafe trait ICaptureGraphBuilder2: IUnknown {
    fn SetFiltergraph(&self, graph: *mut c_void) -> HRESULT;
    fn GetFiltergraph(&self, graph: *mut *mut c_void) -> HRESULT;
    fn SetOutputFileName(&self, kind: *const GUID, file: PCWSTR, mux: *mut *mut c_void, sink: *mut *mut c_void) -> HRESULT;
    fn FindInterface(
        &self,
        category: *const GUID,
        kind: *const GUID,
        filter: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT;
    fn RenderStream(
        &self,
        category: *const GUID,
        kind: *const GUID,
        source: *mut c_void,
        compressor: *mut c_void,
        renderer: *mut c_void,
    ) -> HRESULT;
}

/// Deriva de `IDispatch`: sus cuatro métodos van delante como relleno.
#[interface("56a868b1-0ad4-11ce-b03a-0020af0ba770")]
unsafe trait IMediaControl: IUnknown {
    fn GetTypeInfoCount(&self, count: *mut u32) -> HRESULT;
    fn GetTypeInfo(&self, index: u32, lcid: u32, info: *mut *mut c_void) -> HRESULT;
    fn GetIDsOfNames(&self, iid: *const GUID, names: *const PCWSTR, count: u32, lcid: u32, ids: *mut i32) -> HRESULT;
    fn Invoke(
        &self,
        id: i32,
        iid: *const GUID,
        lcid: u32,
        flags: u16,
        params: *mut c_void,
        result: *mut c_void,
        exception: *mut c_void,
        arg_err: *mut u32,
    ) -> HRESULT;
    fn Run(&self) -> HRESULT;
    fn Pause(&self) -> HRESULT;
    fn Stop(&self) -> HRESULT;
}

#[interface("6b652fff-11fe-4fce-92ad-0266b5d7c78f")]
unsafe trait ISampleGrabber: IUnknown {
    fn SetOneShot(&self, one_shot: BOOL) -> HRESULT;
    fn SetMediaType(&self, kind: *const AM_MEDIA_TYPE) -> HRESULT;
    fn GetConnectedMediaType(&self, kind: *mut AM_MEDIA_TYPE) -> HRESULT;
    fn SetBufferSamples(&self, buffer: BOOL) -> HRESULT;
    fn GetCurrentBuffer(&self, size: *mut i32, buffer: *mut i32) -> HRESULT;
    fn GetCurrentSample(&self, sample: *mut *mut c_void) -> HRESULT;
    fn SetCallback(&self, callback: *mut c_void, which: i32) -> HRESULT;
}

#[interface("0579154a-2b53-4994-b0d0-e773148eff85")]
unsafe trait ISampleGrabberCB: IUnknown {
    fn SampleCB(&self, time: f64, sample: *mut c_void) -> HRESULT;
    fn BufferCB(&self, time: f64, buffer: *mut u8, len: i32) -> HRESULT;
}

#[interface("c6e13340-30ac-11d0-a18c-00a0c9118956")]
unsafe trait IAMStreamConfig: IUnknown {
    fn SetFormat(&self, kind: *const AM_MEDIA_TYPE) -> HRESULT;
    fn GetFormat(&self, kind: *mut *mut AM_MEDIA_TYPE) -> HRESULT;
    fn GetNumberOfCapabilities(&self, count: *mut i32, size: *mut i32) -> HRESULT;
    fn GetStreamCaps(&self, index: i32, kind: *mut *mut AM_MEDIA_TYPE, caps: *mut u8) -> HRESULT;
}

/// Libera un `AM_MEDIA_TYPE` que reservó DirectShow (el bloque y su formato).
///
/// # Safety
/// `kind` es nulo o un tipo reservado con `CoTaskMemAlloc` que nadie más usa.
unsafe fn free_media_type(kind: *mut AM_MEDIA_TYPE) {
    if kind.is_null() {
        return;
    }
    // SAFETY: ver la función.
    unsafe {
        free_format(&mut *kind);
        CoTaskMemFree(Some(kind.cast_const().cast()));
    }
}

/// Libera el formato y la interfaz de un `AM_MEDIA_TYPE` (no el bloque).
///
/// # Safety
/// El formato lo reservó DirectShow con `CoTaskMemAlloc`.
unsafe fn free_format(kind: &mut AM_MEDIA_TYPE) {
    // SAFETY: ver la función.
    unsafe {
        if !kind.pbFormat.is_null() {
            CoTaskMemFree(Some(kind.pbFormat.cast_const().cast()));
            kind.pbFormat = null_mut();
        }
        std::mem::ManuallyDrop::drop(&mut kind.pUnk);
    }
}

/// `VIDEOINFOHEADER` de un tipo, si lo trae.
fn video_info(kind: &AM_MEDIA_TYPE) -> Option<VIDEOINFOHEADER> {
    if kind.formattype != FORMAT_VideoInfo || kind.pbFormat.is_null() || (kind.cbFormat as usize) < size_of::<VIDEOINFOHEADER>() {
        return None;
    }
    // SAFETY: el formato es un VIDEOINFOHEADER de al menos su tamaño (comprobado arriba).
    Some(unsafe { kind.pbFormat.cast::<VIDEOINFOHEADER>().read_unaligned() })
}

/// Monikers de las cámaras de DirectShow, con su nombre.
fn monikers() -> Vec<(String, IMoniker)> {
    ensure_mta();
    // SAFETY: llamadas COM sobre objetos recién creados; cada VARIANT se libera.
    unsafe {
        let Ok(devices) = CoCreateInstance::<_, ICreateDevEnum>(&CLSID_SystemDeviceEnum, None, CLSCTX_INPROC_SERVER) else {
            return Vec::new();
        };
        let mut raw = null_mut();
        // S_FALSE (no hay ninguna) deja el puntero nulo.
        if devices.CreateClassEnumerator(&CLSID_VideoInputDeviceCategory, &mut raw, 0).is_err() || raw.is_null() {
            return Vec::new();
        }
        let list = IEnumMoniker::from_raw(raw);
        let mut out = Vec::new();
        loop {
            let mut item = [None];
            if list.Next(&mut item, None).is_err() {
                break;
            }
            let Some(moniker) = item[0].take() else { break };
            let Ok(bag) = moniker.BindToStorage::<_, _, IPropertyBag>(None, None) else { continue };
            let mut value = VARIANT::default();
            if bag.Read(w!("FriendlyName"), &mut value, None).is_ok() && value.Anonymous.Anonymous.vt == VT_BSTR {
                let name = value.Anonymous.Anonymous.Anonymous.bstrVal.to_string();
                out.push((name, moniker));
            }
            let _ = VariantClear(&mut value);
        }
        out
    }
}

/// Nombres de las cámaras de DirectShow.
pub fn names() -> Vec<String> {
    monikers().into_iter().map(|(name, _)| name).collect()
}

/// Recibe cada imagen en el hilo de streaming de DirectShow y la pasa al lector.
#[implement(ISampleGrabberCB)]
struct Grabber {
    frames: SyncSender<Vec<u8>>,
    /// Si alguien quiere la imagen: si no, ni se copia.
    wanted: Arc<AtomicBool>,
}

impl ISampleGrabberCB_Impl for Grabber_Impl {
    unsafe fn SampleCB(&self, _time: f64, _sample: *mut c_void) -> HRESULT {
        S_OK
    }

    unsafe fn BufferCB(&self, _time: f64, buffer: *mut u8, len: i32) -> HRESULT {
        // Una muestra (aunque no se copie) cuenta para saber que la cámara sigue viva.
        let data = match (self.wanted.load(Ordering::Relaxed), usize::try_from(len)) {
            (true, Ok(len)) if !buffer.is_null() => {
                // SAFETY: DirectShow da `len` bytes válidos durante la llamada.
                unsafe { std::slice::from_raw_parts(buffer.cast_const(), len) }.to_vec()
            }
            _ => Vec::new(),
        };
        // Si el lector va atrasado, se pierde este fotograma (no se bloquea el grafo).
        let _ = self.frames.try_send(data);
        S_OK
    }
}

/// Un formato que ofrece la cámara.
struct Mode {
    width: u32,
    height: u32,
    rate: f64,
    index: i32,
}

/// Como `mfcam::choose`: con los fps del lienzo (o los más altos por debajo),
/// el más pequeño que llegue a su alto o, si ninguno llega, el más grande.
fn choose(modes: &[Mode], canvas_height: u32, canvas_fps: f64) -> Option<&Mode> {
    let matches = |rate: f64, fps: f64| (rate - fps).abs() < 0.1;
    let fps = if modes.iter().any(|m| matches(m.rate, canvas_fps)) {
        canvas_fps
    } else {
        modes.iter().map(|m| m.rate).filter(|r| *r < canvas_fps && *r >= 1.0).fold(0.0, f64::max)
    };
    modes.iter().filter(|m| fps <= 0.0 || matches(m.rate, fps)).min_by_key(|m| {
        let reaches = m.height >= canvas_height;
        // Primero los que llegan (el menor), luego los que no (el mayor).
        (!reaches, if reaches { m.height as i64 } else { -(m.height as i64) }, -(m.width as i64))
    })
}

/// Una cámara de DirectShow abierta. El grafo se para al soltarla.
pub struct Capture {
    control: IMediaControl,
    grabber: ISampleGrabber,
    _graph: IGraphBuilder,
    frames: Receiver<Vec<u8>>,
    wanted: Arc<AtomicBool>,
    width: usize,
    height: usize,
    /// RGB32 con alto positivo: la primera fila de la imagen va al final.
    bottom_up: bool,
    pool: BufferPool,
    description: String,
}

impl Capture {
    /// Abre la cámara `name` con el formato que mejor encaja con un lienzo de
    /// `canvas_height` líneas a `fps`.
    pub fn open(name: &str, canvas_height: u32, fps: u32) -> Result<Capture, String> {
        let moniker = monikers().into_iter().find(|(n, _)| n == name).map(|(_, m)| m).ok_or("la cámara no está conectada")?;
        // SAFETY: llamadas COM sobre objetos recién creados, en el orden que pide
        // DirectShow (filtros en el grafo, formato, conexión y arranque). Los tipos
        // de DirectShow se liberan con `free_media_type`/`free_format`.
        unsafe {
            let source: IBaseFilter = moniker.BindToObject(None, None).map_err(|e| err(e, "No se pudo abrir la cámara"))?;
            let graph: IGraphBuilder =
                CoCreateInstance(&CLSID_FilterGraph, None, CLSCTX_INPROC_SERVER).map_err(|e| err(e, "FilterGraph"))?;
            let builder: ICaptureGraphBuilder2 =
                CoCreateInstance(&CLSID_CaptureGraphBuilder2, None, CLSCTX_INPROC_SERVER).map_err(|e| err(e, "CaptureGraphBuilder2"))?;
            builder.SetFiltergraph(graph.as_raw()).ok().map_err(|e| err(e, "SetFiltergraph"))?;
            graph.AddFilter(source.as_raw(), w!("Cámara")).ok().map_err(|e| err(e, "AddFilter"))?;

            let format = Self::set_format(&builder, &source, canvas_height, fps);

            let grabber_filter: IBaseFilter =
                CoCreateInstance(&CLSID_SAMPLE_GRABBER, None, CLSCTX_INPROC_SERVER).map_err(|e| err(e, "SampleGrabber"))?;
            let grabber: ISampleGrabber = grabber_filter.cast().map_err(|e| err(e, "ISampleGrabber"))?;
            let wanted_type =
                AM_MEDIA_TYPE { majortype: MEDIATYPE_Video, subtype: MEDIASUBTYPE_RGB32, formattype: FORMAT_VideoInfo, ..Default::default() };
            grabber.SetMediaType(&wanted_type).ok().map_err(|e| err(e, "SetMediaType"))?;
            grabber.SetOneShot(false.into()).ok().map_err(|e| err(e, "SetOneShot"))?;
            grabber.SetBufferSamples(false.into()).ok().map_err(|e| err(e, "SetBufferSamples"))?;
            let (tx, frames) = sync_channel(2);
            let wanted = Arc::new(AtomicBool::new(true));
            let callback: ISampleGrabberCB = Grabber { frames: tx, wanted: wanted.clone() }.into();
            // 1: BufferCB (la imagen ya copiada en un búfer).
            grabber.SetCallback(callback.as_raw(), 1).ok().map_err(|e| err(e, "SetCallback"))?;
            graph.AddFilter(grabber_filter.as_raw(), w!("Sample Grabber")).ok().map_err(|e| err(e, "AddFilter"))?;
            let null: IBaseFilter =
                CoCreateInstance(&CLSID_NULL_RENDERER, None, CLSCTX_INPROC_SERVER).map_err(|e| err(e, "NullRenderer"))?;
            graph.AddFilter(null.as_raw(), w!("Null Renderer")).ok().map_err(|e| err(e, "AddFilter"))?;
            builder
                .RenderStream(&PIN_CATEGORY_CAPTURE, &MEDIATYPE_Video, source.as_raw(), grabber_filter.as_raw(), null.as_raw())
                .ok()
                .map_err(|e| err(e, "No se pudo conectar la cámara"))?;

            let mut connected = AM_MEDIA_TYPE::default();
            grabber.GetConnectedMediaType(&mut connected).ok().map_err(|e| err(e, "GetConnectedMediaType"))?;
            let info = video_info(&connected);
            free_format(&mut connected);
            let info = info.ok_or("la cámara no da un formato de vídeo conocido")?;
            let (width, height) = (info.bmiHeader.biWidth.unsigned_abs() as usize, info.bmiHeader.biHeight.unsigned_abs() as usize);
            let bottom_up = info.bmiHeader.biHeight > 0;
            let pool = BufferPool::new(width as u32, height as u32, kCVPixelFormatType_32BGRA, ColorMatrix::Bt601)
                .ok_or("no se pudo reservar la imagen de la cámara")?;

            let control: IMediaControl = graph.cast().map_err(|e| err(e, "IMediaControl"))?;
            control.Run().ok().map_err(|e| err(e, "No se pudo arrancar la cámara"))?;
            let description = format!("{name} (DirectShow): {width}×{height} {format}");
            Ok(Capture { control, grabber, _graph: graph, frames, wanted, width, height, bottom_up, pool, description })
        }
    }

    /// Fija el formato de la cámara; devuelve una descripción para el registro.
    ///
    /// # Safety
    /// `builder` y `source` son objetos válidos del mismo grafo.
    unsafe fn set_format(builder: &ICaptureGraphBuilder2, source: &IBaseFilter, canvas_height: u32, fps: u32) -> String {
        // SAFETY: ver la función; cada tipo devuelto se libera.
        unsafe {
            let mut raw = null_mut();
            let found = builder.FindInterface(
                &PIN_CATEGORY_CAPTURE,
                &MEDIATYPE_Video,
                source.as_raw(),
                &IAMStreamConfig::IID,
                &mut raw,
            );
            if found.is_err() || raw.is_null() {
                return "formato por defecto".into();
            }
            let config = IAMStreamConfig::from_raw(raw);
            let (mut count, mut size) = (0i32, 0i32);
            if config.GetNumberOfCapabilities(&mut count, &mut size).is_err() || size <= 0 {
                return "formato por defecto".into();
            }
            let mut caps = vec![0u8; size as usize];
            let mut modes = Vec::new();
            for index in 0..count {
                let mut kind = null_mut();
                if config.GetStreamCaps(index, &mut kind, caps.as_mut_ptr()).is_err() || kind.is_null() {
                    continue;
                }
                if let Some(info) = video_info(&*kind) {
                    let rate = if info.AvgTimePerFrame > 0 { 10_000_000.0 / info.AvgTimePerFrame as f64 } else { 0.0 };
                    let (width, height) = (info.bmiHeader.biWidth.unsigned_abs(), info.bmiHeader.biHeight.unsigned_abs());
                    modes.push(Mode { width, height, rate, index });
                }
                free_media_type(kind);
            }
            let Some(mode) = choose(&modes, canvas_height, f64::from(fps.max(1))) else {
                return "formato por defecto".into();
            };
            let mut kind = null_mut();
            if config.GetStreamCaps(mode.index, &mut kind, caps.as_mut_ptr()).is_err() || kind.is_null() {
                return "formato por defecto".into();
            }
            let set = config.SetFormat(kind).ok();
            free_media_type(kind);
            match set {
                Ok(()) => format!("a {:.0} fps (lienzo de {canvas_height} líneas a {fps})", mode.rate),
                Err(e) => {
                    log::warn!("No se pudo fijar el formato de la cámara: {}", e.message());
                    "formato por defecto".into()
                }
            }
        }
    }

    /// Formato elegido, para el registro.
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Espera al siguiente fotograma. Copia la imagen sólo si `copy`. `Ok(None)`:
    /// no llegó ninguno en un rato (un hueco del flujo).
    pub fn read(&mut self, copy: bool) -> Result<Option<Option<PixelBuffer>>, String> {
        self.wanted.store(copy, Ordering::Relaxed);
        let data = match self.frames.recv_timeout(Duration::from_millis(500)) {
            Ok(data) => data,
            Err(RecvTimeoutError::Timeout) => return Ok(None),
            Err(RecvTimeoutError::Disconnected) => return Err("la cámara dejó de entregar imagen".into()),
        };
        Ok(Some(if copy { self.fill(&data) } else { None }))
    }

    fn fill(&self, data: &[u8]) -> Option<PixelBuffer> {
        let row = self.width * 4;
        if data.len() < row * self.height {
            return None;
        }
        let mut out = self.pool.next_mut()?;
        {
            let mut lock = out.lock()?;
            let plane = lock.plane_mut(0)?;
            for line in 0..self.height {
                let from = if self.bottom_up { self.height - 1 - line } else { line } * row;
                let at = line * plane.stride;
                let dst = plane.data.get_mut(at..at + row)?;
                dst.copy_from_slice(&data[from..from + row]);
                // RGB32 trae el cuarto byte indefinido: se escribe opaco.
                dst.chunks_exact_mut(4).for_each(|px| px[3] = 255);
            }
        }
        Some(out.into_shared())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: grafo válido; se para y se suelta la llamada antes que el resto.
        unsafe {
            let _ = self.control.Stop();
            let _ = self.grabber.SetCallback(null_mut(), 1);
        }
    }
}

//! Codificación de vídeo por hardware con Media Foundation (NVENC, AMF o Quick
//! Sync a través de su MFT) a partir de texturas NV12 del dispositivo D3D11.
//!
//! Se elige el MFT con `MFTEnum2` y el LUID de la GPU del dispositivo: en un
//! portátil con dos GPU, `MFTEnumEx` sin filtrar devuelve primero el de la otra.
//! La textura se entrega tal cual (`MFCreateDXGISurfaceBuffer`): el MFT la lee
//! por GPU, sin pasar por memoria del sistema (medido en la máquina de pruebas).
//!
//! El MFT es asíncrono: pide entrada y avisa de salida con eventos. `encode`
//! entrega un fotograma y recoge lo que ya esté listo; los paquetes llegan con
//! unos milisegundos de retraso (una salida por entrada, sin reordenar).
//!
//! Con `software`, H.264 por CPU con el MFT de Microsoft (`CLSID_MSH264EncoderMFT`):
//! es síncrono y lee memoria del sistema, así que cada textura se baja a la CPU
//! con una textura de paso (staging) que se reutiliza. Adaptado del port de
//! jonathanmanchego (github.com/jonathanmanchego/midulive, rama `windows-port`,
//! `crates/platform/src/windows/mf.rs`), GPL como este.

use std::mem::ManuallyDrop;
use std::ptr::null_mut;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{S_OK, VARIANT_TRUE};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
use windows::core::{GUID, Interface};

use crate::d3d::{Gpu, Texture};

#[derive(Clone, Debug)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    /// Fotogramas entre dos fotogramas clave.
    pub gop: u32,
    pub hevc: bool,
    /// Tasa constante (directo). Si no, tasa variable con ese promedio.
    pub cbr: bool,
    pub low_latency: bool,
    /// Calidad constante 0..=100 (sustituye al control de tasa) si se indica.
    pub quality: Option<u32>,
    /// Perfil H.264: 66 baseline, 77 main, 100 high. `None`: el del MFT.
    pub h264_profile: Option<u32>,
    /// H.264 por software (MFT de Microsoft, en la CPU) en vez del de la GPU.
    pub software: bool,
}

/// Un fotograma comprimido en Annex B (códigos de inicio), con los conjuntos de
/// parámetros en banda en cada fotograma clave.
#[derive(Clone, Debug)]
pub struct Packet {
    pub data: Vec<u8>,
    /// Marca de presentación, en unidades de 100 ns (la que se pasó a `encode`).
    pub pts: i64,
    pub keyframe: bool,
}

pub struct Encoder {
    /// `None` en el de software (se crea directamente con su CLSID).
    activate: Option<IMFActivate>,
    mft: IMFTransform,
    /// Sólo el MFT asíncrono de hardware genera eventos.
    events: Option<IMFMediaEventGenerator>,
    codec: Option<ICodecAPI>,
    _manager: Option<IMFDXGIDeviceManager>,
    /// Software: de dónde se bajan los fotogramas a la CPU.
    software: Option<Readback>,
    input_id: u32,
    output_id: u32,
    /// Peticiones de entrada del MFT que aún no se han atendido.
    pending_input: usize,
    name: String,
    duration: i64,
    started: bool,
}

// SAFETY: el MFT asíncrono de hardware, el síncrono de software (modelo «Both») y
// los objetos de Media Foundation y D3D11 que se guardan admiten llamadas desde
// cualquier hilo (MTA; el dispositivo tiene la protección multihilo); el codificador
// se usa desde un solo hilo a la vez porque todas sus operaciones piden `&mut self`.
unsafe impl Send for Encoder {}

/// Copia de las texturas NV12 a memoria del sistema para el MFT de software.
struct Readback {
    gpu: Gpu,
    /// Textura de paso (staging) con su tamaño; se rehace si cambia.
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

impl Readback {
    /// Baja `frame` (NV12) a un búfer de Media Foundation con las filas seguidas:
    /// alto filas de luma y alto/2 de croma, de `ancho` bytes cada una.
    fn download(&mut self, frame: &Texture) -> Result<IMFMediaBuffer, String> {
        let (w, h) = (frame.width(), frame.height());
        if !frame.is_nv12() || w % 2 != 0 || h % 2 != 0 {
            return Err(format!("el codificador por software espera NV12 de tamaño par, no {w}x{h}"));
        }
        // SAFETY: la textura de paso tiene el tamaño y formato de `frame`; el mapa se
        // lee dentro de sus límites (`RowPitch` por fila, alto + alto/2 filas) y el
        // búfer de destino tiene exactamente `ancho` bytes por fila de esas filas.
        unsafe {
            if self.staging.as_ref().is_none_or(|(_, sw, sh)| (*sw, *sh) != (w, h)) {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging = None;
                self.gpu.device().CreateTexture2D(&desc, None, Some(&mut staging)).map_err(|e| err(e, "textura de paso"))?;
                self.staging = staging.map(|t| (t, w, h));
            }
            let (staging, _, _) = self.staging.as_ref().ok_or("sin textura de paso")?;
            let (w, h) = (w as usize, h as usize);
            let len = w * h * 3 / 2;
            let buffer = MFCreateMemoryBuffer(len as u32).map_err(|e| err(e, "búfer"))?;
            let mut dst = null_mut();
            buffer.Lock(&mut dst, None, None).map_err(|e| err(e, "Lock"))?;
            let copied = {
                let ctx = self.gpu.context();
                let _guard = self.gpu.lock_draw();
                ctx.CopyResource(staging, &frame.texture);
                let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                match ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map)) {
                    Ok(()) => {
                        let (src, pitch) = (map.pData.cast::<u8>().cast_const(), map.RowPitch as usize);
                        for row in 0..h + h / 2 {
                            std::ptr::copy_nonoverlapping(src.add(row * pitch), dst.add(row * w), w);
                        }
                        ctx.Unmap(staging, 0);
                        Ok(())
                    }
                    Err(e) => Err(err(e, "Map")),
                }
            };
            let _ = buffer.Unlock();
            copied?;
            buffer.SetCurrentLength(len as u32).map_err(|e| err(e, "longitud"))?;
            Ok(buffer)
        }
    }
}

fn err(e: windows::core::Error, what: &str) -> String {
    format!("{what}: {}", e.message())
}

fn pair(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | low as u64
}

fn variant_u32(value: u32) -> VARIANT {
    let mut v = VARIANT::default();
    // SAFETY: se escribe el discriminante y el campo que le corresponde.
    unsafe {
        (*v.Anonymous.Anonymous).vt = VT_UI4;
        (*v.Anonymous.Anonymous).Anonymous.ulVal = value;
    }
    v
}

fn variant_true() -> VARIANT {
    let mut v = VARIANT::default();
    // SAFETY: se escribe el discriminante y el campo que le corresponde.
    unsafe {
        (*v.Anonymous.Anonymous).vt = VT_BOOL;
        (*v.Anonymous.Anonymous).Anonymous.boolVal = VARIANT_TRUE;
    }
    v
}

/// Fija una propiedad de ICodecAPI. Se mira el HRESULT crudo: el crate convierte
/// S_FALSE («no soportada») en éxito.
fn set(codec: &ICodecAPI, key: &GUID, value: &VARIANT) -> bool {
    let table = Interface::vtable(codec);
    // SAFETY: puntero de la propia interfaz y argumentos que viven durante la llamada.
    unsafe { (table.SetValue)(Interface::as_raw(codec), key, value) == S_OK }
}

fn video_type(subtype: GUID, cfg: &EncoderConfig, bitrate: bool) -> windows::core::Result<IMFMediaType> {
    // SAFETY: llamadas FFI sobre un tipo recién creado.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pair(cfg.width, cfg.height))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pair(cfg.fps, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        if bitrate {
            t.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate_bps)?;
            if let (false, Some(profile)) = (cfg.hevc, cfg.h264_profile) {
                t.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
            }
        }
        Ok(t)
    }
}

/// MFT de codificación por hardware de la GPU `luid` para H.264 o HEVC.
fn find(luid: (u32, i32), hevc: bool) -> Option<IMFActivate> {
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: if hevc { MFVideoFormat_HEVC } else { MFVideoFormat_H264 },
    };
    let mut list: *mut Option<IMFActivate> = null_mut();
    let mut count = 0u32;
    // SAFETY: el array devuelto tiene `count` elementos; cada uno se toma una vez y el
    // array se libera con CoTaskMemFree.
    unsafe {
        let attributes = {
            let mut a = None;
            MFCreateAttributes(&mut a, 1).ok()?;
            a?
        };
        let mut blob = [0u8; 8];
        blob[..4].copy_from_slice(&luid.0.to_ne_bytes());
        blob[4..].copy_from_slice(&luid.1.to_ne_bytes());
        attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, &blob).ok()?;
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&output),
            &attributes,
            &mut list,
            &mut count,
        )
        .ok()?;
        if list.is_null() {
            return None;
        }
        let all: Vec<IMFActivate> = (0..count as usize).filter_map(|i| list.add(i).read()).collect();
        CoTaskMemFree(Some(list.cast()));
        all.into_iter().next()
    }
}

/// ¿Hay codificador por hardware de ese códec en la GPU de `gpu`?
pub fn available(gpu: &Gpu, hevc: bool) -> bool {
    startup();
    find(gpu.luid(), hevc).is_some()
}

/// Arranca Media Foundation (una vez por proceso) y COM en el hilo que llama, si
/// aún no lo estaba: en multihilo; un hilo que ya es STA (el de la interfaz) se queda así.
/// También lo usan la cámara y los vídeos.
pub fn startup() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    thread_local!(static COM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    COM.with(|done| {
        if !done.replace(true) {
            // SAFETY: inicializa COM en este hilo; si ya lo estaba en otro modo, devuelve
            // un error que se ignora. No se desinicializa: el hilo lo usa hasta que acaba.
            let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
        }
    });
    // SAFETY: inicialización global de Media Foundation; no se libera (vive todo el proceso).
    STARTED.call_once(|| unsafe {
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
    });
}

impl Encoder {
    pub fn new(gpu: &Gpu, cfg: &EncoderConfig) -> Result<Encoder, String> {
        startup();
        if cfg.software && cfg.hevc {
            return Err("sólo hay H.264 por software".into());
        }
        let activate = if cfg.software {
            None
        } else {
            Some(find(gpu.luid(), cfg.hevc).ok_or_else(|| {
                format!("no hay codificador {} por hardware en «{}»", if cfg.hevc { "HEVC" } else { "H.264" }, gpu.name())
            })?)
        };
        // SAFETY: llamadas FFI en el orden que exige un MFT asíncrono: desbloquear,
        // gestor D3D, salida, entrada y arranque. El síncrono de software no lleva
        // desbloqueo ni gestor D3D.
        unsafe {
            let (mft, name): (IMFTransform, String) = match &activate {
                Some(activate) => {
                    let mut p = windows::core::PWSTR::null();
                    let mut len = 0;
                    let name = match activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut p, &mut len) {
                        Ok(()) => {
                            let s = p.to_string().unwrap_or_default();
                            CoTaskMemFree(Some(p.0.cast()));
                            s
                        }
                        Err(_) => String::from("MFT"),
                    };
                    (activate.ActivateObject().map_err(|e| err(e, "ActivateObject"))?, name)
                }
                None => (
                    CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)
                        .map_err(|e| err(e, "H.264 por software de Microsoft"))?,
                    String::from("Microsoft H.264 Encoder MFT (software)"),
                ),
            };
            let attributes = mft.GetAttributes();
            if activate.is_some() {
                let attributes = attributes.as_ref().map_err(|e| err(e.clone(), "GetAttributes"))?;
                attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).map_err(|e| err(e, "desbloqueo"))?;
            }
            if cfg.low_latency
                && let Ok(attributes) = &attributes
            {
                let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            let codec = mft.cast::<ICodecAPI>().ok();
            if let Some(codec) = &codec {
                match cfg.quality {
                    Some(q) => {
                        set(codec, &CODECAPI_AVEncCommonRateControlMode, &variant_u32(eAVEncCommonRateControlMode_Quality.0 as u32));
                        set(codec, &CODECAPI_AVEncCommonQuality, &variant_u32(q.min(100)));
                    }
                    None => {
                        let mode = if cfg.cbr { eAVEncCommonRateControlMode_CBR } else { eAVEncCommonRateControlMode_UnconstrainedVBR };
                        set(codec, &CODECAPI_AVEncCommonRateControlMode, &variant_u32(mode.0 as u32));
                        set(codec, &CODECAPI_AVEncCommonMeanBitRate, &variant_u32(cfg.bitrate_bps));
                    }
                }
                set(codec, &CODECAPI_AVEncMPVGOPSize, &variant_u32(cfg.gop.max(1)));
                set(codec, &CODECAPI_AVEncMPVDefaultBPictureCount, &variant_u32(0));
                if cfg.low_latency {
                    set(codec, &CODECAPI_AVLowLatencyMode, &variant_true());
                }
            }
            let manager = if cfg.software {
                None
            } else {
                let mut token = 0u32;
                let mut manager = None;
                MFCreateDXGIDeviceManager(&mut token, &mut manager).map_err(|e| err(e, "MFCreateDXGIDeviceManager"))?;
                let manager: IMFDXGIDeviceManager = manager.ok_or("MFCreateDXGIDeviceManager sin gestor")?;
                manager.ResetDevice(gpu.device(), token).map_err(|e| err(e, "ResetDevice"))?;
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize).map_err(|e| err(e, "SET_D3D_MANAGER"))?;
                Some(manager)
            };
            let (mut ins, mut outs) = ([0u32; 1], [0u32; 1]);
            let (input_id, output_id) = match mft.GetStreamIDs(&mut ins, &mut outs) {
                Ok(()) => (ins[0], outs[0]),
                Err(_) => (0, 0),
            };
            let subtype = if cfg.hevc { MFVideoFormat_HEVC } else { MFVideoFormat_H264 };
            mft.SetOutputType(output_id, &video_type(subtype, cfg, true).map_err(|e| err(e, "tipo"))?, 0)
                .map_err(|e| err(e, "SetOutputType"))?;
            mft.SetInputType(input_id, &video_type(MFVideoFormat_NV12, cfg, false).map_err(|e| err(e, "tipo"))?, 0)
                .map_err(|e| err(e, "SetInputType"))?;
            let events: Option<IMFMediaEventGenerator> =
                if cfg.software { None } else { Some(mft.cast().map_err(|e| err(e, "eventos"))?) };
            Ok(Encoder {
                activate,
                mft,
                events,
                codec,
                _manager: manager,
                software: cfg.software.then(|| Readback { gpu: gpu.clone(), staging: None }),
                input_id,
                output_id,
                pending_input: 0,
                name,
                duration: 10_000_000 / cfg.fps.max(1) as i64,
                started: false,
            })
        }
    }

    /// Nombre del MFT, por ejemplo «NVIDIA H.264 Encoder MFT».
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Cambia la tasa media en caliente. `false` si el MFT no lo admite.
    pub fn set_bitrate(&self, bps: u32) -> bool {
        self.codec.as_ref().is_some_and(|c| set(c, &CODECAPI_AVEncCommonMeanBitRate, &variant_u32(bps)))
    }

    fn start(&mut self) -> Result<(), String> {
        if !self.started {
            // SAFETY: mensajes de arranque de un MFT ya configurado.
            unsafe {
                self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(|e| err(e, "BEGIN_STREAMING"))?;
                self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(|e| err(e, "START_OF_STREAM"))?;
            }
            self.started = true;
        }
        Ok(())
    }

    /// Atiende los eventos que haya. Con `need_input`, espera (como mucho
    /// `timeout`) a que el MFT pida entrada. Devuelve los paquetes listos.
    fn pump(&mut self, need_input: bool, timeout: Duration, drained: &mut bool) -> Result<Vec<Packet>, String> {
        let mut packets = Vec::new();
        let Some(events) = self.events.clone() else { return Ok(packets) };
        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: lectura de eventos sin espera de un generador válido.
            let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => event,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    if !need_input || self.pending_input > 0 || *drained || Instant::now() > deadline {
                        return Ok(packets);
                    }
                    std::thread::yield_now();
                    continue;
                }
                Err(e) => return Err(err(e, "GetEvent")),
            };
            // SAFETY: consultas sobre el evento recibido.
            let (kind, status) = unsafe { (evento_tipo(&event), event.GetStatus()) };
            if let Ok(status) = status
                && status.is_err()
            {
                return Err(format!("el codificador avisó de un error: {}", windows::core::Error::from(status).message()));
            }
            match kind {
                k if k == METransformNeedInput.0 => self.pending_input += 1,
                k if k == METransformHaveOutput.0 => {
                    if let Some(packet) = self.output()? {
                        packets.push(packet);
                    }
                }
                k if k == METransformDrainComplete.0 => {
                    *drained = true;
                    return Ok(packets);
                }
                _ => {}
            }
        }
    }

    fn output(&mut self) -> Result<Option<Packet>, String> {
        // SAFETY: `MFT_OUTPUT_DATA_BUFFER` se rellena según `GetOutputStreamInfo` y sus
        // dos referencias se toman y se sueltan una vez, vaya bien o mal la llamada.
        unsafe {
            let info = self.mft.GetOutputStreamInfo(self.output_id).map_err(|e| err(e, "GetOutputStreamInfo"))?;
            let provides = info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32
                != 0;
            let own = if provides {
                None
            } else {
                let sample = MFCreateSample().map_err(|e| err(e, "MFCreateSample"))?;
                sample
                    .AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(1 << 20)).map_err(|e| err(e, "búfer"))?)
                    .map_err(|e| err(e, "AddBuffer"))?;
                Some(sample)
            };
            let mut out = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.output_id,
                pSample: ManuallyDrop::new(own),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let result = self.mft.ProcessOutput(0, &mut out, &mut status);
            let sample = ManuallyDrop::take(&mut out[0].pSample);
            drop(ManuallyDrop::take(&mut out[0].pEvents));
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let t = self.mft.GetOutputAvailableType(self.output_id, 0).map_err(|e| err(e, "tipo"))?;
                    self.mft.SetOutputType(self.output_id, &t, 0).map_err(|e| err(e, "SetOutputType"))?;
                    // El síncrono no avisa con otro evento: se pide la salida otra vez.
                    return if self.software.is_some() { self.output() } else { Ok(None) };
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) => return Err(err(e, "ProcessOutput")),
            }
            let Some(sample) = sample else { return Ok(None) };
            let pts = sample.GetSampleTime().unwrap_or(0);
            let keyframe = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            let buffer = sample.ConvertToContiguousBuffer().map_err(|e| err(e, "búfer"))?;
            let mut p = null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut p, None, Some(&mut len)).map_err(|e| err(e, "Lock"))?;
            let data = std::slice::from_raw_parts(p, len as usize).to_vec();
            let _ = buffer.Unlock();
            Ok(Some(Packet { data, pts, keyframe }))
        }
    }

    /// Entrega un fotograma (textura NV12 del mismo dispositivo) con su marca de
    /// presentación en unidades de 100 ns. Devuelve los paquetes ya terminados.
    pub fn encode(&mut self, frame: &Texture, pts: i64, keyframe: bool) -> Result<Vec<Packet>, String> {
        startup();
        self.start()?;
        if self.software.is_some() {
            return self.encode_software(frame, pts, keyframe);
        }
        let mut drained = false;
        let mut packets = self.pump(true, Duration::from_millis(500), &mut drained)?;
        if self.pending_input == 0 {
            return Err("el codificador no pidió más entrada en 500 ms".into());
        }
        if keyframe && let Some(codec) = &self.codec {
            set(codec, &CODECAPI_AVEncVideoForceKeyFrame, &variant_u32(1));
        }
        // SAFETY: la textura es de este dispositivo; la muestra la retiene el MFT el
        // tiempo que la necesite (lleva su propia referencia).
        unsafe {
            let texture: &ID3D11Texture2D = &frame.texture;
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false).map_err(|e| err(e, "búfer DXGI"))?;
            let len = buffer.cast::<IMF2DBuffer>().and_then(|b| b.GetContiguousLength()).map_err(|e| err(e, "longitud"))?;
            buffer.SetCurrentLength(len).map_err(|e| err(e, "longitud"))?;
            let sample = MFCreateSample().map_err(|e| err(e, "MFCreateSample"))?;
            sample.AddBuffer(&buffer).map_err(|e| err(e, "AddBuffer"))?;
            sample.SetSampleTime(pts).map_err(|e| err(e, "tiempo"))?;
            sample.SetSampleDuration(self.duration).map_err(|e| err(e, "duración"))?;
            self.mft.ProcessInput(self.input_id, &sample, 0).map_err(|e| err(e, "ProcessInput"))?;
        }
        self.pending_input -= 1;
        packets.extend(self.pump(false, Duration::ZERO, &mut drained)?);
        Ok(packets)
    }

    /// El MFT de software es síncrono: entra el fotograma, ya en memoria del
    /// sistema, y sale todo lo que tenga listo.
    fn encode_software(&mut self, frame: &Texture, pts: i64, keyframe: bool) -> Result<Vec<Packet>, String> {
        let buffer = self.software.as_mut().ok_or("sin copia a la CPU")?.download(frame)?;
        if keyframe && let Some(codec) = &self.codec {
            set(codec, &CODECAPI_AVEncVideoForceKeyFrame, &variant_u32(1));
        }
        let mut packets = Vec::new();
        // SAFETY: la muestra lleva su propia referencia al búfer, que es memoria nuestra.
        unsafe {
            let sample = MFCreateSample().map_err(|e| err(e, "MFCreateSample"))?;
            sample.AddBuffer(&buffer).map_err(|e| err(e, "AddBuffer"))?;
            sample.SetSampleTime(pts).map_err(|e| err(e, "tiempo"))?;
            sample.SetSampleDuration(self.duration).map_err(|e| err(e, "duración"))?;
            loop {
                match self.mft.ProcessInput(self.input_id, &sample, 0) {
                    Ok(()) => break,
                    // Aún tiene salida sin recoger: se recoge y se vuelve a intentar.
                    Err(e) if e.code() == MF_E_NOTACCEPTING => {
                        let before = packets.len();
                        packets.extend(self.drain()?);
                        if packets.len() == before {
                            return Err(err(e, "ProcessInput"));
                        }
                    }
                    Err(e) => return Err(err(e, "ProcessInput")),
                }
            }
        }
        packets.extend(self.drain()?);
        Ok(packets)
    }

    /// Todas las salidas que tenga listas el MFT síncrono.
    fn drain(&mut self) -> Result<Vec<Packet>, String> {
        let mut packets = Vec::new();
        while let Some(packet) = self.output()? {
            packets.push(packet);
        }
        Ok(packets)
    }

    /// Recoge los paquetes que ya estén listos, sin entregar nada.
    pub fn poll(&mut self) -> Result<Vec<Packet>, String> {
        if self.software.is_some() {
            return if self.started { self.drain() } else { Ok(Vec::new()) };
        }
        let mut drained = false;
        self.pump(false, Duration::ZERO, &mut drained)
    }

    /// Vacía el codificador al terminar: devuelve los últimos paquetes.
    pub fn finish(&mut self) -> Vec<Packet> {
        if !self.started {
            return Vec::new();
        }
        // SAFETY: mensajes de fin de flujo de un MFT en marcha.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, self.input_id as usize);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        if self.software.is_some() {
            self.started = false;
            return self.drain().unwrap_or_default();
        }
        let mut drained = false;
        let mut packets = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !drained && Instant::now() < deadline {
            match self.pump(false, Duration::ZERO, &mut drained) {
                Ok(more) => packets.extend(more),
                Err(_) => break,
            }
            std::thread::yield_now();
        }
        self.started = false;
        packets
    }
}

/// Tipo de un evento de Media Foundation como entero.
unsafe fn evento_tipo(event: &IMFMediaEvent) -> i32 {
    // SAFETY: consulta sobre un evento válido.
    unsafe { event.GetType().map_or(-1, |t| t as i32) }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: cierre ordenado: fin de flujo, retirar el gestor D3D y apagar el MFT.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            if let Ok(shutdown) = self.mft.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
            if let Some(activate) = &self.activate {
                let _ = activate.ShutdownObject();
            }
        }
    }
}

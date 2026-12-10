//! Audio con WASAPI: enumeración de micrófonos y salidas, captura de un
//! micrófono y captura «loopback» de lo que suena en una salida.
//!
//! Cada captura vive en un hilo propio (COM en el MTA) que espera el evento de
//! WASAPI y entrega los paquetes ya convertidos a float32 intercalado, en el
//! formato de mezcla del dispositivo (frecuencia y canales los decide Windows;
//! remuestrear es cosa de quien los recibe).

use std::panic::AssertUnwindSafe;
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{GUID, HSTRING, PWSTR};

use crate::com::Mta;

/// Un micrófono o una salida de audio.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// Identificador del endpoint («{0.0.1.00000000}.{guid}»): estable entre reinicios.
    pub id: String,
    pub name: String,
}

fn enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    // SAFETY: COM ya inicializado (o MTA implícito) por quien llama.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

/// Copia una cadena reservada por COM y la libera.
fn take_pwstr(p: PWSTR) -> Option<String> {
    if p.is_null() {
        return None;
    }
    // SAFETY: cadena terminada en cero reservada con CoTaskMemAlloc por la API
    // que la devolvió; se lee una vez y se libera una vez.
    unsafe {
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

fn id_of(device: &IMMDevice) -> Option<String> {
    // SAFETY: dispositivo válido; la cadena devuelta se libera en `take_pwstr`.
    take_pwstr(unsafe { device.GetId() }.ok()?)
}

fn name_of(device: &IMMDevice) -> Option<String> {
    // SAFETY: dispositivo válido; el PROPVARIANT se libera con PropVariantClear
    // y la cadena convertida en `take_pwstr`.
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        let mut value = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        let name = PropVariantToStringAlloc(&value).ok().and_then(take_pwstr);
        let _ = PropVariantClear(&mut value);
        name.filter(|n| !n.is_empty())
    }
}

fn flow(capture: bool) -> EDataFlow {
    if capture { eCapture } else { eRender }
}

fn default_endpoint(enumerator: &IMMDeviceEnumerator, capture: bool) -> windows::core::Result<IMMDevice> {
    // SAFETY: enumerador válido.
    unsafe { enumerator.GetDefaultAudioEndpoint(flow(capture), eConsole) }
}

fn device_by_id(enumerator: &IMMDeviceEnumerator, id: &str) -> windows::core::Result<IMMDevice> {
    // SAFETY: enumerador válido; el identificador se pasa como cadena terminada en cero.
    unsafe { enumerator.GetDevice(&HSTRING::from(id)) }
}

/// Micrófonos (`capture`) o salidas conectados y activos.
pub fn list_devices(capture: bool) -> Vec<Device> {
    let _com = Mta::enter();
    let Ok(enumerator) = enumerator() else { return Vec::new() };
    // SAFETY: colección válida; sólo se leen índices menores que `GetCount`.
    unsafe {
        let Ok(list) = enumerator.EnumAudioEndpoints(flow(capture), DEVICE_STATE_ACTIVE) else { return Vec::new() };
        let count = list.GetCount().unwrap_or(0);
        (0..count)
            .filter_map(|i| {
                let device = list.Item(i).ok()?;
                let id = id_of(&device)?;
                let name = name_of(&device).unwrap_or_else(|| id.clone());
                Some(Device { id, name })
            })
            .collect()
    }
}

/// Micrófono o salida por defecto del sistema (Configuración → Sonido).
pub fn default_device(capture: bool) -> Option<Device> {
    let _com = Mta::enter();
    let device = default_endpoint(&enumerator().ok()?, capture).ok()?;
    let id = id_of(&device)?;
    let name = name_of(&device).unwrap_or_else(|| id.clone());
    Some(Device { id, name })
}

/// Identificador del micrófono o la salida por defecto (más barato que `default_device`).
pub fn default_device_id(capture: bool) -> Option<String> {
    let _com = Mta::enter();
    id_of(&default_endpoint(&enumerator().ok()?, capture).ok()?)
}

/// ¿El dispositivo `id` está conectado y activo?
pub fn is_active(id: &str) -> bool {
    let _com = Mta::enter();
    let Ok(enumerator) = enumerator() else { return false };
    // SAFETY: dispositivo válido.
    device_by_id(&enumerator, id).and_then(|d| unsafe { d.GetState() }).is_ok_and(|s| s == DEVICE_STATE_ACTIVE)
}

/// Nombre de un dispositivo conocido por Windows, aunque esté desconectado.
pub fn device_name(id: &str) -> Option<String> {
    let _com = Mta::enter();
    name_of(&device_by_id(&enumerator().ok()?, id).ok()?)
}

// ---------- Captura ----------

/// Qué capturar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// Un micrófono por su identificador, o el predeterminado del sistema.
    Microphone(Option<String>),
    /// Lo que suena en la salida por defecto.
    Loopback,
}

/// Un paquete capturado, en float32 intercalado.
pub struct Packet<'a> {
    pub samples: &'a [f32],
    pub frames: usize,
    pub channels: usize,
    pub rate: u32,
    /// Hace cuánto se capturó la primera muestra, según el reloj del
    /// dispositivo (`None` si Windows no lo da o no es creíble).
    pub age: Option<Duration>,
}

/// Captura en marcha; se detiene al soltarla.
pub struct Capture {
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    device_id: String,
    name: String,
    rate: u32,
    channels: usize,
}

impl Capture {
    /// Abre el dispositivo y empieza a llamar a `sink` (desde el hilo de la
    /// captura) con cada paquete. Bloquea hasta que el dispositivo se abre o falla.
    pub fn start(source: Source, mut sink: impl FnMut(Packet<'_>) + Send + 'static) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let (stop2, failed2) = (stop.clone(), failed.clone());
        let loopback = source == Source::Loopback;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name(if loopback { "midulive-wasapi-loopback" } else { "midulive-wasapi-mic" }.into())
            .spawn(move || {
                let _com = Mta::enter();
                let mut stream = match Stream::open(&source) {
                    Ok(stream) => stream,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                };
                let info = (stream.device_id.clone(), stream.name.clone(), stream.format.rate, stream.format.channels);
                let _ = tx.send(Ok(info));
                // Un pánico en `sink` no puede tumbar la app: se da la captura por caída.
                let result = std::panic::catch_unwind(AssertUnwindSafe(|| stream.run(&stop2, &mut sink)));
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        log::warn!("WASAPI: la captura de «{}» se detuvo: {}", stream.name, e.message());
                        failed2.store(true, Ordering::Relaxed);
                    }
                    Err(_) => failed2.store(true, Ordering::Relaxed),
                }
                // `stream` se suelta aquí, antes de salir del MTA.
            })
            .map_err(|e| format!("no se pudo crear el hilo de captura: {e}"))?;
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok((device_id, name, rate, channels))) => {
                Ok(Self { stop, failed, thread: Some(thread), device_id, name, rate, channels })
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                // Se queda colgado abriendo: que salga solo si alguna vez vuelve.
                stop.store(true, Ordering::Relaxed);
                Err("el dispositivo no respondió en 5 s".into())
            }
        }
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn device_name(&self) -> &str {
        &self.name
    }

    /// Frecuencia y canales de los paquetes.
    pub fn format(&self) -> (u32, usize) {
        (self.rate, self.channels)
    }

    /// La captura terminó sola: dispositivo desconectado, formato cambiado…
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed) || self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            // Sale en ≤100 ms (lo que espera el evento como mucho).
            let _ = thread.join();
        }
    }
}

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
/// Búfer compartido que se pide a WASAPI (200 ms, en unidades de 100 ns).
const BUFFER_HNS: i64 = 2_000_000;

#[derive(Clone, Copy, Debug)]
enum Sample {
    F32,
    I16,
    I24,
    I32,
}

#[derive(Clone, Copy, Debug)]
struct Format {
    rate: u32,
    channels: usize,
    sample: Sample,
    block_align: usize,
}

/// Lee el formato de mezcla que devuelve `GetMixFormat`.
///
/// # Safety
/// `mix` apunta a un `WAVEFORMATEX` válido (y a un `WAVEFORMATEXTENSIBLE` si
/// su etiqueta lo dice y `cbSize` alcanza).
unsafe fn parse_format(mix: *const WAVEFORMATEX) -> Result<Format, String> {
    // SAFETY: según el contrato; la estructura está empaquetada, se lee sin alinear.
    let f = unsafe { std::ptr::read_unaligned(mix) };
    let (tag, bits, channels, rate, align) = (f.wFormatTag, f.wBitsPerSample, f.nChannels, f.nSamplesPerSec, f.nBlockAlign);
    let sub = (tag == WAVE_FORMAT_EXTENSIBLE && f.cbSize >= 22)
        // SAFETY: la etiqueta y `cbSize` garantizan la estructura extendida.
        .then(|| unsafe { std::ptr::read_unaligned(mix.cast::<WAVEFORMATEXTENSIBLE>()) }.SubFormat);
    let float = tag == WAVE_FORMAT_IEEE_FLOAT || sub == Some(SUBTYPE_IEEE_FLOAT);
    let pcm = tag == WAVE_FORMAT_PCM || sub == Some(SUBTYPE_PCM);
    let sample = match (float, pcm, bits) {
        (true, _, 32) => Sample::F32,
        (_, true, 16) => Sample::I16,
        (_, true, 24) => Sample::I24,
        (_, true, 32) => Sample::I32,
        _ => return Err(format!("formato de audio no admitido (etiqueta {tag:#x}, {bits} bits)")),
    };
    if channels == 0 || rate == 0 || usize::from(align) != usize::from(channels) * usize::from(bits / 8) {
        return Err(format!("formato de audio incoherente ({channels} canales, {rate} Hz, bloque de {align})"));
    }
    Ok(Format { rate, channels: channels.into(), sample, block_align: align.into() })
}

/// Evento de Win32 que se cierra al soltarlo.
struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: handle propio, abierto por CreateEventW y cerrado una vez.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Salida que reproduce silencio en el mismo dispositivo: sin ella, la
/// captura loopback no entrega nada mientras no suena nada (y el mezclador
/// daría la entrada por muerta).
struct Silence {
    client: IAudioClient,
    render: IAudioRenderClient,
    frames: u32,
}

impl Silence {
    fn open(device: &IMMDevice) -> windows::core::Result<Self> {
        // SAFETY: dispositivo válido; el formato de mezcla se libera tras Initialize.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let mix = client.GetMixFormat()?;
            let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_HNS, 0, mix, None);
            CoTaskMemFree(Some(mix as *const _));
            init?;
            let frames = client.GetBufferSize()?;
            let render: IAudioRenderClient = client.GetService()?;
            let silence = Self { client, render, frames };
            silence.feed()?;
            silence.client.Start()?;
            Ok(silence)
        }
    }

    /// Rellena lo que falte del búfer con silencio.
    fn feed(&self) -> windows::core::Result<()> {
        // SAFETY: cliente iniciado; se piden y se sueltan los mismos frames, marcados
        // como silencio (WASAPI no lee los datos).
        unsafe {
            let free = self.frames.saturating_sub(self.client.GetCurrentPadding()?);
            if free > 0 {
                self.render.GetBuffer(free)?;
                self.render.ReleaseBuffer(free, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
            }
        }
        Ok(())
    }
}

impl Drop for Silence {
    fn drop(&mut self) {
        // SAFETY: cliente válido.
        let _ = unsafe { self.client.Stop() };
    }
}

struct Stream {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    silence: Option<Silence>,
    // Tras los clientes: se cierra cuando ya no hay quien lo señale.
    event: Event,
    format: Format,
    device_id: String,
    name: String,
    buffer: Vec<f32>,
    qpc_frequency: i64,
}

impl Stream {
    fn open(source: &Source) -> Result<Self, String> {
        let fail = |what: &str, e: windows::core::Error| format!("{what}: {}", e.message());
        let enumerator = enumerator().map_err(|e| fail("MMDeviceEnumerator", e))?;
        let device = match source {
            Source::Microphone(Some(id)) => device_by_id(&enumerator, id),
            Source::Microphone(None) => default_endpoint(&enumerator, true),
            Source::Loopback => default_endpoint(&enumerator, false),
        }
        .map_err(|e| fail("no se encontró el dispositivo", e))?;
        let loopback = *source == Source::Loopback;
        let device_id = id_of(&device).unwrap_or_default();
        let name = name_of(&device).unwrap_or_else(|| device_id.clone());
        let mut qpc_frequency = 0i64;
        // SAFETY: llamadas FFI sobre objetos válidos recién creados, en el orden que
        // pide WASAPI: activar, formato, Initialize, evento, servicio y Start. El
        // formato de mezcla se lee antes de liberarlo.
        unsafe {
            let _ = QueryPerformanceFrequency(&mut qpc_frequency);
            // El audio del sistema, sin lo que suena el propio Emite (Windows 10 2004
            // o posterior); si no se puede, el de toda la salida.
            let own = if loopback {
                process_loopback()
                    .inspect_err(|e| log::warn!("WASAPI: sin loopback por proceso ({}): se captura toda la salida", e.message()))
                    .ok()
            } else {
                None
            };
            let excludes_self = own.is_some();
            let (client, format) = match own {
                Some(client) => {
                    // Este cliente no tiene formato de mezcla: se pide float estéreo a
                    // 48 kHz y WASAPI convierte.
                    let wave = WAVEFORMATEX {
                        wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
                        nChannels: 2,
                        nSamplesPerSec: 48_000,
                        nAvgBytesPerSec: 48_000 * 8,
                        nBlockAlign: 8,
                        wBitsPerSample: 32,
                        cbSize: 0,
                    };
                    let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_LOOPBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                    client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_HNS, 0, &wave, None).map_err(|e| fail("Initialize", e))?;
                    (client, Format { rate: 48_000, channels: 2, sample: Sample::F32, block_align: 8 })
                }
                None => {
                    let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(|e| fail("Activate", e))?;
                    let mix = client.GetMixFormat().map_err(|e| fail("GetMixFormat", e))?;
                    let format = parse_format(mix);
                    let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | if loopback { AUDCLNT_STREAMFLAGS_LOOPBACK } else { 0 };
                    let init = match format {
                        Ok(_) => client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_HNS, 0, mix, None),
                        Err(_) => Ok(()),
                    };
                    CoTaskMemFree(Some(mix as *const _));
                    let format = format?;
                    init.map_err(|e| fail("Initialize", e))?;
                    (client, format)
                }
            };
            let event = Event(CreateEventW(None, false, false, None).map_err(|e| fail("CreateEvent", e))?);
            client.SetEventHandle(event.0).map_err(|e| fail("SetEventHandle", e))?;
            let capture: IAudioCaptureClient = client.GetService().map_err(|e| fail("IAudioCaptureClient", e))?;
            let silence = if loopback {
                Silence::open(&device)
                    .inspect_err(|e| log::warn!("WASAPI: no se pudo reproducir silencio en «{name}»: {}", e.message()))
                    .ok()
            } else {
                None
            };
            client.Start().map_err(|e| fail("Start", e))?;
            log::info!(
                "WASAPI: {} «{name}» abierto ({} Hz, {} canales, {:?}){}",
                if loopback { "audio del sistema de" } else { "micrófono" },
                format.rate,
                format.channels,
                format.sample,
                if excludes_self { ", sin el propio Emite" } else { "" }
            );
            Ok(Self { client, capture, silence, event, format, device_id, name, buffer: Vec::new(), qpc_frequency })
        }
    }

    /// Hace cuánto se capturó una muestra con marca `qpc` (en unidades de 100 ns del QPC).
    fn age(&self, qpc: u64) -> Option<Duration> {
        if qpc == 0 || self.qpc_frequency <= 0 {
            return None;
        }
        let mut now = 0i64;
        // SAFETY: sin requisitos.
        unsafe { QueryPerformanceCounter(&mut now) }.ok()?;
        let now = (i128::from(now) * 10_000_000 / i128::from(self.qpc_frequency)) as i64;
        let age = now.saturating_sub(qpc as i64);
        // Un reloj del dispositivo que se adelanta un poco cuenta como «ahora».
        (-1_000_000..50_000_000).contains(&age).then(|| Duration::from_nanos(age.max(0) as u64 * 100))
    }

    fn convert(&mut self, bytes: &[u8]) {
        let out = &mut self.buffer;
        match self.format.sample {
            Sample::F32 => out.extend(bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b))),
            Sample::I16 => out.extend(bytes.as_chunks::<2>().0.iter().map(|b| f32::from(i16::from_le_bytes(*b)) / 32_768.0)),
            Sample::I24 => out.extend(
                bytes.as_chunks::<3>().0.iter().map(|b| (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0),
            ),
            Sample::I32 => {
                out.extend(bytes.as_chunks::<4>().0.iter().map(|b| i32::from_le_bytes(*b) as f32 / 2_147_483_648.0))
            }
        }
    }

    fn run(&mut self, stop: &AtomicBool, sink: &mut dyn FnMut(Packet<'_>)) -> windows::core::Result<()> {
        while !stop.load(Ordering::Relaxed) {
            // SAFETY: evento propio y vivo; como mucho 100 ms para atender `stop`.
            unsafe { WaitForSingleObject(self.event.0, 100) };
            if let Some(silence) = &self.silence {
                silence.feed()?;
            }
            loop {
                // SAFETY: cliente de captura iniciado.
                if unsafe { self.capture.GetNextPacketSize()? } == 0 {
                    break;
                }
                let (mut data, mut frames, mut flags, mut qpc) = (null_mut(), 0u32, 0u32, 0u64);
                // SAFETY: el paquete se copia entero antes de soltarlo con
                // ReleaseBuffer; `frames` frames de `block_align` bytes.
                unsafe {
                    self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                    self.buffer.clear();
                    let samples = frames as usize * self.format.channels;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        self.buffer.resize(samples, 0.0);
                    } else {
                        let bytes = std::slice::from_raw_parts(data, frames as usize * self.format.block_align);
                        self.convert(bytes);
                    }
                    self.capture.ReleaseBuffer(frames)?;
                }
                if frames > 0 {
                    let age = self.age(qpc);
                    sink(Packet {
                        samples: &self.buffer,
                        frames: frames as usize,
                        channels: self.format.channels,
                        rate: self.format.rate,
                        age,
                    });
                }
            }
        }
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: cliente válido.
        let _ = unsafe { self.client.Stop() };
    }
}

/// Avisa cuando termina la activación asíncrona del loopback por proceso.
#[windows::core::implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _operation: windows::core::Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        if let Some(done) = self.0.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = done.send(());
        }
        Ok(())
    }
}

/// Cliente de audio del «process loopback» que excluye a este proceso y a sus
/// hijos: lo que suena en el equipo salvo el propio Emite. Adaptado del port a
/// Windows de jonathanmanchego (<https://github.com/jonathanmanchego/midulive>,
/// `crates/platform/src/windows/wasapi.rs`).
fn process_loopback() -> windows::core::Result<IAudioClient> {
    use windows::Win32::System::Com::BLOB;
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Variant::VT_BLOB;
    use windows::core::{HRESULT, IUnknown, Interface};

    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: std::process::id(),
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // El PROPVARIANT de `windows` llama a PropVariantClear al soltarse, que
    // liberaría el blob (está en la pila): no se suelta.
    let mut variant = std::mem::ManuallyDrop::new(PROPVARIANT::default());
    let (tx, rx) = std::sync::mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(std::sync::Mutex::new(Some(tx))).into();
    // SAFETY: el blob apunta a `params`, que vive hasta que termina la activación
    // (se espera abajo; Windows copia los parámetros).
    unsafe {
        let inner = &mut variant.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob =
            BLOB { cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32, pBlobData: &params as *const _ as *mut u8 };
        let operation =
            ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&*variant), &handler)?;
        if rx.recv_timeout(Duration::from_secs(5)).is_err() {
            return Err(windows::core::Error::from_hresult(HRESULT(0x8000_000A_u32 as i32))); // E_PENDING
        }
        let mut result = HRESULT(0);
        let mut client: Option<IUnknown> = None;
        operation.GetActivateResult(&mut result, &mut client)?;
        result.ok()?;
        client.ok_or_else(|| windows::core::Error::from_hresult(HRESULT(0x8000_4005_u32 as i32)))?.cast()
    }
}

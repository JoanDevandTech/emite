//! Codificador AAC-LC con Media Foundation («Microsoft AAC Audio Encoder MFT»,
//! síncrono). Misma API pública que el de macOS (AudioToolbox).
//!
//! El MFT sólo acepta PCM de 16 bits a 44,1 o 48 kHz y no cambia la
//! frecuencia: si la de salida es otra, aquí se remuestrea (interpolación
//! lineal) antes de entregarle el PCM. Sale AAC crudo (sin ADTS,
//! `MF_MT_AAC_PAYLOAD_TYPE` = 0), un paquete por cada 1024 frames.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::ptr::null_mut;

use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::Interface;

use crate::com::Mta;

/// Frecuencias que admite el MFT.
const RATES: [u32; 2] = [44_100, 48_000];
/// Tasas que admite el MFT, en bytes por segundo (96, 128, 160 y 192 kbps).
const BYTE_RATES: [u32; 4] = [12_000, 16_000, 20_000, 24_000];
/// Retardo del codificador de Microsoft: frames que un decodificador AAC
/// estándar entrega antes de la primera muestra real. Es el mínimo de AAC (la
/// mitad de la ventana MDCT): decodificado con el «Microsoft AAC Audio Decoder
/// MFT», que descarta ese primer frame, sale alineado con la entrada (retardo 0).
const LEADING_FRAMES: u32 = 1024;
/// paramErr, como en macOS.
const PARAM_ERR: i32 = -50;

/// Codifica bloques de PCM float32 intercalado en paquetes AAC-LC crudos.
pub struct AacEncoder {
    mft: IMFTransform,
    channels: u32,
    frames_per_packet: u32,
    rate: u32,
    resampler: Option<Resampler>,
    /// PCM de 16 bits del bloque en curso (reutilizado).
    pcm: Vec<i16>,
    resampled: Vec<f32>,
    /// Frames entregados al MFT (para la marca de tiempo de cada muestra).
    position: u64,
    output_size: u32,
    /// Paquetes ya codificados que aún no se han devuelto (`encode` devuelve uno).
    ready: VecDeque<Vec<u8>>,
    out: Vec<u8>,
    asc: Vec<u8>,
}

// SAFETY: el MFT de audio de Microsoft es libre de hilos (MTA) y todos los usos
// pasan por `&mut self` (nunca desde dos hilos a la vez).
unsafe impl Send for AacEncoder {}

fn code(e: windows::core::Error) -> i32 {
    e.code().0
}

/// Interpolación lineal entre dos frecuencias, con estado entre bloques.
struct Resampler {
    /// Posición de la siguiente muestra de salida, en unidades de 1/`unit` de
    /// muestra de entrada (relativa al bloque en curso; -1 es la última del anterior).
    next: i64,
    unit: i64,
    step: i64,
    previous: Vec<f32>,
}

impl Resampler {
    fn new(input_rate: u32, output_rate: u32, channels: usize) -> Self {
        Self { next: 0, unit: output_rate.into(), step: input_rate.into(), previous: vec![0.0; channels] }
    }

    fn reset(&mut self) {
        self.next = 0;
        self.previous.fill(0.0);
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let channels = self.previous.len();
        let frames = (input.len() / channels) as i64;
        if frames == 0 {
            return;
        }
        while self.next < (frames - 1) * self.unit {
            let index = self.next.div_euclid(self.unit);
            let frac = self.next.rem_euclid(self.unit) as f32 / self.unit as f32;
            for c in 0..channels {
                let a = if index < 0 { self.previous[c] } else { input[index as usize * channels + c] };
                let b = input[(index + 1) as usize * channels + c];
                out.push(a + (b - a) * frac);
            }
            self.next += self.step;
        }
        self.next -= frames * self.unit;
        self.previous.copy_from_slice(&input[input.len() - channels..]);
    }
}

fn audio_type(
    subtype: &windows::core::GUID,
    rate: u32,
    channels: u32,
    byte_rate: Option<u32>,
) -> windows::core::Result<IMFMediaType> {
    // SAFETY: llamadas FFI sobre un tipo recién creado.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
        match byte_rate {
            Some(bytes) => {
                t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes)?;
                t.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?; // AAC crudo, sin ADTS
                t.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?; // AAC-LC
            }
            None => {
                t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, channels * 2)?;
                t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate * channels * 2)?;
            }
        }
        Ok(t)
    }
}

/// El MFT de codificación AAC del sistema.
fn create() -> windows::core::Result<IMFTransform> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Audio, guidSubtype: MFAudioFormat_PCM };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Audio, guidSubtype: MFAudioFormat_AAC };
    let mut list: *mut Option<IMFActivate> = null_mut();
    let mut count = 0u32;
    // SAFETY: el array devuelto tiene `count` elementos; cada uno se toma una vez y el
    // array se libera con CoTaskMemFree.
    let all: Vec<IMFActivate> = unsafe {
        MFTEnumEx(
            MFT_CATEGORY_AUDIO_ENCODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut list,
            &mut count,
        )?;
        if list.is_null() {
            return Err(MF_E_TOPO_CODEC_NOT_FOUND.into());
        }
        let all = (0..count as usize).filter_map(|i| list.add(i).read()).collect();
        CoTaskMemFree(Some(list.cast()));
        all
    };
    let activate = all.into_iter().next().ok_or(windows::core::Error::from(MF_E_TOPO_CODEC_NOT_FOUND))?;
    // SAFETY: activador válido.
    unsafe { activate.ActivateObject() }
}

impl AacEncoder {
    /// `frames_per_packet` es el tamaño de bloque de `encode` (1024 en AAC-LC).
    /// Si `output_rate` no es `sample_rate`, se convierte la frecuencia aquí.
    pub fn new(
        sample_rate: u32,
        output_rate: u32,
        channels: u32,
        frames_per_packet: u32,
        bitrate_bps: u32,
    ) -> Result<Self, i32> {
        if !(8_000..=384_000).contains(&sample_rate)
            || !(8_000..=96_000).contains(&output_rate)
            || !(1..=8).contains(&channels)
            || !(1..=4096).contains(&frames_per_packet)
        {
            return Err(PARAM_ERR);
        }
        // El MFT de Microsoft sólo codifica mono, estéreo y 5.1 a 44,1 o 48 kHz.
        if !RATES.contains(&output_rate) || !matches!(channels, 1 | 2 | 6) {
            return Err(MF_E_INVALIDMEDIATYPE.0);
        }
        crate::mft::startup();
        let _com = Mta::enter();
        let wanted = bitrate_bps / 8;
        let byte_rate = BYTE_RATES.into_iter().min_by_key(|b| b.abs_diff(wanted)).unwrap_or(BYTE_RATES[1]);
        if byte_rate != wanted {
            log::info!(
                "AAC: {} kbps (el codificador de Windows no admite {} kbps)",
                byte_rate * 8 / 1000,
                bitrate_bps / 1000
            );
        }
        let mft = create().map_err(code)?;
        // SAFETY: llamadas FFI sobre el MFT recién creado, en el orden que pide el
        // codificador AAC (salida, entrada, arranque). El blob de la configuración se
        // copia a un búfer propio del tamaño que indica el propio tipo.
        unsafe {
            let output = audio_type(&MFAudioFormat_AAC, output_rate, channels, Some(byte_rate)).map_err(code)?;
            mft.SetOutputType(0, &output, 0).map_err(code)?;
            let input = audio_type(&MFAudioFormat_PCM, output_rate, channels, None).map_err(code)?;
            mft.SetInputType(0, &input, 0).map_err(code)?;
            let output_size = mft.GetOutputStreamInfo(0).map_err(code)?.cbSize.max(8192);
            // MF_MT_USER_DATA: HEAACWAVEINFO sin la cabecera WAVEFORMATEX (12 bytes)
            // y después el AudioSpecificConfig.
            let current = mft.GetOutputCurrentType(0).map_err(code)?;
            let mut asc = vec![0u8; current.GetBlobSize(&MF_MT_USER_DATA).unwrap_or(0) as usize];
            let mut len = 0u32;
            if current.GetBlob(&MF_MT_USER_DATA, &mut asc, Some(&mut len)).is_ok() && len as usize > 12 {
                asc.truncate(len as usize);
                asc.drain(..12);
            } else {
                asc.clear();
            }
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(code)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(code)?;
            let samples = (frames_per_packet * channels) as usize;
            Ok(Self {
                mft,
                channels,
                frames_per_packet,
                rate: output_rate,
                resampler: (sample_rate != output_rate)
                    .then(|| Resampler::new(sample_rate, output_rate, channels as usize)),
                pcm: Vec::with_capacity(samples * 2),
                resampled: Vec::with_capacity(samples * 2),
                position: 0,
                output_size,
                ready: VecDeque::new(),
                out: Vec::new(),
                asc,
            })
        }
    }

    /// Frames de retardo del codificador.
    pub fn leading_frames(&self) -> u32 {
        LEADING_FRAMES
    }

    /// AudioSpecificConfig que da el codificador (sólo en Windows; el código
    /// compartido usa el fijo de `flv`, que coincide con éste).
    pub fn audio_specific_config(&self) -> &[u8] {
        &self.asc
    }

    /// Codifica exactamente un bloque (`frames_per_packet` frames intercalados).
    /// Devuelve el paquete AAC crudo, o `None` si el codificador aún lo retiene.
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
        let samples = (self.frames_per_packet as usize).saturating_mul(self.channels as usize);
        if pcm.len() != samples {
            return Err(PARAM_ERR);
        }
        Mta::stay();
        let input = match &mut self.resampler {
            Some(resampler) => {
                self.resampled.clear();
                resampler.process(pcm, &mut self.resampled);
                &self.resampled[..]
            }
            None => pcm,
        };
        self.pcm.clear();
        self.pcm.extend(input.iter().map(|s| {
            let s = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
            (s * 32_767.0).round() as i16
        }));
        if !self.pcm.is_empty() {
            self.feed().map_err(code)?;
        }
        Ok(match self.ready.pop_front() {
            Some(packet) => {
                self.out = packet;
                Some(&self.out[..])
            }
            None => None,
        })
    }

    /// Entrega `self.pcm` al MFT y recoge lo que produzca.
    fn feed(&mut self) -> windows::core::Result<()> {
        let frames = (self.pcm.len() / self.channels as usize) as u64;
        let bytes = self.pcm.len() * 2;
        let rate = u64::from(self.rate);
        // SAFETY: el búfer se reserva con `bytes` de capacidad y se escribe entero
        // bajo Lock/Unlock; la muestra lleva su propia referencia al búfer.
        let sample = unsafe {
            let buffer = MFCreateMemoryBuffer(bytes as u32)?;
            let mut p = null_mut();
            buffer.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(self.pcm.as_ptr().cast::<u8>(), p, bytes);
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime((self.position * 10_000_000 / rate) as i64)?;
            sample.SetSampleDuration((frames * 10_000_000 / rate) as i64)?;
            sample
        };
        self.position += frames;
        // SAFETY: MFT válido; la muestra vive durante la llamada.
        match unsafe { self.mft.ProcessInput(0, &sample, 0) } {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                // Tiene salida pendiente: se recoge y se vuelve a intentar.
                self.drain()?;
                // SAFETY: igual que arriba.
                unsafe { self.mft.ProcessInput(0, &sample, 0)? };
            }
            Err(e) => return Err(e),
        }
        self.drain()
    }

    /// Recoge todos los paquetes que el MFT tenga listos.
    fn drain(&mut self) -> windows::core::Result<()> {
        loop {
            // SAFETY: el MFT no da muestras propias: se le entrega una con un búfer
            // de `cbSize` bytes. Las dos referencias de MFT_OUTPUT_DATA_BUFFER se toman
            // y se sueltan una vez, vaya bien o mal la llamada.
            unsafe {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                let mut out = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(Some(sample)),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let result = self.mft.ProcessOutput(0, &mut out, &mut status);
                let sample = ManuallyDrop::take(&mut out[0].pSample);
                drop(ManuallyDrop::take(&mut out[0].pEvents));
                match result {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) => return Err(e),
                }
                let Some(sample) = sample else { continue };
                let buffer = sample.ConvertToContiguousBuffer()?;
                let mut p = null_mut();
                let mut len = 0u32;
                buffer.Lock(&mut p, None, Some(&mut len))?;
                let packet = std::slice::from_raw_parts(p, len as usize).to_vec();
                buffer.Unlock()?;
                if !packet.is_empty() {
                    self.ready.push_back(packet);
                }
            }
        }
    }

    /// Descarta lo que retiene el codificador (tras una discontinuidad).
    pub fn reset(&mut self) {
        // SAFETY: MFT válido.
        let _ = unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
        self.ready.clear();
        if let Some(resampler) = &mut self.resampler {
            resampler.reset();
        }
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        // SAFETY: MFT válido; fin de flujo antes de soltarlo.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(shutdown) = self.mft.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
        }
    }
}

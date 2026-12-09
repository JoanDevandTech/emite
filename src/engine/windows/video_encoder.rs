//! Gemelo de `video_encoder` en Windows: H.264 y HEVC por hardware con el MFT de
//! Media Foundation de la GPU del compositor (NVENC, AMF o Quick Sync), a partir
//! de las texturas NV12 que dibuja el compositor, sin pasar por la CPU.
//!
//! El MFT entrega Annex B (códigos de inicio, con AUD y los conjuntos de
//! parámetros en cada fotograma clave). FLV, RTMP y MP4 esperan AVCC/HVCC: aquí
//! se convierte cada paquete y se saca la cabecera de secuencia (avcC/hvcC), que
//! se emite sólo cuando cambia, como hace VideoToolbox en macOS.

use super::flv::{self, MediaPacket};
use super::sys::PixelBuffer;
use crate::config::{EncoderKind, H264Profile, RateControl};
use anyhow::{Result, bail};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[derive(Clone, Debug)]
pub struct VideoEncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub keyframe_sec: u32,
    pub kind: EncoderKind,
    pub profile: H264Profile,
    pub rate_control: RateControl,
    /// `true` en directo (baja latencia); `false` en grabación local (más margen de calidad).
    pub real_time: bool,
    /// Calidad constante (0.0..=1.0): cuando se indica, reemplaza CBR/ABR.
    pub quality: Option<f32>,
}

pub type PacketSink = Box<dyn Fn(MediaPacket) + Send + Sync>;

/// Para qué hace falta un keyframe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyframeNeed {
    /// Un destino o una grabación empieza (o se resincroniza): en el siguiente frame.
    Now,
    /// Un destino descartó frames por congestión. Basta el siguiente GOP.
    Recovery,
}

/// Pide un keyframe en la pista indicada (`None`: todas).
pub type KeyframeRequester = Arc<dyn Fn(Option<u8>, KeyframeNeed) + Send + Sync>;

/// Momento del lienzo de un frame (ver la versión de macOS).
#[derive(Clone, Copy, Debug)]
pub struct FrameTick {
    pub index: u64,
    pub fps: u32,
    pub align: u64,
}

const RECOVERY_MAX_WAIT_SEC: u64 = 3;
const NO_GOP: u64 = u64::MAX;

/// Cuándo va cada keyframe; las calidades de Twitch Enhanced comparten uno.
/// Igual que en macOS.
pub struct KeyframeClock(Mutex<ClockState>);

struct ClockState {
    now: bool,
    recovery: bool,
    last_gop: u64,
    last_key_tick: u64,
    decided: Option<(u64, bool)>,
}

impl KeyframeClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(ClockState { now: true, recovery: false, last_gop: NO_GOP, last_key_tick: NO_GOP, decided: None })))
    }

    fn request(&self, need: KeyframeNeed) {
        let mut state = self.0.lock();
        match need {
            KeyframeNeed::Now => state.now = true,
            KeyframeNeed::Recovery => state.recovery = true,
        }
    }

    fn decide(&self, tick: FrameTick, keyframe_sec: u32) -> bool {
        let mut state = self.0.lock();
        if let Some((index, keyframe)) = state.decided
            && index == tick.index
        {
            return keyframe;
        }
        if !tick.index.is_multiple_of(tick.align.max(1)) {
            return false;
        }
        let fps = u64::from(tick.fps.max(1));
        let gop_ticks = (fps * u64::from(keyframe_sec.clamp(1, 10))).max(1);
        let gop = tick.index / gop_ticks;
        let scheduled = std::mem::replace(&mut state.last_gop, gop) != gop;
        let now = std::mem::take(&mut state.now);
        let recovery = state.recovery && {
            let max_wait = RECOVERY_MAX_WAIT_SEC * fps;
            let until_next = gop_ticks - tick.index % gop_ticks;
            let last = state.last_key_tick;
            until_next > max_wait && (last == NO_GOP || tick.index.saturating_sub(last) >= max_wait)
        };
        let keyframe = scheduled || now || recovery;
        if keyframe {
            state.recovery = false;
            state.last_key_tick = tick.index;
        }
        state.decided = Some((tick.index, keyframe));
        keyframe
    }
}

// ---------- Annex B → AVCC/HVCC ----------

/// Las unidades NAL de un bloque Annex B (sin códigos de inicio ni ceros finales).
fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push((i, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (n, &(_, begin)) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(data.len(), |&(code, _)| code);
        while end > begin && data[end - 1] == 0 {
            end -= 1;
        }
        if end > begin {
            out.push(&data[begin..end]);
        }
    }
    out
}

fn nal_type(nal: &[u8], hevc: bool) -> u8 {
    if hevc { (nal[0] >> 1) & 0x3F } else { nal[0] & 0x1F }
}

/// Quita los bytes de prevención de emulación (00 00 03).
fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

fn push_u16(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(&(n as u16).to_be_bytes());
}

/// AVCDecoderConfigurationRecord con longitudes de 4 bytes.
fn avcc(sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    if sps.len() < 4 {
        return None;
    }
    let mut out = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
    push_u16(&mut out, sps.len());
    out.extend_from_slice(sps);
    out.push(1);
    push_u16(&mut out, pps.len());
    out.extend_from_slice(pps);
    Some(out)
}

/// HEVCDecoderConfigurationRecord con longitudes de 4 bytes. El perfil, el tier y
/// el nivel salen del `profile_tier_level` del SPS.
fn hvcc(vps: &[u8], sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    // Tras la cabecera NAL (2 bytes): un byte con el id de VPS, las subcapas y el
    // anidamiento, y después 12 bytes del perfil general.
    let rbsp = unescape(sps.get(2..)?);
    let ptl = rbsp.get(1..13)?;
    let mut out = vec![1];
    out.extend_from_slice(ptl.get(0..11)?);
    out.push(ptl[11]);
    out.extend_from_slice(&[0xF0, 0x00, 0xFC, 0xFD, 0xF8, 0xF8, 0x00, 0x00]);
    // Sin frecuencia constante; una capa temporal anidada; longitudes de 4 bytes.
    out.push((1 << 3) | (1 << 2) | 3);
    out.push(3);
    for (kind, nal) in [(32u8, vps), (33, sps), (34, pps)] {
        out.push(0x80 | kind);
        push_u16(&mut out, 1);
        push_u16(&mut out, nal.len());
        out.extend_from_slice(nal);
    }
    Some(out)
}

/// Un paquete convertido: los NAL con prefijo de longitud, la configuración si
/// trae conjuntos de parámetros y si es un punto de entrada.
struct Converted {
    avcc: Vec<u8>,
    config: Option<Vec<u8>>,
    keyframe: bool,
}

fn convert(data: &[u8], hevc: bool) -> Converted {
    let (mut vps, mut sps, mut pps) = (None, None, None);
    let mut keyframe = false;
    let mut avcc_out = Vec::with_capacity(data.len());
    for nal in nal_units(data) {
        match (hevc, nal_type(nal, hevc)) {
            (false, 7) | (true, 33) => sps = Some(nal),
            (false, 8) | (true, 34) => pps = Some(nal),
            (true, 32) => vps = Some(nal),
            // AUD y relleno no van en AVCC.
            (false, 9 | 12) | (true, 35 | 38) => {}
            (kind_hevc, t) => {
                keyframe |= if kind_hevc { matches!(t, 19..=21) } else { t == 5 };
                avcc_out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                avcc_out.extend_from_slice(nal);
            }
        }
    }
    let config = match (hevc, vps, sps, pps) {
        (false, _, Some(sps), Some(pps)) => avcc(sps, pps),
        (true, Some(vps), Some(sps), Some(pps)) => hvcc(vps, sps, pps),
        _ => None,
    };
    Converted { avcc: avcc_out, config, keyframe }
}

// ---------- Codificador ----------

struct State {
    encoder: platform::mft::Encoder,
    /// Frames entregados y aún sin paquete: se retienen para que el pool del
    /// compositor no reutilice su textura mientras el codificador la lee.
    in_flight: VecDeque<(i64, PixelBuffer)>,
    /// Textura de la calidad menor cuando se codifica a otro tamaño.
    scaled: Option<platform::d3d::Texture>,
}

struct Output {
    sink: PacketSink,
    hevc: bool,
    track: u8,
    last_config: Mutex<Vec<u8>>,
    encoded: AtomicU64,
}

impl Output {
    fn deliver(&self, packet: platform::mft::Packet) {
        let converted = convert(&packet.data, self.hevc);
        if converted.avcc.is_empty() {
            return;
        }
        let ts_ms = (packet.pts.max(0) / 10_000) as u32;
        if let Some(config) = converted.config {
            let mut last = self.last_config.lock();
            if *last != config {
                let mut header = flv::video_sequence_header_track(&config, self.hevc, self.track);
                header.ts_ms = ts_ms;
                *last = config;
                drop(last);
                (self.sink)(header);
            }
        }
        let keyframe = converted.keyframe || packet.keyframe;
        let avcc = converted.avcc;
        let frame = flv::video_frame_track(avcc.len(), keyframe, ts_ms, 0, self.hevc, self.track, |dst| {
            dst.extend_from_slice(&avcc);
            true
        });
        if let Some(frame) = frame {
            self.encoded.fetch_add(1, Ordering::Relaxed);
            (self.sink)(frame);
        }
    }
}

pub struct VideoEncoder {
    state: Mutex<State>,
    output: Output,
    cfg: VideoEncoderConfig,
    gpu: platform::d3d::Gpu,
    input_size: (u32, u32),
    keyframes: Arc<KeyframeClock>,
    bitrate_kbps: AtomicU32,
    failed: AtomicU64,
}

impl VideoEncoder {
    pub fn new(cfg: &VideoEncoderConfig, sink: PacketSink) -> Result<Self> {
        Self::new_track(cfg, 0, (cfg.width, cfg.height), sink)
    }

    pub fn new_track(cfg: &VideoEncoderConfig, track: u8, input_size: (u32, u32), sink: PacketSink) -> Result<Self> {
        Self::new_in_group(cfg, track, input_size, sink, KeyframeClock::new())
    }

    pub fn new_in_group(
        cfg: &VideoEncoderConfig,
        track: u8,
        input_size: (u32, u32),
        sink: PacketSink,
        keyframes: Arc<KeyframeClock>,
    ) -> Result<Self> {
        let hevc = cfg.kind.is_hevc();
        if cfg.kind == EncoderKind::H264Software {
            bail!(
                "{}",
                tr(
                    "No se pudo crear el codificador H.264 por software: en Windows sólo hay codificación por hardware; elige H.264 o HEVC por hardware en Ajustes.",
                    "Could not create the software H.264 encoder: on Windows only hardware encoding is available; choose hardware H.264 or HEVC in Settings."
                )
            );
        }
        let Some(gpu) = platform::d3d::Gpu::shared() else {
            bail!("{}", tr("No se pudo crear el codificador: no hay GPU con Direct3D 11", "Could not create the encoder: there is no Direct3D 11 GPU"));
        };
        let kbps = cfg.bitrate_kbps.clamp(100, 500_000);
        let fps = cfg.fps.max(1);
        let mft_cfg = platform::mft::EncoderConfig {
            width: cfg.width & !1,
            height: cfg.height & !1,
            fps,
            bitrate_bps: kbps * 1000,
            // Los keyframes los fuerza `KeyframeClock`; el GOP del MFT es la red de seguridad.
            gop: fps * (cfg.keyframe_sec.clamp(1, 10) + 1),
            hevc,
            cbr: cfg.rate_control == RateControl::Cbr,
            low_latency: cfg.real_time,
            quality: cfg.quality.map(|q| (q.clamp(0.0, 1.0) * 100.0).round() as u32),
            h264_profile: Some(match cfg.profile {
                H264Profile::Baseline => 66,
                H264Profile::Main => 77,
                H264Profile::High => 100,
            }),
        };
        let encoder = platform::mft::Encoder::new(&gpu, &mft_cfg).map_err(|e| {
            anyhow::anyhow!("{}", trf!("No se pudo crear el codificador {}: {}", "Could not create the {} encoder: {}", cfg.kind.label(), e))
        })?;
        log::info!("Codificador de vídeo: {} ({}x{} a {} fps, {} kbps)", encoder.name(), mft_cfg.width, mft_cfg.height, fps, kbps);
        keyframes.request(KeyframeNeed::Now);
        Ok(Self {
            state: Mutex::new(State { encoder, in_flight: VecDeque::new(), scaled: None }),
            output: Output { sink, hevc, track, last_config: Mutex::new(Vec::new()), encoded: AtomicU64::new(0) },
            cfg: cfg.clone(),
            gpu,
            input_size,
            keyframes,
            bitrate_kbps: AtomicU32::new(kbps),
            failed: AtomicU64::new(0),
        })
    }

    /// Siempre por hardware: Media Foundation sólo da aquí MFT de la GPU.
    pub fn hardware(&self) -> Option<bool> {
        Some(true)
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps.load(Ordering::Relaxed)
    }

    pub fn set_bitrate(&self, kbps: u32) -> bool {
        let kbps = kbps.clamp(100, 500_000);
        let applied = self.state.lock().encoder.set_bitrate(kbps * 1000);
        if applied {
            self.bitrate_kbps.store(kbps, Ordering::Relaxed);
        }
        applied
    }

    pub fn request(&self, need: KeyframeNeed) {
        self.keyframes.request(need);
    }

    #[cfg(test)]
    pub fn encode(&self, frame: &PixelBuffer, pts_ms: u64, duration_ms: u64) -> bool {
        let tick = FrameTick { index: 0, fps: self.cfg.fps, align: 1 };
        let _ = duration_ms;
        self.encode_at(frame, pts_ms, 0, tick)
    }

    pub fn encode_at(&self, frame: &PixelBuffer, pts_ms: u64, _duration_ms: u64, tick: FrameTick) -> bool {
        let keyframe = self.keyframes.decide(tick, self.cfg.keyframe_sec);
        let pts = pts_ms as i64 * 10_000;
        let result = {
            let mut state = self.state.lock();
            let Some(mut texture) = frame.texture() else {
                drop(state);
                return self.fail(keyframe);
            };
            let (w, h) = (self.cfg.width & !1, self.cfg.height & !1);
            if (texture.width(), texture.height()) != (w, h) || self.input_size != (self.cfg.width, self.cfg.height) {
                if state.scaled.as_ref().is_none_or(|t| (t.width(), t.height()) != (w, h)) {
                    state.scaled = self.gpu.nv12_texture(w, h);
                }
                match &state.scaled {
                    Some(scaled) if self.gpu.scale_nv12(&texture, scaled) => texture = scaled.clone(),
                    _ => {
                        drop(state);
                        return self.fail(keyframe);
                    }
                }
            }
            state.in_flight.push_back((pts, frame.clone()));
            let result = state.encoder.encode(&texture, pts, keyframe);
            if let Ok(packets) = &result
                && let Some(last) = packets.iter().map(|p| p.pts).max()
            {
                while state.in_flight.front().is_some_and(|(t, _)| *t <= last) {
                    state.in_flight.pop_front();
                }
            }
            // Nunca más de unos pocos frames retenidos, aunque el MFT no avise.
            while state.in_flight.len() > 8 {
                state.in_flight.pop_front();
            }
            result
        };
        match result {
            Ok(packets) => {
                for packet in packets {
                    self.output.deliver(packet);
                }
                true
            }
            Err(e) => {
                log::warn!("El codificador rechazó un frame: {e}");
                self.fail(keyframe)
            }
        }
    }

    fn fail(&self, keyframe: bool) -> bool {
        self.failed.fetch_add(1, Ordering::Relaxed);
        if keyframe {
            self.keyframes.request(KeyframeNeed::Now);
        }
        false
    }

    pub fn frames_encoded(&self) -> u64 {
        self.output.encoded.load(Ordering::Relaxed)
    }

    pub fn frames_failed(&self) -> u64 {
        self.failed.load(Ordering::Relaxed)
    }
}

impl Drop for VideoEncoder {
    /// Vacía el codificador: los últimos frames llegan al sink antes de soltarlo.
    fn drop(&mut self) {
        let packets = self.state.lock().encoder.finish();
        for packet in packets {
            self.output.deliver(packet);
        }
    }
}

use crate::i18n::tr;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annex_b_a_avcc_con_cabecera() {
        // AUD, SPS, PPS, IDR con códigos de inicio de 4 y 3 bytes.
        let data = [
            0, 0, 0, 1, 0x09, 0xF0, 0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xAC, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80, 0, 0, 0, 1, 0x65, 0x88,
            0x84, 0x00,
        ];
        let c = convert(&data, false);
        assert!(c.keyframe);
        assert_eq!(c.avcc, [0, 0, 0, 3, 0x65, 0x88, 0x84]);
        let config = c.config.expect("avcC");
        assert_eq!(&config[..6], &[1, 0x64, 0x00, 0x28, 0xFF, 0xE1]);
    }

    #[test]
    fn delta_sin_cabecera() {
        let c = convert(&[0, 0, 0, 1, 0x09, 0xF0, 0, 0, 0, 1, 0x41, 0x9A, 0x02], false);
        assert!(!c.keyframe);
        assert!(c.config.is_none());
        assert_eq!(c.avcc, [0, 0, 0, 3, 0x41, 0x9A, 0x02]);
    }

    #[test]
    fn quita_la_prevencion_de_emulacion() {
        assert_eq!(unescape(&[1, 0, 0, 3, 1, 0, 0, 3]), [1, 0, 0, 1, 0, 0]);
    }
}

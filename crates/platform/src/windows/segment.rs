//! Recorte de la persona para quitar el fondo de la cámara: el modelo «Selfie
//! Segmentation» de MediaPipe (versión apaisada) en Windows ML. Cada frame se
//! reduce en la GPU al tamaño del modelo y la máscara sale como `PixelBuffer`.
//!
//! Adaptado del port a Windows de DesiList753
//! (<https://github.com/DesiList753/midulive>, `crates/platform-windows/src/segment.rs`).
//!
//! El modelo es MediaPipe Selfie Segmentation apaisado (Google, Apache-2.0), en
//! la conversión a ONNX de onnx-community
//! (<https://huggingface.co/onnx-community/mediapipe_selfie_segmentation_landscape>,
//! `onnx/model.onnx`, SHA-256 `7a0adcfdb1715d3b0ff0f61486d8a181c33f4a208343a5abfccbc6540e872d24`),
//! sin modificar. Entrada `[1, 3, 144, 256]` RGB en 0..1; salida `[1, 1, 144, 256]`,
//! probabilidad de persona en 0..1. Necesita el opset 14: con un Windows ML más
//! antiguo no carga y la cámara se ve entera.

use std::borrow::Cow;
use std::marker::PhantomData;

use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};

use crate::cv::{BufferPool, ColorMatrix, PixelBuffer, kCVPixelFormatType_32BGRA};
use crate::ml::Model;

const MODEL: &[u8] = include_bytes!("../../../../resources/windows/selfie_segmentation_landscape.onnx");

/// Recortador de personas. Se crea y se usa en un mismo hilo, que dedica a él:
/// inicia WinRT en ese hilo y lo cierra al soltarse.
pub struct PersonSegmenter {
    model: Model,
    width: u32,
    height: u32,
    input: Vec<f32>,
    output: Vec<f32>,
    luma: Vec<u8>,
    /// El último frame reducido (BGRA, del tamaño del modelo), para desenfocarlo.
    small: Vec<u8>,
    masks: BufferPool,
    backgrounds: BufferPool,
    // El último campo: WinRT se cierra cuando ya se ha soltado todo lo demás.
    _apartment: Apartment,
}

impl PersonSegmenter {
    /// Prepara el modelo, en la GPU si se puede. Falla si este Windows no tiene
    /// un Windows ML que lo entienda (hace falta Windows 11 al día).
    pub fn new() -> Result<Self, String> {
        let apartment = Apartment::enter();
        let model = Model::load(&model_bytes(), true)?;
        // [lote, canales RGB, alto, ancho]
        let (height, width) = match model.input_shape() {
            &[_, 3, h, w] if h > 0 && w > 0 => (h as u32, w as u32),
            other => return Err(format!("entrada del modelo inesperada: {other:?}")),
        };
        let pool = || BufferPool::new(width, height, kCVPixelFormatType_32BGRA, ColorMatrix::Bt709);
        let (masks, backgrounds) = (pool().ok_or("no se pudo reservar la máscara")?, pool().ok_or("no se pudo reservar el fondo")?);
        Ok(Self {
            model,
            width,
            height,
            input: Vec::new(),
            output: Vec::new(),
            luma: Vec::new(),
            small: Vec::new(),
            masks,
            backgrounds,
            _apartment: apartment,
        })
    }

    pub fn on_gpu(&self) -> bool {
        self.model.on_gpu()
    }

    /// La máscara de la persona en `frame` (0..=1 por punto, fila a fila, del
    /// tamaño del modelo) y la luma de la imagen en esa misma rejilla. La imagen
    /// se estira al tamaño del modelo: la máscara cubre el frame entero.
    pub fn segment(&mut self, frame: &PixelBuffer) -> Result<(&[f32], &[u8]), String> {
        let (w, h) = (self.width as usize, self.height as usize);
        let bgra = frame.bgra_scaled(w, h).ok_or("no se pudo reducir el frame")?;
        if bgra.len() != w * h * 4 {
            return Err("frame reducido de tamaño inesperado".into());
        }
        let plane = w * h;
        // Planos R, G y B en 0..=1, como se entrenó el modelo.
        self.input.resize(plane * 3, 0.0);
        self.luma.resize(plane, 0);
        for (i, px) in bgra.chunks_exact(4).enumerate() {
            let (b, g, r) = (px[0], px[1], px[2]);
            self.input[i] = f32::from(r) / 255.0;
            self.input[plane + i] = f32::from(g) / 255.0;
            self.input[2 * plane + i] = f32::from(b) / 255.0;
            // Luma BT.709 en 8 bits.
            self.luma[i] = ((u32::from(r) * 54 + u32::from(g) * 183 + u32::from(b) * 19) >> 8) as u8;
        }
        self.small = bgra;
        self.model.run(&[1, 3, h as i64, w as i64], &self.input, &mut self.output)?;
        if self.output.len() != plane {
            return Err(format!("la máscara mide {} valores en vez de {plane}", self.output.len()));
        }
        Ok((&self.output, &self.luma))
    }

    /// Una máscara (0..=255 por punto, del tamaño del modelo) como imagen BGRA
    /// gris: el compositor lee su canal rojo.
    pub fn mask_buffer(&self, mask: &[u8]) -> Option<PixelBuffer> {
        let (w, h) = (self.width as usize, self.height as usize);
        if mask.len() != w * h {
            return None;
        }
        let mut out = self.masks.next_mut()?;
        {
            let mut lock = out.lock()?;
            let plane = lock.plane_mut(0)?;
            for (y, row) in mask.chunks_exact(w).enumerate() {
                let at = y * plane.stride;
                let dst = plane.data.get_mut(at..at + w * 4)?;
                for (px, &v) in dst.chunks_exact_mut(4).zip(row) {
                    px.copy_from_slice(&[v, v, v, 255]);
                }
            }
        }
        Some(out.into_shared())
    }

    /// El último frame de `segment`, muy desenfocado (a la resolución del modelo;
    /// el compositor lo amplía con filtrado, que lo suaviza aún más). Es el fondo
    /// de «difuminar»: la persona recortada va encima.
    pub fn blurred_background(&self) -> Option<PixelBuffer> {
        let (w, h) = (self.width as usize, self.height as usize);
        if self.small.len() != w * h * 4 {
            return None;
        }
        let mut pixels: Vec<f32> = self.small.iter().map(|&v| f32::from(v)).collect();
        // Tres pasadas de caja ≈ gaussiano; radio 3 en 256×144 ≈ 22 px en 1080p.
        for _ in 0..3 {
            box_blur(&mut pixels, w, h, 3);
        }
        let mut out = self.backgrounds.next_mut()?;
        {
            let mut lock = out.lock()?;
            let plane = lock.plane_mut(0)?;
            for (y, row) in pixels.chunks_exact(w * 4).enumerate() {
                let at = y * plane.stride;
                let dst = plane.data.get_mut(at..at + w * 4)?;
                for (d, s) in dst.chunks_exact_mut(4).zip(row.chunks_exact(4)) {
                    d.copy_from_slice(&[s[0].round() as u8, s[1].round() as u8, s[2].round() as u8, 255]);
                }
            }
        }
        Some(out.into_shared())
    }
}

/// Desenfoque de caja separable de radio `r` sobre BGRA en `f32` (los bordes se repiten).
fn box_blur(pixels: &mut [f32], w: usize, h: usize, r: usize) {
    // Filas (h líneas de w puntos) y después columnas (w líneas de h puntos).
    blur_lines(pixels, h, w, 4, w * 4, r);
    blur_lines(pixels, w, h, w * 4, 4, r);
}

/// Desenfoca `count` líneas de `len` puntos: el punto `k` de la línea `i` está
/// en `i * line_stride + k * step`.
fn blur_lines(pixels: &mut [f32], count: usize, len: usize, step: usize, line_stride: usize, r: usize) {
    let n = (2 * r + 1) as f32;
    let (r, last) = (r as isize, len as isize - 1);
    let mut line = vec![0f32; len * 3];
    for i in 0..count {
        let base = i * line_stride;
        for c in 0..3 {
            let get = |k: isize| pixels[base + k.clamp(0, last) as usize * step + c];
            let mut acc: f32 = (-r..=r).map(get).sum();
            for k in 0..len as isize {
                line[k as usize * 3 + c] = acc / n;
                acc += get(k + r + 1) - get(k - r);
            }
        }
        for k in 0..len {
            for c in 0..3 {
                pixels[base + k * step + c] = line[k * 3 + c];
            }
        }
    }
}

/// El ONNX publicado declara la versión 10 del formato, que el Windows ML de
/// Windows 11 aún no acepta (llega a la 9). Lo único que añade la 10 son tipos
/// de 4 bits que este modelo no usa, así que se declara la 9.
fn model_bytes() -> Cow<'static, [u8]> {
    // El primer campo del archivo es `ir_version` (campo 1, varint).
    match MODEL {
        [0x08, 10, ..] => {
            let mut bytes = MODEL.to_vec();
            bytes[1] = 9;
            Cow::Owned(bytes)
        }
        _ => Cow::Borrowed(MODEL),
    }
}

/// WinRT iniciado en el hilo actual mientras exista. No se puede pasar a otro hilo.
struct Apartment {
    initialized: bool,
    _thread: PhantomData<*const ()>,
}

impl Apartment {
    fn enter() -> Self {
        // SAFETY: se empareja con `RoUninitialize` en `drop`, en este mismo hilo
        // (el tipo no es `Send`). Si ya estaba iniciado de otro modo, no se toca.
        let initialized = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok();
        Self { initialized, _thread: PhantomData }
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: empareja el `RoInitialize` de `enter`; los objetos de WinRT
            // de este hilo ya se han soltado (es el último campo de su dueño).
            unsafe { RoUninitialize() };
        }
    }
}

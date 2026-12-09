//! Gemelo de `cv` en Windows: buffers de píxeles en memoria de la CPU o en
//! texturas de Direct3D 11, con la misma API segura que la versión de CoreVideo.
//!
//! Como un `CVPixelBuffer` respaldado por `IOSurface`, un buffer se puede leer
//! desde la CPU y usar en la GPU sin que el código compartido sepa dónde vive:
//! - los de CPU (los que se escriben con `PixelBufferMut`) se suben a una textura
//!   la primera vez que la GPU los necesita;
//! - los de GPU (captura, salida del compositor) se copian a la CPU sólo si
//!   alguien los lee, y una sola vez.
//!
//! `PixelBufferMut` es la única referencia a un buffer recién sacado del pool y
//! el único que se escribe; al publicarlo con `into_shared` pasa a ser inmutable.

// Los nombres de los formatos son los de CoreVideo.
#![allow(non_upper_case_globals)]

use std::sync::{Arc, Mutex, OnceLock};

use crate::d3d::{Gpu, Texture};

// Formatos en FourCC de CoreVideo en todas las plataformas: mismos valores.
pub const kCVPixelFormatType_32BGRA: u32 = 0x4247_5241;
pub const kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange: u32 = 0x3432_3076;
pub const kCVPixelFormatType_420YpCbCr8BiPlanarFullRange: u32 = 0x3432_3066;

/// Filas alineadas como las de CoreVideo: el código que lee usa `stride`, no
/// el ancho por bytes de píxel.
const ROW_ALIGN: usize = 64;

/// Buffers que conserva un pool para reutilizar.
const POOL_MAX: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
}

/// Memoria de un plano: `data` tiene `stride * height` bytes.
pub(crate) struct PlaneData {
    pub(crate) data: Vec<u8>,
    pub(crate) stride: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
}

struct Buffer {
    width: usize,
    height: usize,
    format: u32,
    matrix: ColorMatrix,
    /// Píxeles en la CPU: desde el principio en los buffers de CPU; copiados
    /// de la GPU la primera vez que se leen en los demás.
    cpu: OnceLock<Option<Vec<PlaneData>>>,
    /// Textura en la GPU: desde el principio en los de GPU; subida la primera vez
    /// que se necesita en los de CPU.
    gpu: OnceLock<Option<Texture>>,
}

impl Buffer {
    fn planes(&self) -> Option<&[PlaneData]> {
        self.cpu
            .get_or_init(|| {
                let texture = self.gpu.get()?.as_ref()?;
                Gpu::shared()?.read_back(texture)
            })
            .as_deref()
    }

    fn plane(&self, index: usize) -> Option<Plane<'_>> {
        let p = self.planes()?.get(index)?;
        Some(Plane { data: &p.data, stride: p.stride, width: p.width, height: p.height })
    }

    fn texture(&self) -> Option<&Texture> {
        self.gpu
            .get_or_init(|| {
                let planes = self.cpu.get()?.as_ref()?;
                Gpu::shared()?.upload(self.format == kCVPixelFormatType_32BGRA, self.width as u32, self.height as u32, planes)
            })
            .as_ref()
    }
}

/// Geometría de los planos de `format`: (ancho en píxeles, alto, bytes por píxel).
fn layout(format: u32, width: usize, height: usize) -> Option<Vec<(usize, usize, usize)>> {
    match format {
        kCVPixelFormatType_32BGRA => Some(vec![(width, height, 4)]),
        // NV12: luma a tamaño completo y croma CbCr intercalado a la mitad.
        kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange | kCVPixelFormatType_420YpCbCr8BiPlanarFullRange => {
            Some(vec![(width, height, 1), (width.div_ceil(2), height.div_ceil(2), 2)])
        }
        _ => None,
    }
}

/// Buffer de píxeles con conteo de referencias, compartible entre hilos.
#[derive(Clone)]
pub struct PixelBuffer(Arc<Buffer>);

impl std::fmt::Debug for PixelBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PixelBuffer")
            .field("width", &self.0.width)
            .field("height", &self.0.height)
            .field("format", &self.0.format)
            .finish()
    }
}

/// Igualdad por identidad, como dos referencias al mismo `CVPixelBuffer`.
impl PartialEq for PixelBuffer {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PixelBuffer {}

impl PixelBuffer {
    /// Buffer BGRA o NV12 que ya vive en una textura (captura de pantalla).
    pub fn from_texture(texture: Texture, matrix: ColorMatrix) -> PixelBuffer {
        let format = if texture.is_nv12() { kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange } else { kCVPixelFormatType_32BGRA };
        let gpu = OnceLock::new();
        let (width, height) = (texture.width() as usize, texture.height() as usize);
        let _ = gpu.set(Some(texture));
        PixelBuffer(Arc::new(Buffer { width, height, format, matrix, cpu: OnceLock::new(), gpu }))
    }

    pub fn width(&self) -> usize {
        self.0.width
    }

    pub fn height(&self) -> usize {
        self.0.height
    }

    pub fn pixel_format(&self) -> u32 {
        self.0.format
    }

    pub fn is_planar(&self) -> bool {
        self.0.format != kCVPixelFormatType_32BGRA
    }

    /// ¿Declara matriz BT.601? (Por defecto se asume BT.709.)
    pub fn is_bt601(&self) -> bool {
        self.0.matrix == ColorMatrix::Bt601
    }

    /// Los buffers se etiquetan siempre con primarios BT.709.
    pub fn is_p3(&self) -> bool {
        false
    }

    /// Acceso de lectura. Un buffer de GPU se copia a la CPU la primera vez
    /// (bloquea hasta que la GPU termina); `None` si no se puede.
    pub fn lock_read(&self) -> Option<ReadLock<'_>> {
        self.0.planes()?;
        Some(ReadLock { buf: &self.0 })
    }

    /// La textura del buffer en la GPU (se sube la primera vez si vive en la CPU).
    pub fn texture(&self) -> Option<Texture> {
        self.0.texture().cloned()
    }

    /// ¿Vive ya en la GPU? (Sin subirlo.)
    pub fn on_gpu(&self) -> bool {
        self.0.gpu.get().is_some_and(Option::is_some)
    }

    /// Los píxeles en BGRA, filas seguidas sin relleno (ancho × 4 bytes por fila).
    /// Un BGRA de CPU se copia tal cual; lo demás se convierte en la GPU.
    pub fn bgra_bytes(&self) -> Option<Vec<u8>> {
        let (w, h) = (self.0.width, self.0.height);
        if self.0.format == kCVPixelFormatType_32BGRA && !self.on_gpu() {
            let lock = self.lock_read()?;
            let plane = lock.plane(0)?;
            let mut out = Vec::with_capacity(w * h * 4);
            for y in 0..h {
                out.extend_from_slice(plane.row(y, w * 4));
            }
            return (out.len() == w * h * 4).then_some(out);
        }
        self.bgra_scaled(w, h)
    }

    /// La imagen escalada a `width` × `height` en BGRA (filas sin relleno),
    /// convertida y reducida en la GPU.
    pub fn bgra_scaled(&self, width: usize, height: usize) -> Option<Vec<u8>> {
        let texture = self.texture()?;
        let video_range = self.0.format == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        Gpu::shared()?.read_bgra(&texture, width as u32, height as u32, self.0.matrix == ColorMatrix::Bt709, video_range)
    }
}

/// Plano de un buffer bloqueado: `data` cubre `stride * height` bytes.
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

impl Plane<'_> {
    /// Los primeros `len` bytes de la fila `y` (menos si no caben).
    pub fn row(&self, y: usize, len: usize) -> &[u8] {
        let start = y.saturating_mul(self.stride).min(self.data.len());
        let end = start.saturating_add(len.min(self.stride)).min(self.data.len());
        &self.data[start..end]
    }
}

/// Plano de un buffer bloqueado para escribir: `data` cubre `stride * height` bytes.
pub struct PlaneMut<'a> {
    pub data: &'a mut [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

/// Memoria de un buffer bloqueada para lectura.
pub struct ReadLock<'a> {
    buf: &'a Buffer,
}

impl ReadLock<'_> {
    /// El plano `index` (0 en buffers no planares).
    pub fn plane(&self, index: usize) -> Option<Plane<'_>> {
        self.buf.plane(index)
    }
}

/// Buffer recién creado del que no existe ninguna otra referencia: el único
/// que se puede escribir desde la CPU.
pub struct PixelBufferMut(Buffer);

impl std::fmt::Debug for PixelBufferMut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PixelBufferMut")
            .field("width", &self.0.width)
            .field("height", &self.0.height)
            .field("format", &self.0.format)
            .finish()
    }
}

impl PixelBufferMut {
    pub fn width(&self) -> usize {
        self.0.width
    }

    pub fn height(&self) -> usize {
        self.0.height
    }

    /// Acceso de escritura; `&mut self` ya garantiza que es exclusivo.
    pub fn lock(&mut self) -> Option<WriteLock<'_>> {
        let planes = self.0.cpu.get_mut()?.as_mut()?;
        Some(WriteLock { planes })
    }

    /// El buffer, ya escrito, para publicarlo.
    pub fn into_shared(self) -> PixelBuffer {
        PixelBuffer(Arc::new(self.0))
    }
}

/// Memoria de un `PixelBufferMut` bloqueada para escritura.
pub struct WriteLock<'a> {
    planes: &'a mut Vec<PlaneData>,
}

impl WriteLock<'_> {
    /// El plano `index` (0 en buffers no planares).
    pub fn plane_mut(&mut self, index: usize) -> Option<PlaneMut<'_>> {
        let p = self.planes.get_mut(index)?;
        Some(PlaneMut { data: &mut p.data, stride: p.stride, width: p.width, height: p.height })
    }
}

/// Pool de buffers. `next` da buffers en la GPU (si hay) que se reciclan cuando
/// nadie más los usa; `next_mut` da buffers de CPU nuevos para escribirlos.
pub struct BufferPool {
    pub width: u32,
    pub height: u32,
    format: u32,
    matrix: ColorMatrix,
    recycled: Mutex<Vec<Arc<Buffer>>>,
}

impl BufferPool {
    pub fn new(width: u32, height: u32, pixel_format: u32, matrix: ColorMatrix) -> Option<Self> {
        if !(1..=16384).contains(&width) || !(1..=16384).contains(&height) {
            return None;
        }
        layout(pixel_format, width as usize, height as usize)?;
        Some(Self { width, height, format: pixel_format, matrix, recycled: Mutex::new(Vec::new()) })
    }

    /// Suelta los buffers que nadie usa.
    pub fn release_unused(&self) {
        if let Ok(mut list) = self.recycled.lock() {
            list.retain(|b| Arc::strong_count(b) > 1);
        }
    }

    /// Un buffer para leerlo o dibujar en él en la GPU. Reutiliza uno que ya no
    /// use nadie; sin GPU, uno nuevo de CPU.
    pub fn next(&self) -> Option<PixelBuffer> {
        let Some(gpu) = Gpu::shared() else {
            return self.create().map(|buf| PixelBuffer(Arc::new(buf)));
        };
        let mut list = self.recycled.lock().ok()?;
        // Uno que sólo retiene el pool: nadie lo está leyendo ni escribiendo.
        for slot in list.iter_mut() {
            if let Some(buffer) = Arc::get_mut(slot) {
                // La copia de CPU que hubiera es del contenido anterior.
                buffer.cpu = OnceLock::new();
                return Some(PixelBuffer(slot.clone()));
            }
        }
        let texture = if self.format == kCVPixelFormatType_32BGRA {
            gpu.bgra_texture(self.width, self.height)?
        } else {
            gpu.nv12_texture(self.width, self.height)?
        };
        let gpu_cell = OnceLock::new();
        let _ = gpu_cell.set(Some(texture));
        let buffer = Arc::new(Buffer {
            width: self.width as usize,
            height: self.height as usize,
            format: self.format,
            matrix: self.matrix,
            cpu: OnceLock::new(),
            gpu: gpu_cell,
        });
        if list.len() >= POOL_MAX {
            list.retain(|b| Arc::strong_count(b) > 1);
        }
        if list.len() < POOL_MAX {
            list.push(buffer.clone());
        }
        Some(PixelBuffer(buffer))
    }

    /// Un buffer nuevo de CPU, único, para escribirlo antes de publicarlo.
    pub fn next_mut(&self) -> Option<PixelBufferMut> {
        self.create().map(PixelBufferMut)
    }

    fn create(&self) -> Option<Buffer> {
        let (width, height) = (self.width as usize, self.height as usize);
        let planes = layout(self.format, width, height)?
            .into_iter()
            .map(|(w, h, bytes)| {
                let stride = w.checked_mul(bytes)?.checked_next_multiple_of(ROW_ALIGN)?;
                let data = vec![0u8; stride.checked_mul(h)?];
                Some(PlaneData { data, stride, width: w, height: h })
            })
            .collect::<Option<Vec<_>>>()?;
        let cpu = OnceLock::new();
        let _ = cpu.set(Some(planes));
        Some(Buffer { width, height, format: self.format, matrix: self.matrix, cpu, gpu: OnceLock::new() })
    }
}

//! Gemelo de `cv` fuera de macOS: buffers de píxeles en memoria de la CPU.
//!
//! Misma API segura que la versión de CoreVideo (salvo lo que recibe tipos de
//! Apple) y el mismo modelo de unicidad: `PixelBufferMut` es la única
//! referencia a un buffer recién sacado del pool y el único que se escribe; al
//! publicarlo con `into_shared` pasa a ser inmutable y barato de clonar.
//! Sin GPU de por medio: la versión respaldada por texturas llega después.

// Los nombres de los formatos son los de CoreVideo.
#![allow(non_upper_case_globals)]

use std::sync::Arc;

// Formatos en FourCC de CoreVideo en todas las plataformas: mismos valores.
pub const kCVPixelFormatType_32BGRA: u32 = 0x4247_5241;
pub const kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange: u32 = 0x3432_3076;
pub const kCVPixelFormatType_420YpCbCr8BiPlanarFullRange: u32 = 0x3432_3066;
pub const kCVPixelFormatType_OneComponent8: u32 = 0x4C30_3038;

/// Filas alineadas como las de CoreVideo: el código que lee usa `stride`, no
/// el ancho por bytes de píxel.
const ROW_ALIGN: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
}

/// Memoria de un plano: `data` tiene `stride * height` bytes.
struct PlaneData {
    data: Vec<u8>,
    stride: usize,
    width: usize,
    height: usize,
}

struct Buffer {
    width: usize,
    height: usize,
    format: u32,
    matrix: ColorMatrix,
    planes: Vec<PlaneData>,
}

impl Buffer {
    fn plane(&self, index: usize) -> Option<Plane<'_>> {
        let p = self.planes.get(index)?;
        Some(Plane { data: &p.data, stride: p.stride, width: p.width, height: p.height })
    }
}

/// Geometría de los planos de `format`: (ancho en píxeles, alto, bytes por píxel).
fn layout(format: u32, width: usize, height: usize) -> Option<Vec<(usize, usize, usize)>> {
    match format {
        kCVPixelFormatType_32BGRA => Some(vec![(width, height, 4)]),
        kCVPixelFormatType_OneComponent8 => Some(vec![(width, height, 1)]),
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
        self.0.planes.len() > 1
    }

    /// ¿Declara matriz BT.601? (Por defecto se asume BT.709.)
    pub fn is_bt601(&self) -> bool {
        self.0.matrix == ColorMatrix::Bt601
    }

    /// Los buffers del pool se etiquetan siempre con primarios BT.709.
    pub fn is_p3(&self) -> bool {
        false
    }

    /// Acceso de lectura: un buffer publicado ya no cambia, así que no hay
    /// nada que bloquear y nunca falla.
    pub fn lock_read(&self) -> Option<ReadLock<'_>> {
        Some(ReadLock { buf: &self.0 })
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
        Some(WriteLock { buf: &mut self.0 })
    }

    /// El buffer, ya escrito, para publicarlo.
    pub fn into_shared(self) -> PixelBuffer {
        PixelBuffer(Arc::new(self.0))
    }
}

/// Memoria de un `PixelBufferMut` bloqueada para escritura.
pub struct WriteLock<'a> {
    buf: &'a mut Buffer,
}

impl WriteLock<'_> {
    /// El plano `index` (0 en buffers no planares).
    pub fn plane_mut(&mut self, index: usize) -> Option<PlaneMut<'_>> {
        let p = self.buf.planes.get_mut(index)?;
        Some(PlaneMut { data: &mut p.data, stride: p.stride, width: p.width, height: p.height })
    }
}

/// Pool de buffers en memoria de la CPU. Cada buffer se reserva nuevo (a
/// ceros): sin reciclaje todavía, sencillo y correcto.
pub struct BufferPool {
    pub width: u32,
    pub height: u32,
    format: u32,
    matrix: ColorMatrix,
}

impl BufferPool {
    pub fn new(width: u32, height: u32, pixel_format: u32, matrix: ColorMatrix) -> Option<Self> {
        if !(1..=16384).contains(&width) || !(1..=16384).contains(&height) {
            return None;
        }
        layout(pixel_format, width as usize, height as usize)?;
        Some(Self { width, height, format: pixel_format, matrix })
    }

    /// No retiene buffers sobrantes: nada que soltar.
    pub fn release_unused(&self) {}

    /// Un buffer para leerlo; ver `next_mut` para escribirlo desde la CPU.
    pub fn next(&self) -> Option<PixelBuffer> {
        self.create().map(|buf| PixelBuffer(Arc::new(buf)))
    }

    /// Un buffer nuevo, único, para escribirlo desde la CPU antes de publicarlo.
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
        Some(Buffer { width, height, format: self.format, matrix: self.matrix, planes })
    }
}

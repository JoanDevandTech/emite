//! Imágenes con WIC (Windows Imaging Component): PNG, JPEG, GIF, WebP, BMP…
//! descodificadas a BGRA premultiplicado, como las de CoreImage en macOS.
//!
//! WIC es COM: la primera vez se pide un apartamento MTA para todo el proceso
//! (`CoIncrementMTAUsage`), así cualquier hilo puede usarlo sin inicializar COM
//! ni cambiar el apartamento de nadie (la interfaz vive en uno STA).

use std::cell::OnceCell;

use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoIncrementMTAUsage};
use windows::core::HSTRING;

/// Imagen BGRA premultiplicada en memoria normal: filas seguidas de `width * 4` bytes.
pub struct Bgra {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

/// La fábrica de WIC de este hilo, creada la primera vez.
pub(crate) fn factory() -> Option<IWICImagingFactory> {
    static MTA: std::sync::Once = std::sync::Once::new();
    // SAFETY: sin argumentos; la galleta no se devuelve nunca (el MTA vive todo el proceso).
    MTA.call_once(|| unsafe {
        if let Err(e) = CoIncrementMTAUsage() {
            log::warn!("No se pudo preparar COM para WIC: {e}");
        }
    });
    thread_local! {
        static FACTORY: OnceCell<Option<IWICImagingFactory>> = const { OnceCell::new() };
    }
    FACTORY.with(|cell| {
        cell.get_or_init(|| {
            // SAFETY: CLSID y contexto válidos; COM ya está disponible (MTA del proceso o
            // el apartamento propio del hilo).
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| log::warn!("No se pudo crear la fábrica de WIC: {e}"))
                .ok()
        })
        .clone()
    })
}

/// Imagen descodificada (el primer fotograma si tiene varios), en BGRA
/// premultiplicado. Como en CoreImage, no se aplica la orientación EXIF.
#[derive(Clone)]
pub struct Image {
    source: IWICBitmapSource,
    width: u32,
    height: u32,
}

impl Image {
    /// Abre el archivo `path`. Los píxeles se leen al copiarlos.
    pub fn open(path: &str) -> Option<Image> {
        if path.is_empty() {
            return None;
        }
        let factory = factory()?;
        // SAFETY: ruta en una HSTRING que vive durante la llamada; el descodificador
        // guarda su propio acceso al archivo.
        let decoder = unsafe {
            factory.CreateDecoderFromFilename(&HSTRING::from(path), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
        }
        .ok()?;
        Self::first_frame(&factory, &decoder)
    }

    /// Descodifica los bytes de un archivo (PNG, JPEG, GIF, WebP…), entera: la
    /// imagen no depende de `bytes` después.
    pub fn decode(bytes: &[u8]) -> Option<Image> {
        if bytes.is_empty() || u32::try_from(bytes.len()).is_err() {
            return None;
        }
        let factory = factory()?;
        // SAFETY: el flujo lee de `bytes`, que vive hasta el final de este bloque; antes
        // de salir la imagen se copia entera a un mapa de bits propio (`CacheOnLoad`), y
        // flujo y descodificador se sueltan aquí.
        unsafe {
            let stream = factory.CreateStream().ok()?;
            stream.InitializeFromMemory(bytes).ok()?;
            let decoder = factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnLoad).ok()?;
            let image = Self::first_frame(&factory, &decoder)?;
            let bitmap = factory.CreateBitmapFromSource(&image.source, WICBitmapCacheOnLoad).ok()?;
            Some(Image { source: bitmap.into(), ..image })
        }
    }

    fn first_frame(factory: &IWICImagingFactory, decoder: &IWICBitmapDecoder) -> Option<Image> {
        // SAFETY: objetos COM válidos; los punteros de salida apuntan a variables locales.
        unsafe {
            let frame = decoder.GetFrame(0).ok()?;
            let converter = factory.CreateFormatConverter().ok()?;
            converter
                .Initialize(
                    &frame,
                    &GUID_WICPixelFormat32bppPBGRA,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
                .ok()?;
            let (mut width, mut height) = (0, 0);
            converter.GetSize(&mut width, &mut height).ok()?;
            (width > 0 && height > 0).then(|| Image { source: converter.into(), width, height })
        }
    }

    pub fn width(&self) -> usize {
        self.width as usize
    }

    pub fn height(&self) -> usize {
        self.height as usize
    }

    /// La imagen a `width` × `height` píxeles (cúbica de alta calidad).
    pub fn scaled(&self, width: usize, height: usize) -> Option<Image> {
        let (w, h) = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
        if (w, h) == (self.width, self.height) {
            return Some(self.clone());
        }
        if w == 0 || h == 0 {
            return None;
        }
        let factory = factory()?;
        // SAFETY: origen válido y tamaño distinto de cero.
        unsafe {
            let scaler = factory.CreateBitmapScaler().ok()?;
            scaler.Initialize(&self.source, w, h, WICBitmapInterpolationModeHighQualityCubic).ok()?;
            Some(Image { source: scaler.into(), width: w, height: h })
        }
    }

    /// Copia los píxeles a `data`, con filas de `stride` bytes.
    pub fn copy_to(&self, data: &mut [u8], stride: usize) -> Option<()> {
        let row = self.width() * 4;
        let needed = stride.checked_mul(self.height().saturating_sub(1))?.checked_add(row)?;
        if stride < row || data.len() < needed {
            return None;
        }
        let stride = u32::try_from(stride).ok()?;
        // SAFETY: sin rectángulo (la imagen entera); `data` tiene sitio para todas las
        // filas con ese `stride`, comprobado arriba (WIC lo vuelve a comprobar).
        unsafe { self.source.CopyPixels(std::ptr::null(), stride, data) }.ok()
    }

    /// Los píxeles en memoria normal.
    pub fn pixels(&self) -> Option<Bgra> {
        let (width, height) = (self.width(), self.height());
        let mut data = vec![0; width.checked_mul(height)?.checked_mul(4)?];
        self.copy_to(&mut data, width * 4)?;
        Some(Bgra { width, height, data })
    }
}

/// Tamaño en píxeles de la imagen del archivo `path`, sin descodificarla.
pub fn image_size(path: &str) -> Option<(u32, u32)> {
    let image = Image::open(path)?;
    Some((image.width, image.height))
}

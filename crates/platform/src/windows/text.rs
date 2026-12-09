//! Texto con DirectWrite (fuentes, medida) y Direct2D (rasterizado sobre un mapa
//! de bits de WIC), en BGRA premultiplicado como el de CoreGraphics en macOS.
//!
//! Para que las cajas se parezcan a las de macOS, cada línea mide lo que mediría
//! con la fuente del sistema de Apple (SF Pro: ascendente 1950 y descendente 494
//! de 2048 unidades), sea cual sea la fuente: Segoe UI y SF tienen casi la misma
//! altura de mayúsculas, así que el texto queda en el mismo sitio. Lo que sobresale
//! de esa caja (acentos, emojis) se dibuja igual si hay sitio alrededor.
//!
//! Como AppKit sin suavizado de fuentes: antialias en escala de grises sin
//! corrección de gamma ni contraste (la cobertura es el alfa), y emojis en color.

use std::cell::OnceCell;

use windows::Win32::Graphics::Direct2D::Common::{D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad};
use windows::core::{BOOL, HSTRING, Interface, w};

use crate::wic::Bgra;

/// Ascendente y descendente de la caja de una línea, en proporción al tamaño.
const ASCENT: f32 = 1950.0 / 2048.0;
const DESCENT: f32 = 494.0 / 2048.0;

/// Lo que se crea una vez por hilo.
struct Shared {
    factory: IDWriteFactory,
    /// Familias tipográficas (con ejes de fuentes variables), si el sistema las tiene.
    typographic: Option<(IDWriteFactory6, IDWriteFontCollection2)>,
    legacy: IDWriteFontCollection,
    params: Option<IDWriteRenderingParams>,
    d2d: OnceCell<Option<ID2D1Factory>>,
}

fn shared<T>(work: impl FnOnce(&Shared) -> Option<T>) -> Option<T> {
    thread_local! {
        static SHARED: OnceCell<Option<Shared>> = const { OnceCell::new() };
    }
    SHARED.with(|cell| work(cell.get_or_init(create_shared).as_ref()?))
}

fn create_shared() -> Option<Shared> {
    // SAFETY: llamadas FFI con argumentos válidos; los resultados son punteros COM con
    // conteo de referencias que gestiona windows-rs.
    unsafe {
        let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
            .map_err(|e| log::warn!("No se pudo crear la fábrica de DirectWrite: {e}"))
            .ok()?;
        let typographic = factory.cast::<IDWriteFactory6>().ok().and_then(|f6| {
            let collection = f6.GetSystemFontCollection(false, DWRITE_FONT_FAMILY_MODEL_TYPOGRAPHIC).ok()?;
            Some((f6, collection))
        });
        let mut legacy = None;
        factory.GetSystemFontCollection(&mut legacy, false).ok()?;
        // Cobertura tal cual: gamma 1, sin realce de contraste ni ClearType.
        let params = match factory.cast::<IDWriteFactory1>() {
            Ok(f1) => f1
                .CreateCustomRenderingParams(1.0, 0.0, 0.0, 0.0, DWRITE_PIXEL_GEOMETRY_FLAT, DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC)
                .map(|p| p.into())
                .ok(),
            Err(_) => factory
                .CreateCustomRenderingParams(1.0, 0.0, 0.0, DWRITE_PIXEL_GEOMETRY_FLAT, DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC)
                .ok(),
        };
        Some(Shared { factory, typographic, legacy: legacy?, params, d2d: OnceCell::new() })
    }
}

fn exists(collection: &IDWriteFontCollection, family: &str) -> bool {
    let (mut index, mut found) = (0, BOOL(0));
    // SAFETY: nombre en una HSTRING que vive durante la llamada; salidas locales.
    unsafe { collection.FindFamilyName(&HSTRING::from(family), &mut index, &mut found) }.is_ok() && found.as_bool()
}

/// Familias tipográficas instaladas (para pruebas y diagnóstico).
pub fn families() -> Vec<String> {
    shared(|shared| {
        let collection: IDWriteFontCollection = match &shared.typographic {
            Some((_, collection)) => collection.clone().into(),
            None => shared.legacy.clone(),
        };
        let mut names = Vec::new();
        // SAFETY: índices dentro del número de familias; búfer local para el nombre.
        unsafe {
            for i in 0..collection.GetFontFamilyCount() {
                let Ok(names_of) = collection.GetFontFamily(i).and_then(|f| f.GetFamilyNames()) else { continue };
                let len = names_of.GetStringLength(0).unwrap_or(0) as usize;
                let mut buf = vec![0u16; len + 1];
                if names_of.GetString(0, &mut buf).is_ok() {
                    names.push(String::from_utf16_lossy(&buf[..len]));
                }
            }
        }
        Some(names)
    })
    .unwrap_or_default()
}

/// Fuente con su tamaño (en píxeles) y grosor.
pub struct Font {
    format: IDWriteTextFormat,
    typography: Option<IDWriteTypography>,
}

impl Font {
    /// La primera familia de `families` que esté instalada (si no, Segoe UI), a
    /// `size` píxeles y con grosor `weight` (100 a 900; las variables, exacto).
    /// Con `tabular`, todas las cifras ocupan lo mismo (y son de caja alta).
    pub fn new(families: &[&str], size: f32, weight: u16, tabular: bool) -> Option<Font> {
        if !(size.is_finite() && size > 0.0) {
            return None;
        }
        let weight = weight.clamp(1, 999);
        shared(|shared| {
            // SAFETY: cadenas en HSTRING que viven durante cada llamada; objetos COM válidos.
            unsafe {
                let format: IDWriteTextFormat = match &shared.typographic {
                    Some((factory, collection)) => {
                        let as_legacy: IDWriteFontCollection = collection.clone().into();
                        let family = families.iter().copied().find(|f| exists(&as_legacy, f)).unwrap_or("Segoe UI");
                        let axes = [DWRITE_FONT_AXIS_VALUE { axisTag: DWRITE_FONT_AXIS_TAG_WEIGHT, value: weight as f32 }];
                        let format = factory.CreateTextFormat(&HSTRING::from(family), collection, &axes, size, w!("es-es")).ok()?;
                        // El tamaño óptico de las fuentes variables (Segoe UI Variable, Sitka) va con el tamaño.
                        let _ = format.SetAutomaticFontAxes(DWRITE_AUTOMATIC_FONT_AXES_OPTICAL_SIZE);
                        format.into()
                    }
                    None => {
                        let family = families.iter().copied().find(|f| exists(&shared.legacy, f)).unwrap_or("Segoe UI");
                        shared
                            .factory
                            .CreateTextFormat(
                                &HSTRING::from(family),
                                &shared.legacy,
                                DWRITE_FONT_WEIGHT(weight as i32),
                                DWRITE_FONT_STYLE_NORMAL,
                                DWRITE_FONT_STRETCH_NORMAL,
                                size,
                                w!("es-es"),
                            )
                            .ok()?
                    }
                };
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP).ok()?;
                let ascent = (size * ASCENT).ceil();
                format.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, ascent + (size * DESCENT).ceil(), ascent).ok()?;
                let typography = if tabular {
                    let typography = shared.factory.CreateTypography().ok()?;
                    // Y de caja alta: Sitka, por ejemplo, las trae de estilo antiguo.
                    for tag in [DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES, DWRITE_FONT_FEATURE_TAG_LINING_FIGURES] {
                        typography.AddFontFeature(DWRITE_FONT_FEATURE { nameTag: tag, parameter: 1 }).ok()?;
                    }
                    Some(typography)
                } else {
                    None
                };
                Some(Font { format, typography })
            }
        })
    }
}

/// Texto maquetado con una fuente, en una o varias líneas (una por salto de línea).
pub struct TextLayout {
    layout: IDWriteTextLayout,
    /// Ancho de la línea más larga (con sus espacios del final).
    pub width: f64,
    /// Alto de todas las líneas.
    pub height: f64,
}

impl TextLayout {
    pub fn new(text: &str, font: &Font) -> Option<TextLayout> {
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let len = u32::try_from(utf16.len()).ok()?;
        shared(|shared| {
            // SAFETY: texto y formato válidos durante la llamada (DirectWrite copia el
            // texto); la salida de las medidas es una variable local.
            unsafe {
                let layout = shared.factory.CreateTextLayout(&utf16, &font.format, 1.0e6, 1.0e6).ok()?;
                if let Some(typography) = &font.typography {
                    layout.SetTypography(typography, DWRITE_TEXT_RANGE { startPosition: 0, length: len }).ok()?;
                }
                let mut metrics = DWRITE_TEXT_METRICS::default();
                layout.GetMetrics(&mut metrics).ok()?;
                Some(TextLayout {
                    layout,
                    width: metrics.widthIncludingTrailingWhitespace as f64,
                    height: metrics.height as f64,
                })
            }
        })
    }

    /// Dibuja el texto en el color sRGB `rgb` (0xRRGGBB) sobre una imagen
    /// transparente de `width` × `height` píxeles, con la esquina superior
    /// izquierda de su caja en (`x`, `y`). Lo que no cabe se recorta.
    pub fn render(&self, rgb: u32, width: usize, height: usize, x: f32, y: f32) -> Option<Bgra> {
        if width == 0 || height == 0 || width > 16384 || height > 16384 || !(x.is_finite() && y.is_finite()) {
            return None;
        }
        let wic = crate::wic::factory()?;
        let channel = |shift: u32| ((rgb >> shift) & 0xFF) as f32 / 255.0;
        shared(|shared| {
            let d2d = shared
                .d2d
                .get_or_init(|| {
                    // SAFETY: fábrica de un solo hilo, que sólo usa este (vive en su `thread_local`).
                    unsafe { D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                        .map_err(|e| log::warn!("No se pudo crear la fábrica de Direct2D: {e}"))
                        .ok()
                })
                .as_ref()?;
            // SAFETY: mapa de bits y destino creados aquí con el formato que Direct2D
            // admite para WIC (BGRA premultiplicado); el destino se suelta antes de leer
            // los píxeles, en un búfer local del tamaño exacto (`width * 4` por fila).
            unsafe {
                let bitmap = wic.CreateBitmap(width as u32, height as u32, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad).ok()?;
                let properties = D2D1_RENDER_TARGET_PROPERTIES {
                    r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                    pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                    // Un DIP por píxel.
                    dpiX: 96.0,
                    dpiY: 96.0,
                    usage: D2D1_RENDER_TARGET_USAGE_NONE,
                    minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
                };
                let target = d2d.CreateWicBitmapRenderTarget(&bitmap, &properties).ok()?;
                target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                if let Some(params) = &shared.params {
                    target.SetTextRenderingParams(params);
                }
                let color = D2D1_COLOR_F { r: channel(16), g: channel(8), b: channel(0), a: 1.0 };
                let brush = target.CreateSolidColorBrush(&color, None).ok()?;
                target.BeginDraw();
                target.Clear(Some(&D2D1_COLOR_F::default()));
                let origin = windows_numerics::Vector2 { X: x, Y: y };
                target.DrawTextLayout(origin, &self.layout, &brush, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT);
                target.EndDraw(None, None).ok()?;
                drop((brush, target));
                let mut data = vec![0; width * height * 4];
                bitmap.CopyPixels(std::ptr::null(), (width * 4) as u32, &mut data).ok()?;
                Some(Bgra { width, height, data })
            }
        })
    }
}

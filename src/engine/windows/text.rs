//! Textos, tarjetas e imágenes de archivo en Windows, con la misma maquetación
//! que en macOS (mismas medidas, márgenes y colocación; ver «Textos con
//! CoreGraphics» y «Mensaje del chat» en `compositor.rs`).
//!
//! DirectWrite mide y Direct2D rasteriza cada texto (`platform::text`); WIC lee
//! las imágenes (`platform::wic`). Fondos, imágenes, textos y sombras se juntan
//! aquí, en la CPU: en luz lineal al rasterizar una tarjeta (como CoreImage en
//! macOS) y en sRGB en los mensajes de la columna del chat (como su contexto de
//! CoreGraphics). Las coordenadas van con el origen arriba a la izquierda.

use super::super::{
    BufferPool, CHAT_BACKGROUND, CHAT_RADIUS, ChatHighlight, ChatMessage, ChatOverlayStyle, ColorMatrix,
    CountdownStyle, EMOTE, LEAD, PixelBuffer, TwitchAlert, chat_initial, emote_size, kCVPixelFormatType_32BGRA,
    wrap_lines,
};
use crate::config::{
    ChatBackground, ChatFeed, CountdownFont, CountdownWeight, Platform, TwitchAlertEvent, TwitchAlertStyle,
};
use platform::text::{Font, TextLayout};
use platform::wic::{Bgra, Image};
use std::cell::RefCell;
use std::sync::mpsc::SyncSender;

// ---------- Fuentes ----------

const REGULAR: u16 = 400;
const MEDIUM: u16 = 500;
const SEMIBOLD: u16 = 600;
const BOLD: u16 = 700;
const BLACK: u16 = 900;

/// La fuente de Windows más parecida a cada diseño de la del sistema de macOS
/// (SF Pro, SF Mono, SF Pro Rounded y New York), con la que haya instalada.
fn font(design: CountdownFont, size: f64, weight: u16, tabular: bool) -> Option<Font> {
    let families: &[&str] = match design {
        // Segoe UI Variable llega hasta negrita (700); Segoe UI tiene Black.
        CountdownFont::System if weight > BOLD => &["Segoe UI"],
        CountdownFont::System => &["Segoe UI Variable", "Segoe UI"],
        CountdownFont::Mono => &["Cascadia Mono", "Consolas"],
        // Windows no trae ninguna redondeada: la de Office si está y, si no, otra distinta.
        CountdownFont::Rounded => &["Arial Rounded MT", "Arial Rounded MT Bold", "Bahnschrift"],
        CountdownFont::Serif => &["Sitka", "Cambria", "Georgia"],
    };
    Font::new(families, size as f32, weight, tabular)
}

fn system_font(size: f64, weight: u16) -> Option<Font> {
    font(CountdownFont::System, size, weight, false)
}

// ---------- Tarjetas ----------

/// Rectángulo con la esquina superior izquierda en (`x`, `y`).
#[derive(Clone, Copy)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Rect {
    fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }

    /// Cobertura (0 a 1) del píxel cuyo centro es (`px`, `py`) con las esquinas
    /// redondeadas con `radius` (que se limita a media caja).
    fn coverage(&self, radius: f64, px: f64, py: f64) -> f32 {
        let (hx, hy) = (self.w / 2.0, self.h / 2.0);
        let r = radius.clamp(0.0, hx.min(hy));
        let qx = (px - self.x - hx).abs() - hx + r;
        let qy = (py - self.y - hy).abs() - hy + r;
        let outside = qx.max(0.0).hypot(qy.max(0.0));
        let distance = outside + qx.max(qy).min(0.0) - r;
        (0.5 - distance).clamp(0.0, 1.0) as f32
    }
}

/// Texto listo para dibujar, con su caja.
struct TextBlock {
    layout: TextLayout,
    rgb: u32,
}

impl TextBlock {
    fn width(&self) -> f64 {
        self.layout.width
    }

    fn height(&self) -> f64 {
        self.layout.height
    }

    /// La caja en píxeles enteros.
    fn dims(&self) -> (f64, f64) {
        (self.width().ceil(), self.height().ceil())
    }
}

fn text_block(text: &str, font: &Font, rgb: u32) -> Option<TextBlock> {
    if text.is_empty() {
        return None;
    }
    Some(TextBlock { layout: TextLayout::new(text, font)?, rgb })
}

/// Rectángulo redondeado relleno de un color.
struct Fill {
    rect: Rect,
    rgb: u32,
    alpha: f64,
    radius: f64,
}

impl Fill {
    /// Ocupa toda la tarjeta (el fondo).
    fn whole(size: (f64, f64), rgb: u32, alpha: f64, radius: f64) -> Self {
        Self { rect: Rect::new(0.0, 0.0, size.0, size.1), rgb, alpha, radius }
    }
}

struct CardImage {
    image: Image,
    rect: Rect,
    radius: f64,
}

impl CardImage {
    /// `image` entera y centrada en `area`, sin deformarla.
    fn contained(image: Image, area: Rect) -> Self {
        let (iw, ih) = (image.width().max(1) as f64, image.height().max(1) as f64);
        let scale = (area.w / iw).min(area.h / ih);
        let (w, h) = (iw * scale, ih * scale);
        let rect = Rect::new(area.x + (area.w - w) / 2.0, area.y + (area.h - h) / 2.0, w, h);
        Self { image, rect, radius: 0.0 }
    }
}

/// Imagen hecha de rectángulos redondeados (el primero, el fondo), imágenes y
/// textos encima.
pub(in crate::engine::compositor) struct Card {
    /// Tamaño en píxeles, como en macOS (lo lee la columna del chat).
    pub(in crate::engine::compositor) size: (f64, f64),
    /// Se pintan en orden, antes que las imágenes y los textos.
    fills: Vec<Fill>,
    images: Vec<CardImage>,
    /// Cada texto con la esquina superior izquierda de su caja.
    texts: Vec<(TextBlock, (f64, f64))>,
    /// Desenfoque de la sombra de imágenes y textos (0 = sin sombra).
    shadow: f64,
}

impl Card {
    /// Un texto suelto, del tamaño de su caja.
    fn text(block: TextBlock) -> Self {
        Self { size: block.dims(), fills: Vec::new(), images: Vec::new(), texts: vec![(block, (0.0, 0.0))], shadow: 0.0 }
    }

    pub(in crate::engine::compositor) fn pixel_size(&self) -> (f32, f32) {
        (self.size.0.ceil() as f32, self.size.1.ceil() as f32)
    }

    /// Pone las líneas de un mensaje, con sus emojis en orden, desde `top` hacia abajo.
    fn add_lines(&mut self, lines: Vec<ChatCardLine>, emotes: Vec<Option<Image>>, left: f64, mut top: f64) {
        let mut emotes = emotes.into_iter();
        for line in lines {
            for (x, part) in line.parts {
                let height = part.as_ref().map_or(line.emote, |block| block.height().ceil());
                let at = (left + x, top + ((line.height - height) / 2.0).round());
                match part {
                    Some(block) => self.texts.push((block, at)),
                    None => self.images.extend(
                        emotes
                            .next()
                            .flatten()
                            .map(|image| CardImage::contained(image, Rect::new(at.0, at.1, line.emote, line.emote))),
                    ),
                }
            }
            top += line.height;
        }
    }
}

/// Textos de uno en uno en macOS (AppKit); DirectWrite admite varios hilos.
pub(in crate::engine::compositor) fn appkit_text<T>(work: impl FnOnce() -> T) -> T {
    work()
}

pub(in crate::engine::compositor) fn text_card(text: &str, size: f32, rgb: u32) -> Option<Card> {
    let font = system_font(size.clamp(4.0, 2000.0) as f64, BOLD)?;
    text_block(text, &font, rgb).map(Card::text)
}

// ---------- Rasterizado ----------

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

fn linear_to_srgb(c: f32) -> f32 {
    if c <= 0.003_130_8 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 }
}

/// Lo que se dibuja en un sitio del lienzo: píxeles premultiplicados en el
/// espacio del lienzo.
struct Patch {
    left: usize,
    top: usize,
    width: usize,
    height: usize,
    pixels: Vec<[f32; 4]>,
}

/// Lienzo de una tarjeta: BGRA premultiplicado en `f32`, en luz lineal o en sRGB
/// (donde se mezcla cada capa con la de debajo).
pub(in crate::engine::compositor) struct Canvas {
    width: usize,
    height: usize,
    linear: bool,
    pixels: RefCell<Vec<[f32; 4]>>,
}

impl Canvas {
    fn new(width: usize, height: usize, linear: bool) -> Self {
        Self { width, height, linear, pixels: RefCell::new(vec![[0.0; 4]; width * height]) }
    }

    /// Un canal sRGB (0 a 1, sin premultiplicar) en el espacio del lienzo.
    fn channel(&self, c: f32) -> f32 {
        if self.linear { srgb_to_linear(c) } else { c }
    }

    /// Mezcla `patch` encima (fuente sobre destino).
    fn blend(&self, patch: &Patch) {
        let mut pixels = self.pixels.borrow_mut();
        for y in 0..patch.height {
            let row = (patch.top + y) * self.width + patch.left;
            for (dst, src) in pixels[row..row + patch.width].iter_mut().zip(&patch.pixels[y * patch.width..]) {
                let keep = 1.0 - src[3];
                if keep < 1.0 {
                    *dst = std::array::from_fn(|i| src[i] + dst[i] * keep);
                }
            }
        }
    }

    fn fill(&self, fill: &Fill) {
        let rect = fill.rect;
        let (Some((x0, x1)), Some((y0, y1))) = (self.span(rect.x, rect.w, self.width), self.span(rect.y, rect.h, self.height))
        else {
            return;
        };
        let alpha = fill.alpha.clamp(0.0, 1.0) as f32;
        let channel = |shift: u32| self.channel(((fill.rgb >> shift) & 0xFF) as f32 / 255.0);
        let color = [channel(0), channel(8), channel(16), 1.0];
        let (width, height) = (x1 - x0, y1 - y0);
        let mut pixels = Vec::with_capacity(width * height);
        for y in y0..y1 {
            for x in x0..x1 {
                let a = alpha * rect.coverage(fill.radius, x as f64 + 0.5, y as f64 + 0.5);
                pixels.push(color.map(|c| c * a));
            }
        }
        self.blend(&Patch { left: x0, top: y0, width, height, pixels });
    }

    /// Las columnas (o filas) del lienzo que toca el tramo de `start` a `start + len`.
    fn span(&self, start: f64, len: f64, limit: usize) -> Option<(usize, usize)> {
        if !(start.is_finite() && len.is_finite()) || len <= 0.0 {
            return None;
        }
        let from = start.floor().clamp(0.0, limit as f64) as usize;
        let to = (start + len).ceil().clamp(0.0, limit as f64) as usize;
        (to > from).then_some((from, to))
    }

    /// `image` (BGRA sRGB premultiplicado) en el espacio del lienzo, con su
    /// esquina en (`left`, `top`) y recortada a `clip` si hay.
    fn patch(&self, image: &Bgra, left: usize, top: usize, clip: Option<(Rect, f64)>) -> Patch {
        let width = image.width.min(self.width.saturating_sub(left));
        let height = image.height.min(self.height.saturating_sub(top));
        let mut pixels = Vec::with_capacity(width * height);
        for y in 0..height {
            for x in 0..width {
                let i = (y * image.width + x) * 4;
                let px = &image.data[i..i + 4];
                let mut a = px[3] as f32 / 255.0;
                if let Some((rect, radius)) = clip {
                    a *= rect.coverage(radius, (left + x) as f64 + 0.5, (top + y) as f64 + 0.5);
                }
                if a <= 0.0 {
                    pixels.push([0.0; 4]);
                    continue;
                }
                let scale = a / (px[3] as f32 / 255.0);
                let pixel = std::array::from_fn(|c| match c {
                    3 => a,
                    _ => {
                        let premultiplied = px[c] as f32 / 255.0;
                        if self.linear {
                            self.channel((premultiplied / (px[3] as f32 / 255.0)).min(1.0)) * a
                        } else {
                            premultiplied * scale
                        }
                    }
                });
                pixels.push(pixel);
            }
        }
        Patch { left, top, width, height, pixels }
    }

    /// Sombra negra de `patch`, como la de CoreGraphics: desenfoque gaussiano de
    /// su alfa (radio `blur`, sigma la mitad), `dy` píxeles más abajo y al 90 %.
    fn shadow(&self, patch: &Patch, blur: f64, dy: f64) {
        let sigma = blur / 2.0;
        let pad = (sigma * 3.0).ceil() as usize + 1;
        let dy = dy.round() as i64;
        let (w, h) = (patch.width + pad * 2, patch.height + pad * 2);
        let mut alpha = vec![0.0f32; w * h];
        for y in 0..patch.height {
            for x in 0..patch.width {
                alpha[(y + pad) * w + x + pad] = patch.pixels[y * patch.width + x][3];
            }
        }
        gaussian_blur(&mut alpha, w, h, sigma);
        // En el lienzo: desplazada `dy` y recortada.
        let (left, top) = (patch.left as i64 - pad as i64, patch.top as i64 - pad as i64 + dy);
        let (x0, y0) = (left.max(0), top.max(0));
        let x1 = (left + w as i64).min(self.width as i64);
        let y1 = (top + h as i64).min(self.height as i64);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let (width, height) = ((x1 - x0) as usize, (y1 - y0) as usize);
        let mut pixels = Vec::with_capacity(width * height);
        for y in y0..y1 {
            for x in x0..x1 {
                let a = 0.9 * alpha[(y - top) as usize * w + (x - left) as usize];
                pixels.push([0.0, 0.0, 0.0, a]);
            }
        }
        self.blend(&Patch { left: x0 as usize, top: y0 as usize, width, height, pixels });
    }

    /// Mezcla `patch` con su sombra si la tarjeta la lleva.
    fn draw(&self, patch: Patch, shadow: f64) {
        if shadow > 0.0 {
            self.shadow(&patch, shadow, shadow * 0.25);
        }
        self.blend(&patch);
    }

    fn image(&self, card_image: &CardImage, shadow: f64) {
        let CardImage { image, rect, radius } = card_image;
        let (x, y) = (rect.x.round(), rect.y.round());
        let (w, h) = (rect.w.round().max(1.0), rect.h.round().max(1.0));
        if x < 0.0 || y < 0.0 || x >= self.width as f64 || y >= self.height as f64 {
            return;
        }
        let Some(pixels) = image.scaled(w as usize, h as usize).and_then(|image| image.pixels()) else { return };
        let clip = (*radius > 0.0).then_some((*rect, *radius));
        self.draw(self.patch(&pixels, x as usize, y as usize, clip), shadow);
    }

    fn text(&self, block: &TextBlock, (x, y): (f64, f64), shadow: f64) {
        // Hueco alrededor de la caja para lo que sobresale (acentos, emojis, cursivas).
        let margin = (block.height() * 0.5).ceil() + 2.0;
        let (Some((x0, x1)), Some((y0, y1))) = (
            self.span(x - margin, block.width() + margin * 2.0, self.width),
            self.span(y - margin, block.height() + margin * 2.0, self.height),
        ) else {
            return;
        };
        let (dx, dy) = ((x - x0 as f64) as f32, (y - y0 as f64) as f32);
        let Some(pixels) = block.layout.render(block.rgb, x1 - x0, y1 - y0, dx, dy) else { return };
        self.draw(self.patch(&pixels, x0, y0, None), shadow);
    }

    /// Escribe el lienzo en BGRA sRGB premultiplicado de 8 bits, con filas de `stride` bytes.
    fn write_bgra(&self, data: &mut [u8], stride: usize) {
        let pixels = self.pixels.borrow();
        for (y, row) in pixels.chunks_exact(self.width).enumerate() {
            let Some(out) = data.get_mut(y * stride..y * stride + self.width * 4) else { return };
            for (px, out) in row.iter().zip(out.chunks_exact_mut(4)) {
                let a = px[3].clamp(0.0, 1.0);
                if a <= 0.0 {
                    out.fill(0);
                    continue;
                }
                let byte = |v: f32| (v * 255.0).round().clamp(0.0, 255.0) as u8;
                for c in 0..3 {
                    let color = (px[c] / a).clamp(0.0, 1.0);
                    out[c] = byte(if self.linear { linear_to_srgb(color) } else { color } * a);
                }
                out[3] = byte(a);
            }
        }
    }
}

/// Desenfoque gaussiano aproximado con tres cajas seguidas en cada dirección.
fn gaussian_blur(data: &mut [f32], width: usize, height: usize, sigma: f64) {
    if sigma <= 0.0 {
        return;
    }
    // Anchos de caja para tres pasadas (W. Jarosz, «Fast image convolutions»).
    let ideal = (12.0 * sigma * sigma / 3.0 + 1.0).sqrt();
    let mut lower = ideal.floor() as usize;
    if lower % 2 == 0 {
        lower = lower.saturating_sub(1);
    }
    let lower = lower.max(1);
    let upper = lower + 2;
    let m = ((12.0 * sigma * sigma - (3 * lower * lower) as f64 - (12 * lower) as f64 - 9.0) / (-4.0 * lower as f64 - 4.0))
        .round()
        .clamp(0.0, 3.0) as usize;
    let mut scratch = vec![0.0f32; data.len()];
    for pass in 0..3 {
        let radius = (if pass < m { lower } else { upper } - 1) / 2;
        if radius == 0 {
            continue;
        }
        // Por filas y luego por columnas.
        box_pass(data, &mut scratch, height, width, radius, width, 1);
        box_pass(&scratch, data, width, height, radius, 1, width);
    }
}

/// Media de cada muestra con sus `radius` vecinas a cada lado (fuera, ceros),
/// por líneas de `len` muestras separadas `step`; `lines` líneas separadas `stride`.
fn box_pass(src: &[f32], dst: &mut [f32], lines: usize, len: usize, radius: usize, stride: usize, step: usize) {
    let scale = 1.0 / (radius * 2 + 1) as f32;
    for line in 0..lines {
        let at = |i: usize| line * stride + i * step;
        let mut sum: f32 = (0..=radius.min(len - 1)).map(|i| src[at(i)]).sum();
        for i in 0..len {
            dst[at(i)] = sum * scale;
            if i + radius + 1 < len {
                sum += src[at(i + radius + 1)];
            }
            if i >= radius {
                sum -= src[at(i - radius)];
            }
        }
    }
}

/// Pinta los fondos, las imágenes y los textos de `card`.
pub(in crate::engine::compositor) fn paint_card(ctx: &Canvas, card: &Card) {
    for fill in &card.fills {
        ctx.fill(fill);
    }
    for image in &card.images {
        ctx.image(image, card.shadow);
    }
    for (block, origin) in &card.texts {
        ctx.text(block, *origin, card.shadow);
    }
}

/// Rasteriza `card` en un buffer BGRA premultiplicado; reutiliza el pool si
/// sigue siendo de su tamaño.
pub(in crate::engine::compositor) fn rasterize_card_with_pool(
    card: &Card,
    cached_pool: &mut Option<BufferPool>,
) -> Option<PixelBuffer> {
    let (w, h) = (card.size.0.ceil(), card.size.1.ceil());
    if !(w.is_finite() && h.is_finite()) || w < 1.0 || h < 1.0 || w > 16384.0 || h > 16384.0 {
        return None;
    }
    let (wu, hu) = (w as usize, h as usize);
    // Un texto suelto va tal cual; lo demás se compone en luz lineal, como en CoreImage.
    let single = card.fills.is_empty() && card.images.is_empty() && card.texts.len() == 1 && card.shadow <= 0.0;
    let canvas = Canvas::new(wu, hu, !single);
    paint_card(&canvas, card);
    let (w32, h32) = (wu as u32, hu as u32);
    let reuse = cached_pool.as_ref().is_some_and(|p| (p.width, p.height) == (w32, h32));
    if !reuse {
        *cached_pool = Some(BufferPool::new(w32, h32, kCVPixelFormatType_32BGRA, ColorMatrix::Bt709)?);
    }
    let mut buffer = cached_pool.as_ref()?.next_mut()?;
    {
        let mut lock = buffer.lock()?;
        let plane = lock.plane_mut(0)?;
        canvas.write_bgra(plane.data, plane.stride);
    }
    Some(buffer.into_shared())
}

/// Imagen BGRA premultiplicada en sRGB de un mensaje del chat.
pub(in crate::engine::compositor) struct Bitmap {
    width: usize,
    height: usize,
    data: Vec<u8>,
}

impl Bitmap {
    /// La imagen que dibuje `paint`, sobre fondo transparente (mezclando en sRGB).
    pub(in crate::engine::compositor) fn draw(width: usize, height: usize, paint: impl FnOnce(&Canvas)) -> Option<Self> {
        if width == 0 || height == 0 || width > 16384 || height > 16384 {
            return None;
        }
        let canvas = Canvas::new(width, height, false);
        paint(&canvas);
        let mut data = vec![0; width * height * 4];
        canvas.write_bgra(&mut data, width * 4);
        Some(Self { width, height, data })
    }

    pub(in crate::engine::compositor) fn width(&self) -> usize {
        self.width
    }

    pub(in crate::engine::compositor) fn height(&self) -> usize {
        self.height
    }

    /// Los píxeles de la fila `y`, contando desde arriba.
    pub(in crate::engine::compositor) fn row(&self, y: usize) -> Option<&[u8]> {
        self.data.chunks_exact(self.width * 4).nth(y)
    }
}

// ---------- Mensaje del chat ----------

/// El texto con `EMOTE` en lugar de cada emoji con imagen, y esas imágenes en
/// orden. Las que no se pueden leer se quedan como texto; las que aún no han
/// llegado (sin bytes), como un hueco.
fn rich_text(message: &str, emotes: &[(std::ops::Range<usize>, std::sync::Arc<[u8]>)]) -> (String, Vec<Option<Image>>) {
    let (mut text, mut images, mut at) = (String::new(), Vec::new(), 0);
    let plain = |part: &str| part.replace([EMOTE, LEAD], "");
    for (range, bytes) in emotes {
        let (Some(before), true) = (message.get(at..range.start), message.is_char_boundary(range.end)) else { continue };
        let image = Image::decode(bytes);
        if image.is_none() && !bytes.is_empty() {
            continue;
        }
        text.push_str(&plain(before));
        text.push(EMOTE);
        images.push(image);
        at = range.end;
    }
    text.push_str(&plain(message.get(at..).unwrap_or_default()));
    (text, images)
}

/// Tarjeta del mensaje destacado: cabecera con la foto del autor (o un círculo
/// de su color con su inicial) y su nombre, y debajo el texto partido en líneas
/// de como mucho `max_width` píxeles, sobre una caja redondeada oscura.
pub(in crate::engine::compositor) fn chat_card(
    chat: &ChatHighlight,
    style: &ChatOverlayStyle,
    max_width: f32,
) -> Option<Card> {
    let size = style.size.clamp(8.0, 400.0) as f64;
    let (pad_x, pad_y) = ((size * 0.7).round(), (size * 0.6).round());
    let avatar = (size * 1.2).round();
    // Entre el círculo y el nombre, y entre la cabecera y el mensaje.
    let (beside, below) = ((size * 0.35).round(), (size * 0.35).round());
    let name_font = system_font(size * 0.8, BOLD)?;
    let initial_font = system_font(size * 0.62, BOLD)?;
    let text_font = system_font(size, MEDIUM)?;
    let inner = (max_width as f64 - pad_x * 2.0).max(size * 4.0);
    let (background, text_color) = chat.background.map_or((CHAT_BACKGROUND, 0xFFFFFF), |rgb| (rgb, chat.color));
    let name = text_block(chat.name.trim(), &name_font, chat.color);
    let (text, emotes) = rich_text(&chat.text, &chat.emotes);
    let lines = chat_lines(&text, size, inner, 0.0, |text| text_block(text, &text_font, text_color));
    if name.is_none() && lines.is_empty() {
        return None;
    }
    let (header_w, header_h) = name.as_ref().map_or((0.0, 0.0), |name| {
        let (w, h) = name.dims();
        (avatar + beside + w, avatar.max(h))
    });
    let lines_w = lines.iter().map(|line| line.width).fold(0.0, f64::max);
    let lines_h: f64 = lines.iter().map(|line| line.height).sum();
    let spacing = if name.is_some() && !lines.is_empty() { below } else { 0.0 };
    let (w, h) = ((header_w.max(lines_w) + pad_x * 2.0).ceil(), (header_h + spacing + lines_h + pad_y * 2.0).ceil());
    // El color de un Super Chat, sin transparencia para que sea el suyo.
    let alpha = if chat.background.is_some() { 1.0 } else { 0.92 };
    let mut fills = vec![Fill::whole((w, h), background, alpha, size * CHAT_RADIUS)];
    let (mut texts, mut images) = (Vec::new(), Vec::new());
    if let Some(name) = name {
        let circle_top = pad_y + ((header_h - avatar) / 2.0).round();
        let circle = Rect::new(pad_x, circle_top, avatar, avatar);
        fills.push(Fill { rect: circle, rgb: chat.color, alpha: 1.0, radius: avatar / 2.0 });
        if let Some(image) = chat.avatar.as_deref().and_then(Image::decode) {
            images.push(CardImage { image, rect: circle, radius: avatar / 2.0 });
        } else if let Some(letter) = chat_initial(&chat.name).and_then(|c| text_block(&c, &initial_font, background)) {
            let (lw, lh) = letter.dims();
            let at = (pad_x + ((avatar - lw) / 2.0).round(), circle_top + ((avatar - lh) / 2.0).round());
            texts.push((letter, at));
        }
        let nh = name.dims().1;
        texts.push((name, (pad_x + avatar + beside, pad_y + ((header_h - nh) / 2.0).round())));
    }
    let mut card = Card { size: (w, h), fills, images, texts, shadow: 0.0 };
    card.add_lines(lines, emotes, pad_x, pad_y + header_h + spacing);
    Some(card)
}

/// Línea del mensaje: textos y emojis (`None`), cada uno con su x.
struct ChatCardLine {
    parts: Vec<(f64, Option<TextBlock>)>,
    width: f64,
    height: f64,
    /// Lado de sus emojis.
    emote: f64,
}

/// Reparte el texto de un mensaje (ver `rich_text`) en líneas de como mucho
/// `max` píxeles, con sus textos (los crea `block`, a tamaño `size`) y emojis
/// colocados. Si empieza por `LEAD`, deja ahí un hueco de ancho `lead`.
fn chat_lines(text: &str, size: f64, max: f64, lead: f64, block: impl Fn(&str) -> Option<TextBlock>) -> Vec<ChatCardLine> {
    let (emote, space) = (emote_size(size), (size * 0.28).round());
    // Reparte una línea en textos y emojis (`None`), cada uno con su x; y su ancho.
    let place = |line: &str| {
        let (line, mut x) = line.strip_prefix(LEAD).map_or((line, 0.0), |rest| (rest, lead));
        let mut parts = Vec::new();
        for (i, part) in line.split(EMOTE).enumerate() {
            if i > 0 {
                parts.push((x, None));
                x += emote;
            }
            let word = part.trim();
            if part.starts_with(' ') {
                x += space;
            }
            if let Some(block) = block(word) {
                let width = block.width();
                parts.push((x, Some(block)));
                x += width;
                if part.ends_with(' ') {
                    x += space;
                }
            }
        }
        (parts, x)
    };
    wrap_lines(text, max, |line| place(line).1)
        .iter()
        .map(|line| {
            let (parts, width) = place(line);
            let height = parts.iter().map(|(_, part)| part.as_ref().map_or(emote, |b| b.height().ceil()));
            ChatCardLine { width: width.ceil(), height: height.fold(0.0, f64::max), parts, emote }
        })
        .filter(|line| line.width > 0.0)
        .collect()
}

// ---------- Cuenta atrás ----------

/// Texto de la cuenta atrás (siempre con cifras de ancho fijo) con su caja de
/// fondo opcional (esquinas redondeadas).
pub(in crate::engine::compositor) fn countdown_card(text: &str, style: &CountdownStyle) -> Option<Card> {
    let weight = match style.weight {
        CountdownWeight::Regular => REGULAR,
        CountdownWeight::Semibold => SEMIBOLD,
        CountdownWeight::Bold => BOLD,
        CountdownWeight::Black => BLACK,
    };
    let font = font(style.font, style.size.clamp(4.0, 2000.0) as f64, weight, true)?;
    let block = text_block(text, &font, style.rgb)?;
    if !style.background {
        return Some(Card::text(block));
    }
    let pad = style.bg_padding.clamp(0.0, 1000.0).round() as f64;
    let (bw, bh) = block.dims();
    let (w, h) = (bw + pad * 2.0, bh + pad * 2.0);
    let radius = (style.bg_radius.max(0.0) as f64).min(w.min(h) / 2.0);
    let background = Fill::whole((w, h), style.bg_rgb, style.bg_opacity.clamp(0.0, 1.0) as f64, radius);
    Some(Card { size: (w, h), fills: vec![background], images: Vec::new(), texts: vec![(block, (pad, pad))], shadow: 0.0 })
}

// ---------- Alertas de Twitch ----------

/// Tarjeta de la alerta: la foto del autor (o un círculo de su color con su
/// inicial), su nombre y qué ha hecho, y debajo su mensaje partido en líneas de
/// como mucho `max_width` píxeles.
pub(in crate::engine::compositor) fn alert_card(
    alert: &TwitchAlert,
    style: &TwitchAlertStyle,
    max_width: f32,
) -> Option<Card> {
    let size = style.size.clamp(8.0, 400.0) as f64;
    let (pad_x, pad_y) = ((size * 0.7).round(), (size * 0.6).round());
    let avatar = (size * 1.9).round();
    let (beside, below) = ((size * 0.45).round(), (size * 0.4).round());
    let name_font = font(style.font, size, BOLD, false)?;
    let title_font = font(style.font, size * 0.62, SEMIBOLD, false)?;
    let text_size = size * 0.72;
    let text_font = font(style.font, text_size, MEDIUM, false)?;
    let initial_font = system_font(size * 0.95, BOLD)?;
    let name = text_block(alert.name.trim(), &name_font, style.rgb)?;
    let icon = match alert.event {
        TwitchAlertEvent::Subscription | TwitchAlertEvent::Resubscription => "⭐",
        TwitchAlertEvent::Gift => "🎁",
    };
    let title = text_block(&format!("{icon} {}", alert.title.trim()), &title_font, style.rgb);
    let (name_w, name_h) = name.dims();
    let (title_w, title_h) = title.as_ref().map_or((0.0, 0.0), TextBlock::dims);
    let header_h = avatar.max(name_h + title_h);
    let header_w = avatar + beside + name_w.max(title_w);
    let (text, emotes) = if style.message { rich_text(&alert.text, &alert.emotes) } else { Default::default() };
    let inner = (max_width as f64 - pad_x * 2.0).max(size * 4.0);
    let lines = chat_lines(&text, text_size, inner, 0.0, |text| text_block(text, &text_font, style.rgb));
    let lines_w = lines.iter().map(|line| line.width).fold(0.0, f64::max);
    let lines_h: f64 = lines.iter().map(|line| line.height).sum();
    let spacing = if lines.is_empty() { 0.0 } else { below };
    let (w, h) = ((header_w.max(lines_w) + pad_x * 2.0).ceil(), (header_h + spacing + lines_h + pad_y * 2.0).ceil());
    let alpha = style.bg_opacity.clamp(0.0, 1.0) as f64;
    let mut fills = vec![Fill::whole((w, h), style.bg_rgb, alpha, size * CHAT_RADIUS)];
    let (mut texts, mut images) = (Vec::new(), Vec::new());
    let circle_top = pad_y + ((header_h - avatar) / 2.0).round();
    let circle = Rect::new(pad_x, circle_top, avatar, avatar);
    fills.push(Fill { rect: circle, rgb: alert.color, alpha: 1.0, radius: avatar / 2.0 });
    if let Some(image) = alert.avatar.as_deref().and_then(Image::decode) {
        images.push(CardImage { image, rect: circle, radius: avatar / 2.0 });
    } else if let Some(letter) = chat_initial(&alert.name).and_then(|c| text_block(&c, &initial_font, CHAT_BACKGROUND)) {
        let (lw, lh) = letter.dims();
        texts.push((letter, (pad_x + ((avatar - lw) / 2.0).round(), circle_top + ((avatar - lh) / 2.0).round())));
    }
    // Nombre y título, juntos y centrados junto al círculo.
    let left = pad_x + avatar + beside;
    let top = pad_y + ((header_h - name_h - title_h) / 2.0).round();
    texts.push((name, (left, top)));
    if let Some(title) = title {
        texts.push((title, (left, top + name_h)));
    }
    let mut card = Card { size: (w, h), fills, images, texts, shadow: 0.0 };
    card.add_lines(lines, emotes, pad_x, pad_y + header_h + spacing);
    Some(card)
}

// ---------- Columna del chat ----------

/// Un mensaje: el logo de su plataforma, el nombre y el texto seguido, en líneas
/// de como mucho `width` píxeles.
pub(in crate::engine::compositor) fn message_card(
    message: &ChatMessage,
    style: &ChatFeed,
    width: f64,
    logo: Option<Image>,
) -> Option<Card> {
    let chat = &message.content;
    let size = style.size as f64;
    // Un Super Chat lleva siempre su color.
    let fill = match (chat.background, style.background) {
        (Some(rgb), _) => Some((rgb, 1.0)),
        (None, ChatBackground::Bubbles) => Some((style.bg_rgb, style.bg_opacity as f64)),
        (None, _) => None,
    };
    let (text_rgb, name_rgb) = match chat.background {
        Some(_) => (chat.color, chat.color),
        None => (style.rgb, style.name_rgb.unwrap_or(chat.color)),
    };
    let shadow = if style.shadow && chat.background.is_none() { size * 0.2 } else { 0.0 };
    // Sin fondo, sólo el hueco para que la sombra no se corte.
    let (pad_x, pad_y) = match fill {
        Some(_) => ((size * 0.5).round(), (size * 0.32).round()),
        None => (shadow.ceil(), (shadow * 0.75).ceil()),
    };
    let (regular, bold) = (font(style.font, size, REGULAR, false)?, font(style.font, size, BOLD, false)?);
    let name = text_block(chat.name.trim(), &bold, name_rgb);
    let logo_size = (size * 0.9).round();
    let name_x = if logo.is_some() { logo_size + (size * 0.3).round() } else { 0.0 };
    let (name_w, name_h) = name.as_ref().map_or((0.0, 0.0), TextBlock::dims);
    let lead = name_x + name_w + (size * 0.12).round();

    let (text, emotes) = rich_text(&chat.text, &chat.emotes);
    let inner = (width - pad_x * 2.0).max(size);
    let mut lines = chat_lines(&format!("{LEAD} {text}"), size, inner, lead, |text| text_block(text, &regular, text_rgb));
    let first = lines.first_mut()?;
    first.height = first.height.max(name_h).max(if logo.is_some() { logo_size } else { 0.0 });
    let first = first.height;
    let w = (lines.iter().map(|line| line.width).fold(0.0, f64::max) + pad_x * 2.0).min(width).ceil();
    let h = (lines.iter().map(|line| line.height).sum::<f64>() + pad_y * 2.0).ceil();

    let fills = fill.map(|(rgb, alpha)| Fill::whole((w, h), rgb, alpha, style.bg_radius as f64));
    let mut card = Card { size: (w, h), fills: fills.into_iter().collect(), images: Vec::new(), texts: Vec::new(), shadow };
    // Centrados en la primera línea.
    let at = |x: f64, height: f64| (pad_x + x, pad_y + ((first - height) / 2.0).round());
    if let Some(logo) = logo {
        let (x, y) = at(0.0, logo_size);
        card.images.push(CardImage::contained(logo, Rect::new(x, y, logo_size, logo_size)));
    }
    card.texts.extend(name.map(|name| (name, at(name_x, name_h))));
    card.add_lines(lines, emotes, pad_x, pad_y);
    Some(card)
}

/// Los logos ya descodificados.
#[derive(Default)]
pub(in crate::engine::compositor) struct Logos(Vec<(Platform, Option<Image>)>);

impl Logos {
    pub(in crate::engine::compositor) fn get(&mut self, platform: Platform) -> Option<Image> {
        if let Some((_, logo)) = self.0.iter().find(|(p, _)| *p == platform) {
            return logo.clone();
        }
        let file: &[u8] = match platform {
            Platform::Twitch => include_bytes!("../../../resources/platforms/twitch.png"),
            Platform::YouTube => include_bytes!("../../../resources/platforms/youtube.png"),
            _ => return None,
        };
        let logo = Image::decode(file);
        self.0.push((platform, logo.clone()));
        logo
    }
}

// ---------- Imágenes de archivo ----------

fn is_file(path: &str) -> bool {
    !path.is_empty() && std::path::Path::new(path).is_file()
}

/// Tamaño en píxeles de una imagen en disco.
pub fn image_size(path: &str) -> Option<(f32, f32)> {
    if !is_file(path) {
        return None;
    }
    let (w, h) = platform::wic::image_size(path)?;
    Some((w as f32, h as f32))
}

/// La imagen de archivo `path` en un buffer BGRA premultiplicado de su tamaño.
fn load_image(path: &str) -> Option<PixelBuffer> {
    if !is_file(path) {
        return None;
    }
    let image = Image::open(path)?;
    let (w, h) = (u32::try_from(image.width()).ok()?, u32::try_from(image.height()).ok()?);
    let pool = BufferPool::new(w, h, kCVPixelFormatType_32BGRA, ColorMatrix::Bt709)?;
    let mut buffer = pool.next_mut()?;
    {
        let mut lock = buffer.lock()?;
        let plane = lock.plane_mut(0)?;
        image.copy_to(plane.data, plane.stride)?;
    }
    Some(buffer.into_shared())
}

/// Carga la imagen de archivo `path` y la manda por `tx` (`None` si no se puede
/// leer). Como en macOS, en una cola serie: una imagen detrás de otra.
pub(in crate::engine::compositor) fn load_image_async(path: String, tx: SyncSender<Option<PixelBuffer>>) {
    type Job = (String, SyncSender<Option<PixelBuffer>>);
    static QUEUE: std::sync::Mutex<Option<std::sync::mpsc::Sender<Job>>> = std::sync::Mutex::new(None);
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let mut job = (path, tx);
    if let Some(queue) = queue.as_ref() {
        match queue.send(job) {
            Ok(()) => return,
            // El hilo de la cola ya no está (no debería pasar): se crea otro.
            Err(std::sync::mpsc::SendError(back)) => job = back,
        }
    }
    let (sender, jobs) = std::sync::mpsc::channel::<Job>();
    platform::process::spawn_detached("midulive-images", move || {
        for (path, tx) in jobs {
            let _ = tx.send(load_image(&path));
        }
    });
    let _ = sender.send(job);
    *queue = Some(sender);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// La imagen de una tarjeta rasterizada: (ancho, alto, BGRA premultiplicado).
    fn pixels(card: &Card) -> (usize, usize, Vec<u8>) {
        let buffer = rasterize_card_with_pool(card, &mut None).expect("tarjeta");
        let (w, h) = (buffer.width(), buffer.height());
        let lock = buffer.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        let data = (0..h).flat_map(|y| plane.row(y, w * 4).to_vec()).collect();
        (w, h, data)
    }

    #[test]
    fn text_card_measures_like_a_line_of_its_size() {
        let card = text_card("Hola", 100.0, 0xFFFFFF).expect("tarjeta");
        let (w, h) = card.pixel_size();
        // La caja de una línea de SF Pro a 100 px: 96 + 25.
        assert_eq!(h, 121.0);
        assert!(w > 150.0 && w < 260.0, "{w}");
        let two = text_card("Hola\nqué tal", 100.0, 0xFFFFFF).unwrap().pixel_size();
        assert_eq!(two.1, 242.0, "una línea por salto");
        assert!(text_card("", 100.0, 0xFFFFFF).is_none());
    }

    #[test]
    fn text_is_drawn_in_its_color_with_antialias() {
        let (w, h, data) = pixels(&text_card("Hola", 48.0, 0xFF0000).unwrap());
        assert_eq!(data.len(), w * h * 4);
        let alphas: Vec<u8> = data.chunks_exact(4).map(|px| px[3]).collect();
        assert!(alphas.contains(&255) && alphas.iter().any(|a| (1..255).contains(a)), "opaco y bordes suaves");
        // Rojo puro premultiplicado: B = G = 0 y R = alfa.
        assert!(data.chunks_exact(4).all(|px| px[0] == 0 && px[1] == 0 && px[2] == px[3]));
    }

    #[test]
    fn emojis_keep_their_colors() {
        let (_, _, data) = pixels(&text_card("🚀🔥", 64.0, 0xFFFFFF).unwrap());
        let colored = data.chunks_exact(4).filter(|px| px[3] == 255 && (px[0] != px[1] || px[1] != px[2])).count();
        assert!(colored > 100, "emojis en color: {colored} píxeles");
    }

    #[test]
    fn countdown_box_is_padded_and_rounded() {
        let style = CountdownStyle { background: true, bg_padding: 20.0, bg_radius: 30.0, ..CountdownStyle::default() };
        let plain = countdown_card("12:34", &CountdownStyle { background: false, ..style.clone() }).unwrap();
        let card = countdown_card("12:34", &style).unwrap();
        assert_eq!(card.size, (plain.size.0 + 40.0, plain.size.1 + 40.0));
        let (w, _, data) = pixels(&card);
        let alpha = |x: usize, y: usize| data[(y * w + x) * 4 + 3];
        assert_eq!(alpha(0, 0), 0, "esquina redondeada");
        assert!(alpha(w / 2, 1) > 0, "fondo");
    }

    #[test]
    fn logos_and_avatars_are_decoded() {
        let mut logos = Logos::default();
        let twitch = logos.get(Platform::Twitch).expect("logo de Twitch");
        assert!(twitch.width() > 0 && twitch.height() > 0);
        assert!(logos.get(Platform::YouTube).is_some());
        let png = include_bytes!("../../../resources/platforms/twitch.png");
        let chat = ChatHighlight { name: "midudev".into(), color: 0x9146FF, text: "Hola".into(), avatar: Some(png[..].into()), ..Default::default() };
        let card = chat_card(&chat, &ChatOverlayStyle::default(), 640.0).unwrap();
        assert_eq!(card.images.len(), 1, "foto del autor");
        assert!(Image::decode(b"no es una imagen").is_none());
    }

    #[test]
    fn missing_files_have_no_image() {
        assert!(image_size("").is_none() && image_size("C:\\no\\existe.png").is_none());
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        load_image_async("C:\\no\\existe.png".into(), tx);
        assert!(rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().is_none());
    }

    #[test]
    fn file_images_load_at_their_size() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/resources/platforms/youtube.png");
        let size = image_size(path).expect("tamaño");
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        load_image_async(path.into(), tx);
        let buffer = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().expect("imagen");
        assert_eq!((buffer.width() as f32, buffer.height() as f32), size);
    }

    /// PNG sin comprimir con la imagen BGRA premultiplicada `data` sobre gris (para mirarla).
    fn png(width: usize, height: usize, data: &[u8]) -> Vec<u8> {
        fn crc(bytes: &[u8]) -> u32 {
            let mut crc = !0u32;
            for &b in bytes {
                crc ^= b as u32;
                for _ in 0..8 {
                    crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
                }
            }
            !crc
        }
        fn chunk(out: &mut Vec<u8>, kind: &[u8], body: &[u8]) {
            out.extend((body.len() as u32).to_be_bytes());
            let start = out.len();
            out.extend(kind);
            out.extend(body);
            let crc = crc(&out[start..]);
            out.extend(crc.to_be_bytes());
        }
        let mut raw = Vec::new();
        for row in data.chunks_exact(width * 4).take(height) {
            raw.push(0);
            for px in row.chunks_exact(4) {
                // Encima de un gris, para ver también lo transparente.
                let over = |c: u8| (c as u32 + 0x50 * (255 - px[3] as u32) / 255).min(255) as u8;
                raw.extend([over(px[2]), over(px[1]), over(px[0]), 255]);
            }
        }
        let mut zlib = vec![0x78, 0x01];
        let blocks: Vec<&[u8]> = raw.chunks(65535).collect();
        for (i, block) in blocks.iter().enumerate() {
            zlib.push((i + 1 == blocks.len()) as u8);
            zlib.extend((block.len() as u16).to_le_bytes());
            zlib.extend((!(block.len() as u16)).to_le_bytes());
            zlib.extend(*block);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for &byte in &raw {
            a = (a + byte as u32) % 65521;
            b = (b + a) % 65521;
        }
        zlib.extend(((b << 16) | a).to_be_bytes());
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut header = Vec::new();
        header.extend((width as u32).to_be_bytes());
        header.extend((height as u32).to_be_bytes());
        header.extend([8, 6, 0, 0, 0]);
        chunk(&mut out, b"IHDR", &header);
        chunk(&mut out, b"IDAT", &zlib);
        chunk(&mut out, b"IEND", &[]);
        out
    }

    /// `MIDULIVE_CARDS_PNG=C:\carpeta cargo test -- --ignored cards_png`: guarda
    /// varias tarjetas para mirarlas.
    #[test]
    #[ignore]
    fn cards_png() {
        let dir = std::path::PathBuf::from(std::env::var("MIDULIVE_CARDS_PNG").expect("MIDULIVE_CARDS_PNG"));
        let save = |name: &str, (w, h, data): (usize, usize, Vec<u8>)| {
            std::fs::write(dir.join(format!("{name}.png")), png(w, h, &data)).unwrap();
        };
        save("texto", pixels(&text_card("Hola, ¿qué tal? Ñandú 🚀", 64.0, 0xFFFFFF).unwrap()));
        for (i, font) in CountdownFont::ALL.into_iter().enumerate() {
            let style = CountdownStyle { font, background: true, ..CountdownStyle::default() };
            save(&format!("cuenta_{i}"), pixels(&countdown_card("12:34", &style).unwrap()));
        }
        let png_logo = include_bytes!("../../../resources/platforms/twitch.png");
        let text = "¿Alguien ha probado :a: ya el nuevo modo de Midulive para enseñar mensajes del chat en el directo? 🚀 :a::a:";
        let chat = ChatHighlight {
            name: "midudev".into(),
            color: 0x9146FF,
            text: text.into(),
            emotes: text.match_indices(":a:").map(|(at, _)| (at..at + 3, png_logo[..].into())).collect(),
            ..Default::default()
        };
        save("chat", pixels(&chat_card(&chat, &ChatOverlayStyle::default(), 640.0).unwrap()));
        save("chat_inicial", pixels(&chat_card(&ChatHighlight { emotes: Vec::new(), ..chat.clone() }, &ChatOverlayStyle::default(), 640.0).unwrap()));
        let alert = TwitchAlert {
            name: "midudev".into(),
            color: 0xFF4500,
            title: "Suscripción de nivel 1 · 5 meses".into(),
            text: "¡Gracias por los directos!".into(),
            ..Default::default()
        };
        save("alerta", pixels(&alert_card(&alert, &TwitchAlertStyle::default(), 800.0).unwrap()));
        // Mensajes de la columna, con cada estilo, en un Bitmap como `chat_feed`.
        for (name, preset) in ChatFeed::PRESETS {
            let style = ChatFeed::default().with_preset(preset);
            let mut logos = Logos::default();
            let (mut rows, mut height) = (Vec::new(), 0);
            for (platform, text) in [(Platform::Twitch, "¡Hola a todos! 👋"), (Platform::YouTube, chat.text.as_str())] {
                let message = ChatMessage { platform, content: ChatHighlight { emotes: Vec::new(), ..chat.clone() } };
                let message = ChatMessage { content: ChatHighlight { text: text.into(), ..message.content }, ..message };
                let card = message_card(&message, &style, 538.0, logos.get(platform)).unwrap();
                let bitmap = Bitmap::draw(card.size.0 as usize, card.size.1 as usize, |ctx| paint_card(ctx, &card)).unwrap();
                height += bitmap.height() + 8;
                rows.push(bitmap);
            }
            let mut data = vec![0u8; 538 * height * 4];
            let mut top = 0;
            for bitmap in rows {
                for y in 0..bitmap.height() {
                    let row = bitmap.row(y).unwrap();
                    data[(top + y) * 538 * 4..][..row.len()].copy_from_slice(row);
                }
                top += bitmap.height() + 8;
            }
            save(&format!("columna_{name}"), (538, height, data));
        }
    }
}

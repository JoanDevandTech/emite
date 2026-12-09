//! Gemelo de la parte de macOS del compositor: la escena se resuelve igual
//! (capas, animaciones, cachés), pero aún no hay GPU ni rasterizador de textos.
//!
//! `MetalResources::prepare` devuelve `None`, así que el motor se queda en
//! `Renderer::Failed` (como un Mac sin Metal) y no llega a crear ningún
//! `Compositor`: lo que sólo existe con GPU no se puede construir. Los textos y
//! las tarjetas no se rasterizan y las imágenes de archivo no se cargan; todo
//! sale por los `None` que el código compartido ya maneja.

use super::*;
use crate::config::{ChatFeed, Platform, TwitchAlertStyle};
use std::convert::Infallible;
use std::sync::mpsc::SyncSender;

// ---------- GPU ----------

use crate::engine::gpu::Renderer;
use crate::engine::sys::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
use platform::compose::{DrawLayer, LayerUniforms, Plane, PlaneKind};
use platform::d3d::Gpu;

/// Un plano de una textura de Direct3D 11 (BGRA, luma o croma).
pub(super) type Texture = Plane;

/// Recursos de la GPU (conserva el nombre de macOS): el dispositivo D3D11 de
/// la aplicación, el mismo que usan la captura y el codificador.
#[derive(Clone)]
pub struct MetalResources {
    gpu: Gpu,
}

impl MetalResources {
    pub fn prepare() -> Option<Self> {
        let gpu = Gpu::shared();
        if gpu.is_none() {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| log::warn!("No hay GPU con Direct3D 11: la escena no se compone"));
        }
        Some(Self { gpu: gpu? })
    }
}

/// Fotograma ya dibujado. En Direct3D 11 todo va por el contexto inmediato en
/// orden, así que no hay nada que esperar: quien lea las texturas (el
/// codificador, la vista previa) lo hace después en la misma cola.
pub struct PendingRender {
    buffer: PixelBuffer,
    preview: Option<PixelBuffer>,
}

fn set_nv12(u: &mut LayerUniforms, bt601: bool, video_range: bool, p3: bool) {
    u.modes[0] = 2;
    u.modes[1] = i32::from(!bt601) | (i32::from(p3) << 1);
    if video_range {
        u.decode[0] = 16.0 / 255.0;
        u.decode[1] = 255.0 / 219.0;
        u.decode[2] = 255.0 / 224.0;
    }
}

/// Reducción (texels de origen por píxel de destino, en el eje mayor) con la
/// que se dibujará `plane` en la capa.
fn downscale(u: &LayerUniforms, plane: &Plane) -> f32 {
    let [u0, v0, u1, v1] = u.region;
    let sx = (u1 - u0).abs() * plane.width() as f32 / u.quad[0].max(1.0);
    let sy = (v1 - v0).abs() * plane.height() as f32 / u.quad[1].max(1.0);
    sx.max(sy)
}

impl Compositor {
    /// Dispositivo con el que compone. Conserva la variante de macOS: el nombre
    /// es el de la GPU y el identificador, su LUID.
    pub fn renderer(&self) -> Renderer {
        Renderer::Metal { name: self.metal.gpu.name().to_string(), registry_id: self.metal.gpu.luid_u64() }
    }

    pub fn submit_frame(&mut self, layers: &[Layer], target: Target, preview_size: Option<(u32, u32)>) -> Option<PendingRender> {
        let (buffer, planes) = self.encode_layers(layers, target)?;
        let preview = preview_size.and_then(|size| self.preview_of(planes, target, size));
        Some(PendingRender { buffer, preview })
    }

    pub fn submit_transition(
        &mut self,
        first: &[Layer],
        second: Option<&[Layer]>,
        opacity: f32,
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        let (_first, first_planes) = self.encode_layers(first, target)?;
        let second = match second {
            Some(layers) => Some(self.encode_layers(layers, target)?),
            None => None,
        };
        let format = target.format();
        let first_opacity = if second.is_some() { 1.0 } else { opacity };
        let mut layers = vec![self.full_canvas_layer(LayerContent::Rendered(first_planes, format), first_opacity)];
        if let Some((_, planes)) = &second {
            layers.push(self.full_canvas_layer(LayerContent::Rendered(planes.clone(), format), opacity));
        }
        self.submit_frame(&layers, target, preview_size)
    }

    pub fn complete_render(&mut self, pending: PendingRender) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        Some((pending.buffer, pending.preview))
    }

    /// Vista previa a partir de los planos que se acaban de dibujar.
    ///
    /// GPUI en Windows no pinta superficies de vídeo: el preview se entrega en BGRA
    /// de CPU, escalado y convertido en la GPU en este mismo hilo, para que la
    /// interfaz sólo tenga que subirlo como imagen, sin esperar a la GPU.
    fn preview_of(&mut self, planes: [Texture; 2], target: Target, (w, h): (u32, u32)) -> Option<PixelBuffer> {
        let format = target.format();
        let (w, h) = (w.max(16) & !1, h.max(16) & !1);
        let bytes = self.metal.gpu.read_bgra(&planes[0].texture, w, h, format.matrix == ColorMatrix::Bt709, format.video_range)?;
        let pool = BufferPool::new(w, h, kCVPixelFormatType_32BGRA, ColorMatrix::Bt709)?;
        let mut buffer = pool.next_mut()?;
        {
            let mut lock = buffer.lock()?;
            let plane = lock.plane_mut(0)?;
            let row = w as usize * 4;
            for (y, chunk) in bytes.chunks_exact(row).enumerate() {
                let start = y * plane.stride;
                plane.data.get_mut(start..start + row)?.copy_from_slice(chunk);
            }
        }
        Some(buffer.into_shared())
    }

    fn encode_layers(&mut self, layers: &[Layer], target: Target) -> Option<(PixelBuffer, [Texture; 2])> {
        let buffer = match target {
            Target::Program => {
                let (w, h) = self.canvas;
                if self.out_pool.as_ref().is_none_or(|p| (p.width, p.height) != (w, h)) {
                    self.out_pool = BufferPool::new(w, h, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, ColorMatrix::Bt709);
                }
                self.out_pool.as_ref()?.next()?
            }
            Target::Preview(pw, ph) => self.preview_buffer(pw, ph)?,
        };
        let texture = buffer.texture()?;
        self.draw(layers, &texture, target.format())?;
        Some((buffer, [Plane::new(texture.clone(), PlaneKind::Luma), Plane::new(texture, PlaneKind::Chroma)]))
    }

    fn draw(&mut self, layers: &[Layer], target: &platform::d3d::Texture, format: Format) -> Option<()> {
        let (cw, ch) = (self.canvas.0 as f32, self.canvas.1 as f32);
        // Píxeles de destino por píxel de lienzo (para el antialias de las formas).
        let k = target.width() as f32 / cw.max(1.0);
        // Una capa de color opaco que cubre todo el destino tapa por completo las anteriores.
        let background = layers.iter().enumerate().rev().find_map(|(i, layer)| {
            let LayerContent::Color(rgb) = layer.content else { return None };
            (layer.opacity >= 1.0 && layer.fx.shadow.is_none() && layer.fx.shape.is_none() && layer.fx.person.is_none()
                && layer.x <= 0.0 && layer.y <= 0.0 && layer.x + layer.w >= cw && layer.y + layer.h >= ch)
                .then_some((i + 1, rgb))
        });
        let (first, rgb) = background.unwrap_or((0, 0));
        let mut prepared: Vec<DrawLayer> = Vec::with_capacity(layers.len());
        for layer in &layers[first..] {
            if layer.x >= cw || layer.y >= ch || layer.x + layer.w <= 0.0 || layer.y + layer.h <= 0.0 {
                continue;
            }
            let mut u = LayerUniforms {
                rect: [
                    layer.x / cw * 2.0 - 1.0,
                    1.0 - layer.y / ch * 2.0,
                    (layer.x + layer.w) / cw * 2.0 - 1.0,
                    1.0 - (layer.y + layer.h) / ch * 2.0,
                ],
                decode: [0.0, 1.0, 1.0, layer.opacity.clamp(0.0, 1.0)],
                region: layer.region,
                modes: [0, 1, 0, 0],
                quad: [layer.w * k, layer.h * k, 0.0, 0.0],
                fx: [0, 0, 0, i32::from(layer.region != FULL_REGION)],
                ..Default::default()
            };
            if let Some(shape) = layer.fx.shape {
                u.fx[0] = layer.fx.shadow.is_none() as i32;
                u.shape = [shape.w * k, shape.h * k, shape.radius * k, shape.border * k];
                u.border = [
                    ((shape.border_rgb >> 16) & 0xFF) as f32 / 255.0,
                    ((shape.border_rgb >> 8) & 0xFF) as f32 / 255.0,
                    (shape.border_rgb & 0xFF) as f32 / 255.0,
                    1.0,
                ];
            }
            if let Some((blur, alpha)) = layer.fx.shadow {
                u.fx[2] = 1;
                u.quad[2] = blur * k;
                u.quad[3] = alpha;
            }
            let person = layer.fx.person.as_ref().and_then(|mask| mask.texture()).map(|t| Plane::new(t, PlaneKind::Luma));
            if person.is_some() {
                u.fx[1] = 1;
            }
            match &layer.content {
                LayerContent::Color(rgb) => {
                    u.color = [
                        ((rgb >> 16) & 0xFF) as f32 / 255.0,
                        ((rgb >> 8) & 0xFF) as f32 / 255.0,
                        (rgb & 0xFF) as f32 / 255.0,
                        1.0,
                    ];
                    prepared.push(DrawLayer { uniforms: u, tex0: None, tex1: None, person });
                }
                LayerContent::Rendered([y, cbcr], format) => {
                    set_nv12(&mut u, format.matrix == ColorMatrix::Bt601, format.video_range, false);
                    prepared.push(DrawLayer { uniforms: u, tex0: Some(y.clone()), tex1: Some(cbcr.clone()), person: None });
                }
                LayerContent::Frame(LayerFrame::Raster(image)) => {
                    let plane = match image.texture.get() {
                        Some(plane) => plane.clone(),
                        None => {
                            let Some(texture) = image.buffer.texture() else { continue };
                            let plane = Plane::new(texture, PlaneKind::Bgra);
                            let _ = image.texture.set(plane.clone());
                            plane
                        }
                    };
                    u.modes[0] = 1;
                    prepared.push(DrawLayer { uniforms: u, tex0: Some(plane), tex1: None, person });
                }
                LayerContent::Frame(LayerFrame::Live(frame)) => {
                    let pixel_format = frame.pixel_format();
                    let p3 = frame.is_p3();
                    let Some(texture) = frame.texture() else { continue };
                    if pixel_format == kCVPixelFormatType_32BGRA {
                        u.modes[0] = 1;
                        u.modes[1] = 1 | (i32::from(p3) << 1);
                        prepared.push(DrawLayer { uniforms: u, tex0: Some(Plane::new(texture, PlaneKind::Bgra)), tex1: None, person });
                    } else if pixel_format == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                        || pixel_format == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
                    {
                        set_nv12(&mut u, is_bt601(frame), pixel_format == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, p3);
                        prepared.push(DrawLayer {
                            uniforms: u,
                            tex0: Some(Plane::new(texture.clone(), PlaneKind::Luma)),
                            tex1: Some(Plane::new(texture, PlaneKind::Chroma)),
                            person,
                        });
                    } else if !self.warned_format {
                        self.warned_format = true;
                        log::warn!("Formato de píxel no soportado en una fuente: {pixel_format:#x}");
                    }
                }
            }
        }
        self.reduce_strong_downscales(&mut prepared);
        let flags = (format.matrix == ColorMatrix::Bt709) as i32 | ((format.video_range as i32) << 1);
        let [y, cb, cr] = format.background(rgb);
        self.metal.gpu.draw_layers(target, [y as f32, cb as f32, cr as f32], flags, &prepared).then_some(())
    }

    /// Las texturas que se reducen más de 2,5× se sustituyen por una copia
    /// reducida por bloques hasta que quede 2× o menos (ver la versión de macOS).
    fn reduce_strong_downscales(&mut self, prepared: &mut [DrawLayer]) {
        let mut used = vec![false; self.reduced_pool.len()];
        for layer in prepared.iter_mut() {
            let uniforms = layer.uniforms;
            for slot in [&mut layer.tex0, &mut layer.tex1] {
                let Some(plane) = slot.as_ref() else { continue };
                let n = reduction_factor(downscale(&uniforms, plane));
                if n == 1 {
                    continue;
                }
                let (w, h) = (plane.width().div_ceil(n as u32), plane.height().div_ceil(n as u32));
                let free = self.reduced_pool.iter().enumerate().position(|(i, r)| {
                    !used[i] && r.kind == plane.kind && (r.width(), r.height()) == (w, h)
                });
                let ix = match free {
                    Some(ix) => ix,
                    None => {
                        let Some(created) = self.metal.gpu.plane_texture(plane.kind, w, h) else { continue };
                        self.reduced_pool.push(created);
                        used.push(false);
                        self.reduced_pool.len() - 1
                    }
                };
                used[ix] = true;
                let reduced = self.reduced_pool[ix].clone();
                if self.metal.gpu.reduce(plane, n as u32, &reduced) {
                    *slot = Some(reduced);
                }
            }
        }
        while self.reduced_pool.len() > REDUCED_POOL_MAX {
            let Some(ix) = used.iter().position(|u| !u) else { break };
            self.reduced_pool.remove(ix);
            used.remove(ix);
        }
    }
}
// ---------- Textos y tarjetas ----------

/// Tarjeta ya maquetada: sin rasterizador de textos no se maqueta ninguna.
pub(super) struct Card {
    /// Tamaño en píxeles, como en macOS (lo lee la columna del chat).
    pub(super) size: (f64, f64),
    never: Infallible,
}

impl Card {
    pub(super) fn pixel_size(&self) -> (f32, f32) {
        match self.never {}
    }
}

/// Sin AppKit no hay nada que hacer de uno en uno: el trabajo se hace tal cual.
pub(super) fn appkit_text<T>(work: impl FnOnce() -> T) -> T {
    work()
}

pub(super) fn text_card(_text: &str, _size: f32, _rgb: u32) -> Option<Card> {
    None
}

pub(super) fn countdown_card(_text: &str, _style: &CountdownStyle) -> Option<Card> {
    None
}

pub(super) fn chat_card(_chat: &ChatHighlight, _style: &ChatOverlayStyle, _max_width: f32) -> Option<Card> {
    None
}

pub(super) fn alert_card(_alert: &TwitchAlert, _style: &TwitchAlertStyle, _max_width: f32) -> Option<Card> {
    None
}

pub(super) fn message_card(
    _message: &ChatMessage,
    _style: &ChatFeed,
    _width: f64,
    _logo: Option<Infallible>,
) -> Option<Card> {
    None
}

pub(super) fn rasterize_card_with_pool(card: &Card, _cached_pool: &mut Option<BufferPool>) -> Option<PixelBuffer> {
    match card.never {}
}

pub(super) fn paint_card(_ctx: &Infallible, card: &Card) {
    match card.never {}
}

/// Imagen BGRA de un mensaje del chat: sin rasterizador no se dibuja ninguna.
pub(super) enum Bitmap {}

impl Bitmap {
    pub(super) fn draw(_width: usize, _height: usize, _paint: impl FnOnce(&Infallible)) -> Option<Self> {
        None
    }

    pub(super) fn width(&self) -> usize {
        match *self {}
    }

    pub(super) fn height(&self) -> usize {
        match *self {}
    }

    pub(super) fn row(&self, _y: usize) -> Option<&[u8]> {
        match *self {}
    }
}

/// Logos de las plataformas: sin decodificador de imágenes no hay ninguno.
#[derive(Default)]
pub(super) struct Logos;

impl Logos {
    pub(super) fn get(&mut self, _platform: Platform) -> Option<Infallible> {
        None
    }
}

// ---------- Imágenes y trabajo de fondo ----------

/// Tamaño en píxeles de una imagen en disco: sin decodificador no se puede leer.
pub fn image_size(_path: &str) -> Option<(f32, f32)> {
    None
}

/// Carga la imagen de archivo `path` y la manda por `tx` (en macOS, en una cola
/// serie). Sin decodificador de imágenes llega `None`, como un archivo que no se
/// puede leer.
pub(super) fn load_image_async(_path: String, tx: SyncSender<Option<PixelBuffer>>) {
    let _ = tx.send(None);
}

/// Trabajo de fondo sin plazo, como la cola global «utility» de GCD en macOS.
pub(super) fn utility_async(work: impl FnOnce() + Send + 'static) {
    platform::process::spawn_detached("midulive-utility", move || {
        platform::process::set_thread_qos(platform::process::ThreadQos::Utility);
        work();
    });
}

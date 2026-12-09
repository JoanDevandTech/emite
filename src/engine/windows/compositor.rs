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
use std::sync::LazyLock;
use std::sync::mpsc::{SendError, Sender, SyncSender, channel};

// ---------- GPU ----------

/// Sin GPU no hay texturas: no existe ningún valor de este tipo.
pub(super) type Texture = Infallible;

/// Recursos de la GPU (conserva el nombre de macOS). Sin backend en este
/// sistema no se pueden preparar.
#[derive(Clone)]
pub struct MetalResources {
    never: Infallible,
}

impl MetalResources {
    /// Como un Mac sin Metal: el motor marca el compositor como fallido y reintenta.
    pub fn prepare() -> Option<Self> {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| log::warn!("Aún no hay compositor de GPU en este sistema: la escena no se compone"));
        None
    }
}

/// Envío a la GPU pendiente de completar: sin GPU no se crea ninguno.
pub struct PendingRender {
    never: Infallible,
}

// Sin `MetalResources` no hay `Compositor`: estos métodos no llegan a
// ejecutarse (el `match` vacío lo comprueba el compilador).
impl Compositor {
    pub fn renderer(&self) -> crate::engine::gpu::Renderer {
        match self.metal.never {}
    }

    pub fn submit_frame(
        &mut self,
        _layers: &[Layer],
        _target: Target,
        _preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        match self.metal.never {}
    }

    pub fn submit_transition(
        &mut self,
        _first: &[Layer],
        _second: Option<&[Layer]>,
        _opacity: f32,
        _target: Target,
        _preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        match self.metal.never {}
    }

    pub fn complete_render(&mut self, pending: PendingRender) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        match pending.never {}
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

type Job = Box<dyn FnOnce() + Send>;

/// Prepara en otro hilo la imagen de archivo `path` y la manda por `tx`, de una
/// en una y en orden como la cola serie de macOS. Sin decodificador de imágenes
/// llega `None`, como un archivo que no se puede leer.
pub(super) fn load_image_async(path: String, tx: SyncSender<Option<PixelBuffer>>) {
    static QUEUE: LazyLock<Sender<Job>> = LazyLock::new(|| serial_queue("midulive-images"));
    let job: Job = Box::new(move || {
        log::warn!("No se puede cargar la imagen {path}: aún no hay decodificador de imágenes en este sistema");
        let _ = tx.send(None);
    });
    // Sin hilo (no se pudo crear), se hace aquí: mejor tarde que nunca.
    if let Err(SendError(job)) = QUEUE.send(job) {
        job();
    }
}

/// Un hilo que hace los trabajos que recibe de uno en uno y en orden.
fn serial_queue(name: &str) -> Sender<Job> {
    let (jobs, rx) = channel::<Job>();
    let spawned = std::thread::Builder::new().name(name.into()).spawn(move || {
        for job in rx {
            // El hook ya registra el pánico: la cola sigue con los demás.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        }
    });
    if let Err(e) = spawned {
        log::error!("No se pudo crear el hilo {name}: {e}; sus trabajos se harán en el hilo que los pida");
    }
    jobs
}

/// Trabajo de fondo sin plazo, como la cola global «utility» de GCD en macOS.
pub(super) fn utility_async(work: impl FnOnce() + Send + 'static) {
    platform::process::spawn_detached("midulive-utility", move || {
        platform::process::set_thread_qos(platform::process::ThreadQos::Utility);
        work();
    });
}

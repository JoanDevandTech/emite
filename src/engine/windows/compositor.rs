//! Gemelo de la parte de macOS del compositor: la escena se resuelve igual
//! (capas, animaciones, cachés), pero aún no hay GPU.
//!
//! `MetalResources::prepare` devuelve `None`, así que el motor se queda en
//! `Renderer::Failed` (como un Mac sin Metal) y no llega a crear ningún
//! `Compositor`: lo que sólo existe con GPU no se puede construir. Textos,
//! tarjetas e imágenes de archivo ya se rasterizan en la CPU (`text.rs`).

use super::*;
use std::convert::Infallible;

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
//
// Con DirectWrite, Direct2D y WIC (ver `text.rs`), con la maquetación de macOS.

#[path = "text.rs"]
mod text;
pub use self::text::image_size;
pub(super) use self::text::{
    Bitmap, Card, Logos, alert_card, appkit_text, chat_card, countdown_card, load_image_async, message_card,
    paint_card, rasterize_card_with_pool, text_card,
};

// ---------- Imágenes y trabajo de fondo ----------

/// Trabajo de fondo sin plazo, como la cola global «utility» de GCD en macOS.
pub(super) fn utility_async(work: impl FnOnce() + Send + 'static) {
    platform::process::spawn_detached("midulive-utility", move || {
        platform::process::set_thread_qos(platform::process::ThreadQos::Utility);
        work();
    });
}

//! Gemelo de `ui/main_view.rs` fuera de macOS, como hijo suyo para ver `MainView`
//! por dentro.

use super::MainView;
use crate::engine::sys::PixelBuffer;
use gpui_kit::*;
use std::cell::RefCell;
use std::sync::Arc;

impl MainView {
    /// Abre `live_pages` en el navegador predeterminado: lanzar Helium con
    /// `/usr/bin/open -a` sólo existe en macOS.
    pub(super) fn open_live_pages(&self, _window: &mut Window, cx: &mut Context<Self>) {
        for page in self.live_pages(cx) {
            cx.open_url(&page);
        }
    }
}

/// Imágenes ya subidas al atlas de GPUI, por buffer de preview. Hay como mucho
/// dos lienzos y cada uno pinta su último frame muchas veces: sólo se sube un
/// frame nuevo cuando llega, y el anterior se suelta del atlas.
const CACHED: usize = 4;

thread_local! {
    static IMAGES: RefCell<Vec<(PixelBuffer, Arc<RenderImage>)>> = const { RefCell::new(Vec::new()) };
}

/// Frame del preview. `paint_surface` (un CVPixelBuffer) sólo existe en el GPUI de
/// macOS: aquí se pinta como imagen BGRA, estirada al rectángulo como hace aquel.
pub(super) fn paint_frame(window: &mut Window, rect: Bounds<Pixels>, frame: &PixelBuffer) {
    let cached = IMAGES.with_borrow(|images| images.iter().find(|(f, _)| f == frame).map(|(_, image)| image.clone()));
    let image = match cached {
        Some(image) => image,
        None => {
            let Some(image) = render_image(frame) else { return };
            let evicted = IMAGES.with_borrow_mut(|images| {
                images.push((frame.clone(), image.clone()));
                (images.len() > CACHED).then(|| images.remove(0).1)
            });
            if let Some(old) = evicted {
                let _ = window.drop_image(old);
            }
            image
        }
    };
    if let Err(e) = window.paint_image(rect, rect, Corners::default(), image, 0, false) {
        log::warn!("No se pudo pintar el preview: {e}");
    }
}

fn render_image(frame: &PixelBuffer) -> Option<Arc<RenderImage>> {
    let (w, h) = (frame.width() as u32, frame.height() as u32);
    let mut bytes = frame.bgra_bytes()?;
    // El atlas espera alfa 255: el preview es opaco.
    for px in bytes.chunks_exact_mut(4) {
        px[3] = 255;
    }
    // GPUI guarda los bytes en un `RgbaImage`, pero los interpreta como BGRA.
    let buffer = image::RgbaImage::from_raw(w, h, bytes)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

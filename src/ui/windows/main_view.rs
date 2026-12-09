//! Gemelo de `ui/main_view.rs` fuera de macOS, como hijo suyo para ver `MainView`
//! por dentro.

use super::MainView;
use crate::engine::sys::PixelBuffer;
use gpui_kit::*;

impl MainView {
    /// Abre `live_pages` en el navegador predeterminado: lanzar Helium con
    /// `/usr/bin/open -a` sólo existe en macOS.
    pub(super) fn open_live_pages(&self, _window: &mut Window, cx: &mut Context<Self>) {
        for page in self.live_pages(cx) {
            cx.open_url(&page);
        }
    }
}

/// Frame del preview. `paint_surface` (un CVPixelBuffer) sólo existe en el GPUI de
/// macOS: hasta que haya otra forma de pintarlo, el preview se queda vacío.
pub(super) fn paint_frame(_window: &mut Window, _rect: Bounds<Pixels>, _frame: &PixelBuffer) {}

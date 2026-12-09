//! Gemelo de `ui/mod.rs` fuera de macOS: los atajos van con Ctrl y, como no hay
//! barra de menús del sistema, los menús se abren desde la barra superior.
//!
//! `main_view.rs` de esta carpeta es otro gemelo (hijo de `ui::main_view`), no un
//! submódulo de este.

use gpui_kit::component::{GlobalState, StyledExt as _};
use gpui_kit::component::menu::AppMenuBar;
use gpui_kit::prelude::*;
use gpui_kit::*;

pub fn mac_or<T>(_mac: T, other: T) -> T {
    other
}

/// `KeyBinding` para la lista de `bind_keys`: misma firma, con Ctrl donde macOS
/// usa ⌘ (aquí «cmd» sería la tecla Windows).
pub struct KeyBinding;

impl KeyBinding {
    pub fn new<A: Action>(keystrokes: &'static str, action: A, context: Option<&str>) -> gpui_kit::KeyBinding {
        // `KeyBinding::new` pide `&'static str`; los atajos se registran una vez al arrancar.
        gpui_kit::KeyBinding::new(keystrokes.replace("cmd-", "ctrl-").leak(), action, context)
    }
}

/// Atajos que sólo hacen falta aquí. En macOS ⇧⌘Z dentro de un campo de texto es
/// del campo; aquí los campos rehacen con Ctrl+Y y, sin esto, Ctrl+Mayús+Z dentro
/// de uno llegaría al «Rehacer» de la ventana.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([gpui_kit::KeyBinding::new("ctrl-shift-z", gpui_kit::component::input::Redo, Some("Input"))]);
}

/// Barra de menús de gpui-component, una para toda la app.
struct AppMenus(Entity<AppMenuBar>);

impl Global for AppMenus {}

/// GPUI sólo guarda los menús de `cx.set_menus` y no los dibuja: se pasan a la
/// `AppMenuBar`, que los vuelve a leer al cambiar el idioma.
pub fn menus_changed(cx: &mut App) {
    let menus = cx.get_menus().unwrap_or_default();
    GlobalState::global_mut(cx).set_app_menus(menus);
    match cx.try_global::<AppMenus>().map(|menus| menus.0.clone()) {
        Some(bar) => bar.update(cx, |bar, cx| bar.reload(cx)),
        None => {
            let bar = AppMenuBar::new(cx);
            cx.set_global(AppMenus(bar));
        }
    }
}

/// Nombre de la app en la barra superior. Con menús, es la propia barra de menús:
/// el primero se llama «Emite» y lleva Acerca de, Ajustes y Salir.
pub fn app_title(cx: &App) -> AnyElement {
    match cx.try_global::<AppMenus>() {
        Some(menus) => div().flex().items_center().child(menus.0.clone()).into_any_element(),
        None => div().font_bold().text_sm().child("Emite").into_any_element(),
    }
}

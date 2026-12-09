//! Gemelo de `input` fuera de macOS: todavía no se capturan los botones extra
//! del ratón. El gancho existe pero no recibe pulsaciones y el permiso consta
//! como no concedido, así que la interfaz lo muestra como no disponible.

/// Primer botón que se puede asignar (la rueda). Los anteriores son los principales.
pub const FIRST_EXTRA_BUTTON: i64 = 2;

/// Captura de los botones extra del ratón. Sin backend: no notifica nada.
pub struct MouseButtonHook {
    _private: (),
}

impl MouseButtonHook {
    /// `on_press` no se llama nunca hasta que haya backend.
    pub fn start(_on_press: impl Fn(i64) + Send + 'static) -> Self {
        log::info!("Captura de botones del ratón no disponible en esta plataforma");
        Self { _private: () }
    }

    /// Botones que se capturan (sin efecto todavía).
    pub fn set_buttons(&self, _buttons: impl IntoIterator<Item = i64>) {}

    /// Modo aprendizaje (sin efecto todavía).
    pub fn set_learning(&self, _on: bool) {}
}

/// Sin backend no hay captura posible: consta como no concedido.
pub fn has_permission() -> bool {
    false
}

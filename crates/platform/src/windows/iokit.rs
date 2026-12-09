//! Gemelo de `iokit` fuera de macOS: sin estadísticas de la GPU todavía.

/// Uso de la GPU en porcentaje. Sin backend: desconocido.
pub fn accelerator_utilization(_registry_id: Option<u64>) -> Option<f32> {
    None
}

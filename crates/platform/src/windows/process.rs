//! Gemelo de `process` fuera de macOS: hilos con nombre y, de momento, sin
//! medidas del proceso ni QoS (valores neutros de «no disponible»).
//!
//! `Activity` no tiene gemelo: su constructor recibe tipos de Foundation.

use std::sync::{Arc, Mutex};

/// Ejecuta `work` en un hilo propio llamado `name` (con captura de pánicos).
/// Si el sistema no puede crear más hilos se ejecuta aquí: sin cola global,
/// es mejor bloquear un momento que perder el cierre de sesiones nativas.
pub fn spawn_detached(name: &str, work: impl FnOnce() + Send + 'static) {
    let clean: String = name.chars().filter(|&c| c != '\0').collect();
    let slot = Arc::new(Mutex::new(Some(work)));
    let inner = slot.clone();
    let spawned = std::thread::Builder::new().name(clean).spawn(move || {
        let work = inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(work) = work {
            catch(work);
        }
    });
    if let Err(e) = spawned {
        log::error!("No se pudo crear el hilo {name}: {e}; se ejecuta en el hilo actual");
        let work = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(work) = work {
            catch(work);
        }
    }
}

/// Un pánico ya queda registrado por el hook: no debe tumbar la emisión.
fn catch(work: impl FnOnce()) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
}

/// Segundos de CPU del proceso. Sin backend todavía: 0.
pub fn cpu_time_secs() -> f64 {
    0.0
}

/// Clase de calidad de servicio (QoS) de un hilo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadQos {
    /// Plazos de cada frame o bloque de audio: núcleos de rendimiento y
    /// temporizadores sin holgura (un `sleep` despierta a su hora).
    UserInteractive,
    /// Trabajo que alguien espera (decodificar vídeo, enviar a la red).
    UserInitiated,
    /// Trabajo de fondo sin plazo estricto.
    Utility,
}

/// Fija la QoS del hilo actual. Sin backend todavía: siempre `false`.
pub fn set_thread_qos(_qos: ThreadQos) -> bool {
    false
}

/// Memoria física del proceso, en bytes. Sin backend todavía.
pub fn phys_footprint() -> Option<u64> {
    None
}

/// `sysctl` sólo existe en macOS.
pub fn sysctl_string(_name: &str) -> Option<String> {
    None
}

/// `sysctl` sólo existe en macOS.
pub fn sysctl_u64(_name: &str) -> Option<u64> {
    None
}

/// Bytes libres para el usuario en el volumen de `dir`. Sin backend todavía:
/// `None`, y la grabación no vigila el espacio libre.
pub fn free_disk_bytes(_dir: &std::path::Path) -> Option<u64> {
    None
}

/// Idiomas preferidos del usuario (códigos BCP 47), del más preferido al menos.
/// Sin backend todavía: ninguno, y la app queda en inglés.
pub fn preferred_languages() -> Vec<String> {
    Vec::new()
}

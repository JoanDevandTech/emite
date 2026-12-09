//! COM en el apartamento multihilo (MTA) para WASAPI y Media Foundation.

use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoIncrementMTAUsage, CoInitializeEx, CoUninitialize};

/// Mantiene vivo el MTA del proceso (una vez, para siempre): así un objeto
/// creado en él sigue siendo válido aunque el hilo que lo creó salga del MTA,
/// y cualquier hilo sin COM inicializado lo usa de forma implícita.
fn keep_mta() {
    static KEPT: std::sync::Once = std::sync::Once::new();
    KEPT.call_once(|| {
        // SAFETY: sin requisitos; la «cookie» no se devuelve nunca a propósito.
        if let Err(e) = unsafe { CoIncrementMTAUsage() } {
            log::warn!("COM: no se pudo fijar el MTA del proceso: {}", e.message());
        }
    });
}

/// El hilo actual en el MTA mientras viva el guardián. Si el hilo ya estaba en
/// un STA (el de la interfaz), se sigue en él: los objetos de audio admiten los dos.
pub(crate) struct Mta {
    joined: bool,
    _thread: std::marker::PhantomData<*const ()>,
}

impl Mta {
    pub(crate) fn enter() -> Self {
        keep_mta();
        // SAFETY: se equilibra en `drop` sólo si tuvo éxito (S_OK o S_FALSE).
        let joined = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        Self { joined, _thread: std::marker::PhantomData }
    }
}

impl Drop for Mta {
    fn drop(&mut self) {
        if self.joined {
            // SAFETY: equilibra el `CoInitializeEx` correcto de `enter` en el mismo hilo
            // (el guardián no es `Send`: no puede cambiar de hilo).
            unsafe { CoUninitialize() };
        }
    }
}

impl Mta {
    /// Para hilos ajenos que llaman a menudo (el del mezclador con el AAC): se
    /// unen al MTA una vez y no salen (salir y volver en cada bloque cuesta).
    pub(crate) fn stay() {
        thread_local!(static JOINED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
        JOINED.with(|joined| {
            if !joined.replace(true) {
                std::mem::forget(Self::enter());
            }
        });
    }
}

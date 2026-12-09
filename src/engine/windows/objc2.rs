//! Gemelo mínimo del crate `objc2` fuera de macOS: sólo `rc::autoreleasepool`,
//! para que el código compartido que lo llama compile sin cambios.

pub mod rc {
    /// Sin Objective-C no hay objetos autoliberados que vaciar: sólo ejecuta `f`.
    pub fn autoreleasepool<T>(f: impl FnOnce(AutoreleasePool) -> T) -> T {
        f(AutoreleasePool(()))
    }

    /// Mismo nombre que en `objc2`; aquí no guarda nada.
    pub struct AutoreleasePool(());
}

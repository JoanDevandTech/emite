//! Gemelo de lo que `obs_import.rs` sólo tiene en macOS.

use super::ObsDisplay;

/// Pantallas conectadas. Sin backend todavía: ninguna (cada captura de
/// pantalla de OBS lo deja anotado en el informe).
pub(super) fn system_displays() -> Vec<ObsDisplay> {
    Vec::new()
}

/// ¿Hay otra instancia de Midulive (la app, no esta orden) en marcha? Sin
/// `pgrep`, se pregunta a `tasklist` (CSV sin cabecera: «"imagen","pid",…»).
pub(super) fn app_running() -> bool {
    let own = std::process::id().to_string();
    std::process::Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq midulive.exe", "/FO", "CSV", "/NH"])
        .output()
        .map(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|line| line.split(',').nth(1))
                .map(|pid| pid.trim().trim_matches('"'))
                .any(|pid| !pid.is_empty() && pid != own)
        })
        .unwrap_or(false)
}

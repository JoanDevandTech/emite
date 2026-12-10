//! Captura de pantallas y ventanas con Windows.Graphics.Capture.
//!
//! Cada fotograma se copia en la GPU a una textura propia (un anillo de tres) y
//! se cierra en el acto: así el pool de captura nunca se queda sin búferes y el
//! compositor puede leer la copia el tiempo que necesite.
//!
//! Lo que se midió en la máquina de pruebas y explica las decisiones:
//! - sólo llegan fotogramas cuando la pantalla cambia: quien consume debe
//!   conservar el último;
//! - con el `MinUpdateInterval` por defecto (16 ms) llegan unos 45 fps irregulares;
//!   con 1 ms llega la cadencia real del contenido. Se fija a 1 ms y el
//!   compositor muestrea a su propio ritmo.

use std::sync::Mutex;

use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetWindowLongW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, IInspectable, Interface};

use crate::d3d::{Gpu, Texture};

/// Una pantalla conectada.
#[derive(Clone, Debug)]
pub struct Monitor {
    /// Nombre GDI estable mientras no cambie la conexión, por ejemplo `\\.\DISPLAY1`.
    pub id: String,
    /// El número de ese nombre (1 en `\\.\DISPLAY1`).
    pub number: u32,
    /// Ruta del dispositivo del monitor: no cambia aunque cambie el nombre GDI.
    pub uuid: String,
    /// Nombre del monitor («DELL U2723QE»); vacío si el sistema no lo da.
    pub name: String,
    /// Posición y tamaño en el escritorio, en píxeles físicos.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    handle: isize,
}

/// Una ventana de nivel superior que se puede capturar.
#[derive(Clone, Debug)]
pub struct Window {
    pub id: u64,
    pub title: String,
    pub pid: u32,
    /// Nombre del ejecutable sin extensión.
    pub app: String,
    pub width: u32,
    pub height: u32,
}

/// Nombre del ejecutable de un proceso, sin carpeta ni extensión.
fn process_name(pid: u32) -> String {
    // SAFETY: el identificador de proceso se cierra antes de salir; el búfer tiene el
    // tamaño que se declara.
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(process);
        if !ok {
            return String::new();
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        std::path::Path::new(&path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

/// Nombre y ruta de dispositivo de cada monitor activo, por su nombre GDI.
fn monitor_names() -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    // SAFETY: los arrays tienen el tamaño que devuelve el propio sistema; cada
    // consulta lleva su cabecera con el tamaño de la estructura.
    unsafe {
        let (mut paths, mut modes) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths, &mut modes).is_err() {
            return out;
        }
        let mut path_info = vec![DISPLAYCONFIG_PATH_INFO::default(); paths as usize];
        let mut mode_info = vec![DISPLAYCONFIG_MODE_INFO::default(); modes as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut paths, path_info.as_mut_ptr(), &mut modes, mode_info.as_mut_ptr(), None).is_err() {
            return out;
        }
        for path in &path_info[..paths as usize] {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            source.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            source.header.adapterId = path.sourceInfo.adapterId;
            source.header.id = path.sourceInfo.id;
            let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            target.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            target.header.size = size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            target.header.adapterId = path.targetInfo.adapterId;
            target.header.id = path.targetInfo.id;
            if DisplayConfigGetDeviceInfo(&mut source.header) != 0 || DisplayConfigGetDeviceInfo(&mut target.header) != 0 {
                continue;
            }
            let text = |s: &[u16]| String::from_utf16_lossy(&s[..s.iter().position(|c| *c == 0).unwrap_or(s.len())]);
            out.push((text(&source.viewGdiDeviceName), text(&target.monitorFriendlyDeviceName), text(&target.monitorDevicePath)));
        }
    }
    out
}

/// Pantallas conectadas, la principal primero.
pub fn monitors() -> Vec<Monitor> {
    unsafe extern "system" fn add(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        // SAFETY: `data` es el puntero al `Vec` que pasa `monitors` y vive durante la enumeración.
        let list = unsafe { &mut *(data.0 as *mut Vec<Monitor>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: estructura del tamaño declarado.
        if unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }.as_bool() {
            let r = info.monitorInfo.rcMonitor;
            let len = info.szDevice.iter().position(|c| *c == 0).unwrap_or(info.szDevice.len());
            let id = String::from_utf16_lossy(&info.szDevice[..len]);
            let number = id.trim_start_matches(|c: char| !c.is_ascii_digit()).parse().unwrap_or(0);
            list.push(Monitor {
                id,
                number,
                uuid: String::new(),
                name: String::new(),
                x: r.left,
                y: r.top,
                width: (r.right - r.left).max(0) as u32,
                height: (r.bottom - r.top).max(0) as u32,
                primary: info.monitorInfo.dwFlags & 1 != 0,
                handle: monitor.0 as isize,
            });
        }
        true.into()
    }
    let mut list: Vec<Monitor> = Vec::new();
    // SAFETY: la devolución de llamada sólo usa `list`, que sobrevive a la llamada.
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(add), LPARAM(&mut list as *mut _ as isize));
    }
    let names = monitor_names();
    for monitor in &mut list {
        if let Some((_, name, path)) = names.iter().find(|(gdi, ..)| *gdi == monitor.id) {
            monitor.name = name.clone();
            monitor.uuid = path.clone();
        }
    }
    list.sort_by_key(|m| !m.primary);
    list
}

/// Ventanas visibles con título, en orden Z (la de delante primero). Excluye las
/// del propio proceso y las de herramientas.
pub fn windows() -> Vec<Window> {
    unsafe extern "system" fn add(hwnd: HWND, data: LPARAM) -> BOOL {
        // SAFETY: `data` es el puntero al `Vec` que pasa `windows` y vive durante la enumeración.
        let list = unsafe { &mut *(data.0 as *mut Vec<Window>) };
        // SAFETY: consultas sobre una ventana que nos da el propio sistema.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return true.into();
            }
            if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
                return true.into();
            }
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return true.into();
            }
            let mut buf = vec![0u16; len as usize + 1];
            let n = GetWindowTextW(hwnd, &mut buf);
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == std::process::id() {
                return true.into();
            }
            let mut rect = RECT::default();
            let _ = GetWindowRect(hwnd, &mut rect);
            list.push(Window {
                id: hwnd.0 as u64,
                title: String::from_utf16_lossy(&buf[..n.max(0) as usize]),
                pid,
                app: process_name(pid),
                width: (rect.right - rect.left).max(0) as u32,
                height: (rect.bottom - rect.top).max(0) as u32,
            });
        }
        true.into()
    }
    let mut list: Vec<Window> = Vec::new();
    // SAFETY: la devolución de llamada sólo usa `list`, que sobrevive a la llamada.
    unsafe {
        let _ = EnumWindows(Some(add), LPARAM(&mut list as *mut _ as isize));
    }
    list
}

/// Qué capturar.
#[derive(Clone, Debug)]
pub enum Target {
    /// Pantalla por su nombre GDI (`Monitor::id`).
    Monitor(String),
    /// Ventana por su identificador (`Window::id`).
    Window(u64),
}

/// Recibe cada fotograma: una textura BGRA propia (válida hasta que llegan tres
/// fotogramas más) y el instante en que el compositor del sistema lo dibujó, en
/// unidades de 100 ns del reloj QPC.
pub type FrameSink = Box<dyn Fn(Texture, i64) + Send + Sync + 'static>;

/// Captura en marcha. Se detiene al soltarla.
pub struct Capture {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    token: i64,
}

// SAFETY: los objetos de Windows.Graphics.Capture son ágiles (se pueden usar desde
// cualquier hilo); el pool se crea con `CreateFreeThreaded`.
unsafe impl Send for Capture {}
unsafe impl Sync for Capture {}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// ¿Está disponible Windows.Graphics.Capture?
pub fn supported() -> bool {
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

impl Capture {
    pub fn start(gpu: &Gpu, target: &Target, cursor: bool, sink: FrameSink) -> Result<Capture, String> {
        Self::start_inner(gpu, target, cursor, sink).map_err(|e| e.message().to_string())
    }

    fn start_inner(gpu: &Gpu, target: &Target, cursor: bool, sink: FrameSink) -> windows::core::Result<Capture> {
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        // SAFETY: identificadores de pantalla o ventana obtenidos del sistema; si ya no
        // existen, la llamada devuelve un error.
        let item: GraphicsCaptureItem = unsafe {
            match target {
                Target::Monitor(id) => {
                    let monitor = monitors()
                        .into_iter()
                        .find(|m| &m.id == id)
                        .ok_or_else(|| windows::core::Error::new(windows::Win32::Foundation::E_INVALIDARG, "pantalla no encontrada"))?;
                    interop.CreateForMonitor(HMONITOR(monitor.handle as _))?
                }
                Target::Window(id) => interop.CreateForWindow(HWND(*id as _))?,
            }
        };
        Self::start_item(gpu, &item, cursor, sink)
    }

    /// Captura un elemento ya creado (el visual de una página web, en `web`).
    pub(crate) fn start_item(gpu: &Gpu, item: &GraphicsCaptureItem, cursor: bool, sink: FrameSink) -> windows::core::Result<Capture> {
        let dxgi: IDXGIDevice = gpu.device().cast()?;
        // SAFETY: dispositivo DXGI válido del mismo proceso.
        let d3d: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
        let size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&d3d, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
        let session = pool.CreateCaptureSession(item)?;
        let _ = session.SetIsCursorCaptureEnabled(cursor);
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000 });

        let state = Mutex::new(Ring { gpu: gpu.clone(), d3d, size, textures: Vec::new(), next: 0 });
        let handler = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
            let Some(pool) = pool.as_ref() else { return Ok(()) };
            let Ok(frame) = pool.TryGetNextFrame() else { return Ok(()) };
            let time = frame.SystemRelativeTime().map_or(0, |t| t.Duration);
            let content = frame.ContentSize().ok();
            let copied = (|| -> windows::core::Result<Option<Texture>> {
                let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
                // SAFETY: la superficie del fotograma es una textura D3D11 de nuestro dispositivo.
                let source = Texture::wrap(unsafe { access.GetInterface::<ID3D11Texture2D>()? });
                let Ok(mut ring) = state.lock() else { return Ok(None) };
                // La ventana o la pantalla cambió de tamaño: se recrea el pool a la nueva medida.
                if let Some(content) = content
                    && (content.Width != ring.size.Width || content.Height != ring.size.Height)
                    && content.Width > 0
                    && content.Height > 0
                {
                    ring.size = content;
                    ring.textures.clear();
                    let _ = pool.Recreate(&ring.d3d, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, content);
                    return Ok(None);
                }
                Ok(ring.copy(&source))
            })();
            let _ = frame.Close();
            if let Ok(Some(texture)) = copied {
                sink(texture, time);
            }
            Ok(())
        });
        let token = pool.FrameArrived(&handler)?;
        session.StartCapture()?;
        Ok(Capture { session, pool, token })
    }
}

/// Anillo de texturas propias donde se copian los fotogramas.
struct Ring {
    // `d3d` es un objeto WinRT ágil: se puede usar desde cualquier hilo.
    gpu: Gpu,
    d3d: IDirect3DDevice,
    size: SizeInt32,
    textures: Vec<Texture>,
    next: usize,
}

// SAFETY: `IDirect3DDevice` es ágil (WinRT) y el resto de campos ya son `Send`.
unsafe impl Send for Ring {}

impl Ring {
    fn copy(&mut self, source: &Texture) -> Option<Texture> {
        if self.textures.first().is_none_or(|t| t.width() != source.width() || t.height() != source.height()) {
            self.textures = (0..3).filter_map(|_| self.gpu.bgra_texture(source.width(), source.height())).collect();
        }
        let target = self.textures.get(self.next % self.textures.len().max(1))?.clone();
        self.next = self.next.wrapping_add(1);
        self.gpu.copy(&target, source);
        Some(target)
    }
}

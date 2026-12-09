//! Direct3D 11 en Windows: el dispositivo que comparten captura, composición y
//! codificación, sus texturas y la conversión de BGRA a NV12 en la GPU.
//!
//! Un único dispositivo, creado sobre la GPU de alto rendimiento: en un portátil
//! con dos GPU, captura, composición y NVENC trabajan así en la misma y nada
//! cruza de una a otra. Lleva activada la protección multihilo de D3D11 porque
//! lo usan a la vez el hilo de captura, el del compositor y el de Media Foundation.

use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Foundation::{HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, PCSTR, s};

/// El dispositivo D3D11 de la aplicación. Barato de clonar.
#[derive(Clone)]
pub struct Gpu(Arc<GpuInner>);

struct GpuInner {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    name: String,
    luid: LUID,
    /// Sombreadores y estados de la conversión, creados la primera vez que se usan.
    shaders: OnceLock<Option<Shaders>>,
    /// Serializa las secuencias de varias llamadas sobre el contexto inmediato
    /// (la protección de D3D11 sólo cubre cada llamada por separado).
    draw: Mutex<()>,
}

impl Gpu {
    /// El dispositivo compartido de la aplicación, creado la primera vez. `None` si
    /// no hay ninguna GPU con Direct3D 11 (se informa en el registro).
    pub fn shared() -> Option<Gpu> {
        static GPU: OnceLock<Option<Gpu>> = OnceLock::new();
        GPU.get_or_init(|| match Gpu::create() {
            Ok(gpu) => {
                log::info!("GPU: {} (Direct3D 11)", gpu.name());
                Some(gpu)
            }
            Err(e) => {
                log::error!("No se pudo crear el dispositivo Direct3D 11: {e}");
                None
            }
        })
        .clone()
    }

    fn create() -> windows::core::Result<Gpu> {
        // SAFETY: llamadas FFI con argumentos válidos; los resultados son punteros COM
        // con conteo de referencias que gestiona windows-rs.
        unsafe {
            let factory: IDXGIFactory6 = CreateDXGIFactory1()?;
            let adapter: IDXGIAdapter1 = factory.EnumAdapterByGpuPreference(0, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE)?;
            let desc = adapter.GetDesc1()?;
            let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device: ID3D11Device = device.ok_or_else(windows::core::Error::empty)?;
            let context: ID3D11DeviceContext = context.ok_or_else(windows::core::Error::empty)?;
            let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            let len = desc.Description.iter().position(|c| *c == 0).unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..len]);
            Ok(Gpu(Arc::new(GpuInner {
                device,
                context,
                name,
                luid: desc.AdapterLuid,
                shaders: OnceLock::new(),
                draw: Mutex::new(()),
            })))
        }
    }

    pub fn name(&self) -> &str {
        &self.0.name
    }

    /// LUID del adaptador, para elegir el codificador de esta misma GPU.
    pub fn luid(&self) -> (u32, i32) {
        (self.0.luid.LowPart, self.0.luid.HighPart)
    }

    pub(crate) fn device(&self) -> &ID3D11Device {
        &self.0.device
    }

    pub(crate) fn context(&self) -> &ID3D11DeviceContext {
        &self.0.context
    }

    /// Textura NV12 como las que consume el codificador: se dibuja en ella por planos.
    pub fn nv12_texture(&self, width: u32, height: u32) -> Option<Texture> {
        self.texture(width & !1, height & !1, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0)
    }

    /// Textura BGRA en la que se puede dibujar y que se puede muestrear.
    pub fn bgra_texture(&self, width: u32, height: u32) -> Option<Texture> {
        self.texture(width, height, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0)
    }

    fn texture(&self, width: u32, height: u32, format: DXGI_FORMAT, bind: i32) -> Option<Texture> {
        if !(1..=16384).contains(&width) || !(1..=16384).contains(&height) {
            return None;
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: la descripción es válida y vive durante la llamada.
        unsafe { self.0.device.CreateTexture2D(&desc, None, Some(&mut texture)) }.ok()?;
        Some(Texture { texture: texture?, width, height, format })
    }

    /// Copia `source` en `target` (mismo tamaño y formato) en la GPU.
    pub fn copy(&self, target: &Texture, source: &Texture) {
        // SAFETY: dos texturas del mismo dispositivo; D3D11 comprueba tamaño y formato.
        unsafe { self.0.context.CopyResource(&target.texture, &source.texture) };
    }

    /// Rellena `target` (NV12) con negro de rango vídeo.
    pub fn clear_nv12(&self, target: &Texture) -> bool {
        let Some(views) = nv12_views(&self.0.device, target) else { return false };
        let _guard = self.0.draw.lock();
        // SAFETY: vistas válidas de una textura de este dispositivo.
        unsafe {
            self.0.context.ClearRenderTargetView(&views[0], &[16.0 / 255.0, 0.0, 0.0, 0.0]);
            self.0.context.ClearRenderTargetView(&views[1], &[128.0 / 255.0, 128.0 / 255.0, 0.0, 0.0]);
        }
        true
    }

    /// Dibuja `source` (BGRA) en el rectángulo `dest` de `target` (NV12), escalado
    /// con filtro bilineal y convertido a YCbCr BT.709 de rango vídeo. `dest` va en
    /// píxeles del destino: (x, y, ancho, alto). `opacity` mezcla con lo que ya hay.
    pub fn draw_bgra_into_nv12(&self, target: &Texture, source: &Texture, dest: (f32, f32, f32, f32), opacity: f32) -> bool {
        let Some(shaders) = self.0.shaders.get_or_init(|| Shaders::create(&self.0.device)).as_ref() else {
            return false;
        };
        let Some(views) = nv12_views(&self.0.device, target) else { return false };
        let Some(srv) = srv(&self.0.device, source, DXGI_FORMAT_B8G8R8A8_UNORM) else { return false };
        let ctx = &self.0.context;
        let _guard = self.0.draw.lock();
        let (x, y, w, h) = dest;
        // SAFETY: todos los objetos son de este dispositivo y viven durante las llamadas.
        unsafe {
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&shaders.vs, None);
            ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
            ctx.PSSetSamplers(0, Some(&[Some(shaders.sampler.clone())]));
            ctx.RSSetState(&shaders.raster);
            ctx.OMSetBlendState(&shaders.blend, Some(&[opacity; 4]), u32::MAX);
            // Luma a tamaño completo; croma a la mitad en cada dimensión.
            for (plane, (ps, scale)) in [(&shaders.ps_y, 1.0f32), (&shaders.ps_uv, 0.5)].into_iter().enumerate() {
                let viewport = D3D11_VIEWPORT {
                    TopLeftX: x * scale,
                    TopLeftY: y * scale,
                    Width: w * scale,
                    Height: h * scale,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                };
                ctx.RSSetViewports(Some(&[viewport]));
                ctx.OMSetRenderTargets(Some(&[Some(views[plane].clone())]), None);
                ctx.PSSetShader(ps, None);
                ctx.Draw(3, 0);
            }
            ctx.OMSetRenderTargets(None, None);
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.Flush();
        }
        true
    }

    /// Lee una imagen BGRA pequeña de `source` (NV12 o BGRA) para la vista previa:
    /// `width` x `height`, filas sin relleno. Bloquea hasta que la GPU termina.
    pub fn read_preview(&self, source: &Texture, width: u32, height: u32) -> Option<Vec<u8>> {
        let Some(shaders) = self.0.shaders.get_or_init(|| Shaders::create(&self.0.device)).as_ref() else {
            return None;
        };
        let small = self.bgra_texture(width, height)?;
        let rtv = rtv(&self.0.device, &small, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        let ctx = &self.0.context;
        let staging = {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut t = None;
            // SAFETY: descripción válida.
            unsafe { self.0.device.CreateTexture2D(&desc, None, Some(&mut t)) }.ok()?;
            t?
        };
        let (srvs, ps) = if source.format == DXGI_FORMAT_NV12 {
            let y = srv(&self.0.device, source, DXGI_FORMAT_R8_UNORM)?;
            let uv = srv(&self.0.device, source, DXGI_FORMAT_R8G8_UNORM)?;
            ([Some(y), Some(uv)], &shaders.ps_nv12_to_rgb)
        } else {
            ([Some(srv(&self.0.device, source, DXGI_FORMAT_B8G8R8A8_UNORM)?), None], &shaders.ps_copy)
        };
        let _guard = self.0.draw.lock();
        // SAFETY: objetos de este dispositivo; el mapa se lee dentro de sus límites
        // (filas de `RowPitch` bytes, `height` filas) y se libera antes de salir.
        unsafe {
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&shaders.vs, None);
            ctx.PSSetShader(ps, None);
            ctx.PSSetShaderResources(0, Some(&srvs));
            ctx.PSSetSamplers(0, Some(&[Some(shaders.sampler.clone())]));
            ctx.RSSetState(&shaders.raster);
            ctx.OMSetBlendState(None, None, u32::MAX);
            let viewport =
                D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: width as f32, Height: height as f32, MinDepth: 0.0, MaxDepth: 1.0 };
            ctx.RSSetViewports(Some(&[viewport]));
            ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
            ctx.Draw(3, 0);
            ctx.OMSetRenderTargets(None, None);
            ctx.PSSetShaderResources(0, Some(&[None, None]));
            ctx.CopyResource(&staging, &small.texture);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map)).ok()?;
            let row = width as usize * 4;
            let mut out = Vec::with_capacity(row * height as usize);
            for y in 0..height as usize {
                let p = map.pData.cast::<u8>().add(y * map.RowPitch as usize);
                out.extend_from_slice(std::slice::from_raw_parts(p, row));
            }
            ctx.Unmap(&staging, 0);
            Some(out)
        }
    }
}

/// Una textura de la GPU. Barata de clonar (conteo de referencias).
#[derive(Clone)]
pub struct Texture {
    pub(crate) texture: ID3D11Texture2D,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl std::fmt::Debug for Texture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Texture").field("width", &self.width).field("height", &self.height).field("format", &self.format.0).finish()
    }
}

impl Texture {
    pub(crate) fn wrap(texture: ID3D11Texture2D) -> Texture {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `GetDesc` sólo escribe en la estructura.
        unsafe { texture.GetDesc(&mut desc) };
        Texture { texture, width: desc.Width, height: desc.Height, format: desc.Format }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn is_nv12(&self) -> bool {
        self.format == DXGI_FORMAT_NV12
    }

    /// Identidad de la textura (dos clones de la misma son iguales).
    pub fn same(&self, other: &Texture) -> bool {
        self.texture.as_raw() == other.texture.as_raw()
    }
}

fn rtv(device: &ID3D11Device, texture: &Texture, format: DXGI_FORMAT) -> Option<ID3D11RenderTargetView> {
    let desc = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 } },
    };
    let mut view = None;
    // SAFETY: descripción válida para una textura de este dispositivo.
    unsafe { device.CreateRenderTargetView(&texture.texture, Some(&desc), Some(&mut view)) }.ok()?;
    view
}

fn srv(device: &ID3D11Device, texture: &Texture, format: DXGI_FORMAT) -> Option<ID3D11ShaderResourceView> {
    let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 } },
    };
    let mut view = None;
    // SAFETY: descripción válida para una textura de este dispositivo.
    unsafe { device.CreateShaderResourceView(&texture.texture, Some(&desc), Some(&mut view)) }.ok()?;
    view
}

/// Vistas de dibujo de los dos planos de una textura NV12: luma (R8) y croma (R8G8).
fn nv12_views(device: &ID3D11Device, texture: &Texture) -> Option<[ID3D11RenderTargetView; 2]> {
    Some([rtv(device, texture, DXGI_FORMAT_R8_UNORM)?, rtv(device, texture, DXGI_FORMAT_R8G8_UNORM)?])
}

const HLSL: &str = r#"
Texture2D src : register(t0);
Texture2D src_uv : register(t1);
SamplerState samp : register(s0);
struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
VSOut vs(uint id : SV_VertexID) {
    VSOut o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.pos = float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
    o.uv = uv;
    return o;
}
// BT.709, rango vídeo.
float ps_y(VSOut i) : SV_Target {
    float3 c = src.Sample(samp, i.uv).rgb;
    return (16.0 + 219.0 * dot(c, float3(0.2126, 0.7152, 0.0722))) / 255.0;
}
float2 ps_uv(VSOut i) : SV_Target {
    float3 c = src.Sample(samp, i.uv).rgb;
    float u = dot(c, float3(-0.1146, -0.3854, 0.5));
    float v = dot(c, float3(0.5, -0.4542, -0.0458));
    return float2(128.0 + 224.0 * u, 128.0 + 224.0 * v) / 255.0;
}
float4 ps_copy(VSOut i) : SV_Target {
    return float4(src.Sample(samp, i.uv).rgb, 1);
}
float4 ps_nv12_to_rgb(VSOut i) : SV_Target {
    float y = (src.Sample(samp, i.uv).r * 255.0 - 16.0) / 219.0;
    float2 uv = (src_uv.Sample(samp, i.uv).rg * 255.0 - 128.0) / 224.0;
    float3 rgb = float3(y + 1.5748 * uv.y, y - 0.1873 * uv.x - 0.4681 * uv.y, y + 1.8556 * uv.x);
    return float4(saturate(rgb), 1);
}
"#;

struct Shaders {
    vs: ID3D11VertexShader,
    ps_y: ID3D11PixelShader,
    ps_uv: ID3D11PixelShader,
    ps_copy: ID3D11PixelShader,
    ps_nv12_to_rgb: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
    blend: ID3D11BlendState,
}

fn compile(entry: PCSTR, target: PCSTR) -> Option<Vec<u8>> {
    let (mut code, mut errors) = (None, None);
    // SAFETY: el código fuente vive durante la llamada; los blobs devueltos se leen
    // dentro de su tamaño.
    let result = unsafe {
        D3DCompile(HLSL.as_ptr().cast(), HLSL.len(), s!("emite.hlsl"), None, None, entry, target, 0, 0, &mut code, Some(&mut errors))
    };
    if let Err(e) = result {
        let detail = errors.map(|b: ID3DBlob| unsafe {
            String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())).into_owned()
        });
        log::error!("No se pudo compilar el sombreador: {e} {}", detail.unwrap_or_default());
        return None;
    }
    let code: ID3DBlob = code?;
    // SAFETY: puntero y tamaño del propio blob.
    Some(unsafe { std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()) }.to_vec())
}

impl Shaders {
    fn create(device: &ID3D11Device) -> Option<Shaders> {
        let ps = |entry| -> Option<ID3D11PixelShader> {
            let code = compile(entry, s!("ps_5_0"))?;
            let mut shader = None;
            // SAFETY: código compilado para este perfil.
            unsafe { device.CreatePixelShader(&code, None, Some(&mut shader)) }.ok()?;
            shader
        };
        let vs_code = compile(s!("vs"), s!("vs_5_0"))?;
        let mut vs = None;
        // SAFETY: descripciones válidas; los objetos devueltos los gestiona windows-rs.
        unsafe {
            device.CreateVertexShader(&vs_code, None, Some(&mut vs)).ok()?;
            let sampler_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler = None;
            device.CreateSamplerState(&sampler_desc, Some(&mut sampler)).ok()?;
            let raster_desc =
                D3D11_RASTERIZER_DESC { FillMode: D3D11_FILL_SOLID, CullMode: D3D11_CULL_NONE, DepthClipEnable: true.into(), ..Default::default() };
            let mut raster = None;
            device.CreateRasterizerState(&raster_desc, Some(&mut raster)).ok()?;
            // Mezcla con el factor constante: opacidad de la capa.
            let mut blend_desc = D3D11_BLEND_DESC::default();
            blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_BLEND_FACTOR,
                DestBlend: D3D11_BLEND_INV_BLEND_FACTOR,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_ZERO,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend = None;
            device.CreateBlendState(&blend_desc, Some(&mut blend)).ok()?;
            Some(Shaders {
                vs: vs?,
                ps_y: ps(s!("ps_y"))?,
                ps_uv: ps(s!("ps_uv"))?,
                ps_copy: ps(s!("ps_copy"))?,
                ps_nv12_to_rgb: ps(s!("ps_nv12_to_rgb"))?,
                sampler: sampler?,
                raster: raster?,
                blend: blend?,
            })
        }
    }
}

//! Direct3D 11 en Windows: el dispositivo que comparten captura, composición y
//! codificación, y sus texturas.
//!
//! Un único dispositivo, creado sobre la GPU de alto rendimiento: en un portátil
//! con dos GPU, captura, composición y NVENC trabajan así en la misma y nada
//! cruza de una a otra. Lleva activada la protección multihilo de D3D11 porque
//! lo usan a la vez el hilo de captura, el del compositor y el de Media Foundation.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use windows::Win32::Foundation::{HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, PCSTR, s};

use crate::cv::PlaneData;

/// El dispositivo D3D11 de la aplicación. Barato de clonar.
#[derive(Clone)]
pub struct Gpu(Arc<GpuInner>);

struct GpuInner {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    name: String,
    luid: LUID,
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
            Ok(Gpu(Arc::new(GpuInner { device, context, name, luid: desc.AdapterLuid, draw: Mutex::new(()) })))
        }
    }

    pub fn name(&self) -> &str {
        &self.0.name
    }

    /// LUID del adaptador, para elegir el codificador de esta misma GPU.
    pub fn luid(&self) -> (u32, i32) {
        (self.0.luid.LowPart, self.0.luid.HighPart)
    }

    /// El LUID en un solo número (identifica la GPU durante la sesión).
    pub fn luid_u64(&self) -> u64 {
        ((self.0.luid.HighPart as u32 as u64) << 32) | self.0.luid.LowPart as u64
    }

    pub(crate) fn device(&self) -> &ID3D11Device {
        &self.0.device
    }

    pub(crate) fn context(&self) -> &ID3D11DeviceContext {
        &self.0.context
    }

    pub(crate) fn lock_draw(&self) -> MutexGuard<'_, ()> {
        self.0.draw.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Textura NV12 en la que se dibuja por planos y que lee el codificador.
    pub fn nv12_texture(&self, width: u32, height: u32) -> Option<Texture> {
        self.texture_with(width & !1, height & !1, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0)
    }

    /// Textura BGRA en la que se puede dibujar y que se puede muestrear.
    pub fn bgra_texture(&self, width: u32, height: u32) -> Option<Texture> {
        self.texture_with(width, height, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0)
    }

    pub(crate) fn texture_with(&self, width: u32, height: u32, format: DXGI_FORMAT, bind: i32) -> Option<Texture> {
        self.create_texture(width, height, format, bind, None)
    }

    fn create_texture(&self, width: u32, height: u32, format: DXGI_FORMAT, bind: i32, init: Option<(&[u8], u32)>) -> Option<Texture> {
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
        let initial = init.map(|(data, pitch)| D3D11_SUBRESOURCE_DATA { pSysMem: data.as_ptr().cast(), SysMemPitch: pitch, SysMemSlicePitch: 0 });
        let mut texture = None;
        // SAFETY: la descripción es válida; los datos iniciales (si los hay) cubren
        // `pitch` bytes por fila de todos los planos y viven durante la llamada.
        unsafe { self.0.device.CreateTexture2D(&desc, initial.as_ref().map(|i| i as *const _), Some(&mut texture)) }.ok()?;
        Some(Texture { texture: texture?, width, height, format })
    }

    /// Copia `source` en `target` (mismo tamaño y formato) en la GPU.
    pub fn copy(&self, target: &Texture, source: &Texture) {
        // SAFETY: dos texturas del mismo dispositivo; D3D11 comprueba tamaño y formato.
        unsafe { self.0.context.CopyResource(&target.texture, &source.texture) };
    }

    /// Sube planos de CPU (BGRA, o NV12 luma + croma) a una textura muestreable.
    pub(crate) fn upload(&self, bgra: bool, width: u32, height: u32, planes: &[PlaneData]) -> Option<Texture> {
        let bind = D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0;
        if bgra {
            let p = planes.first()?;
            return self.create_texture(width, height, DXGI_FORMAT_B8G8R8A8_UNORM, bind, Some((&p.data, p.stride as u32)));
        }
        // NV12: un solo bloque con la luma y, a continuación, la croma, con el mismo paso.
        if width % 2 != 0 || height % 2 != 0 {
            return None;
        }
        let (y, uv) = (planes.first()?, planes.get(1)?);
        let stride = y.stride.max(uv.stride);
        let mut data = vec![0u8; stride * (height as usize + height as usize / 2)];
        for (row, chunk) in data.chunks_mut(stride).enumerate() {
            let (source, r) = if row < height as usize { (y, row) } else { (uv, row - height as usize) };
            let from = &source.data[(r * source.stride).min(source.data.len())..];
            let n = source.stride.min(chunk.len()).min(from.len());
            chunk[..n].copy_from_slice(&from[..n]);
        }
        self.create_texture(width, height, DXGI_FORMAT_NV12, bind, Some((&data, stride as u32)))
    }

    /// Copia una textura a la CPU, plano a plano. Bloquea hasta que la GPU termina.
    pub(crate) fn read_back(&self, texture: &Texture) -> Option<Vec<PlaneData>> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: texture.width,
            Height: texture.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: texture.format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let ctx = &self.0.context;
        // SAFETY: la copia de staging tiene el mismo tamaño y formato; el mapa se lee
        // dentro de sus límites (`RowPitch` por fila; en NV12, alto + alto/2 filas).
        unsafe {
            let mut staging = None;
            self.0.device.CreateTexture2D(&desc, None, Some(&mut staging)).ok()?;
            let staging: ID3D11Texture2D = staging?;
            let _guard = self.lock_draw();
            ctx.CopyResource(&staging, &texture.texture);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map)).ok()?;
            let pitch = map.RowPitch as usize;
            let (w, h) = (texture.width as usize, texture.height as usize);
            let base = map.pData.cast::<u8>();
            let planes = if texture.format == DXGI_FORMAT_NV12 {
                vec![
                    PlaneData { data: std::slice::from_raw_parts(base, pitch * h).to_vec(), stride: pitch, width: w, height: h },
                    PlaneData {
                        data: std::slice::from_raw_parts(base.add(pitch * h), pitch * (h / 2)).to_vec(),
                        stride: pitch,
                        width: w / 2,
                        height: h / 2,
                    },
                ]
            } else {
                vec![PlaneData { data: std::slice::from_raw_parts(base, pitch * h).to_vec(), stride: pitch, width: w, height: h }]
            };
            ctx.Unmap(&staging, 0);
            Some(planes)
        }
    }

    /// Imagen BGRA de `width` x `height` (filas sin relleno) a partir de `source`
    /// (NV12 con la matriz y el rango indicados, o BGRA), escalada en la GPU.
    /// Para pintar la vista previa. Bloquea hasta que la GPU termina.
    pub fn read_bgra(&self, source: &Texture, width: u32, height: u32, bt709: bool, video_range: bool) -> Option<Vec<u8>> {
        static SHADERS: OnceLock<Option<PreviewShaders>> = OnceLock::new();
        let shaders = SHADERS.get_or_init(|| PreviewShaders::create(&self.0.device)).as_ref()?;
        let small = self.bgra_texture(width, height)?;
        let device = &self.0.device;
        let ctx = &self.0.context;
        let view = |format| -> Option<ID3D11ShaderResourceView> {
            let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: format,
                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 } },
            };
            let mut srv = None;
            // SAFETY: descripción válida para una textura de este dispositivo.
            unsafe { device.CreateShaderResourceView(&source.texture, Some(&desc), Some(&mut srv)) }.ok()?;
            srv
        };
        let nv12 = source.format == DXGI_FORMAT_NV12;
        let views = if nv12 {
            [Some(view(DXGI_FORMAT_R8_UNORM)?), Some(view(DXGI_FORMAT_R8G8_UNORM)?)]
        } else {
            [Some(view(DXGI_FORMAT_B8G8R8A8_UNORM)?), None]
        };
        let rtv = {
            let desc = D3D11_RENDER_TARGET_VIEW_DESC {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 } },
            };
            let mut rtv = None;
            // SAFETY: descripción válida.
            unsafe { device.CreateRenderTargetView(&small.texture, Some(&desc), Some(&mut rtv)) }.ok()?;
            rtv?
        };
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
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut t)) }.ok()?;
            t?
        };
        let params = [f32::from(nv12 as u8), f32::from(bt709 as u8), f32::from(video_range as u8), 0.0];
        let _guard = self.lock_draw();
        // SAFETY: objetos de este dispositivo; el mapa se lee dentro de sus límites
        // (`height` filas de `RowPitch` bytes) y se libera antes de salir.
        unsafe {
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&shaders.params, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut map)).ok()?;
            std::ptr::copy_nonoverlapping(params.as_ptr().cast::<u8>(), map.pData.cast::<u8>(), 16);
            ctx.Unmap(&shaders.params, 0);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&shaders.vs, None);
            ctx.PSSetShader(&shaders.ps, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(shaders.params.clone())]));
            ctx.PSSetShaderResources(0, Some(&views));
            ctx.PSSetSamplers(0, Some(&[Some(shaders.sampler.clone())]));
            ctx.RSSetState(&shaders.raster);
            ctx.OMSetBlendState(None, None, u32::MAX);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: width as f32,
                Height: height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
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

/// Conversión de NV12 o BGRA a BGRA escalada, para la vista previa.
struct PreviewShaders {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
    params: ID3D11Buffer,
}

const PREVIEW_HLSL: &str = r#"
Texture2D src : register(t0);
Texture2D src_uv : register(t1);
SamplerState samp : register(s0);
cbuffer P : register(b0) { float4 params; }; // x: NV12, y: BT.709, z: rango vídeo
struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
VSOut vs(uint id : SV_VertexID) {
    VSOut o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.pos = float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
    o.uv = uv;
    return o;
}
float4 ps(VSOut i) : SV_Target {
    if (params.x < 0.5) return float4(src.Sample(samp, i.uv).rgb, 1);
    float y = src.Sample(samp, i.uv).r;
    float2 c = src_uv.Sample(samp, i.uv).rg;
    if (params.z > 0.5) { y = (y * 255.0 - 16.0) / 219.0; c = (c * 255.0 - 128.0) / 224.0; } else { c = c - 0.5; }
    float3 rgb = params.y > 0.5
        ? float3(y + 1.5748 * c.y, y - 0.1873 * c.x - 0.4681 * c.y, y + 1.8556 * c.x)
        : float3(y + 1.402 * c.y, y - 0.3441 * c.x - 0.7141 * c.y, y + 1.772 * c.x);
    return float4(saturate(rgb), 1);
}
"#;

fn compile(source: &str, entry: PCSTR, target: PCSTR) -> Option<Vec<u8>> {
    let (mut code, mut errors) = (None, None);
    // SAFETY: el código fuente vive durante la llamada; los blobs se leen dentro de su tamaño.
    let result = unsafe {
        D3DCompile(source.as_ptr().cast(), source.len(), s!("emite.hlsl"), None, None, entry, target, 0, 0, &mut code, Some(&mut errors))
    };
    if let Err(e) = result {
        // SAFETY: puntero y tamaño del propio blob de errores.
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

impl PreviewShaders {
    fn create(device: &ID3D11Device) -> Option<PreviewShaders> {
        let vs_code = compile(PREVIEW_HLSL, s!("vs"), s!("vs_5_0"))?;
        let ps_code = compile(PREVIEW_HLSL, s!("ps"), s!("ps_5_0"))?;
        // SAFETY: descripciones válidas; los objetos los gestiona windows-rs.
        unsafe {
            let (mut vs, mut ps) = (None, None);
            device.CreateVertexShader(&vs_code, None, Some(&mut vs)).ok()?;
            device.CreatePixelShader(&ps_code, None, Some(&mut ps)).ok()?;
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
            let buffer_desc = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut params = None;
            device.CreateBuffer(&buffer_desc, None, Some(&mut params)).ok()?;
            Some(PreviewShaders { vs: vs?, ps: ps?, sampler: sampler?, raster: raster?, params: params? })
        }
    }
}

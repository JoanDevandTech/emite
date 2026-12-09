//! Dibujo de las capas del compositor en Direct3D 11: el mismo sombreador que
//! usa Metal en macOS (`SHADERS` en `src/engine/compositor.rs`), traducido a HLSL
//! sin cambiar sus uniformes ni su lógica. Dos pases por fotograma, uno por
//! plano NV12 (luma R8 y croma R8G8), con mezcla «source-over» premultiplicada.

use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{PCSTR, s};

use crate::d3d::{Gpu, Texture};

/// Uniformes de una capa: mismo orden y significado que `Uniforms` en Metal.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct LayerUniforms {
    pub rect: [f32; 4],
    pub color: [f32; 4],
    pub decode: [f32; 4],
    pub region: [f32; 4],
    pub modes: [i32; 4],
    pub shape: [f32; 4],
    pub quad: [f32; 4],
    pub border: [f32; 4],
    pub fx: [i32; 4],
}

/// Qué parte de una textura se lee o se escribe.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PlaneKind {
    /// Color BGRA.
    Bgra,
    /// Luma: el plano Y de una NV12 o una textura R8.
    Luma,
    /// Croma: el plano CbCr de una NV12 o una textura R8G8.
    Chroma,
}

/// Un plano de una textura.
#[derive(Clone, Debug)]
pub struct Plane {
    pub texture: Texture,
    pub kind: PlaneKind,
}

impl Plane {
    pub fn new(texture: Texture, kind: PlaneKind) -> Plane {
        Plane { texture, kind }
    }

    /// Ancho del plano (el croma de una NV12 mide la mitad).
    pub fn width(&self) -> u32 {
        if self.kind == PlaneKind::Chroma && self.texture.is_nv12() { self.texture.width() / 2 } else { self.texture.width() }
    }

    pub fn height(&self) -> u32 {
        if self.kind == PlaneKind::Chroma && self.texture.is_nv12() { self.texture.height() / 2 } else { self.texture.height() }
    }

    fn view_format(&self) -> DXGI_FORMAT {
        match self.kind {
            PlaneKind::Bgra => DXGI_FORMAT_B8G8R8A8_UNORM,
            PlaneKind::Luma => DXGI_FORMAT_R8_UNORM,
            PlaneKind::Chroma => DXGI_FORMAT_R8G8_UNORM,
        }
    }
}

/// Una capa lista para dibujar.
pub struct DrawLayer {
    pub uniforms: LayerUniforms,
    pub tex0: Option<Plane>,
    pub tex1: Option<Plane>,
    pub person: Option<Plane>,
}

struct Pipeline {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    box_vs: ID3D11VertexShader,
    box_ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    uniforms: ID3D11Buffer,
    params: ID3D11Buffer,
}

const HLSL: &str = r#"
struct Uniforms {
    float4 rect; float4 color; float4 decode; float4 region; int4 modes;
    float4 shape; float4 quad; float4 border; int4 fx;
};
cbuffer U : register(b0) { Uniforms u; };
cbuffer P : register(b1) { float4 params; };
Texture2D tex0 : register(t0);
Texture2D tex1 : register(t1);
Texture2D person : register(t2);
SamplerState smp : register(s0);

struct VertexOut { float4 position : SV_Position; float2 uv : TEXCOORD0; float2 local : TEXCOORD1; };

VertexOut layer_vertex(uint vid : SV_VertexID) {
    const float2 unit[6] = { float2(0, 0), float2(1, 0), float2(0, 1), float2(1, 0), float2(1, 1), float2(0, 1) };
    float2 p = unit[vid];
    VertexOut o;
    o.position = float4(lerp(u.rect.x, u.rect.z, p.x), lerp(u.rect.y, u.rect.w, p.y), 0.0, 1.0);
    o.uv = lerp(u.region.xy, u.region.zw, p);
    o.local = p;
    return o;
}

float2 size_of(Texture2D t) { uint w, h; t.GetDimensions(w, h); return float2(w, h); }

float2 inside(float2 uv, float2 size) {
    if (u.fx.w == 0) return uv;
    float4 region = u.region;
    float2 half_texel = 0.5 / size;
    float2 mid = (region.xy + region.zw) * 0.5;
    float2 lo = min(region.xy + half_texel, mid);
    float2 hi = max(region.zw - half_texel, mid);
    return clamp(uv, lo, hi);
}

float4 sample_filtered(Texture2D t, float2 uv) {
    float2 size = size_of(t);
    float2 dst_step = (u.region.zw - u.region.xy) / max(u.quad.xy, float2(1.0, 1.0));
    float2 scale = dst_step * size;
    if (max(scale.x, scale.y) <= 1.25) {
        return t.Sample(smp, inside(uv, size));
    }
    const float off[4] = { -1.25, -0.4167, 0.4167, 1.25 };
    const float w[4] = { -0.0704, 0.5704, 0.5704, -0.0704 };
    float4 sum = float4(0, 0, 0, 0);
    [unroll] for (int j = 0; j < 4; j++) {
        float4 row = float4(0, 0, 0, 0);
        [unroll] for (int i = 0; i < 4; i++) {
            float2 p = inside(uv + float2(off[i], off[j]) * dst_step, size);
            row += t.Sample(smp, p) * w[i];
        }
        sum += row * w[j];
    }
    return sum;
}

float4 sample_bgra(Texture2D t, float2 uv) {
    float4 sum = saturate(sample_filtered(t, uv));
    sum.rgb = min(sum.rgb, sum.aaa);
    return sum;
}

float sample_luma(Texture2D t, float2 uv) { return saturate(sample_filtered(t, uv).r); }

float rounded_box(float2 p, float2 half_size, float r) {
    r = clamp(r, 0.0, min(half_size.x, half_size.y));
    float2 q = abs(p) - half_size + r;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

float matte(float2 uv) { return smoothstep(0.3, 0.7, person.Sample(smp, uv).r); }

float3 srgb_to_linear(float3 c) { return (c <= 0.04045) ? c / 12.92 : pow((c + 0.055) / 1.055, 2.4); }
float3 linear_to_srgb(float3 c) { c = saturate(c); return (c <= 0.0031308) ? c * 12.92 : 1.055 * pow(c, 1.0 / 2.4) - 0.055; }
float3 p3_to_srgb(float3 c) {
    float3 lin = srgb_to_linear(saturate(c));
    float3 o = float3(1.2249401 * lin.r - 0.2249401 * lin.g,
                      -0.0420569 * lin.r + 1.0420569 * lin.g,
                      -0.0196376 * lin.r - 0.0786361 * lin.g + 1.0982737 * lin.b);
    return linear_to_srgb(o);
}

float4 to_target(float3 rgb, float alpha) {
    bool bt709 = (u.modes.w & 1) != 0;
    bool video_range = (u.modes.w & 2) != 0;
    float3 k = bt709 ? float3(0.2126, 0.7152, 0.0722) : float3(0.299, 0.587, 0.114);
    float luma = dot(k, rgb);
    if (u.modes.z == 1) {
        float value = video_range ? (16.0 / 255.0) * alpha + luma * (219.0 / 255.0) : luma;
        return float4(value, 0.0, 0.0, alpha);
    }
    float cb = (rgb.b - luma) / (bt709 ? 1.8556 : 1.772);
    float cr = (rgb.r - luma) / (bt709 ? 1.5748 : 1.402);
    float scale = video_range ? 224.0 / 255.0 : 1.0;
    float center = video_range ? 128.0 / 255.0 : 0.5;
    return float4(center * alpha + cb * scale, center * alpha + cr * scale, 0.0, alpha);
}

float4 layer_fragment(VertexOut i) : SV_Target {
    float opacity = u.decode.w;
    if (u.fx.z == 1) {
        float a;
        if (u.fx.y == 1) {
            float2 st = u.quad.z / max(u.quad.xy, float2(1.0, 1.0)) * (u.region.zw - u.region.xy);
            float sum = 0.0;
            [unroll] for (int x = -1; x <= 1; x++) {
                [unroll] for (int y = -1; y <= 1; y++) {
                    sum += matte(i.uv + float2(x, y) * st);
                }
            }
            a = sum / 9.0;
        } else {
            float2 p = (i.local - 0.5) * u.quad.xy;
            float d = rounded_box(p, u.shape.xy * 0.5, u.shape.z);
            float blur = max(u.quad.z, 0.5);
            a = 1.0 - smoothstep(-blur, blur, d);
        }
        a *= u.quad.w * opacity;
        return to_target(float3(0, 0, 0), a);
    }
    float3 rgb;
    float alpha;
    if (u.modes.x == 0) {
        rgb = u.color.rgb * opacity;
        alpha = opacity;
    } else if (u.modes.x == 1) {
        float4 c = sample_bgra(tex0, i.uv);
        if ((u.modes.y & 2) != 0 && c.a > 0.0001) {
            c.rgb = p3_to_srgb(c.rgb / c.a) * c.a;
        }
        rgb = c.rgb * opacity;
        alpha = c.a * opacity;
    } else {
        float y = (sample_luma(tex0, i.uv) - u.decode.x) * u.decode.y;
        float c_center = (u.decode.x > 0.0) ? (128.0 / 255.0) : 0.5;
        float2 c = (saturate(sample_filtered(tex1, i.uv).rg) - c_center) * u.decode.z;
        float3 v;
        if ((u.modes.y & 1) != 0) {
            v = float3(y + 1.5748 * c.y, y - 0.1873 * c.x - 0.4681 * c.y, y + 1.8556 * c.x);
        } else {
            v = float3(y + 1.402 * c.y, y - 0.3441 * c.x - 0.7141 * c.y, y + 1.772 * c.x);
        }
        if ((u.modes.y & 2) != 0) {
            v = p3_to_srgb(v);
        }
        rgb = saturate(v) * opacity;
        alpha = opacity;
    }
    if (u.fx.y == 1) {
        float m = matte(i.uv);
        rgb *= m;
        alpha *= m;
    }
    if (u.fx.x == 1) {
        float2 p = (i.local - 0.5) * u.quad.xy;
        float d = rounded_box(p, u.shape.xy * 0.5, u.shape.z);
        float outer = saturate(0.5 - d);
        float bw = u.shape.w;
        if (bw > 0.0) {
            float inner = saturate(0.5 - (d + bw));
            float ring = outer - inner;
            rgb = rgb * inner + u.border.rgb * ring * opacity;
            alpha = alpha * inner + ring * opacity;
        } else {
            rgb *= outer;
            alpha *= outer;
        }
    }
    return to_target(rgb, alpha);
}

float4 box_vertex(uint vid : SV_VertexID) : SV_Position {
    float2 p = float2((vid << 1) & 2, vid & 2);
    return float4(p * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}

float4 box_fragment(float4 pos : SV_Position) : SV_Target {
    float2 out_size = params.yz;
    float2 block = 1.0 / out_size;
    float2 origin = floor(pos.xy) * block;
    int m = max(int(params.x) / 2, 1);
    float4 sum = float4(0, 0, 0, 0);
    for (int j = 0; j < m; j++) {
        for (int i = 0; i < m; i++) {
            sum += tex0.Sample(smp, origin + (float2(i, j) + 0.5) / float(m) * block);
        }
    }
    return sum / float(m * m);
}
"#;

fn compile(entry: PCSTR, target: PCSTR) -> Option<Vec<u8>> {
    let (mut code, mut errors) = (None, None);
    // SAFETY: el código fuente vive durante la llamada; los blobs se leen dentro de su tamaño.
    let result = unsafe {
        D3DCompile(HLSL.as_ptr().cast(), HLSL.len(), s!("compositor.hlsl"), None, None, entry, target, 0, 0, &mut code, Some(&mut errors))
    };
    if let Err(e) = result {
        // SAFETY: puntero y tamaño del propio blob de errores.
        let detail = errors.map(|b: ID3DBlob| unsafe {
            String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())).into_owned()
        });
        log::error!("No se pudo compilar el sombreador del compositor: {e} {}", detail.unwrap_or_default());
        return None;
    }
    let code: ID3DBlob = code?;
    // SAFETY: puntero y tamaño del propio blob.
    Some(unsafe { std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()) }.to_vec())
}

fn constant_buffer(device: &ID3D11Device, size: u32) -> Option<ID3D11Buffer> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: size,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut buffer = None;
    // SAFETY: descripción válida.
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }.ok()?;
    buffer
}

impl Pipeline {
    fn create(device: &ID3D11Device) -> Option<Pipeline> {
        let vs = |entry| -> Option<ID3D11VertexShader> {
            let code = compile(entry, s!("vs_5_0"))?;
            let mut shader = None;
            // SAFETY: código compilado para este perfil.
            unsafe { device.CreateVertexShader(&code, None, Some(&mut shader)) }.ok()?;
            shader
        };
        let ps = |entry| -> Option<ID3D11PixelShader> {
            let code = compile(entry, s!("ps_5_0"))?;
            let mut shader = None;
            // SAFETY: código compilado para este perfil.
            unsafe { device.CreatePixelShader(&code, None, Some(&mut shader)) }.ok()?;
            shader
        };
        // SAFETY: descripciones válidas; los objetos los gestiona windows-rs.
        unsafe {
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
            // «Source-over» con color premultiplicado, como el pipeline de Metal.
            let mut blend_desc = D3D11_BLEND_DESC::default();
            blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend = None;
            device.CreateBlendState(&blend_desc, Some(&mut blend)).ok()?;
            Some(Pipeline {
                vs: vs(s!("layer_vertex"))?,
                ps: ps(s!("layer_fragment"))?,
                box_vs: vs(s!("box_vertex"))?,
                box_ps: ps(s!("box_fragment"))?,
                sampler: sampler?,
                blend: blend?,
                raster: raster?,
                uniforms: constant_buffer(device, size_of::<LayerUniforms>() as u32)?,
                params: constant_buffer(device, 16)?,
            })
        }
    }
}

fn pipeline(gpu: &Gpu) -> Option<&'static Pipeline> {
    static PIPELINE: OnceLock<Option<Pipeline>> = OnceLock::new();
    PIPELINE.get_or_init(|| Pipeline::create(gpu.device())).as_ref()
}

fn view(device: &ID3D11Device, plane: &Plane) -> Option<ID3D11ShaderResourceView> {
    let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: plane.view_format(),
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 } },
    };
    let mut srv = None;
    // SAFETY: descripción válida para una textura de este dispositivo.
    unsafe { device.CreateShaderResourceView(&plane.texture.texture, Some(&desc), Some(&mut srv)) }.ok()?;
    srv
}

fn target_view(device: &ID3D11Device, plane: &Plane) -> Option<ID3D11RenderTargetView> {
    let desc = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: plane.view_format(),
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 } },
    };
    let mut rtv = None;
    // SAFETY: descripción válida para una textura de este dispositivo.
    unsafe { device.CreateRenderTargetView(&plane.texture.texture, Some(&desc), Some(&mut rtv)) }.ok()?;
    rtv
}

/// Escribe `data` en un búfer de constantes dinámico.
fn write<T: Copy>(context: &ID3D11DeviceContext, buffer: &ID3D11Buffer, data: &T) -> bool {
    let mut map = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: el búfer se creó con el tamaño de `T` (o mayor) y acceso de escritura.
    unsafe {
        if context.Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut map)).is_err() {
            return false;
        }
        std::ptr::copy_nonoverlapping((data as *const T).cast::<u8>(), map.pData.cast::<u8>(), size_of::<T>());
        context.Unmap(buffer, 0);
    }
    true
}

impl Gpu {
    /// Textura de un solo plano para resultados intermedios (reducciones): BGRA,
    /// R8 (luma) o R8G8 (croma).
    pub fn plane_texture(&self, kind: PlaneKind, width: u32, height: u32) -> Option<Plane> {
        let format = match kind {
            PlaneKind::Bgra => DXGI_FORMAT_B8G8R8A8_UNORM,
            PlaneKind::Luma => DXGI_FORMAT_R8_UNORM,
            PlaneKind::Chroma => DXGI_FORMAT_R8G8_UNORM,
        };
        let texture = self.texture_with(width, height, format, D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0)?;
        Some(Plane { texture, kind })
    }

    /// Dibuja `layers` en `target` (NV12). `clear` es el color de fondo ya en
    /// (Y, Cb, Cr) del formato de destino; `flags` es `modes.w` (bit0 BT.709,
    /// bit1 rango vídeo). Cada capa trae sus uniformes sin `modes.z` ni `modes.w`.
    pub fn draw_layers(&self, target: &Texture, clear: [f32; 3], flags: i32, layers: &[DrawLayer]) -> bool {
        let Some(p) = pipeline(self) else { return false };
        let device = self.device();
        let luma = Plane::new(target.clone(), PlaneKind::Luma);
        let chroma = Plane::new(target.clone(), PlaneKind::Chroma);
        let (Some(rtv_y), Some(rtv_c)) = (target_view(device, &luma), target_view(device, &chroma)) else { return false };
        // Vistas de lectura de cada capa, una vez para los dos pases.
        let views: Vec<[Option<ID3D11ShaderResourceView>; 3]> = layers
            .iter()
            .map(|l| {
                let t0 = l.tex0.as_ref().and_then(|t| view(device, t));
                let t1 = l.tex1.as_ref().and_then(|t| view(device, t)).or_else(|| t0.clone());
                let person = l.person.as_ref().and_then(|t| view(device, t));
                [t0, t1, person]
            })
            .collect();
        let ctx = self.context();
        let _guard = self.lock_draw();
        // SAFETY: todos los objetos son de este dispositivo y viven durante las llamadas.
        unsafe {
            ctx.ClearRenderTargetView(&rtv_y, &[clear[0], 0.0, 0.0, 1.0]);
            ctx.ClearRenderTargetView(&rtv_c, &[clear[1], clear[2], 0.0, 1.0]);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&p.vs, None);
            ctx.PSSetShader(&p.ps, None);
            ctx.VSSetConstantBuffers(0, Some(&[Some(p.uniforms.clone())]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(p.uniforms.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(p.sampler.clone())]));
            ctx.RSSetState(&p.raster);
            ctx.OMSetBlendState(&p.blend, None, u32::MAX);
            for (rtv, plane_mode, w, h) in [
                (&rtv_y, 1, luma.width(), luma.height()),
                (&rtv_c, 2, chroma.width(), chroma.height()),
            ] {
                ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: w as f32,
                    Height: h as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]));
                for (layer, views) in layers.iter().zip(&views) {
                    let mut u = layer.uniforms;
                    u.modes[2] = plane_mode;
                    u.modes[3] = flags;
                    if !write(ctx, &p.uniforms, &u) {
                        return false;
                    }
                    ctx.PSSetShaderResources(0, Some(views));
                    ctx.Draw(6, 0);
                }
            }
            ctx.OMSetRenderTargets(None, None);
            ctx.PSSetShaderResources(0, Some(&[None, None, None]));
            ctx.Flush();
        }
        true
    }

    /// Escala una textura NV12 (BT.709, rango vídeo) a otra de distinto tamaño,
    /// con el mismo filtro que las capas. Para codificar una calidad menor.
    pub fn scale_nv12(&self, source: &Texture, target: &Texture) -> bool {
        let uniforms = LayerUniforms {
            rect: [-1.0, 1.0, 1.0, -1.0],
            decode: [16.0 / 255.0, 255.0 / 219.0, 255.0 / 224.0, 1.0],
            region: [0.0, 0.0, 1.0, 1.0],
            modes: [2, 1, 0, 0],
            quad: [target.width() as f32, target.height() as f32, 0.0, 0.0],
            ..Default::default()
        };
        let layer = DrawLayer {
            uniforms,
            tex0: Some(Plane::new(source.clone(), PlaneKind::Luma)),
            tex1: Some(Plane::new(source.clone(), PlaneKind::Chroma)),
            person: None,
        };
        self.draw_layers(target, [16.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0], 3, &[layer])
    }

    /// Reduce `source` por bloques de `n`×`n` en `target` (mismo tipo de plano).
    pub fn reduce(&self, source: &Plane, n: u32, target: &Plane) -> bool {
        let Some(p) = pipeline(self) else { return false };
        let device = self.device();
        let (Some(srv), Some(rtv)) = (view(device, source), target_view(device, target)) else { return false };
        let ctx = self.context();
        let _guard = self.lock_draw();
        let params = [n as f32, target.width() as f32, target.height() as f32, 0.0];
        // SAFETY: objetos de este dispositivo que viven durante las llamadas.
        unsafe {
            if !write(ctx, &p.params, &params) {
                return false;
            }
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&p.box_vs, None);
            ctx.PSSetShader(&p.box_ps, None);
            ctx.PSSetConstantBuffers(1, Some(&[Some(p.params.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(p.sampler.clone())]));
            ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
            ctx.RSSetState(&p.raster);
            ctx.OMSetBlendState(None, None, u32::MAX);
            ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: target.width() as f32,
                Height: target.height() as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            ctx.Draw(3, 0);
            ctx.OMSetRenderTargets(None, None);
            ctx.PSSetShaderResources(0, Some(&[None]));
        }
        true
    }
}

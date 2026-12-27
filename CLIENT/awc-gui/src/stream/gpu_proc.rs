//! D3D11 HLSL GPU video processor for rotation, 4-tap supersampled downscaling,
//! color normalization (`pc`/BT.601 -> `tv`/BT.709 NV12), and preview RGBA8 output.
//!
//! Runs on the NVIDIA DXGI adapter (`0x10DE`) when present so dual-GPU laptops
//! stay off the integrated GPU, with pure CPU math helpers exposed for unit tests.

use std::ffi::c_void;
use std::ptr;

use windows::core::{s, Interface, PCSTR};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

use crate::stream::nvdec::VideoColorInfo;

/// Maps destination normalized UV `(u, v)` in `[0, 1]^2` to source UV for a
/// clockwise rotation by `rot_deg` (`0`, `90`, `180`, `270`).
#[inline]
pub fn rotate_uv(u: f32, v: f32, rot_deg: u16) -> (f32, f32) {
    match rot_deg {
        90 => (v, 1.0 - u),
        180 => (1.0 - u, 1.0 - v),
        270 => (1.0 - v, u),
        _ => (u, v),
    }
}

/// Returns `(kr, kb)` luma coefficients for `matrix_coefficients` (H.264/HEVC VUI).
#[inline]
pub fn matrix_kr_kb(matrix_coefficients: u8) -> (f32, f32) {
    match matrix_coefficients {
        1 => (0.2126, 0.0722), // BT.709
        9 => (0.2627, 0.0593), // BT.2020 NCL
        _ => (0.2990, 0.1140), // BT.601 / BT.470BG / SMPTE170M
    }
}

/// Converts source encoded `(y_in, u_in, v_in)` in `[0, 1]` to linear-range `[0, 1]` RGB.
pub fn yuv_to_rgb(y_in: f32, u_in: f32, v_in: f32, color: VideoColorInfo) -> [f32; 3] {
    let (y, cb, cr) = if color.full_range {
        (y_in, u_in - 0.5, v_in - 0.5)
    } else {
        (
            (y_in - 16.0 / 255.0) * (255.0 / 219.0),
            (u_in - 128.0 / 255.0) * (255.0 / 224.0),
            (v_in - 128.0 / 255.0) * (255.0 / 224.0),
        )
    };
    let (kr, kb) = matrix_kr_kb(color.matrix_coefficients);
    let kg = 1.0 - kr - kb;
    let r = (y + 2.0 * (1.0 - kr) * cr).clamp(0.0, 1.0);
    let g = (y - (2.0 * kb * (1.0 - kb) / kg) * cb - (2.0 * kr * (1.0 - kr) / kg) * cr).clamp(0.0, 1.0);
    let b = (y + 2.0 * (1.0 - kb) * cb).clamp(0.0, 1.0);
    [r, g, b]
}

/// Converts `[0, 1]` RGB into limited-range (`tv`) BT.709 `(Y, U, V)` in `[0, 1]`.
pub fn rgb_to_bt709_limited(rgb: [f32; 3]) -> [f32; 3] {
    let [r, g, b] = rgb;
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let cb = (b - y) / 1.8556;
    let cr = (r - y) / 1.5748;
    [
        ((16.0 + 219.0 * y) / 255.0).clamp(0.0, 1.0),
        ((128.0 + 224.0 * cb) / 255.0).clamp(0.0, 1.0),
        ((128.0 + 224.0 * cr) / 255.0).clamp(0.0, 1.0),
    ]
}

/// Rotation code expected by the HLSL constant buffer (`0..=3`).
#[inline]
pub fn rotation_code(rot_deg: u16) -> u32 {
    match rot_deg {
        90 => 1,
        180 => 2,
        270 => 3,
        _ => 0,
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ShaderParams {
    rot_code: u32,
    full_range: u32,
    kr: f32,
    kb: f32,
    inv_out_w: f32,
    inv_out_h: f32,
    supersample: u32,
    _pad: u32,
}

const HLSL_SRC: &str = r#"
Texture2D<float>  texY  : register(t0);
Texture2D<float2> texUV : register(t1);
SamplerState      samp  : register(s0);

cbuffer Params : register(b0) {
    uint  rotCode;
    uint  fullRange;
    float kr;
    float kb;
    float invOutW;
    float invOutH;
    uint  supersample;
    uint  _pad;
};

struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut vs_main(uint vid : SV_VertexID) {
    VSOut o;
    float2 p = float2((vid << 1) & 2, vid & 2);
    o.uv = p;
    o.pos = float4(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0);
    return o;
}

float2 map_uv(float2 uv) {
    if (rotCode == 1) return float2(uv.y, 1.0 - uv.x);
    if (rotCode == 2) return float2(1.0 - uv.x, 1.0 - uv.y);
    if (rotCode == 3) return float2(1.0 - uv.y, uv.x);
    return uv;
}

float3 sample_rgb(float2 uv) {
    float yIn = texY.SampleLevel(samp, uv, 0);
    float2 uvIn = texUV.SampleLevel(samp, uv, 0);
    float y, cb, cr;
    if (fullRange != 0) {
        y  = yIn;
        cb = uvIn.x - 0.5;
        cr = uvIn.y - 0.5;
    } else {
        y  = (yIn - 16.0 / 255.0) * (255.0 / 219.0);
        cb = (uvIn.x - 128.0 / 255.0) * (255.0 / 224.0);
        cr = (uvIn.y - 128.0 / 255.0) * (255.0 / 224.0);
    }
    float kg = 1.0 - kr - kb;
    float r = saturate(y + 2.0 * (1.0 - kr) * cr);
    float g = saturate(y - (2.0 * kb * (1.0 - kb) / kg) * cb - (2.0 * kr * (1.0 - kr) / kg) * cr);
    float b = saturate(y + 2.0 * (1.0 - kb) * cb);
    return float3(r, g, b);
}

float3 eval_rgb(float2 destUV) {
    if (supersample != 0) {
        float2 d = float2(invOutW * 0.25, invOutH * 0.25);
        float3 c = sample_rgb(map_uv(destUV + float2(-d.x, -d.y)));
        c += sample_rgb(map_uv(destUV + float2( d.x, -d.y)));
        c += sample_rgb(map_uv(destUV + float2(-d.x,  d.y)));
        c += sample_rgb(map_uv(destUV + float2( d.x,  d.y)));
        return c * 0.25;
    }
    return sample_rgb(map_uv(destUV));
}

float ps_nv12_y(VSOut i) : SV_Target {
    float3 rgb = eval_rgb(i.uv);
    float y709 = 0.2126 * rgb.r + 0.7152 * rgb.g + 0.0722 * rgb.b;
    return saturate((16.0 + 219.0 * y709) / 255.0);
}

float2 ps_nv12_uv(VSOut i) : SV_Target {
    float3 rgb = eval_rgb(i.uv);
    float y709 = 0.2126 * rgb.r + 0.7152 * rgb.g + 0.0722 * rgb.b;
    float cb = (rgb.b - y709) / 1.8556;
    float cr = (rgb.r - y709) / 1.5748;
    return saturate(float2((128.0 + 224.0 * cb) / 255.0, (128.0 + 224.0 * cr) / 255.0));
}

float4 ps_preview_rgba(VSOut i) : SV_Target {
    return float4(eval_rgb(i.uv), 1.0);
}
"#;

struct SrcTextures {
    w: u32,
    h: u32,
    tex_y: ID3D11Texture2D,
    srv_y: ID3D11ShaderResourceView,
    tex_uv: ID3D11Texture2D,
    srv_uv: ID3D11ShaderResourceView,
}

struct Nv12Targets {
    w: u32,
    h: u32,
    rt_y: ID3D11Texture2D,
    rtv_y: ID3D11RenderTargetView,
    stg_y: ID3D11Texture2D,
    rt_uv: ID3D11Texture2D,
    rtv_uv: ID3D11RenderTargetView,
    stg_uv: ID3D11Texture2D,
}

struct RgbaTarget {
    w: u32,
    h: u32,
    rt: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    stg: ID3D11Texture2D,
}

pub struct GpuVideoProcessor {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps_y: ID3D11PixelShader,
    ps_uv: ID3D11PixelShader,
    ps_rgba: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    cbuffer: ID3D11Buffer,
    src: Option<SrcTextures>,
    dst_nv12: Option<Nv12Targets>,
    dst_rgba: Option<RgbaTarget>,
    pub adapter_name: String,
}

unsafe impl Send for GpuVideoProcessor {}

fn compile_shader(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>, String> {
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        let res = D3DCompile(
            HLSL_SRC.as_ptr() as *const c_void,
            HLSL_SRC.len(),
            s!("awc_video_proc.hlsl"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut blob,
            Some(&mut err),
        );
        if res.is_err() {
            let msg = err
                .map(|b| {
                    let s = std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize());
                    String::from_utf8_lossy(s).to_string()
                })
                .unwrap_or_else(|| format!("{res:?}"));
            return Err(format!("HLSL compile failed: {msg}"));
        }
        let b = blob.ok_or("D3DCompile returned null blob")?;
        let slice = std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize());
        Ok(slice.to_vec())
    }
}

fn create_preferred_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext, String), String> {
    unsafe {
        let mut chosen: Option<IDXGIAdapter1> = None;
        let mut adapter_name = "Default DXGI Adapter".to_string();

        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            let mut idx = 0u32;
            while let Ok(adapter) = factory.EnumAdapters1(idx) {
                idx += 1;
                if let Ok(desc) = adapter.GetDesc1() {
                    if desc.VendorId == 0x10DE {
                        let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
                        adapter_name = String::from_utf16_lossy(&desc.Description[..end]);
                        chosen = Some(adapter);
                        break;
                    }
                }
            }
        }

        let mut dev_opt: Option<ID3D11Device> = None;
        let mut ctx_opt: Option<ID3D11DeviceContext> = None;
        let mut fl = D3D_FEATURE_LEVEL_11_0;
        let driver_type = if chosen.is_some() {
            D3D_DRIVER_TYPE_UNKNOWN
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };
        let adapter_cast: Option<IDXGIAdapter> =
            chosen.as_ref().and_then(|a| a.cast::<IDXGIAdapter>().ok());
        let adapter_param: Option<&IDXGIAdapter> = adapter_cast.as_ref();

        D3D11CreateDevice(
            adapter_param,
            driver_type,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut dev_opt),
            Some(&mut fl),
            Some(&mut ctx_opt),
        )
        .map_err(|e| format!("D3D11CreateDevice failed: {e:?}"))?;

        let dev = dev_opt.ok_or("D3D11CreateDevice returned null device")?;
        let ctx = ctx_opt.ok_or("D3D11CreateDevice returned null context")?;
        Ok((dev, ctx, adapter_name))
    }
}

impl GpuVideoProcessor {
    pub fn new() -> Result<Self, String> {
        let (device, ctx, adapter_name) = create_preferred_d3d11_device()?;
        let vs_bin = compile_shader(s!("vs_main"), s!("vs_5_0"))?;
        let ps_y_bin = compile_shader(s!("ps_nv12_y"), s!("ps_5_0"))?;
        let ps_uv_bin = compile_shader(s!("ps_nv12_uv"), s!("ps_5_0"))?;
        let ps_rgba_bin = compile_shader(s!("ps_preview_rgba"), s!("ps_5_0"))?;

        unsafe {
            let mut vs_opt = None;
            device.CreateVertexShader(&vs_bin, None, Some(&mut vs_opt))
                .map_err(|e| format!("CreateVertexShader: {e:?}"))?;
            let mut ps_y_opt = None;
            device.CreatePixelShader(&ps_y_bin, None, Some(&mut ps_y_opt))
                .map_err(|e| format!("CreatePixelShader Y: {e:?}"))?;
            let mut ps_uv_opt = None;
            device.CreatePixelShader(&ps_uv_bin, None, Some(&mut ps_uv_opt))
                .map_err(|e| format!("CreatePixelShader UV: {e:?}"))?;
            let mut ps_rgba_opt = None;
            device.CreatePixelShader(&ps_rgba_bin, None, Some(&mut ps_rgba_opt))
                .map_err(|e| format!("CreatePixelShader RGBA: {e:?}"))?;

            let samp_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut samp_opt = None;
            device.CreateSamplerState(&samp_desc, Some(&mut samp_opt))
                .map_err(|e| format!("CreateSamplerState: {e:?}"))?;

            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<ShaderParams>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let mut cb_opt = None;
            device.CreateBuffer(&cb_desc, None, Some(&mut cb_opt))
                .map_err(|e| format!("CreateBuffer: {e:?}"))?;

            println!("[GpuProc] D3D11 HLSL pipeline ready on {adapter_name}");
            Ok(Self {
                device,
                ctx,
                vs: vs_opt.unwrap(),
                ps_y: ps_y_opt.unwrap(),
                ps_uv: ps_uv_opt.unwrap(),
                ps_rgba: ps_rgba_opt.unwrap(),
                sampler: samp_opt.unwrap(),
                cbuffer: cb_opt.unwrap(),
                src: None,
                dst_nv12: None,
                dst_rgba: None,
                adapter_name,
            })
        }
    }

    fn ensure_src(&mut self, w: u32, h: u32) -> Result<(), String> {
        if self.src.as_ref().map(|s| s.w == w && s.h == h).unwrap_or(false) {
            return Ok(());
        }
        unsafe {
            let mk_srv_tex = |tw: u32, th: u32, fmt: DXGI_FORMAT| -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView), String> {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: tw,
                    Height: th,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: fmt,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    ..Default::default()
                };
                let mut tex_opt = None;
                self.device.CreateTexture2D(&desc, None, Some(&mut tex_opt))
                    .map_err(|e| format!("CreateTexture2D src: {e:?}"))?;
                let tex = tex_opt.unwrap();
                let mut srv_opt = None;
                self.device.CreateShaderResourceView(&tex, None, Some(&mut srv_opt))
                    .map_err(|e| format!("CreateSRV src: {e:?}"))?;
                Ok((tex, srv_opt.unwrap()))
            };
            let (tex_y, srv_y) = mk_srv_tex(w, h, DXGI_FORMAT_R8_UNORM)?;
            let (tex_uv, srv_uv) = mk_srv_tex(w / 2, h / 2, DXGI_FORMAT_R8G8_UNORM)?;
            self.src = Some(SrcTextures { w, h, tex_y, srv_y, tex_uv, srv_uv });
            Ok(())
        }
    }

    fn ensure_dst_nv12(&mut self, w: u32, h: u32) -> Result<(), String> {
        if self.dst_nv12.as_ref().map(|d| d.w == w && d.h == h).unwrap_or(false) {
            return Ok(());
        }
        unsafe {
            let mk_rt = |tw: u32, th: u32, fmt: DXGI_FORMAT| -> Result<(ID3D11Texture2D, ID3D11RenderTargetView, ID3D11Texture2D), String> {
                let rt_desc = D3D11_TEXTURE2D_DESC {
                    Width: tw,
                    Height: th,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: fmt,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                    ..Default::default()
                };
                let mut rt_opt = None;
                self.device.CreateTexture2D(&rt_desc, None, Some(&mut rt_opt))
                    .map_err(|e| format!("CreateTexture2D rt: {e:?}"))?;
                let rt = rt_opt.unwrap();
                let mut rtv_opt = None;
                self.device.CreateRenderTargetView(&rt, None, Some(&mut rtv_opt))
                    .map_err(|e| format!("CreateRTV: {e:?}"))?;

                let stg_desc = D3D11_TEXTURE2D_DESC {
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..rt_desc
                };
                let mut stg_opt = None;
                self.device.CreateTexture2D(&stg_desc, None, Some(&mut stg_opt))
                    .map_err(|e| format!("CreateTexture2D staging: {e:?}"))?;
                Ok((rt, rtv_opt.unwrap(), stg_opt.unwrap()))
            };
            let (rt_y, rtv_y, stg_y) = mk_rt(w, h, DXGI_FORMAT_R8_UNORM)?;
            let (rt_uv, rtv_uv, stg_uv) = mk_rt(w / 2, h / 2, DXGI_FORMAT_R8G8_UNORM)?;
            self.dst_nv12 = Some(Nv12Targets { w, h, rt_y, rtv_y, stg_y, rt_uv, rtv_uv, stg_uv });
            Ok(())
        }
    }

    fn ensure_dst_rgba(&mut self, w: u32, h: u32) -> Result<(), String> {
        if self.dst_rgba.as_ref().map(|d| d.w == w && d.h == h).unwrap_or(false) {
            return Ok(());
        }
        unsafe {
            let rt_desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let mut rt_opt = None;
            self.device.CreateTexture2D(&rt_desc, None, Some(&mut rt_opt))
                .map_err(|e| format!("CreateTexture2D rgba rt: {e:?}"))?;
            let rt = rt_opt.unwrap();
            let mut rtv_opt = None;
            self.device.CreateRenderTargetView(&rt, None, Some(&mut rtv_opt))
                .map_err(|e| format!("CreateRTV rgba: {e:?}"))?;
            let stg_desc = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..rt_desc
            };
            let mut stg_opt = None;
            self.device.CreateTexture2D(&stg_desc, None, Some(&mut stg_opt))
                .map_err(|e| format!("CreateTexture2D rgba staging: {e:?}"))?;
            self.dst_rgba = Some(RgbaTarget { w, h, rt, rtv: rtv_opt.unwrap(), stg: stg_opt.unwrap() });
            Ok(())
        }
    }

    /// Runs GPU rotation, supersampled downscaling, and BT.601/full -> BT.709/limited
    /// color normalization into packed NV12 (`out_nv12`) and optional preview RGBA8 (`out_rgba`).
    #[allow(clippy::too_many_arguments)]
    pub fn process_nv12(
        &mut self,
        src_nv12: &[u8],
        src_w: u32,
        src_h: u32,
        out_w: u32,
        out_h: u32,
        prev_w: u32,
        prev_h: u32,
        rot_deg: u16,
        color: VideoColorInfo,
        out_nv12: &mut Vec<u8>,
        out_rgba: &mut Vec<u8>,
        emit_preview: bool,
    ) -> Result<(), String> {
        let src_w = src_w & !1;
        let src_h = src_h & !1;
        let out_w = out_w & !1;
        let out_h = out_h & !1;
        if src_w == 0 || src_h == 0 || out_w == 0 || out_h == 0 {
            return Err("invalid zero dimensions for GpuVideoProcessor".into());
        }
        let y_bytes = (src_w * src_h) as usize;
        if src_nv12.len() < y_bytes * 3 / 2 {
            return Err("source NV12 buffer too short".into());
        }

        self.ensure_src(src_w, src_h)?;
        self.ensure_dst_nv12(out_w, out_h)?;
        if emit_preview && prev_w > 0 && prev_h > 0 {
            self.ensure_dst_rgba(prev_w, prev_h)?;
        }

        let (kr, kb) = matrix_kr_kb(color.matrix_coefficients);
        let (eff_out_w, eff_out_h) = match rot_deg {
            90 | 270 => (out_h, out_w),
            _ => (out_w, out_h),
        };
        let ss_nv12 = (src_w as f32 / eff_out_w as f32 > 1.35 || src_h as f32 / eff_out_h as f32 > 1.35) as u32;

        unsafe {
            let src = self.src.as_ref().unwrap();
            self.ctx.UpdateSubresource(&src.tex_y, 0, None, src_nv12.as_ptr() as *const c_void, src_w, 0);
            self.ctx.UpdateSubresource(&src.tex_uv, 0, None, src_nv12.as_ptr().add(y_bytes) as *const c_void, src_w, 0);

            self.ctx.IASetInputLayout(None);
            self.ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.ctx.VSSetShader(&self.vs, None);
            let srvs = [Some(src.srv_y.clone()), Some(src.srv_uv.clone())];
            self.ctx.PSSetShaderResources(0, Some(&srvs));
            let samps = [Some(self.sampler.clone())];
            self.ctx.PSSetSamplers(0, Some(&samps));
            let cbs = [Some(self.cbuffer.clone())];
            self.ctx.PSSetConstantBuffers(0, Some(&cbs));

            // Pass 1: NV12 Y plane
            let dst = self.dst_nv12.as_ref().unwrap();
            let params_y = ShaderParams {
                rot_code: rotation_code(rot_deg),
                full_range: color.full_range as u32,
                kr,
                kb,
                inv_out_w: 1.0 / out_w as f32,
                inv_out_h: 1.0 / out_h as f32,
                supersample: ss_nv12,
                _pad: 0,
            };
            self.ctx.UpdateSubresource(&self.cbuffer, 0, None, &params_y as *const _ as *const c_void, 0, 0);
            let vp_y = D3D11_VIEWPORT {
                Width: out_w as f32,
                Height: out_h as f32,
                MaxDepth: 1.0,
                ..Default::default()
            };
            self.ctx.RSSetViewports(Some(&[vp_y]));
            self.ctx.OMSetRenderTargets(Some(&[Some(dst.rtv_y.clone())]), None);
            self.ctx.PSSetShader(&self.ps_y, None);
            self.ctx.Draw(3, 0);

            // Pass 2: NV12 UV plane
            let vp_uv = D3D11_VIEWPORT {
                Width: (out_w / 2) as f32,
                Height: (out_h / 2) as f32,
                MaxDepth: 1.0,
                ..Default::default()
            };
            self.ctx.RSSetViewports(Some(&[vp_uv]));
            self.ctx.OMSetRenderTargets(Some(&[Some(dst.rtv_uv.clone())]), None);
            self.ctx.PSSetShader(&self.ps_uv, None);
            self.ctx.Draw(3, 0);

            // Pass 3: Preview RGBA (always supersampled when downscaled)
            let do_prev = emit_preview && prev_w > 0 && prev_h > 0;
            if do_prev {
                let prt = self.dst_rgba.as_ref().unwrap();
                let params_p = ShaderParams {
                    inv_out_w: 1.0 / prev_w as f32,
                    inv_out_h: 1.0 / prev_h as f32,
                    supersample: 1,
                    ..params_y
                };
                self.ctx.UpdateSubresource(&self.cbuffer, 0, None, &params_p as *const _ as *const c_void, 0, 0);
                let vp_p = D3D11_VIEWPORT {
                    Width: prev_w as f32,
                    Height: prev_h as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                };
                self.ctx.RSSetViewports(Some(&[vp_p]));
                self.ctx.OMSetRenderTargets(Some(&[Some(prt.rtv.clone())]), None);
                self.ctx.PSSetShader(&self.ps_rgba, None);
                self.ctx.Draw(3, 0);
            }

            // Copy NV12 render targets -> staging and read back tightly packed.
            self.ctx.OMSetRenderTargets(None, None);
            self.ctx.CopyResource(&dst.stg_y, &dst.rt_y);
            self.ctx.CopyResource(&dst.stg_uv, &dst.rt_uv);
            if do_prev {
                let prt = self.dst_rgba.as_ref().unwrap();
                self.ctx.CopyResource(&prt.stg, &prt.rt);
            }

            let out_y_bytes = (out_w * out_h) as usize;
            let total_nv12 = out_y_bytes * 3 / 2;
            if out_nv12.len() != total_nv12 {
                out_nv12.resize(total_nv12, 0);
            }

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&dst.stg_y, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("Map staging Y: {e:?}"))?;
            for row in 0..out_h as usize {
                let s_ptr = (mapped.pData as *const u8).add(row * mapped.RowPitch as usize);
                let d_off = row * out_w as usize;
                ptr::copy_nonoverlapping(s_ptr, out_nv12.as_mut_ptr().add(d_off), out_w as usize);
            }
            self.ctx.Unmap(&dst.stg_y, 0);

            self.ctx.Map(&dst.stg_uv, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("Map staging UV: {e:?}"))?;
            for row in 0..(out_h / 2) as usize {
                let s_ptr = (mapped.pData as *const u8).add(row * mapped.RowPitch as usize);
                let d_off = out_y_bytes + row * out_w as usize;
                ptr::copy_nonoverlapping(s_ptr, out_nv12.as_mut_ptr().add(d_off), out_w as usize);
            }
            self.ctx.Unmap(&dst.stg_uv, 0);

            if do_prev {
                let prt = self.dst_rgba.as_ref().unwrap();
                let rgba_len = (prev_w * prev_h * 4) as usize;
                if out_rgba.len() != rgba_len {
                    out_rgba.resize(rgba_len, 0);
                }
                self.ctx.Map(&prt.stg, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| format!("Map staging RGBA: {e:?}"))?;
                let row_bytes = (prev_w * 4) as usize;
                for row in 0..prev_h as usize {
                    let s_ptr = (mapped.pData as *const u8).add(row * mapped.RowPitch as usize);
                    let d_off = row * row_bytes;
                    ptr::copy_nonoverlapping(s_ptr, out_rgba.as_mut_ptr().add(d_off), row_bytes);
                }
                self.ctx.Unmap(&prt.stg, 0);
            }

            Ok(())
        }
    }
}

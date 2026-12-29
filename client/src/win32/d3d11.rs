//! Adaptive Windows Direct3D 11 / DXGI desktop presenter.
//! - Loads `d3d11.dll` and `d3dcompiler_47.dll` dynamically from `System32` so
//!   `xb-viewer.exe` carries zero static DLL imports to D3D11/DXGI/FXC.
//! - In `Auto` mode, enables D3D11 only on real hardware adapters outside RDP
//!   remote sessions, avoiding software rasterizers (WARP / Microsoft Basic Render
//!   Driver / llvmpipe).
//! - Uses a 2-pass separable GPU filter pipeline backed by precomputed 1D filter
//!   weight LUT textures (Lanczos-2 downscale, Catmull-Rom upscale; zero `sin()`
//!   in HLSL) and `IDXGISwapChain1::Present1` dirty-rect presentation when the
//!   swap effect preserves backbuffer contents.
//! - Detaches its swapchain cleanly whenever GDI takes over (explicit GDI mode,
//!   windowed reconnect banner, or runtime device loss).
use super::launcher;
use std::{
    ffi::c_void,
    ptr::{null, null_mut},
    sync::OnceLock,
};
use windows::{
    Win32::{
        Foundation::{DXGI_STATUS_OCCLUDED, HWND as WinHwnd, RECT as WinRect},
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
                D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
                D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, D3D11_SRV_DIMENSION_TEXTURE1DARRAY,
                Fxc::D3DCOMPILE_OPTIMIZATION_LEVEL3, ID3DBlob,
            },
            Direct3D11::{
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
                D3D11_BOX, D3D11_BUFFER_DESC, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_SINGLETHREADED,
                D3D11_REQ_TEXTURE1D_U_DIMENSION, D3D11_SDK_VERSION,
                D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0,
                D3D11_SUBRESOURCE_DATA, D3D11_TEX1D_ARRAY_SRV, D3D11_TEXTURE1D_DESC,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, ID3D11Buffer,
                ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
                ID3D11ShaderResourceView, ID3D11Texture1D, ID3D11Texture2D, ID3D11VertexShader,
            },
            Dxgi::{
                Common::{
                    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_SAMPLE_DESC,
                },
                DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_MWA_NO_ALT_ENTER, DXGI_MWA_NO_WINDOW_CHANGES,
                DXGI_PRESENT, DXGI_PRESENT_PARAMETERS, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
                DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT, DXGI_SWAP_EFFECT_DISCARD,
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_SWAP_EFFECT_SEQUENTIAL,
                DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter1, IDXGIDevice, IDXGIFactory2,
                IDXGISwapChain, IDXGISwapChain1,
            },
        },
    },
    core::{HRESULT, Interface},
};
use windows_sys::Win32::{
    Foundation::HWND,
    System::LibraryLoader::{
        GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    },
    UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION},
};
use xb_client::interaction::Viewport;
use xb_protocol::{Rect, Size};

type FnD3D11CreateDevice = unsafe extern "system" fn(
    padapter: *mut c_void,
    drivertype: D3D_DRIVER_TYPE,
    software: *mut c_void,
    flags: D3D11_CREATE_DEVICE_FLAG,
    pfeaturelevels: *const D3D_FEATURE_LEVEL,
    featurelevels: u32,
    sdkversion: u32,
    ppdevice: *mut *mut c_void,
    pfeaturelevel: *mut D3D_FEATURE_LEVEL,
    ppimmediatecontext: *mut *mut c_void,
) -> HRESULT;

type FnD3DCompile = unsafe extern "system" fn(
    psrcdata: *const c_void,
    srcdatasize: usize,
    pfilename: *const u8,
    pdefines: *const c_void,
    pinclude: *mut c_void,
    pentrypoint: *const u8,
    ptarget: *const u8,
    flags1: u32,
    flags2: u32,
    ppcode: *mut *mut c_void,
    pperrormsgs: *mut *mut c_void,
) -> HRESULT;

struct D3dLibs {
    create_device: FnD3D11CreateDevice,
    compile: FnD3DCompile,
}

static D3D_LIBS: OnceLock<Result<D3dLibs, String>> = OnceLock::new();

fn load_libs() -> Result<&'static D3dLibs, String> {
    D3D_LIBS
        .get_or_init(|| unsafe {
            let d3d11 = LoadLibraryExW(
                super::wide("d3d11.dll").as_ptr(),
                null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            );
            if d3d11.is_null() {
                return Err("d3d11.dll unavailable".to_owned());
            }
            let d3dc = LoadLibraryExW(
                super::wide("d3dcompiler_47.dll").as_ptr(),
                null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            );
            if d3dc.is_null() {
                return Err("d3dcompiler_47.dll unavailable".to_owned());
            }
            let create_sym = GetProcAddress(d3d11, c"D3D11CreateDevice".as_ptr().cast())
                .ok_or_else(|| "missing D3D11CreateDevice".to_owned())?;
            let compile_sym = GetProcAddress(d3dc, c"D3DCompile".as_ptr().cast())
                .ok_or_else(|| "missing D3DCompile".to_owned())?;
            Ok(D3dLibs {
                create_device: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    FnD3D11CreateDevice,
                >(create_sym),
                compile: std::mem::transmute::<unsafe extern "system" fn() -> isize, FnD3DCompile>(
                    compile_sym,
                ),
            })
        })
        .as_ref()
        .map_err(Clone::clone)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderPreference {
    Auto,
    D3d11,
    /// Test-only override (`XBRIDGE_RENDER=d3d11-warp`) allowing headless Wine
    /// suites to exercise the full D3D11/HLSL pipeline via llvmpipe/WARP.
    D3d11Warp,
    Gdi,
}

impl RenderPreference {
    pub fn from_env() -> Self {
        match std::env::var("XBRIDGE_RENDER")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "d3d11" | "gpu" => Self::D3d11,
            "d3d11-warp" | "warp" => Self::D3d11Warp,
            "gdi" | "cpu" => Self::Gdi,
            _ => Self::Auto,
        }
    }
}

/// Maximum filter taps per destination pixel (`filter_scale <= 4.0` yields at
/// most 17 taps for Lanczos-2; 5 `float4` weight slices hold up to 20 taps).
const LUT_WEIGHT_SLICES: usize = 5;
const LUT_MAX_TAPS: usize = LUT_WEIGHT_SLICES * 4;
/// Slice 0 holds `(start, count, 0, 0)`, slices `1..=5` hold packed weights.
const LUT_SLICES: usize = 1 + LUT_WEIGHT_SLICES;
const MAX_DIRTY_RECTS: usize = 32;
const MAX_PENDING_SRC_DIRTY: usize = 64;
const D3D10_REQ_TEXTURE1D_U_DIMENSION: u32 = 8192;

#[repr(C)]
#[derive(Clone, Copy)]
struct ShaderParams {
    origin_x: f32,
    origin_y: f32,
    src_w: i32,
    src_h: i32,
    dst_w: i32,
    dst_h: i32,
    pad0: u32,
    pad1: u32,
}

const HLSL_SRC: &str = r#"
Texture2D<float4> src_tex : register(t0);
Texture1DArray<float4> lut_tex : register(t1);
cbuffer Params : register(b0) {
    float origin_x;
    float origin_y;
    int src_w;
    int src_h;
    int dst_w;
    int dst_h;
    uint pad0;
    uint pad1;
};

float4 vs_main(uint vid : SV_VertexID) : SV_Position {
    float2 uv = float2(vid & 1, (vid >> 1) & 1);
    return float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
}

float4 ps_copy(float4 pos : SV_Position) : SV_Target {
    int2 ij = clamp(
        int2(int(floor(pos.x - origin_x)), int(floor(pos.y - origin_y))),
        int2(0, 0),
        int2(src_w - 1, src_h - 1)
    );
    return float4(src_tex.Load(int3(ij, 0)).rgb, 1.0);
}

float4 ps_horiz(float4 pos : SV_Position) : SV_Target {
    int dx = clamp(int(floor(pos.x)), 0, dst_w - 1);
    int sy = clamp(int(floor(pos.y)), 0, src_h - 1);
    float2 meta = lut_tex.Load(int3(dx, 0, 0)).xy;
    int start = int(meta.x);
    int count = int(meta.y);
    int max_x = src_w - 1;
    float3 acc = float3(0.0, 0.0, 0.0);
    float4 w0 = lut_tex.Load(int3(dx, 1, 0));
    acc += src_tex.Load(int3(min(start + 0, max_x), sy, 0)).rgb * w0.x;
    if (count > 1) acc += src_tex.Load(int3(min(start + 1, max_x), sy, 0)).rgb * w0.y;
    if (count > 2) acc += src_tex.Load(int3(min(start + 2, max_x), sy, 0)).rgb * w0.z;
    if (count > 3) acc += src_tex.Load(int3(min(start + 3, max_x), sy, 0)).rgb * w0.w;
    [loop]
    for (int t = 4; t < count; t += 4) {
        float4 wv = lut_tex.Load(int3(dx, 1 + (t >> 2), 0));
        acc += src_tex.Load(int3(min(start + t + 0, max_x), sy, 0)).rgb * wv.x;
        if (t + 1 < count) acc += src_tex.Load(int3(min(start + t + 1, max_x), sy, 0)).rgb * wv.y;
        if (t + 2 < count) acc += src_tex.Load(int3(min(start + t + 2, max_x), sy, 0)).rgb * wv.z;
        if (t + 3 < count) acc += src_tex.Load(int3(min(start + t + 3, max_x), sy, 0)).rgb * wv.w;
    }
    return float4(saturate(acc), 1.0);
}

float4 ps_vert(float4 pos : SV_Position) : SV_Target {
    int dx = clamp(int(floor(pos.x - origin_x)), 0, dst_w - 1);
    int dy = clamp(int(floor(pos.y - origin_y)), 0, dst_h - 1);
    float2 meta = lut_tex.Load(int3(dy, 0, 0)).xy;
    int start = int(meta.x);
    int count = int(meta.y);
    int max_y = src_h - 1;
    float3 acc = float3(0.0, 0.0, 0.0);
    float4 w0 = lut_tex.Load(int3(dy, 1, 0));
    acc += src_tex.Load(int3(dx, min(start + 0, max_y), 0)).rgb * w0.x;
    if (count > 1) acc += src_tex.Load(int3(dx, min(start + 1, max_y), 0)).rgb * w0.y;
    if (count > 2) acc += src_tex.Load(int3(dx, min(start + 2, max_y), 0)).rgb * w0.z;
    if (count > 3) acc += src_tex.Load(int3(dx, min(start + 3, max_y), 0)).rgb * w0.w;
    [loop]
    for (int t = 4; t < count; t += 4) {
        float4 wv = lut_tex.Load(int3(dy, 1 + (t >> 2), 0));
        acc += src_tex.Load(int3(dx, min(start + t + 0, max_y), 0)).rgb * wv.x;
        if (t + 1 < count) acc += src_tex.Load(int3(dx, min(start + t + 1, max_y), 0)).rgb * wv.y;
        if (t + 2 < count) acc += src_tex.Load(int3(dx, min(start + t + 2, max_y), 0)).rgb * wv.z;
        if (t + 3 < count) acc += src_tex.Load(int3(dx, min(start + t + 3, max_y), 0)).rgb * wv.w;
    }
    return float4(saturate(acc), 1.0);
}
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PixelRect {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl PixelRect {
    fn is_empty(self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    fn intersect(self, other: Self) -> Self {
        Self {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        }
    }

    fn overlaps_or_touches(self, other: Self) -> bool {
        self.x0 <= other.x1 && other.x0 <= self.x1 && self.y0 <= other.y1 && other.y0 <= self.y1
    }

    fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    fn contains(self, other: Self) -> bool {
        self.x0 <= other.x0 && self.y0 <= other.y0 && self.x1 >= other.x1 && self.y1 >= other.y1
    }

    fn to_win_rect(self) -> WinRect {
        WinRect {
            left: self.x0,
            top: self.y0,
            right: self.x1,
            bottom: self.y1,
        }
    }
}

fn rect_within(r: Rect, w: i32, h: i32) -> Option<PixelRect> {
    let x0 = r.x.clamp(0, w);
    let y0 = r.y.clamp(0, h);
    let x1 = r.x.saturating_add(r.size.w as i32).clamp(0, w);
    let y1 = r.y.saturating_add(r.size.h as i32).clamp(0, h);
    let pr = PixelRect { x0, y0, x1, y1 };
    (!pr.is_empty()).then_some(pr)
}

fn merge_rects(mut rects: Vec<PixelRect>) -> Vec<PixelRect> {
    rects.retain(|r| !r.is_empty());
    let mut changed = true;
    while changed {
        changed = false;
        let mut i = 0;
        while i < rects.len() {
            let mut j = i + 1;
            while j < rects.len() {
                if rects[i].overlaps_or_touches(rects[j]) {
                    rects[i] = rects[i].union(rects[j]);
                    rects.swap_remove(j);
                    changed = true;
                } else {
                    j += 1;
                }
            }
            i += 1;
        }
    }
    if rects.len() > MAX_DIRTY_RECTS {
        let mut bounds = rects[0];
        for &r in &rects[1..] {
            bounds = bounds.union(r);
        }
        rects.clear();
        rects.push(bounds);
    }
    rects
}

#[derive(Debug, PartialEq, Eq)]
enum PresentPlan {
    /// Nothing changed in the viewport or expose rect; keep the current
    /// frontbuffer on screen without calling `Present`.
    Skip,
    /// Draw and pass the exact same `dirty_rects` to `Present1` so every
    /// modified pixel lies inside `pDirtyRects`.
    Dirty {
        dirty_rects: Vec<PixelRect>,
        next_prev_dirty: Vec<PixelRect>,
    },
    /// Clear, redraw the full viewport, and call `Present(0, 0)`.
    Full,
}

fn plan_dirty_present(
    swap_effect: DXGI_SWAP_EFFECT,
    present1_supported: bool,
    client_bounds: PixelRect,
    prev_dirty: Option<&[PixelRect]>,
    src_bb: &[PixelRect],
    expose_rect: Option<PixelRect>,
) -> PresentPlan {
    if !present1_supported
        || !matches!(
            swap_effect,
            DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL | DXGI_SWAP_EFFECT_SEQUENTIAL
        )
    {
        return PresentPlan::Full;
    }
    let is_flip = swap_effect == DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
    if is_flip && prev_dirty.is_none() {
        return PresentPlan::Full;
    }
    let mut present_list = src_bb.to_vec();
    if let Some(exp) = expose_rect {
        present_list.push(exp);
    }
    let present_rects = merge_rects(present_list);
    if present_rects.is_empty() {
        return PresentPlan::Skip;
    }
    let dirty_rects = if is_flip {
        let prev = prev_dirty.unwrap();
        let mut all = Vec::with_capacity(prev.len() + present_rects.len());
        all.extend_from_slice(prev);
        all.extend_from_slice(&present_rects);
        merge_rects(all)
    } else {
        present_rects
    };
    if dirty_rects.is_empty() {
        return PresentPlan::Skip;
    }
    if dirty_rects.len() > MAX_DIRTY_RECTS || dirty_rects.iter().any(|r| r.contains(client_bounds))
    {
        return PresentPlan::Full;
    }
    let next_prev_dirty = if is_flip { src_bb.to_vec() } else { Vec::new() };
    PresentPlan::Dirty {
        dirty_rects,
        next_prev_dirty,
    }
}

fn sinc(x: f64) -> f64 {
    let ax = x.abs();
    if ax < 1e-8 {
        1.0
    } else {
        let px = std::f64::consts::PI * ax;
        px.sin() / px
    }
}

fn lanczos2(x: f64) -> f64 {
    let ax = x.abs();
    if ax >= 2.0 {
        0.0
    } else {
        sinc(ax) * sinc(ax * 0.5)
    }
}

fn catmull_rom(x: f64) -> f64 {
    let ax = x.abs();
    if ax <= 1.0 {
        (1.5 * ax - 2.5) * ax * ax + 1.0
    } else if ax < 2.0 {
        ((-0.5 * ax + 2.5) * ax - 4.0) * ax + 2.0
    } else {
        0.0
    }
}

struct FilterLutData {
    starts: Vec<i32>,
    ends: Vec<i32>,
    slices: Vec<Vec<[f32; 4]>>,
}

fn build_filter_lut_data(src_len: u32, dst_len: u32) -> Result<FilterLutData, String> {
    if src_len == 0 || dst_len == 0 {
        return Err("invalid LUT dimensions".to_owned());
    }
    let src_n = src_len as usize;
    let dst_n = dst_len as usize;
    let mut starts = Vec::with_capacity(dst_n);
    let mut ends = Vec::with_capacity(dst_n);
    let mut slices = vec![vec![[0.0f32; 4]; dst_n]; LUT_SLICES];

    if src_n == dst_n {
        for d in 0..dst_n {
            starts.push(d as i32);
            ends.push((d + 1) as i32);
            slices[0][d] = [d as f32, 1.0, 0.0, 0.0];
            slices[1][d] = [1.0, 0.0, 0.0, 0.0];
        }
        return Ok(FilterLutData {
            starts,
            ends,
            slices,
        });
    }

    let ratio = src_n as f64 / dst_n as f64;
    let downscale = dst_n < src_n;
    let filter_scale = if downscale { ratio.min(4.0) } else { 1.0 };
    let support = 2.0 * filter_scale;
    let max_src = src_n as isize - 1;
    let mut raw = Vec::with_capacity(LUT_MAX_TAPS);

    for d in 0..dst_n {
        let center = (d as f64 + 0.5) * ratio - 0.5;
        let left = (center - support).ceil() as isize;
        let right = (center + support).floor() as isize;
        let s0 = left.clamp(0, max_src) as usize;
        let s1 = right.clamp(0, max_src).max(s0 as isize) as usize;
        let tap_count = s1 - s0 + 1;
        if tap_count > LUT_MAX_TAPS {
            return Err(format!(
                "filter tap count {tap_count} exceeds {LUT_MAX_TAPS}"
            ));
        }
        raw.clear();
        raw.resize(tap_count, 0.0f64);
        for k in left..=right {
            let dist = (k as f64 - center) / filter_scale;
            let w = if downscale {
                lanczos2(dist)
            } else {
                catmull_rom(dist)
            };
            let clamped = k.clamp(0, max_src) as usize;
            raw[clamped - s0] += w;
        }
        let sum: f64 = raw.iter().sum();
        let inv = if sum.abs() > 1e-9 { 1.0 / sum } else { 0.0 };
        slices[0][d] = [s0 as f32, tap_count as f32, 0.0, 0.0];
        for (t, &w) in raw.iter().enumerate() {
            slices[1 + (t >> 2)][d][t & 3] = (w * inv) as f32;
        }
        starts.push(s0 as i32);
        ends.push((s0 + tap_count) as i32);
    }

    Ok(FilterLutData {
        starts,
        ends,
        slices,
    })
}

fn lut_dst_range(starts: &[i32], ends: &[i32], s0: i32, s1: i32) -> Option<(i32, i32)> {
    if s0 >= s1 || starts.is_empty() {
        return None;
    }
    let d0 = ends.partition_point(|&e| e <= s0);
    let d1 = starts.partition_point(|&s| s < s1);
    (d0 < d1).then_some((d0 as i32, d1 as i32))
}

fn lut_src_range(starts: &[i32], ends: &[i32], d0: i32, d1: i32) -> Option<(i32, i32)> {
    let n = starts.len() as i32;
    let a = d0.clamp(0, n) as usize;
    let b = d1.clamp(0, n) as usize;
    (a < b).then(|| (starts[a], ends[b - 1]))
}

struct FilterLut {
    src_len: u32,
    dst_len: u32,
    starts: Vec<i32>,
    ends: Vec<i32>,
    _tex: ID3D11Texture1D,
    srv: ID3D11ShaderResourceView,
}

impl FilterLut {
    fn create(
        device: &ID3D11Device,
        max_dim: u32,
        src_len: u32,
        dst_len: u32,
    ) -> Result<Self, String> {
        if dst_len > max_dim {
            return Err(format!(
                "LUT width {dst_len} exceeds device limit {max_dim}"
            ));
        }
        let data = build_filter_lut_data(src_len, dst_len)?;
        let desc = D3D11_TEXTURE1D_DESC {
            Width: dst_len,
            MipLevels: 1,
            ArraySize: LUT_SLICES as u32,
            Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let row_pitch = dst_len.saturating_mul(std::mem::size_of::<[f32; 4]>() as u32);
        let init: Vec<D3D11_SUBRESOURCE_DATA> = data
            .slices
            .iter()
            .map(|slice| D3D11_SUBRESOURCE_DATA {
                pSysMem: slice.as_ptr().cast(),
                SysMemPitch: row_pitch,
                SysMemSlicePitch: 0,
            })
            .collect();
        let mut tex: Option<ID3D11Texture1D> = None;
        unsafe {
            device
                .CreateTexture1D(&desc, Some(init.as_ptr()), Some(&mut tex))
                .map_err(|e| format!("CreateTexture1D(LUT): {e}"))?;
        }
        let tex = tex.ok_or_else(|| "missing LUT texture".to_owned())?;
        let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE1DARRAY,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture1DArray: D3D11_TEX1D_ARRAY_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    FirstArraySlice: 0,
                    ArraySize: LUT_SLICES as u32,
                },
            },
        };
        let mut srv: Option<ID3D11ShaderResourceView> = None;
        unsafe {
            device
                .CreateShaderResourceView(&tex, Some(&srv_desc), Some(&mut srv))
                .map_err(|e| format!("CreateShaderResourceView(LUT): {e}"))?;
        }
        let srv = srv.ok_or_else(|| "missing LUT SRV".to_owned())?;
        Ok(Self {
            src_len,
            dst_len,
            starts: data.starts,
            ends: data.ends,
            _tex: tex,
            srv,
        })
    }

    fn dst_range(&self, s0: i32, s1: i32) -> Option<(i32, i32)> {
        lut_dst_range(&self.starts, &self.ends, s0, s1)
    }

    fn src_range(&self, d0: i32, d1: i32) -> Option<(i32, i32)> {
        lut_src_range(&self.starts, &self.ends, d0, d1)
    }
}

struct MidTarget {
    width: u32,
    height: u32,
    _tex: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    srv: ID3D11ShaderResourceView,
}

impl MidTarget {
    fn create(device: &ID3D11Device, width: u32, height: u32) -> Result<Self, String> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .map_err(|e| format!("CreateTexture2D(mid): {e}"))?;
        }
        let tex = tex.ok_or_else(|| "missing intermediate texture".to_owned())?;
        let mut rtv: Option<ID3D11RenderTargetView> = None;
        let mut srv: Option<ID3D11ShaderResourceView> = None;
        unsafe {
            device
                .CreateRenderTargetView(&tex, None, Some(&mut rtv))
                .map_err(|e| format!("CreateRenderTargetView(mid): {e}"))?;
            device
                .CreateShaderResourceView(&tex, None, Some(&mut srv))
                .map_err(|e| format!("CreateShaderResourceView(mid): {e}"))?;
        }
        let rtv = rtv.ok_or_else(|| "missing intermediate RTV".to_owned())?;
        let srv = srv.ok_or_else(|| "missing intermediate SRV".to_owned())?;
        Ok(Self {
            width,
            height,
            _tex: tex,
            rtv,
            srv,
        })
    }
}

type ViewKey = (i32, i32, i32, i32, i32, i32, i32, i32, Size, u32);

struct DeviceState {
    adapter_name: String,
    max_tex1d: u32,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps_copy: ID3D11PixelShader,
    ps_horiz: ID3D11PixelShader,
    ps_vert: ID3D11PixelShader,
    params: ID3D11Buffer,
    swapchain: Option<IDXGISwapChain>,
    swapchain1: Option<IDXGISwapChain1>,
    swap_effect: DXGI_SWAP_EFFECT,
    present1_supported: bool,
    swap_baseline_valid: bool,
    /// For `DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL` (`BufferCount = 2`), tracks the
    /// backbuffer dirty rects from the preceding frame so the recycled buffer
    /// is brought into sync before `Present1`. `None` forces a full redraw.
    prev_dirty: Option<Vec<PixelRect>>,
    last_view: Option<ViewKey>,
    rtv: Option<ID3D11RenderTargetView>,
    swap_size: (u32, u32),
    swap_hwnd: usize,
    src_tex: Option<ID3D11Texture2D>,
    src_srv: Option<ID3D11ShaderResourceView>,
    src_size: Size,
    mid: Option<MidTarget>,
    mid_valid: bool,
    mid_valid_vp: Option<(i32, i32, i32, i32)>,
    h_lut: Option<FilterLut>,
    v_lut: Option<FilterLut>,
    uploaded_epoch: Option<u64>,
    full_stamp: Option<(u64, u64)>,
    pending_src_dirty: Option<Vec<Rect>>,
}

fn is_running_under_wine() -> bool {
    // SAFETY: ntdll.dll is mapped in every Win32/Wine process; we only probe
    // the well-known Wine export without calling it.
    unsafe {
        let ntdll = GetModuleHandleW(super::wide("ntdll.dll").as_ptr());
        !ntdll.is_null() && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some()
    }
}

fn decode_utf16z(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_owned()
}

fn is_software_adapter(vendor_id: u32, device_id: u32, flags: u32, name: &str) -> bool {
    if (flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
        return true;
    }
    if vendor_id == 0x1414 && device_id == 0x008c {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    [
        "basic render",
        "software",
        "llvmpipe",
        "softpipe",
        "swrast",
        "lavapipe",
        "warp",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn compile_shader(libs: &D3dLibs, entry: &[u8], target: &[u8]) -> Result<Vec<u8>, String> {
    let mut code: *mut c_void = null_mut();
    let mut errs: *mut c_void = null_mut();
    // SAFETY: entry and target are null-terminated ASCII strings; HLSL_SRC lives for the call.
    let hr = unsafe {
        (libs.compile)(
            HLSL_SRC.as_ptr().cast(),
            HLSL_SRC.len(),
            c"xbridge_present.hlsl".as_ptr().cast(),
            null(),
            null_mut(),
            entry.as_ptr(),
            target.as_ptr(),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            &mut errs,
        )
    };
    let err_blob = (!errs.is_null()).then(|| unsafe { ID3DBlob::from_raw(errs) });
    if hr.is_err() || code.is_null() {
        let detail = err_blob
            .map(|b| unsafe {
                let slice = std::slice::from_raw_parts(
                    b.GetBufferPointer().cast::<u8>(),
                    b.GetBufferSize(),
                );
                String::from_utf8_lossy(slice).trim().to_owned()
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("0x{:08x}", hr.0 as u32));
        return Err(format!("HLSL compile failed: {detail}"));
    }
    // SAFETY: code is a valid COM ID3DBlob with ownership transferred by D3DCompile.
    let blob = unsafe { ID3DBlob::from_raw(code) };
    let bytes = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
            .to_vec()
    };
    Ok(bytes)
}

fn create_pixel_shader(
    device: &ID3D11Device,
    libs: &D3dLibs,
    entry: &[u8],
    label: &str,
) -> Result<ID3D11PixelShader, String> {
    let bytes = compile_shader(libs, entry, b"ps_4_0\0")?;
    let mut ps: Option<ID3D11PixelShader> = None;
    unsafe {
        device
            .CreatePixelShader(&bytes, None, Some(&mut ps))
            .map_err(|e| format!("CreatePixelShader({label}): {e}"))?;
    }
    ps.ok_or_else(|| format!("missing pixel shader ({label})"))
}

fn create_device(allow_software: bool) -> Result<DeviceState, String> {
    let libs = load_libs()?;
    let levels = [
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    let flags = D3D11_CREATE_DEVICE_SINGLETHREADED | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    let try_driver = |driver: D3D_DRIVER_TYPE| -> Result<
        (ID3D11Device, ID3D11DeviceContext, D3D_FEATURE_LEVEL),
        String,
    > {
        let mut raw_dev: *mut c_void = null_mut();
        let mut raw_ctx: *mut c_void = null_mut();
        let mut chosen = D3D_FEATURE_LEVEL_10_0;
        let hr = unsafe {
            (libs.create_device)(
                null_mut(),
                driver,
                null_mut(),
                flags,
                levels.as_ptr(),
                levels.len() as u32,
                D3D11_SDK_VERSION,
                &mut raw_dev,
                &mut chosen,
                &mut raw_ctx,
            )
        };
        if hr.is_err() || raw_dev.is_null() || raw_ctx.is_null() {
            if !raw_dev.is_null() {
                unsafe {
                    let _ = ID3D11Device::from_raw(raw_dev);
                }
            }
            if !raw_ctx.is_null() {
                unsafe {
                    let _ = ID3D11DeviceContext::from_raw(raw_ctx);
                }
            }
            return Err(format!("D3D11CreateDevice failed: 0x{:08x}", hr.0 as u32));
        }
        unsafe {
            Ok((
                ID3D11Device::from_raw(raw_dev),
                ID3D11DeviceContext::from_raw(raw_ctx),
                chosen,
            ))
        }
    };

    let (device, context, feature_level) = match try_driver(D3D_DRIVER_TYPE_HARDWARE) {
        Ok(triple) => triple,
        Err(hw_err) if allow_software => try_driver(D3D_DRIVER_TYPE_WARP)
            .map_err(|warp_err| format!("{hw_err}; WARP: {warp_err}"))?,
        Err(hw_err) => return Err(hw_err),
    };

    let dxgi_dev: IDXGIDevice = device.cast().map_err(|e| format!("IDXGIDevice: {e}"))?;
    let adapter = unsafe { dxgi_dev.GetAdapter() }.map_err(|e| format!("GetAdapter: {e}"))?;
    let adapter1: IDXGIAdapter1 = adapter.cast().map_err(|e| format!("IDXGIAdapter1: {e}"))?;
    let desc = unsafe { adapter1.GetDesc1() }.map_err(|e| format!("GetDesc1: {e}"))?;
    let adapter_name = decode_utf16z(&desc.Description);
    if !allow_software
        && is_software_adapter(desc.VendorId, desc.DeviceId, desc.Flags, &adapter_name)
    {
        return Err(format!("software adapter rejected ({adapter_name})"));
    }

    let vs_bytes = compile_shader(libs, b"vs_main\0", b"vs_4_0\0")?;
    let mut vs: Option<ID3D11VertexShader> = None;
    unsafe {
        device
            .CreateVertexShader(&vs_bytes, None, Some(&mut vs))
            .map_err(|e| format!("CreateVertexShader: {e}"))?;
    }
    let vs = vs.ok_or_else(|| "missing vertex shader".to_owned())?;
    let ps_copy = create_pixel_shader(&device, libs, b"ps_copy\0", "copy")?;
    let ps_horiz = create_pixel_shader(&device, libs, b"ps_horiz\0", "horiz")?;
    let ps_vert = create_pixel_shader(&device, libs, b"ps_vert\0", "vert")?;

    let cb_desc = D3D11_BUFFER_DESC {
        ByteWidth: std::mem::size_of::<ShaderParams>() as u32,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut params: Option<ID3D11Buffer> = None;
    unsafe {
        device
            .CreateBuffer(&cb_desc, None, Some(&mut params))
            .map_err(|e| format!("CreateBuffer: {e}"))?;
    }
    let params = params.ok_or_else(|| "missing constant buffer".to_owned())?;
    let max_tex1d = if feature_level.0 >= D3D_FEATURE_LEVEL_11_0.0 {
        D3D11_REQ_TEXTURE1D_U_DIMENSION
    } else {
        D3D10_REQ_TEXTURE1D_U_DIMENSION
    };

    Ok(DeviceState {
        adapter_name,
        max_tex1d,
        device,
        context,
        vs,
        ps_copy,
        ps_horiz,
        ps_vert,
        params,
        swapchain: None,
        swapchain1: None,
        swap_effect: DXGI_SWAP_EFFECT_DISCARD,
        present1_supported: false,
        swap_baseline_valid: false,
        prev_dirty: None,
        last_view: None,
        rtv: None,
        swap_size: (0, 0),
        swap_hwnd: 0,
        src_tex: None,
        src_srv: None,
        src_size: Size { w: 0, h: 0 },
        mid: None,
        mid_valid: false,
        mid_valid_vp: None,
        h_lut: None,
        v_lut: None,
        uploaded_epoch: None,
        full_stamp: None,
        pending_src_dirty: None,
    })
}

impl DeviceState {
    fn invalidate_swap_baseline(&mut self) {
        self.swap_baseline_valid = false;
        self.prev_dirty = None;
    }

    fn clear_mid_resources(&mut self) {
        self.mid = None;
        self.mid_valid = false;
        self.mid_valid_vp = None;
        self.h_lut = None;
        self.v_lut = None;
    }

    fn detach_swapchain(&mut self) {
        unsafe {
            self.context.PSSetShaderResources(0, Some(&[None, None]));
            self.context.OMSetRenderTargets(None, None);
        }
        self.clear_mid_resources();
        self.rtv = None;
        self.swapchain1 = None;
        self.swapchain = None;
        self.swap_effect = DXGI_SWAP_EFFECT_DISCARD;
        self.present1_supported = false;
        self.invalidate_swap_baseline();
        self.last_view = None;
        self.pending_src_dirty = None;
        self.swap_size = (0, 0);
        self.swap_hwnd = 0;
        unsafe {
            self.context.Flush();
        }
    }

    fn ensure_swapchain(&mut self, hwnd: HWND, width: u32, height: u32) -> Result<(), String> {
        let hwnd_key = hwnd as usize;
        if self.swapchain.is_none() || self.swap_hwnd != hwnd_key {
            self.detach_swapchain();
            let dxgi_dev: IDXGIDevice = self
                .device
                .cast()
                .map_err(|e| format!("IDXGIDevice: {e}"))?;
            let adapter =
                unsafe { dxgi_dev.GetAdapter() }.map_err(|e| format!("GetAdapter: {e}"))?;
            let factory: IDXGIFactory2 =
                unsafe { adapter.GetParent() }.map_err(|e| format!("IDXGIFactory2: {e}"))?;
            let win_hwnd = WinHwnd(hwnd.cast());
            let make_desc = |swap_effect, buffer_count| DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: buffer_count,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: swap_effect,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: 0,
            };
            let candidates = [
                (DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, 2u32),
                (DXGI_SWAP_EFFECT_SEQUENTIAL, 1u32),
                (DXGI_SWAP_EFFECT_DISCARD, 1u32),
            ];
            let mut created = None;
            let mut last_err = None;
            for (effect, count) in candidates {
                match unsafe {
                    factory.CreateSwapChainForHwnd(
                        &self.device,
                        win_hwnd,
                        &make_desc(effect, count),
                        None,
                        None,
                    )
                } {
                    Ok(sc1) => {
                        created = Some((sc1, effect));
                        break;
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            let (sc_raw, swap_effect) = created.ok_or_else(|| {
                format!(
                    "CreateSwapChainForHwnd: {}",
                    last_err.map_or_else(|| "unknown".to_owned(), |e| e.to_string())
                )
            })?;
            unsafe {
                let _ = factory.MakeWindowAssociation(
                    win_hwnd,
                    DXGI_MWA_NO_ALT_ENTER | DXGI_MWA_NO_WINDOW_CHANGES,
                );
            }
            let sc: IDXGISwapChain = sc_raw.cast().map_err(|e| format!("IDXGISwapChain: {e}"))?;
            // Dynamically QI IDXGISwapChain1; only enable Present1 dirty rects on
            // swap effects that preserve backbuffer contents across presents.
            let sc1 = sc.cast::<IDXGISwapChain1>().ok();
            let present1_supported = sc1.is_some()
                && matches!(
                    swap_effect,
                    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL | DXGI_SWAP_EFFECT_SEQUENTIAL
                );
            self.swapchain = Some(sc);
            self.swapchain1 = sc1;
            self.swap_effect = swap_effect;
            self.present1_supported = present1_supported;
            self.invalidate_swap_baseline();
            self.last_view = None;
            self.swap_hwnd = hwnd_key;
            self.swap_size = (width, height);
            self.create_rtv()?;
            return Ok(());
        }

        if self.swap_size != (width, height) || self.rtv.is_none() {
            // Unbind and release all RTV references before ResizeBuffers or DXGI
            // fails (notably on DXGI_SWAP_EFFECT_DISCARD fallback chains).
            unsafe {
                self.context.PSSetShaderResources(0, Some(&[None, None]));
                self.context.OMSetRenderTargets(None, None);
            }
            self.rtv = None;
            let sc = self.swapchain.as_ref().unwrap();
            unsafe {
                sc.ResizeBuffers(
                    0,
                    width,
                    height,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )
            }
            .map_err(|e| format!("ResizeBuffers: {e}"))?;
            self.swap_size = (width, height);
            self.invalidate_swap_baseline();
            self.last_view = None;
            self.create_rtv()?;
        }
        Ok(())
    }

    fn create_rtv(&mut self) -> Result<(), String> {
        let sc = self
            .swapchain
            .as_ref()
            .ok_or_else(|| "missing swapchain".to_owned())?;
        let backbuf: ID3D11Texture2D =
            unsafe { sc.GetBuffer(0) }.map_err(|e| format!("GetBuffer: {e}"))?;
        let mut rtv: Option<ID3D11RenderTargetView> = None;
        unsafe {
            self.device
                .CreateRenderTargetView(&backbuf, None, Some(&mut rtv))
                .map_err(|e| format!("CreateRenderTargetView: {e}"))?;
        }
        self.rtv = rtv;
        if self.rtv.is_none() {
            return Err("missing render target view".to_owned());
        }
        Ok(())
    }

    fn ensure_scaled_resources(
        &mut self,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<(), String> {
        let mut rebuilt = false;
        if self
            .mid
            .as_ref()
            .is_none_or(|m| m.width != dst_w || m.height != src_h)
        {
            self.mid = Some(MidTarget::create(&self.device, dst_w, src_h)?);
            rebuilt = true;
        }
        if self
            .h_lut
            .as_ref()
            .is_none_or(|l| l.src_len != src_w || l.dst_len != dst_w)
        {
            self.h_lut = Some(FilterLut::create(
                &self.device,
                self.max_tex1d,
                src_w,
                dst_w,
            )?);
            rebuilt = true;
        }
        if self
            .v_lut
            .as_ref()
            .is_none_or(|l| l.src_len != src_h || l.dst_len != dst_h)
        {
            self.v_lut = Some(FilterLut::create(
                &self.device,
                self.max_tex1d,
                src_h,
                dst_h,
            )?);
            rebuilt = true;
        }
        if rebuilt {
            self.mid_valid = false;
            self.mid_valid_vp = None;
            self.invalidate_swap_baseline();
        }
        Ok(())
    }

    fn ensure_src_texture(
        &mut self,
        size: Size,
        pixels: &[u8],
        stamp: (u64, u64),
    ) -> Result<bool, String> {
        if self.src_tex.is_some() && self.src_srv.is_some() && self.src_size == size {
            return Ok(false);
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.w,
            Height: size.h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: size.w * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
                .map_err(|e| format!("CreateTexture2D: {e}"))?;
        }
        let tex = tex.ok_or_else(|| "missing source texture".to_owned())?;
        let mut srv: Option<ID3D11ShaderResourceView> = None;
        unsafe {
            self.device
                .CreateShaderResourceView(&tex, None, Some(&mut srv))
                .map_err(|e| format!("CreateShaderResourceView: {e}"))?;
        }
        let srv = srv.ok_or_else(|| "missing source SRV".to_owned())?;
        self.src_tex = Some(tex);
        self.src_srv = Some(srv);
        self.src_size = size;
        self.mid_valid = false;
        self.mid_valid_vp = None;
        self.invalidate_swap_baseline();
        self.pending_src_dirty = None;
        self.uploaded_epoch = Some(stamp.0);
        self.full_stamp = Some(stamp);
        Ok(true)
    }

    fn upload_desktop(
        &mut self,
        size: Size,
        pixels: &[u8],
        stamp: (u64, u64),
        dirty_src: Option<&[Rect]>,
    ) -> Result<u32, String> {
        let min_len = (size.w as usize)
            .checked_mul(size.h as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| "source dimensions overflow".to_owned())?;
        if size.w == 0 || size.h == 0 || pixels.len() < min_len {
            return Err("invalid source image buffer".to_owned());
        }
        let full_pixels = size.w.saturating_mul(size.h);
        if self.ensure_src_texture(size, pixels, stamp)? {
            return Ok(full_pixels);
        }
        let stride = size.w * 4;
        let need_full = self.uploaded_epoch != Some(stamp.0) || dirty_src.is_none();
        if need_full {
            if dirty_src.is_none() {
                self.pending_src_dirty = None;
                self.invalidate_swap_baseline();
            }
            if self.full_stamp == Some(stamp) {
                return Ok(full_pixels);
            }
            let tex = self.src_tex.as_ref().unwrap();
            unsafe {
                self.context
                    .UpdateSubresource(tex, 0, None, pixels.as_ptr().cast(), stride, 0);
            }
            self.uploaded_epoch = Some(stamp.0);
            self.full_stamp = Some(stamp);
            self.mid_valid = false;
            self.mid_valid_vp = None;
            self.invalidate_swap_baseline();
            self.pending_src_dirty = None;
            return Ok(full_pixels);
        }
        let tex = self.src_tex.as_ref().unwrap();
        let rects = dirty_src.unwrap_or(&[]);
        if rects.is_empty() {
            return Ok(0);
        }
        let mut uploaded = 0u32;
        for r in rects {
            let rx0 = r.x.clamp(0, size.w as i32) as u32;
            let ry0 = r.y.clamp(0, size.h as i32) as u32;
            let rx1 = r.x.saturating_add(r.size.w as i32).clamp(0, size.w as i32) as u32;
            let ry1 = r.y.saturating_add(r.size.h as i32).clamp(0, size.h as i32) as u32;
            if rx0 >= rx1 || ry0 >= ry1 {
                continue;
            }
            let b = D3D11_BOX {
                left: rx0,
                top: ry0,
                front: 0,
                right: rx1,
                bottom: ry1,
                back: 1,
            };
            let off = (ry0 as usize * size.w as usize + rx0 as usize) * 4;
            unsafe {
                self.context.UpdateSubresource(
                    tex,
                    0,
                    Some(&b),
                    pixels[off..].as_ptr().cast(),
                    stride,
                    0,
                );
            }
            uploaded = uploaded.saturating_add((rx1 - rx0).saturating_mul(ry1 - ry0));
            if let Some(pending) = self.pending_src_dirty.as_mut() {
                if pending.len() < MAX_PENDING_SRC_DIRTY {
                    pending.push(Rect {
                        x: rx0 as i32,
                        y: ry0 as i32,
                        size: Size {
                            w: rx1 - rx0,
                            h: ry1 - ry0,
                        },
                    });
                } else {
                    self.pending_src_dirty = None;
                }
            }
        }
        self.uploaded_epoch = Some(stamp.0);
        self.full_stamp = None;
        Ok(uploaded)
    }

    fn draw_pass(
        &self,
        rtv: &ID3D11RenderTargetView,
        ps: &ID3D11PixelShader,
        srv0: &ID3D11ShaderResourceView,
        srv1: Option<&ID3D11ShaderResourceView>,
        params: &ShaderParams,
        rects: &[PixelRect],
    ) {
        if rects.is_empty() {
            return;
        }
        let rtvs = [Some(rtv.clone())];
        let srvs = [Some(srv0.clone()), srv1.cloned()];
        let cbs = [Some(self.params.clone())];
        unsafe {
            self.context.UpdateSubresource(
                &self.params,
                0,
                None,
                (params as *const ShaderParams).cast(),
                std::mem::size_of::<ShaderParams>() as u32,
                0,
            );
            self.context.OMSetRenderTargets(Some(&rtvs), None);
            self.context
                .IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            self.context.VSSetShader(&self.vs, None);
            self.context.PSSetShader(ps, None);
            self.context.PSSetShaderResources(0, Some(&srvs));
            self.context.PSSetConstantBuffers(0, Some(&cbs));
            for r in rects {
                if r.is_empty() {
                    continue;
                }
                let vp = D3D11_VIEWPORT {
                    TopLeftX: r.x0 as f32,
                    TopLeftY: r.y0 as f32,
                    Width: (r.x1 - r.x0) as f32,
                    Height: (r.y1 - r.y0) as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                };
                self.context.RSSetViewports(Some(&[vp]));
                self.context.Draw(4, 0);
            }
            // Clear SRV and RTV bindings so intermediate reads, texture
            // replacement, and ResizeBuffers succeed on all swap effects.
            self.context.PSSetShaderResources(0, Some(&[None, None]));
            self.context.OMSetRenderTargets(None, None);
        }
    }

    fn update_horiz_pass(
        &mut self,
        vp_x: i32,
        vp_w: i32,
        my_vp0: i32,
        my_vp1: i32,
        pending_src: Option<&[Rect]>,
    ) {
        let req_mid_vp = (vp_x, my_vp0, vp_w, my_vp1);
        let rects = if self.mid_valid && self.mid_valid_vp == Some(req_mid_vp) {
            let Some(src_rects) = pending_src else {
                return;
            };
            if src_rects.is_empty() {
                return;
            }
            let h_lut = self.h_lut.as_ref().unwrap();
            let mut dirty = Vec::with_capacity(src_rects.len());
            for sr in src_rects {
                let s_x0 = sr.x;
                let s_x1 = sr.x.saturating_add(sr.size.w as i32);
                let Some((dx0, dx1)) = h_lut.dst_range(s_x0, s_x1) else {
                    continue;
                };
                let pr = PixelRect {
                    x0: dx0.max(vp_x),
                    y0: sr.y.max(my_vp0),
                    x1: dx1.min(vp_x + vp_w),
                    y1: sr.y.saturating_add(sr.size.h as i32).min(my_vp1),
                };
                if !pr.is_empty() {
                    dirty.push(pr);
                }
            }
            merge_rects(dirty)
        } else {
            vec![PixelRect {
                x0: vp_x,
                y0: my_vp0,
                x1: vp_x + vp_w,
                y1: my_vp1,
            }]
        };
        if !rects.is_empty() {
            let mid = self.mid.as_ref().unwrap();
            let h_lut = self.h_lut.as_ref().unwrap();
            let src_srv = self.src_srv.as_ref().unwrap();
            let params = ShaderParams {
                origin_x: 0.0,
                origin_y: 0.0,
                src_w: self.src_size.w as i32,
                src_h: self.src_size.h as i32,
                dst_w: mid.width as i32,
                dst_h: mid.height as i32,
                pad0: 0,
                pad1: 0,
            };
            self.draw_pass(
                &mid.rtv,
                &self.ps_horiz,
                src_srv,
                Some(&h_lut.srv),
                &params,
                &rects,
            );
        }
        self.mid_valid = true;
        self.mid_valid_vp = Some(req_mid_vp);
    }

    fn draw_backbuffer_rects(&self, v: Viewport, mode: u32, rects: &[PixelRect]) {
        if rects.is_empty() {
            return;
        }
        let rtv = self.rtv.as_ref().unwrap();
        if mode == 0 {
            let src_srv = self.src_srv.as_ref().unwrap();
            let params = ShaderParams {
                origin_x: v.left as f32,
                origin_y: v.top as f32,
                src_w: self.src_size.w as i32,
                src_h: self.src_size.h as i32,
                dst_w: self.src_size.w as i32,
                dst_h: self.src_size.h as i32,
                pad0: 0,
                pad1: 0,
            };
            self.draw_pass(rtv, &self.ps_copy, src_srv, None, &params, rects);
        } else {
            let mid = self.mid.as_ref().unwrap();
            let v_lut = self.v_lut.as_ref().unwrap();
            let params = ShaderParams {
                origin_x: v.left as f32,
                origin_y: v.top as f32,
                src_w: mid.width as i32,
                src_h: mid.height as i32,
                dst_w: v.width.max(1),
                dst_h: v.height.max(1),
                pad0: 0,
                pad1: 0,
            };
            self.draw_pass(
                rtv,
                &self.ps_vert,
                &mid.srv,
                Some(&v_lut.srv),
                &params,
                rects,
            );
        }
    }

    fn present_full(
        &mut self,
        v: Viewport,
        full_vp: Option<PixelRect>,
        mode: u32,
        cur_src_bb_dirty: Option<Vec<PixelRect>>,
    ) -> Result<(), String> {
        let rtv = self.rtv.as_ref().unwrap();
        let black = [0.0f32, 0.0, 0.0, 1.0];
        unsafe {
            self.context.ClearRenderTargetView(rtv, &black);
        }
        if let Some(vp_rect) = full_vp {
            self.draw_backbuffer_rects(v, mode, &[vp_rect]);
        }
        let sc = self.swapchain.as_ref().unwrap();
        let hr = unsafe { sc.Present(0, DXGI_PRESENT(0)) };
        if hr == DXGI_STATUS_OCCLUDED {
            self.invalidate_swap_baseline();
            return Ok(());
        }
        if hr.is_err() {
            self.invalidate_swap_baseline();
            return Err(format!("Present failed: 0x{:08x}", hr.0 as u32));
        }
        if !self.swap_baseline_valid {
            self.swap_baseline_valid = true;
            // For FLIP_SEQUENTIAL (2 buffers), leave `prev_dirty = None` after
            // the first baseline present so the second buffer is also drawn full.
            self.prev_dirty = (self.swap_effect == DXGI_SWAP_EFFECT_SEQUENTIAL).then(Vec::new);
        } else if self.swap_effect == DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL {
            self.prev_dirty = cur_src_bb_dirty;
        } else if self.swap_effect == DXGI_SWAP_EFFECT_SEQUENTIAL {
            self.prev_dirty = Some(Vec::new());
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn present(
        &mut self,
        hwnd: HWND,
        client_w: u32,
        client_h: u32,
        v: Viewport,
        vp_x: i32,
        vp_y: i32,
        vp_w: i32,
        vp_h: i32,
        paint_rect: Option<Rect>,
    ) -> Result<(), String> {
        if client_w == 0 || client_h == 0 {
            return Ok(());
        }
        self.ensure_swapchain(hwnd, client_w, client_h)?;
        let pending_src = self.pending_src_dirty.replace(Vec::new());
        let unscaled = v.width == v.source.w as i32 && v.height == v.source.h as i32;
        let mode: u32 = if unscaled { 0 } else { 1 };
        let has_vp = vp_w > 0 && vp_h > 0 && self.src_srv.is_some();

        let view_key: ViewKey = (
            v.left,
            v.top,
            v.width,
            v.height,
            vp_x,
            vp_y,
            vp_w,
            vp_h,
            self.src_size,
            mode,
        );
        if self.last_view != Some(view_key) {
            self.invalidate_swap_baseline();
            self.last_view = Some(view_key);
        }
        if pending_src.is_none() {
            self.invalidate_swap_baseline();
        }
        if mode == 0 && self.mid.is_some() {
            self.clear_mid_resources();
        }

        let client_bounds = PixelRect {
            x0: 0,
            y0: 0,
            x1: client_w as i32,
            y1: client_h as i32,
        };
        let vp_bounds = PixelRect {
            x0: v.left + vp_x,
            y0: v.top + vp_y,
            x1: v.left + vp_x + vp_w,
            y1: v.top + vp_y + vp_h,
        }
        .intersect(client_bounds);

        let cur_src_bb_dirty = if has_vp && mode == 1 {
            let dst_w = v.width.max(1) as u32;
            let dst_h = v.height.max(1) as u32;
            self.ensure_scaled_resources(self.src_size.w, self.src_size.h, dst_w, dst_h)?;
            let (my_vp0, my_vp1) = self
                .v_lut
                .as_ref()
                .unwrap()
                .src_range(vp_y, vp_y + vp_h)
                .unwrap_or((0, self.src_size.h as i32));
            self.update_horiz_pass(vp_x, vp_w, my_vp0, my_vp1, pending_src.as_deref());
            pending_src.as_ref().map(|src_rects| {
                let h_lut = self.h_lut.as_ref().unwrap();
                let v_lut = self.v_lut.as_ref().unwrap();
                let mut rects = Vec::with_capacity(src_rects.len());
                for sr in src_rects {
                    let s_x1 = sr.x.saturating_add(sr.size.w as i32);
                    let s_y1 = sr.y.saturating_add(sr.size.h as i32);
                    let (Some((dx0, dx1)), Some((dy0, dy1))) =
                        (h_lut.dst_range(sr.x, s_x1), v_lut.dst_range(sr.y, s_y1))
                    else {
                        continue;
                    };
                    let pr = PixelRect {
                        x0: v.left + dx0.max(vp_x),
                        y0: v.top + dy0.max(vp_y),
                        x1: v.left + dx1.min(vp_x + vp_w),
                        y1: v.top + dy1.min(vp_y + vp_h),
                    }
                    .intersect(vp_bounds);
                    if !pr.is_empty() {
                        rects.push(pr);
                    }
                }
                merge_rects(rects)
            })
        } else if has_vp {
            pending_src.as_ref().map(|src_rects| {
                let mut rects = Vec::with_capacity(src_rects.len());
                for sr in src_rects {
                    let pr = PixelRect {
                        x0: v.left + sr.x,
                        y0: v.top + sr.y,
                        x1: v.left + sr.x.saturating_add(sr.size.w as i32),
                        y1: v.top + sr.y.saturating_add(sr.size.h as i32),
                    }
                    .intersect(vp_bounds);
                    if !pr.is_empty() {
                        rects.push(pr);
                    }
                }
                merge_rects(rects)
            })
        } else {
            None
        };

        let expose_rect =
            paint_rect.and_then(|r| rect_within(r, client_bounds.x1, client_bounds.y1));
        let expose_hits_margin = expose_rect.is_some_and(|r| !vp_bounds.contains(r));

        if self.swapchain1.is_some()
            && self.swap_baseline_valid
            && has_vp
            && !expose_hits_margin
            && let Some(src_bb) = cur_src_bb_dirty.as_deref()
        {
            match plan_dirty_present(
                self.swap_effect,
                self.present1_supported,
                client_bounds,
                self.prev_dirty.as_deref(),
                src_bb,
                expose_rect,
            ) {
                PresentPlan::Skip => return Ok(()),
                PresentPlan::Dirty {
                    dirty_rects,
                    next_prev_dirty,
                } => {
                    self.draw_backbuffer_rects(v, mode, &dirty_rects);
                    let mut dxgi_rects: Vec<WinRect> =
                        dirty_rects.iter().map(|r| r.to_win_rect()).collect();
                    let params = DXGI_PRESENT_PARAMETERS {
                        DirtyRectsCount: dxgi_rects.len() as u32,
                        pDirtyRects: dxgi_rects.as_mut_ptr(),
                        pScrollRect: null_mut(),
                        pScrollOffset: null_mut(),
                    };
                    let sc1 = self.swapchain1.as_ref().unwrap();
                    let hr = unsafe { sc1.Present1(0, DXGI_PRESENT(0), &params) };
                    if hr == DXGI_STATUS_OCCLUDED {
                        self.invalidate_swap_baseline();
                        return Ok(());
                    }
                    if hr.is_ok() {
                        if self.swap_effect == DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL {
                            self.prev_dirty = Some(next_prev_dirty);
                        }
                        return Ok(());
                    }
                    // Fall back to full Present(0, 0) if Present1 fails.
                    self.present1_supported = false;
                    self.invalidate_swap_baseline();
                }
                PresentPlan::Full => {}
            }
        }

        let full_vp = has_vp.then_some(PixelRect {
            x0: v.left + vp_x,
            y0: v.top + vp_y,
            x1: v.left + vp_x + vp_w,
            y1: v.top + vp_y + vp_h,
        });
        self.present_full(v, full_vp, mode, cur_src_bb_dirty)
    }
}

pub struct Renderer {
    pref: RenderPreference,
    state: Option<DeviceState>,
    probed: bool,
    fallback_reason: Option<String>,
}

impl Default for Renderer {
    fn default() -> Self {
        Self::new(RenderPreference::from_env())
    }
}

impl Renderer {
    pub fn new(pref: RenderPreference) -> Self {
        Self {
            pref,
            state: None,
            probed: false,
            fallback_reason: None,
        }
    }

    pub fn preference(&self) -> RenderPreference {
        self.pref
    }

    pub fn set_preference(&mut self, pref: RenderPreference) {
        if pref != self.pref || pref == RenderPreference::Gdi {
            self.shutdown();
        }
        self.pref = pref;
        self.probed = false;
        self.fallback_reason = None;
        if pref != RenderPreference::Gdi {
            let _ = self.ensure_ready();
        }
    }

    pub fn ensure_ready(&mut self) -> bool {
        if self.pref == RenderPreference::Gdi {
            return false;
        }
        if self.state.is_some() {
            return true;
        }
        if self.probed {
            return false;
        }
        self.probed = true;
        if self.pref == RenderPreference::Auto && unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0
        {
            self.fallback_reason = Some("RDP remote session".to_owned());
            return false;
        }
        if self.pref == RenderPreference::Auto && is_running_under_wine() {
            self.fallback_reason = Some("Wine environment".to_owned());
            return false;
        }
        let allow_software = self.pref == RenderPreference::D3d11Warp;
        match create_device(allow_software) {
            Ok(state) => {
                self.state = Some(state);
                self.fallback_reason = None;
                true
            }
            Err(reason) => {
                self.fallback_reason = Some(reason);
                false
            }
        }
    }

    pub fn detach_swapchain(&mut self) {
        if let Some(state) = &mut self.state {
            state.detach_swapchain();
        }
    }

    pub fn handle_runtime_error(&mut self, reason: String) {
        self.shutdown();
        self.probed = true;
        self.fallback_reason = Some(reason);
    }

    pub fn shutdown(&mut self) {
        if let Some(mut state) = self.state.take() {
            state.detach_swapchain();
        }
    }

    pub fn upload_desktop(
        &mut self,
        size: Size,
        pixels: &[u8],
        stamp: (u64, u64),
        dirty_src: Option<&[Rect]>,
    ) -> Result<u32, String> {
        let Some(state) = &mut self.state else {
            return Err("D3D11 device unavailable".to_owned());
        };
        state.upload_desktop(size, pixels, stamp, dirty_src)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn present(
        &mut self,
        hwnd: HWND,
        client_w: u32,
        client_h: u32,
        v: Viewport,
        vp_x: i32,
        vp_y: i32,
        vp_w: i32,
        vp_h: i32,
        paint_rect: Option<Rect>,
    ) -> Result<(), String> {
        let Some(state) = &mut self.state else {
            return Err("D3D11 device unavailable".to_owned());
        };
        state.present(
            hwnd, client_w, client_h, v, vp_x, vp_y, vp_w, vp_h, paint_rect,
        )
    }

    pub fn summary(&self) -> String {
        if let Some(state) = &self.state {
            format!("GPU (Direct3D 11 · {})", state.adapter_name)
        } else if self.pref == RenderPreference::Gdi {
            "CPU (GDI)".to_owned()
        } else if let Some(reason) = &self.fallback_reason {
            if launcher::zh() {
                format!("CPU (GDI · 已回退：{reason})")
            } else {
                format!("CPU (GDI · fallback: {reason})")
            }
        } else {
            "CPU (GDI)".to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shader_has_no_sin_calls() {
        assert!(!HLSL_SRC.contains("sin("));
        assert!(!HLSL_SRC.contains("sinc("));
    }

    #[test]
    fn filter_lut_normalized_and_monotonic() {
        for (src, dst) in [
            (1920, 1920),
            (1920, 1280),
            (1920, 480),
            (1920, 200),
            (640, 1280),
        ] {
            let data = build_filter_lut_data(src, dst).unwrap();
            assert_eq!(data.starts.len(), dst as usize);
            assert_eq!(data.ends.len(), dst as usize);
            for d in 0..dst as usize {
                if d > 0 {
                    assert!(data.starts[d] >= data.starts[d - 1]);
                    assert!(data.ends[d] >= data.ends[d - 1]);
                }
                let start = data.slices[0][d][0] as i32;
                let count = data.slices[0][d][1] as i32;
                assert_eq!(start, data.starts[d]);
                assert_eq!(start + count, data.ends[d]);
                assert!(start >= 0 && start + count <= src as i32);
                let mut sum = 0.0f32;
                for t in 0..count as usize {
                    sum += data.slices[1 + (t >> 2)][d][t & 3];
                }
                assert!(
                    (sum - 1.0).abs() < 1e-4,
                    "src={src} dst={dst} d={d} sum={sum}"
                );
            }
        }
    }

    #[test]
    fn lut_ranges_match_bruteforce() {
        for (src, dst) in [(1920, 1000), (1080, 720), (640, 1280), (320, 50)] {
            let data = build_filter_lut_data(src, dst).unwrap();
            for (s0, s1) in [(0, 1), (10, 11), (100, 150), (src as i32 - 5, src as i32)] {
                let got = lut_dst_range(&data.starts, &data.ends, s0, s1);
                let hits: Vec<i32> = (0..dst as i32)
                    .filter(|&d| {
                        let a = data.starts[d as usize];
                        let b = data.ends[d as usize];
                        b > s0 && a < s1
                    })
                    .collect();
                let exp = hits.first().map(|&f| (f, hits.last().unwrap() + 1));
                assert_eq!(got, exp, "src={src} dst={dst} s={s0}..{s1}");
            }
        }
    }

    #[test]
    fn merge_rects_coalesces_overlaps_and_touches() {
        let out = merge_rects(vec![
            PixelRect {
                x0: 0,
                y0: 0,
                x1: 10,
                y1: 10,
            },
            PixelRect {
                x0: 10,
                y0: 0,
                x1: 20,
                y1: 10,
            },
            PixelRect {
                x0: 50,
                y0: 50,
                x1: 60,
                y1: 60,
            },
            PixelRect {
                x0: 5,
                y0: 5,
                x1: 5,
                y1: 15,
            },
        ]);
        assert_eq!(out.len(), 2);
        assert!(out.contains(&PixelRect {
            x0: 0,
            y0: 0,
            x1: 20,
            y1: 10
        }));
        assert!(out.contains(&PixelRect {
            x0: 50,
            y0: 50,
            x1: 60,
            y1: 60
        }));
    }

    #[test]
    fn lut_src_range_handles_empty_and_out_of_bounds_ranges() {
        assert_eq!(lut_src_range(&[], &[], 0, 0), None);
        assert_eq!(lut_src_range(&[], &[], 0, 4), None);
        assert_eq!(lut_src_range(&[], &[], -2, 2), None);

        let starts = [0, 2, 4, 6];
        let ends = [2, 4, 6, 8];
        let n = starts.len() as i32;
        assert_eq!(lut_src_range(&starts, &ends, -5, -1), None);
        assert_eq!(lut_src_range(&starts, &ends, -5, 0), None);
        assert_eq!(lut_src_range(&starts, &ends, 0, 0), None);
        assert_eq!(lut_src_range(&starts, &ends, n, n), None);
        assert_eq!(lut_src_range(&starts, &ends, n, n + 5), None);
        assert_eq!(lut_src_range(&starts, &ends, n + 2, n + 5), None);
        assert_eq!(lut_src_range(&starts, &ends, 3, 1), None);
        assert_eq!(lut_src_range(&starts, &ends, 2, 2), None);
        assert_eq!(lut_src_range(&starts, &ends, 1, 3), Some((2, 6)));
        assert_eq!(lut_src_range(&starts, &ends, -2, 2), Some((0, 4)));
        assert_eq!(lut_src_range(&starts, &ends, 2, n + 5), Some((4, 8)));
    }

    #[test]
    fn plan_dirty_present_double_buffer_disjoint_updates() {
        let client = PixelRect {
            x0: 0,
            y0: 0,
            x1: 100,
            y1: 100,
        };
        let a = PixelRect {
            x0: 10,
            y0: 10,
            x1: 20,
            y1: 20,
        };
        let b = PixelRect {
            x0: 60,
            y0: 60,
            x1: 75,
            y1: 75,
        };
        let c = PixelRect {
            x0: 30,
            y0: 80,
            x1: 45,
            y1: 90,
        };
        let expose = PixelRect {
            x0: 80,
            y0: 10,
            x1: 90,
            y1: 20,
        };

        let PresentPlan::Dirty {
            dirty_rects,
            next_prev_dirty,
        } = plan_dirty_present(
            DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            true,
            client,
            Some(&[a]),
            &[b],
            Some(expose),
        )
        else {
            panic!("expected dirty present");
        };
        assert_eq!(dirty_rects.len(), 3);
        assert!(dirty_rects.contains(&a));
        assert!(dirty_rects.contains(&b));
        assert!(dirty_rects.contains(&expose));
        // Only this frame's source change is carried to the next frame.
        assert_eq!(next_prev_dirty, vec![b]);

        let PresentPlan::Dirty {
            dirty_rects: dirty_rects_2,
            next_prev_dirty: next_prev_dirty_2,
        } = plan_dirty_present(
            DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            true,
            client,
            Some(&next_prev_dirty),
            &[c],
            None,
        )
        else {
            panic!("expected dirty present on subsequent frame");
        };
        assert_eq!(dirty_rects_2.len(), 2);
        assert!(dirty_rects_2.contains(&b));
        assert!(dirty_rects_2.contains(&c));
        assert!(!dirty_rects_2.contains(&a));
        assert_eq!(next_prev_dirty_2, vec![c]);
    }

    #[test]
    fn plan_dirty_present_merges_adjacent_boxes() {
        let client = PixelRect {
            x0: 0,
            y0: 0,
            x1: 100,
            y1: 100,
        };
        let a = PixelRect {
            x0: 0,
            y0: 0,
            x1: 40,
            y1: 40,
        };
        let b = PixelRect {
            x0: 40,
            y0: 0,
            x1: 80,
            y1: 40,
        };
        assert_eq!(
            plan_dirty_present(
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                true,
                client,
                Some(&[a]),
                &[b],
                None,
            ),
            PresentPlan::Dirty {
                dirty_rects: vec![PixelRect {
                    x0: 0,
                    y0: 0,
                    x1: 80,
                    y1: 40,
                }],
                next_prev_dirty: vec![b],
            }
        );
    }

    #[test]
    fn plan_dirty_present_falls_back_on_merged_full_window_and_unavailable_present1() {
        let client = PixelRect {
            x0: 0,
            y0: 0,
            x1: 100,
            y1: 100,
        };
        let left = PixelRect {
            x0: 0,
            y0: 0,
            x1: 50,
            y1: 100,
        };
        let right = PixelRect {
            x0: 50,
            y0: 0,
            x1: 100,
            y1: 100,
        };
        assert_eq!(
            plan_dirty_present(
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                true,
                client,
                Some(&[left]),
                &[right],
                None,
            ),
            PresentPlan::Full
        );
        assert_eq!(
            plan_dirty_present(
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                false,
                client,
                Some(&[left]),
                &[right],
                None,
            ),
            PresentPlan::Full
        );
        assert_eq!(
            plan_dirty_present(
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                true,
                client,
                None,
                &[right],
                None,
            ),
            PresentPlan::Full
        );
        assert_eq!(
            plan_dirty_present(
                DXGI_SWAP_EFFECT_DISCARD,
                true,
                client,
                Some(&[left]),
                &[right],
                None,
            ),
            PresentPlan::Full
        );
        assert_eq!(
            plan_dirty_present(
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                true,
                client,
                Some(&[left]),
                &[],
                None,
            ),
            PresentPlan::Skip
        );
        assert_eq!(
            plan_dirty_present(
                DXGI_SWAP_EFFECT_SEQUENTIAL,
                true,
                client,
                Some(&[left]),
                &[right],
                None,
            ),
            PresentPlan::Dirty {
                dirty_rects: vec![right],
                next_prev_dirty: Vec::new(),
            }
        );
    }
}

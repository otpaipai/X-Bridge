//! Adaptive Windows Direct3D 11 / DXGI desktop presenter.
//! - Loads `d3d11.dll` and `d3dcompiler_47.dll` dynamically from `System32` so
//!   `xb-viewer.exe` carries zero static DLL imports to D3D11/DXGI/FXC.
//! - In `Auto` mode, enables D3D11 only on real hardware adapters outside RDP
//!   remote sessions, avoiding software rasterizers (WARP / Microsoft Basic Render
//!   Driver / llvmpipe).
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
        Foundation::HWND as WinHwnd,
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
                D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
                D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, Fxc::D3DCOMPILE_OPTIMIZATION_LEVEL3,
                ID3DBlob,
            },
            Direct3D11::{
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX,
                D3D11_BUFFER_DESC, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG,
                D3D11_CREATE_DEVICE_SINGLETHREADED, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, ID3D11Buffer,
                ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
                ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
            },
            Dxgi::{
                Common::{DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_MWA_NO_ALT_ENTER, DXGI_MWA_NO_WINDOW_CHANGES,
                DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
                DXGI_SWAP_EFFECT_DISCARD, DXGI_SWAP_EFFECT_FLIP_DISCARD,
                DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter1, IDXGIDevice, IDXGIFactory2,
                IDXGISwapChain1,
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

#[repr(C)]
#[derive(Clone, Copy)]
struct ShaderParams {
    origin_x: f32,
    origin_y: f32,
    src_w: i32,
    src_h: i32,
    scaled_w: f32,
    scaled_h: f32,
    mode: u32,
    pad0: u32,
}

const HLSL_SRC: &str = r#"
Texture2D<float4> src_tex : register(t0);
cbuffer Params : register(b0) {
    float origin_x;
    float origin_y;
    int src_w;
    int src_h;
    float scaled_w;
    float scaled_h;
    uint mode;
    uint pad0;
};

float4 vs_main(uint vid : SV_VertexID) : SV_Position {
    float2 uv = float2(vid & 1, (vid >> 1) & 1);
    return float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
}

static const float PI = 3.14159265359;

float sinc(float x) {
    float ax = abs(x);
    if (ax < 1e-6) return 1.0;
    float px = PI * ax;
    return sin(px) / px;
}

float lanczos2(float x) {
    float ax = abs(x);
    if (ax >= 2.0) return 0.0;
    return sinc(ax) * sinc(ax * 0.5);
}

float catmull_rom(float x) {
    float ax = abs(x);
    if (ax <= 1.0) return (1.5 * ax - 2.5) * ax * ax + 1.0;
    if (ax < 2.0) return ((-0.5 * ax + 2.5) * ax - 4.0) * ax + 2.0;
    return 0.0;
}

float4 ps_main(float4 pos : SV_Position) : SV_Target {
    float dx = pos.x - origin_x;
    float dy = pos.y - origin_y;
    if (mode == 0) {
        int2 ij = clamp(int2(int(floor(dx)), int(floor(dy))), int2(0, 0), int2(src_w - 1, src_h - 1));
        return float4(src_tex.Load(int3(ij, 0)).rgb, 1.0);
    }

    bool down_x = scaled_w < float(src_w);
    float ratio_x = float(src_w) / scaled_w;
    float fscale_x = down_x ? min(ratio_x, 4.0) : 1.0;
    float sup_x = 2.0 * fscale_x;
    float cx = dx * ratio_x - 0.5;
    int kx0 = int(ceil(cx - sup_x));
    int kx1 = min(int(floor(cx + sup_x)), kx0 + 16);
    int nx = max(kx1 - kx0 + 1, 1);

    bool down_y = scaled_h < float(src_h);
    float ratio_y = float(src_h) / scaled_h;
    float fscale_y = down_y ? min(ratio_y, 4.0) : 1.0;
    float sup_y = 2.0 * fscale_y;
    float cy = dy * ratio_y - 0.5;
    int ky0 = int(ceil(cy - sup_y));
    int ky1 = min(int(floor(cy + sup_y)), ky0 + 16);
    int ny = max(ky1 - ky0 + 1, 1);

    float wx[17];
    float sum_x = 0.0;
    [loop]
    for (int ix = 0; ix < nx; ++ix) {
        float dist = (float(kx0 + ix) - cx) / fscale_x;
        float w = down_x ? lanczos2(dist) : catmull_rom(dist);
        wx[ix] = w;
        sum_x += w;
    }

    float wy[17];
    float sum_y = 0.0;
    [loop]
    for (int iy = 0; iy < ny; ++iy) {
        float dist = (float(ky0 + iy) - cy) / fscale_y;
        float w = down_y ? lanczos2(dist) : catmull_rom(dist);
        wy[iy] = w;
        sum_y += w;
    }

    float3 acc = float3(0.0, 0.0, 0.0);
    [loop]
    for (int jy = 0; jy < ny; ++jy) {
        int sy = clamp(ky0 + jy, 0, src_h - 1);
        float wrow = wy[jy];
        float3 row_acc = float3(0.0, 0.0, 0.0);
        [loop]
        for (int jx = 0; jx < nx; ++jx) {
            int sx = clamp(kx0 + jx, 0, src_w - 1);
            row_acc += src_tex.Load(int3(sx, sy, 0)).rgb * wx[jx];
        }
        acc += row_acc * wrow;
    }

    float denom = sum_x * sum_y;
    float3 rgb = (abs(denom) > 1e-6) ? (acc / denom) : acc;
    return float4(saturate(rgb), 1.0);
}
"#;

struct DeviceState {
    adapter_name: String,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    params: ID3D11Buffer,
    swapchain: Option<IDXGISwapChain1>,
    rtv: Option<ID3D11RenderTargetView>,
    swap_size: (u32, u32),
    swap_hwnd: usize,
    src_tex: Option<ID3D11Texture2D>,
    src_srv: Option<ID3D11ShaderResourceView>,
    src_size: Size,
    uploaded_epoch: Option<u64>,
    full_stamp: Option<(u64, u64)>,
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

fn create_device(allow_software: bool) -> Result<DeviceState, String> {
    let libs = load_libs()?;
    let levels = [
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    let flags = D3D11_CREATE_DEVICE_SINGLETHREADED | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    let try_driver =
        |driver: D3D_DRIVER_TYPE| -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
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
                ))
            }
        };

    let (device, context) = match try_driver(D3D_DRIVER_TYPE_HARDWARE) {
        Ok(pair) => pair,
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
    let ps_bytes = compile_shader(libs, b"ps_main\0", b"ps_4_0\0")?;
    let mut vs: Option<ID3D11VertexShader> = None;
    let mut ps: Option<ID3D11PixelShader> = None;
    unsafe {
        device
            .CreateVertexShader(&vs_bytes, None, Some(&mut vs))
            .map_err(|e| format!("CreateVertexShader: {e}"))?;
        device
            .CreatePixelShader(&ps_bytes, None, Some(&mut ps))
            .map_err(|e| format!("CreatePixelShader: {e}"))?;
    }
    let vs = vs.ok_or_else(|| "missing vertex shader".to_owned())?;
    let ps = ps.ok_or_else(|| "missing pixel shader".to_owned())?;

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

    Ok(DeviceState {
        adapter_name,
        device,
        context,
        vs,
        ps,
        params,
        swapchain: None,
        rtv: None,
        swap_size: (0, 0),
        swap_hwnd: 0,
        src_tex: None,
        src_srv: None,
        src_size: Size { w: 0, h: 0 },
        uploaded_epoch: None,
        full_stamp: None,
    })
}

impl DeviceState {
    fn detach_swapchain(&mut self) {
        unsafe {
            self.context.OMSetRenderTargets(None, None);
        }
        self.rtv = None;
        self.swapchain = None;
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
            let sc = unsafe {
                factory
                    .CreateSwapChainForHwnd(
                        &self.device,
                        win_hwnd,
                        &make_desc(DXGI_SWAP_EFFECT_FLIP_DISCARD, 2),
                        None,
                        None,
                    )
                    .or_else(|_| {
                        factory.CreateSwapChainForHwnd(
                            &self.device,
                            win_hwnd,
                            &make_desc(DXGI_SWAP_EFFECT_DISCARD, 1),
                            None,
                            None,
                        )
                    })
            }
            .map_err(|e| format!("CreateSwapChainForHwnd: {e}"))?;
            unsafe {
                let _ = factory.MakeWindowAssociation(
                    win_hwnd,
                    DXGI_MWA_NO_ALT_ENTER | DXGI_MWA_NO_WINDOW_CHANGES,
                );
            }
            self.swapchain = Some(sc);
            self.swap_hwnd = hwnd_key;
            self.swap_size = (width, height);
            self.create_rtv()?;
            return Ok(());
        }

        if self.swap_size != (width, height) || self.rtv.is_none() {
            // Unbind and release all RTV references before ResizeBuffers or DXGI
            // fails (notably on DXGI_SWAP_EFFECT_DISCARD fallback chains).
            unsafe {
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
        let tex = self.src_tex.as_ref().unwrap();
        let stride = size.w * 4;
        let need_full = self.uploaded_epoch != Some(stamp.0) || dirty_src.is_none();
        if need_full {
            if self.full_stamp == Some(stamp) {
                return Ok(full_pixels);
            }
            unsafe {
                self.context
                    .UpdateSubresource(tex, 0, None, pixels.as_ptr().cast(), stride, 0);
            }
            self.uploaded_epoch = Some(stamp.0);
            self.full_stamp = Some(stamp);
            return Ok(full_pixels);
        }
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
        }
        self.uploaded_epoch = Some(stamp.0);
        self.full_stamp = None;
        Ok(uploaded)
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
    ) -> Result<(), String> {
        if client_w == 0 || client_h == 0 {
            return Ok(());
        }
        self.ensure_swapchain(hwnd, client_w, client_h)?;
        let rtv = self.rtv.as_ref().unwrap();
        let black = [0.0f32, 0.0, 0.0, 1.0];
        unsafe {
            self.context.ClearRenderTargetView(rtv, &black);
        }
        if vp_w > 0 && vp_h > 0 && self.src_srv.is_some() {
            let unscaled = v.width == v.source.w as i32 && v.height == v.source.h as i32;
            let params = ShaderParams {
                origin_x: v.left as f32,
                origin_y: v.top as f32,
                src_w: self.src_size.w as i32,
                src_h: self.src_size.h as i32,
                scaled_w: v.width.max(1) as f32,
                scaled_h: v.height.max(1) as f32,
                mode: if unscaled { 0 } else { 1 },
                pad0: 0,
            };
            let vp = D3D11_VIEWPORT {
                TopLeftX: (v.left + vp_x) as f32,
                TopLeftY: (v.top + vp_y) as f32,
                Width: vp_w as f32,
                Height: vp_h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            let rtvs = [Some(rtv.clone())];
            let srvs = [self.src_srv.clone()];
            let cbs = [Some(self.params.clone())];
            unsafe {
                self.context.UpdateSubresource(
                    &self.params,
                    0,
                    None,
                    (&params as *const ShaderParams).cast(),
                    std::mem::size_of::<ShaderParams>() as u32,
                    0,
                );
                self.context.OMSetRenderTargets(Some(&rtvs), None);
                self.context.RSSetViewports(Some(&[vp]));
                self.context
                    .IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
                self.context.VSSetShader(&self.vs, None);
                self.context.PSSetShader(&self.ps, None);
                self.context.PSSetShaderResources(0, Some(&srvs));
                self.context.PSSetConstantBuffers(0, Some(&cbs));
                self.context.Draw(4, 0);
                // Clear SRV and RTV bindings so texture replacement and ResizeBuffers
                // succeed even on legacy DXGI_SWAP_EFFECT_DISCARD chains.
                self.context.PSSetShaderResources(0, Some(&[None]));
                self.context.OMSetRenderTargets(None, None);
            }
        }
        let sc = self.swapchain.as_ref().unwrap();
        let hr = unsafe { sc.Present(0, DXGI_PRESENT(0)) };
        if hr.is_err() {
            return Err(format!("Present failed: 0x{:08x}", hr.0 as u32));
        }
        Ok(())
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
    ) -> Result<(), String> {
        let Some(state) = &mut self.state else {
            return Err("D3D11 device unavailable".to_owned());
        };
        state.present(hwnd, client_w, client_h, v, vp_x, vp_y, vp_w, vp_h)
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

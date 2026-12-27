//! Pluggable background-blur matte backend.
//!
//! Decouples person segmentation/matting from the bokeh blur pass so our D3D11
//! HLSL Dual-Kawase shader handles blurring at <0.4ms on GPU instead of OBS's
//! heavy ~60ms full-frame blur filter.
//!
//! Currently implements NVIDIA Maxine Video Effects SDK (`NVVideoEffects.dll`
//! `GreenScreen` mode 0 — `AIGS_288x512_86_m0`, verified live at `6.96ms/frame`
//! on RTX 3050 with temporal state). Non-NVIDIA future backend slot: Robust Video
//! Matting (RVM MobileNetV3 ONNX via DirectML) for true continuous alpha matting.

use std::ffi::{c_char, c_int, c_uint, c_void, CString};
use std::path::PathBuf;
use std::ptr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlurMode {
    #[default]
    Off,
    Auto,
    Nvidia,
}

impl BlurMode {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "0" | "false" => Ok(Self::Off),
            "auto" => Ok(Self::Auto),
            "nvidia" | "nvvfx" | "maxine" => Ok(Self::Nvidia),
            other => Err(format!("Unknown blur mode '{other}' (expected off|auto|nvidia)")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Nvidia => "nvidia",
        }
    }
}

/// Exact Windows x64 `NvCVImage` layout from `nvvfx-load.h` (`64 bytes`, verified
/// live against `NVCVImage.dll 0.7.6` on RTX 3050).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvCVImage {
    pub width: c_uint,
    pub height: c_uint,
    pub pitch: c_int,
    pub pixel_format: c_int,
    pub component_type: c_int,
    pub pixel_bytes: u8,
    pub component_bytes: u8,
    pub num_components: u8,
    pub planar: u8,
    pub gpu_mem: u8,
    pub colorspace: u8,
    pub reserved: [u8; 2],
    pub pixels: *mut c_void,
    pub delete_ptr: *mut c_void,
    pub delete_proc: *mut c_void,
    pub buffer_bytes: u64,
}

impl Default for NvCVImage {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

const NVCV_FORMAT_A: c_int = 2;
const NVCV_FORMAT_BGR: c_int = 5;
const NVCV_TYPE_U8: c_int = 1;
const NVCV_CHUNKY: c_uint = 0;
const NVCV_CPU: c_uint = 0;
const NVCV_GPU: c_uint = 1;

type FnCvAlloc =
    unsafe extern "C" fn(*mut NvCVImage, c_uint, c_uint, c_int, c_int, c_uint, c_uint, c_uint) -> c_int;
type FnCvDealloc = unsafe extern "C" fn(*mut NvCVImage) -> c_int;
type FnCvTransfer =
    unsafe extern "C" fn(*const NvCVImage, *mut NvCVImage, f32, *mut c_void, *mut NvCVImage) -> c_int;
type FnCvErrStr = unsafe extern "C" fn(c_int) -> *const c_char;

type FnVfxCreate = unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_int;
type FnVfxDestroy = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnVfxSetStr = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type FnVfxSetU32 = unsafe extern "C" fn(*mut c_void, *const c_char, c_uint) -> c_int;
type FnVfxSetImage = unsafe extern "C" fn(*mut c_void, *const c_char, *mut NvCVImage) -> c_int;
type FnVfxSetStream = unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) -> c_int;
type FnVfxStreamCreate = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
type FnVfxStreamDestroy = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnVfxLoad = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnVfxRun = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnVfxAllocState = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> c_int;
type FnVfxDeallocState = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type FnVfxSetStateArr = unsafe extern "C" fn(*mut c_void, *const c_char, *mut *mut c_void) -> c_int;

pub fn nvvfx_sdk_dir() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("NV_VIDEO_EFFECTS_PATH") {
        let pb = PathBuf::from(p);
        if pb.join("NVVideoEffects.dll").exists() {
            return Some(pb);
        }
    }
    if let Ok(pf) = std::env::var("ProgramFiles") {
        let pb = PathBuf::from(pf).join("NVIDIA Corporation").join("NVIDIA Video Effects");
        if pb.join("NVVideoEffects.dll").exists() {
            return Some(pb);
        }
    }
    None
}

#[cfg(windows)]
pub struct NvVfxMatte {
    width: u32,
    height: u32,
    fx: *mut c_void,
    stream: *mut c_void,
    state: *mut c_void,
    _state_arr: Option<Box<[*mut c_void; 1]>>,
    // Heap-pinned so raw pointers registered with NvVFX_SetImage never dangle on move.
    src_cpu: Box<NvCVImage>,
    src_gpu: Box<NvCVImage>,
    dst_gpu: Box<NvCVImage>,
    dst_cpu: Box<NvCVImage>,
    cv_alloc: FnCvAlloc,
    cv_dealloc: FnCvDealloc,
    cv_transfer: FnCvTransfer,
    cv_err_str: Option<FnCvErrStr>,
    vfx_destroy: FnVfxDestroy,
    vfx_run: FnVfxRun,
    vfx_stream_destroy: FnVfxStreamDestroy,
    vfx_dealloc_state: Option<FnVfxDeallocState>,
}

#[cfg(windows)]
unsafe impl Send for NvVfxMatte {}

#[cfg(windows)]
impl NvVfxMatte {
    /// Creates an `AIGS` GreenScreen matte engine (`Mode=0` quality, `512x288`
    /// landscape or `288x512` portrait) using the installed NVIDIA Video Effects SDK.
    pub fn new(width: u32, height: u32) -> Result<Self, String> {
        use windows::core::{s, HSTRING};
        use windows::Win32::System::LibraryLoader::{
            GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        };

        let sdk = nvvfx_sdk_dir().ok_or("NVIDIA Video Effects SDK not installed")?;
        let cv_path = HSTRING::from(sdk.join("NVCVImage.dll").to_string_lossy().into_owned());
        let vfx_path = HSTRING::from(sdk.join("NVVideoEffects.dll").to_string_lossy().into_owned());
        let flags = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS;

        unsafe {
            let cv_mod = LoadLibraryExW(&cv_path, None, flags)
                .map_err(|e| format!("Load NVCVImage.dll failed: {e}"))?;
            let vfx_mod = LoadLibraryExW(&vfx_path, None, flags)
                .map_err(|e| format!("Load NVVideoEffects.dll failed: {e}"))?;

            macro_rules! sym {
                ($m:expr, $n:expr, $t:ty) => {{
                    let p = GetProcAddress($m, $n)
                        .ok_or_else(|| format!("missing symbol {:?}", $n))?;
                    std::mem::transmute::<_, $t>(p)
                }};
            }
            macro_rules! opt {
                ($m:expr, $n:expr, $t:ty) => {
                    GetProcAddress($m, $n).map(|p| std::mem::transmute::<_, $t>(p))
                };
            }

            let cv_alloc: FnCvAlloc = sym!(cv_mod, s!("NvCVImage_Alloc"), FnCvAlloc);
            let cv_dealloc: FnCvDealloc = sym!(cv_mod, s!("NvCVImage_Dealloc"), FnCvDealloc);
            let cv_transfer: FnCvTransfer = sym!(cv_mod, s!("NvCVImage_Transfer"), FnCvTransfer);
            let cv_err_str: Option<FnCvErrStr> = opt!(cv_mod, s!("NvCV_GetErrorStringFromCode"), FnCvErrStr);
            let vfx_create: FnVfxCreate = sym!(vfx_mod, s!("NvVFX_CreateEffect"), FnVfxCreate);
            let vfx_destroy: FnVfxDestroy = sym!(vfx_mod, s!("NvVFX_DestroyEffect"), FnVfxDestroy);
            let vfx_set_str: FnVfxSetStr = sym!(vfx_mod, s!("NvVFX_SetString"), FnVfxSetStr);
            let vfx_set_u32: FnVfxSetU32 = sym!(vfx_mod, s!("NvVFX_SetU32"), FnVfxSetU32);
            let vfx_set_img: FnVfxSetImage = sym!(vfx_mod, s!("NvVFX_SetImage"), FnVfxSetImage);
            let vfx_set_stream: FnVfxSetStream = sym!(vfx_mod, s!("NvVFX_SetCudaStream"), FnVfxSetStream);
            let vfx_stream_create: FnVfxStreamCreate = sym!(vfx_mod, s!("NvVFX_CudaStreamCreate"), FnVfxStreamCreate);
            let vfx_stream_destroy: FnVfxStreamDestroy = sym!(vfx_mod, s!("NvVFX_CudaStreamDestroy"), FnVfxStreamDestroy);
            let vfx_load: FnVfxLoad = sym!(vfx_mod, s!("NvVFX_Load"), FnVfxLoad);
            let vfx_run: FnVfxRun = sym!(vfx_mod, s!("NvVFX_Run"), FnVfxRun);
            let vfx_alloc_state: Option<FnVfxAllocState> = opt!(vfx_mod, s!("NvVFX_AllocateState"), FnVfxAllocState);
            let vfx_dealloc_state: Option<FnVfxDeallocState> = opt!(vfx_mod, s!("NvVFX_DeallocateState"), FnVfxDeallocState);
            let vfx_set_state: Option<FnVfxSetStateArr> = opt!(vfx_mod, s!("NvVFX_SetStateObjectHandleArray"), FnVfxSetStateArr);

            let mut fx: *mut c_void = ptr::null_mut();
            let rc = vfx_create(s!("GreenScreen").as_ptr() as *const c_char, &mut fx);
            if rc != 0 || fx.is_null() {
                return Err(format!("NvVFX_CreateEffect(GreenScreen) failed: rc={rc}"));
            }
            let mut stream: *mut c_void = ptr::null_mut();
            if vfx_stream_create(&mut stream) != 0 {
                vfx_destroy(fx);
                return Err("NvVFX_CudaStreamCreate failed".into());
            }
            let _ = vfx_set_stream(fx, s!("CudaStream").as_ptr() as *const c_char, stream);
            let models = CString::new(sdk.join("models").to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?;
            let _ = vfx_set_str(fx, s!("ModelDir").as_ptr() as *const c_char, models.as_ptr());
            // Mode 0 = quality AIGS model (measured 6.96ms vs 6.60ms m1 on RTX 3050).
            let _ = vfx_set_u32(fx, s!("Mode").as_ptr() as *const c_char, 0);

            let mut src_cpu = Box::new(NvCVImage::default());
            let mut src_gpu = Box::new(NvCVImage::default());
            let mut dst_gpu = Box::new(NvCVImage::default());
            let mut dst_cpu = Box::new(NvCVImage::default());
            let rc_a = cv_alloc(&mut *src_cpu, width, height, NVCV_FORMAT_BGR, NVCV_TYPE_U8, NVCV_CHUNKY, NVCV_CPU, 1)
                | cv_alloc(&mut *src_gpu, width, height, NVCV_FORMAT_BGR, NVCV_TYPE_U8, NVCV_CHUNKY, NVCV_GPU, 1)
                | cv_alloc(&mut *dst_gpu, width, height, NVCV_FORMAT_A, NVCV_TYPE_U8, NVCV_CHUNKY, NVCV_GPU, 1)
                | cv_alloc(&mut *dst_cpu, width, height, NVCV_FORMAT_A, NVCV_TYPE_U8, NVCV_CHUNKY, NVCV_CPU, 1);
            if rc_a != 0 {
                let _ = cv_dealloc(&mut *src_cpu);
                let _ = cv_dealloc(&mut *src_gpu);
                let _ = cv_dealloc(&mut *dst_gpu);
                let _ = cv_dealloc(&mut *dst_cpu);
                let _ = vfx_stream_destroy(stream);
                let _ = vfx_destroy(fx);
                return Err("NvCVImage_Alloc failed".into());
            }

            let _ = vfx_set_img(fx, s!("SrcImage0").as_ptr() as *const c_char, &mut *src_gpu);
            let _ = vfx_set_img(fx, s!("DstImage0").as_ptr() as *const c_char, &mut *dst_gpu);
            let rc_load = vfx_load(fx);
            if rc_load != 0 {
                let _ = vfx_destroy(fx);
                let _ = cv_dealloc(&mut *src_cpu);
                let _ = cv_dealloc(&mut *src_gpu);
                let _ = cv_dealloc(&mut *dst_gpu);
                let _ = cv_dealloc(&mut *dst_cpu);
                let _ = vfx_stream_destroy(stream);
                return Err(format!("NvVFX_Load(GreenScreen m0) failed: rc={rc_load}"));
            }

            let mut state: *mut c_void = ptr::null_mut();
            let mut state_arr: Option<Box<[*mut c_void; 1]>> = None;
            if let (Some(alloc_s), Some(set_s)) = (vfx_alloc_state, vfx_set_state) {
                if alloc_s(fx, &mut state) == 0 && !state.is_null() {
                    let mut arr = Box::new([state]);
                    if set_s(fx, s!("State").as_ptr() as *const c_char, arr.as_mut_ptr()) == 0 {
                        state_arr = Some(arr);
                    }
                }
            }

            println!("[Blur] NVIDIA Maxine GreenScreen matte ready ({width}x{height} m0 + temporal state)");
            Ok(Self {
                width,
                height,
                fx,
                stream,
                state,
                _state_arr: state_arr,
                src_cpu,
                src_gpu,
                dst_gpu,
                dst_cpu,
                cv_alloc,
                cv_dealloc,
                cv_transfer,
                cv_err_str,
                vfx_destroy,
                vfx_run,
                vfx_stream_destroy,
                vfx_dealloc_state,
            })
        }
    }

    fn err_text(&self, rc: c_int) -> String {
        unsafe {
            if let Some(f) = self.cv_err_str {
                let p = f(rc);
                if !p.is_null() {
                    return std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned();
                }
            }
        }
        format!("code {rc}")
    }

    pub fn dims(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Runs TensorRT AIGS matting on a packed `width x height` BGR8 image and writes
    /// an `A8` alpha matte into `out_mask` (`width * height` bytes).
    pub fn compute_mask(&mut self, bgr: &[u8], out_mask: &mut Vec<u8>) -> Result<(), String> {
        let row_bytes = (self.width * 3) as usize;
        if bgr.len() < row_bytes * self.height as usize {
            return Err("BGR input shorter than matte dimensions".into());
        }
        unsafe {
            let dst_base = self.src_cpu.pixels as *mut u8;
            let dst_pitch = self.src_cpu.pitch as usize;
            for y in 0..self.height as usize {
                ptr::copy_nonoverlapping(
                    bgr.as_ptr().add(y * row_bytes),
                    dst_base.add(y * dst_pitch),
                    row_bytes,
                );
            }
            let rc1 = (self.cv_transfer)(&*self.src_cpu, &mut *self.src_gpu, 1.0, self.stream, ptr::null_mut());
            if rc1 != 0 {
                return Err(format!("NvCVImage_Transfer H2D failed: rc={rc1} ({})", self.err_text(rc1)));
            }
            let rc2 = (self.vfx_run)(self.fx, 0);
            if rc2 != 0 {
                return Err(format!("NvVFX_Run failed: rc={rc2} ({})", self.err_text(rc2)));
            }
            let rc3 = (self.cv_transfer)(&*self.dst_gpu, &mut *self.dst_cpu, 1.0, self.stream, ptr::null_mut());
            if rc3 != 0 {
                return Err(format!("NvCVImage_Transfer D2H failed: rc={rc3} ({})", self.err_text(rc3)));
            }

            let out_len = (self.width * self.height) as usize;
            if out_mask.len() != out_len {
                out_mask.resize(out_len, 255);
            }
            let m_base = self.dst_cpu.pixels as *const u8;
            let m_pitch = self.dst_cpu.pitch as usize;
            let m_row = self.width as usize;
            for y in 0..self.height as usize {
                ptr::copy_nonoverlapping(
                    m_base.add(y * m_pitch),
                    out_mask.as_mut_ptr().add(y * m_row),
                    m_row,
                );
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
impl Drop for NvVfxMatte {
    fn drop(&mut self) {
        unsafe {
            if !self.state.is_null() {
                if let Some(d) = self.vfx_dealloc_state {
                    let _ = d(self.fx, self.state);
                }
            }
            if !self.fx.is_null() {
                let _ = (self.vfx_destroy)(self.fx);
            }
            let _ = (self.cv_dealloc)(&mut *self.src_cpu);
            let _ = (self.cv_dealloc)(&mut *self.src_gpu);
            let _ = (self.cv_dealloc)(&mut *self.dst_gpu);
            let _ = (self.cv_dealloc)(&mut *self.dst_cpu);
            if !self.stream.is_null() {
                let _ = (self.vfx_stream_destroy)(self.stream);
            }
        }
    }
}

#[cfg(not(windows))]
pub struct NvVfxMatte;

#[cfg(not(windows))]
impl NvVfxMatte {
    pub fn new(_w: u32, _h: u32) -> Result<Self, String> {
        Err("NVVideoEffects is Windows-only".into())
    }
    pub fn dims(&self) -> (u32, u32) {
        (0, 0)
    }
    pub fn compute_mask(&mut self, _bgr: &[u8], _out_mask: &mut Vec<u8>) -> Result<(), String> {
        Err("NVVideoEffects is Windows-only".into())
    }
}

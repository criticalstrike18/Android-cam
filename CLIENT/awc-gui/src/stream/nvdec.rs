//! Direct NVDEC hardware video decoder (`nvcuda.dll` + `nvcuvid.dll`), loaded
//! dynamically at runtime so there are zero SDK/DLL bundling dependencies and
//! non-NVIDIA machines (including CI runners) fall back cleanly to software.
//!
//! All `#[repr(C)]` layouts follow Windows x64 (LLP64) `dynlink_cuda.h`,
//! `dynlink_cuviddec.h`, and `dynlink_nvcuvid.h` from FFmpeg `nv-codec-headers`
//! (`unsigned long` is `u32` on Windows x64).

use std::ffi::{c_char, c_int, c_uint, c_void};
use std::ptr;
use std::sync::OnceLock;

use crate::stream::rtsp_client::RtspCodec;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoColorInfo {
    pub full_range: bool,
    pub color_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
}

impl Default for VideoColorInfo {
    fn default() -> Self {
        // Default matches OMX.qcom SPS VUI observed on Galaxy M51 streams.
        Self {
            full_range: true,
            color_primaries: 5,
            transfer_characteristics: 6,
            matrix_coefficients: 5,
        }
    }
}

impl VideoColorInfo {
    pub fn label(&self) -> &'static str {
        let matrix = match self.matrix_coefficients {
            1 => "bt709",
            9 => "bt2020",
            _ => "bt601",
        };
        match (self.full_range, matrix) {
            (true, "bt709") => "full/bt709",
            (false, "bt709") => "lim/bt709",
            (true, "bt2020") => "full/bt2020",
            (false, "bt2020") => "lim/bt2020",
            (true, _) => "full/bt601",
            (false, _) => "lim/bt601",
        }
    }
}

// --- Windows x64 LLP64 NVDEC / CUDA Driver ABI ---

pub const CUDA_VIDEO_CODEC_H264: c_int = 4;
pub const CUDA_VIDEO_CODEC_HEVC: c_int = 8;
const CUDA_VIDEO_SURFACE_FORMAT_NV12: c_int = 0;
const CUDA_VIDEO_DEINTERLACE_WEAVE: c_int = 0;
const CUDA_VIDEO_CREATE_PREFER_CUVID: u32 = 4;
const CU_CTX_SCHED_BLOCKING_SYNC: u32 = 4;
const CU_MEMORYTYPE_HOST: c_int = 1;
const CU_MEMORYTYPE_DEVICE: c_int = 2;
const CU_MEMORYTYPE_ARRAY: c_int = 3;
const CU_GRAPHICS_REGISTER_FLAGS_WRITE_DISCARD: c_uint = 2;
const CUVID_PKT_TIMESTAMP: u32 = 0x02;
const CUVID_PKT_ENDOFPICTURE: u32 = 0x08;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FrameRate {
    pub numerator: c_uint,
    pub denominator: c_uint,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct DisplayArea32 {
    pub left: c_int,
    pub top: c_int,
    pub right: c_int,
    pub bottom: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct DisplayAspectRatio {
    pub x: c_int,
    pub y: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VideoSignalDescription {
    /// bit 0..3: video_format, bit 3: video_full_range_flag, bit 4..8: reserved
    pub bits: u8,
    pub color_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CuVideoFormat {
    pub codec: c_int,
    pub frame_rate: FrameRate,
    pub progressive_sequence: u8,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub min_num_decode_surfaces: u8,
    pub coded_width: c_uint,
    pub coded_height: c_uint,
    pub display_area: DisplayArea32,
    pub chroma_format: c_int,
    pub bitrate: c_uint,
    pub display_aspect_ratio: DisplayAspectRatio,
    pub video_signal_description: VideoSignalDescription,
    pub seqhdr_data_length: c_uint,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Rect16 {
    pub left: i16,
    pub top: i16,
    pub right: i16,
    pub bottom: i16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CuvidDecodeCreateInfo {
    pub ul_width: u32,
    pub ul_height: u32,
    pub ul_num_decode_surfaces: u32,
    pub codec_type: c_int,
    pub chroma_format: c_int,
    pub ul_creation_flags: u32,
    pub bit_depth_minus8: u32,
    pub ul_intra_decode_only: u32,
    pub ul_max_width: u32,
    pub ul_max_height: u32,
    pub reserved1: u32,
    pub display_area: Rect16,
    pub output_format: c_int,
    pub deinterlace_mode: c_int,
    pub ul_target_width: u32,
    pub ul_target_height: u32,
    pub ul_num_output_surfaces: u32,
    pub vid_lock: *mut c_void,
    pub target_rect: Rect16,
    pub enable_histogram: u32,
    pub enable_decode_features: u32,
    pub reserved2: [u32; 3],
}

impl Default for CuvidDecodeCreateInfo {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CuvidParserDispInfo {
    pub picture_index: c_int,
    pub progressive_frame: c_int,
    pub top_field_first: c_int,
    pub repeat_first_field: c_int,
    pub timestamp: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CuvidSourceDataPacket {
    pub flags: u32,
    pub payload_size: u32,
    pub payload: *const u8,
    pub timestamp: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CuvidProcParams {
    pub progressive_frame: c_int,
    pub second_field: c_int,
    pub top_field_first: c_int,
    pub unpaired_field: c_int,
    pub reserved_flags: c_uint,
    pub reserved_zero: c_uint,
    pub raw_input_dptr: u64,
    pub raw_input_pitch: c_uint,
    pub raw_input_format: c_uint,
    pub raw_output_dptr: u64,
    pub raw_output_pitch: c_uint,
    pub reserved1: c_uint,
    pub output_stream: *mut c_void,
    pub reserved: [c_uint; 46],
    pub histogram_dptr: *mut u64,
    pub cuvid_proc_ext: *mut c_void,
}

impl Default for CuvidProcParams {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

type PfnSeqCallback = unsafe extern "system" fn(*mut c_void, *mut CuVideoFormat) -> c_int;
type PfnDecCallback = unsafe extern "system" fn(*mut c_void, *mut c_void) -> c_int;
type PfnDispCallback = unsafe extern "system" fn(*mut c_void, *mut CuvidParserDispInfo) -> c_int;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CuvidParserParams {
    pub codec_type: c_int,
    pub ul_max_num_decode_surfaces: c_uint,
    pub ul_clock_rate: c_uint,
    pub ul_error_threshold: c_uint,
    pub ul_max_display_delay: c_uint,
    pub bitfields: c_uint,
    pub u_reserved1: [c_uint; 4],
    pub p_user_data: *mut c_void,
    pub pfn_sequence_callback: Option<PfnSeqCallback>,
    pub pfn_decode_picture: Option<PfnDecCallback>,
    pub pfn_display_picture: Option<PfnDispCallback>,
    pub pfn_get_operating_point: *mut c_void,
    pub pfn_get_sei_msg: *mut c_void,
    pub pv_reserved2: [*mut c_void; 5],
    pub p_ext_video_info: *mut c_void,
}

impl Default for CuvidParserParams {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CudaMemcpy2D {
    pub src_x_in_bytes: usize,
    pub src_y: usize,
    pub src_memory_type: c_int,
    pub src_host: *const c_void,
    pub src_device: u64,
    pub src_array: *mut c_void,
    pub src_pitch: usize,
    pub dst_x_in_bytes: usize,
    pub dst_y: usize,
    pub dst_memory_type: c_int,
    pub dst_host: *mut c_void,
    pub dst_device: u64,
    pub dst_array: *mut c_void,
    pub dst_pitch: usize,
    pub width_in_bytes: usize,
    pub height: usize,
}

impl Default for CudaMemcpy2D {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

// --- Dynamic function table ---

type FnCuInit = unsafe extern "system" fn(c_uint) -> c_int;
type FnCuDeviceGet = unsafe extern "system" fn(*mut c_int, c_int) -> c_int;
type FnCuDeviceGetName = unsafe extern "system" fn(*mut c_char, c_int, c_int) -> c_int;
type FnCuCtxCreate = unsafe extern "system" fn(*mut *mut c_void, c_uint, c_int) -> c_int;
type FnCuCtxDestroy = unsafe extern "system" fn(*mut c_void) -> c_int;
type FnCuCtxPushCurrent = unsafe extern "system" fn(*mut c_void) -> c_int;
type FnCuCtxPopCurrent = unsafe extern "system" fn(*mut *mut c_void) -> c_int;
type FnCuMemcpy2D = unsafe extern "system" fn(*const CudaMemcpy2D) -> c_int;
type FnCuMemHostAlloc = unsafe extern "system" fn(*mut *mut c_void, usize, c_uint) -> c_int;
type FnCuMemFreeHost = unsafe extern "system" fn(*mut c_void) -> c_int;
type FnCuGfxRegD3D11 = unsafe extern "system" fn(*mut *mut c_void, *mut c_void, c_uint) -> c_int;
type FnCuGfxUnreg = unsafe extern "system" fn(*mut c_void) -> c_int;
type FnCuGfxMap = unsafe extern "system" fn(c_uint, *mut *mut c_void, *mut c_void) -> c_int;
type FnCuGfxUnmap = unsafe extern "system" fn(c_uint, *mut *mut c_void, *mut c_void) -> c_int;
type FnCuGfxSubArray = unsafe extern "system" fn(*mut *mut c_void, *mut c_void, c_uint, c_uint) -> c_int;

type FnCuvidCreateParser =
    unsafe extern "system" fn(*mut *mut c_void, *mut CuvidParserParams) -> c_int;
type FnCuvidDestroyParser = unsafe extern "system" fn(*mut c_void) -> c_int;
type FnCuvidParseVideoData =
    unsafe extern "system" fn(*mut c_void, *mut CuvidSourceDataPacket) -> c_int;
type FnCuvidCreateDecoder =
    unsafe extern "system" fn(*mut *mut c_void, *mut CuvidDecodeCreateInfo) -> c_int;
type FnCuvidDestroyDecoder = unsafe extern "system" fn(*mut c_void) -> c_int;
type FnCuvidDecodePicture = unsafe extern "system" fn(*mut c_void, *mut c_void) -> c_int;
type FnCuvidMapVideoFrame64 =
    unsafe extern "system" fn(*mut c_void, c_int, *mut u64, *mut c_uint, *mut CuvidProcParams) -> c_int;
type FnCuvidUnmapVideoFrame64 = unsafe extern "system" fn(*mut c_void, u64) -> c_int;

struct NvApi {
    cu_init: FnCuInit,
    cu_device_get: FnCuDeviceGet,
    cu_device_get_name: FnCuDeviceGetName,
    cu_ctx_create: FnCuCtxCreate,
    cu_ctx_destroy: FnCuCtxDestroy,
    cu_ctx_push_current: FnCuCtxPushCurrent,
    cu_ctx_pop_current: FnCuCtxPopCurrent,
    cu_memcpy_2d: FnCuMemcpy2D,
    cu_mem_host_alloc: Option<FnCuMemHostAlloc>,
    cu_mem_free_host: Option<FnCuMemFreeHost>,
    cu_gfx_reg_d3d11: Option<FnCuGfxRegD3D11>,
    cu_gfx_unreg: Option<FnCuGfxUnreg>,
    cu_gfx_map: Option<FnCuGfxMap>,
    cu_gfx_unmap: Option<FnCuGfxUnmap>,
    cu_gfx_sub_array: Option<FnCuGfxSubArray>,
    cuvid_create_parser: FnCuvidCreateParser,
    cuvid_destroy_parser: FnCuvidDestroyParser,
    cuvid_parse_video_data: FnCuvidParseVideoData,
    cuvid_create_decoder: FnCuvidCreateDecoder,
    cuvid_destroy_decoder: FnCuvidDestroyDecoder,
    cuvid_decode_picture: FnCuvidDecodePicture,
    cuvid_map_video_frame64: FnCuvidMapVideoFrame64,
    cuvid_unmap_video_frame64: FnCuvidUnmapVideoFrame64,
}

unsafe impl Send for NvApi {}
unsafe impl Sync for NvApi {}

static NV_API: OnceLock<Result<NvApi, String>> = OnceLock::new();

#[cfg(windows)]
fn load_nv_api() -> Result<&'static NvApi, String> {
    NV_API
        .get_or_init(|| unsafe {
            use windows::core::{s, w};
            use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

            let cuda = LoadLibraryW(w!("nvcuda.dll"))
                .map_err(|e| format!("nvcuda.dll unavailable: {e}"))?;
            let cuvid = LoadLibraryW(w!("nvcuvid.dll"))
                .map_err(|e| format!("nvcuvid.dll unavailable: {e}"))?;

            macro_rules! sym {
                ($mod:expr, $name:expr, $ty:ty) => {{
                    let p = GetProcAddress($mod, $name)
                        .ok_or_else(|| format!("missing symbol {:?}", $name))?;
                    std::mem::transmute::<_, $ty>(p)
                }};
            }
            macro_rules! opt_sym {
                ($mod:expr, $name:expr, $ty:ty) => {
                    GetProcAddress($mod, $name)
                        .map(|p| std::mem::transmute::<_, $ty>(p))
                };
            }

            let api = NvApi {
                cu_init: sym!(cuda, s!("cuInit"), FnCuInit),
                cu_device_get: sym!(cuda, s!("cuDeviceGet"), FnCuDeviceGet),
                cu_device_get_name: sym!(cuda, s!("cuDeviceGetName"), FnCuDeviceGetName),
                cu_ctx_create: sym!(cuda, s!("cuCtxCreate_v2"), FnCuCtxCreate),
                cu_ctx_destroy: sym!(cuda, s!("cuCtxDestroy_v2"), FnCuCtxDestroy),
                cu_ctx_push_current: sym!(cuda, s!("cuCtxPushCurrent_v2"), FnCuCtxPushCurrent),
                cu_ctx_pop_current: sym!(cuda, s!("cuCtxPopCurrent_v2"), FnCuCtxPopCurrent),
                cu_memcpy_2d: sym!(cuda, s!("cuMemcpy2D_v2"), FnCuMemcpy2D),
                cu_mem_host_alloc: opt_sym!(cuda, s!("cuMemHostAlloc"), FnCuMemHostAlloc),
                cu_mem_free_host: opt_sym!(cuda, s!("cuMemFreeHost"), FnCuMemFreeHost),
                cu_gfx_reg_d3d11: opt_sym!(cuda, s!("cuGraphicsD3D11RegisterResource"), FnCuGfxRegD3D11),
                cu_gfx_unreg: opt_sym!(cuda, s!("cuGraphicsUnregisterResource"), FnCuGfxUnreg),
                cu_gfx_map: opt_sym!(cuda, s!("cuGraphicsMapResources"), FnCuGfxMap),
                cu_gfx_unmap: opt_sym!(cuda, s!("cuGraphicsUnmapResources"), FnCuGfxUnmap),
                cu_gfx_sub_array: opt_sym!(cuda, s!("cuGraphicsSubResourceGetMappedArray"), FnCuGfxSubArray),
                cuvid_create_parser: sym!(cuvid, s!("cuvidCreateVideoParser"), FnCuvidCreateParser),
                cuvid_destroy_parser: sym!(cuvid, s!("cuvidDestroyVideoParser"), FnCuvidDestroyParser),
                cuvid_parse_video_data: sym!(cuvid, s!("cuvidParseVideoData"), FnCuvidParseVideoData),
                cuvid_create_decoder: sym!(cuvid, s!("cuvidCreateDecoder"), FnCuvidCreateDecoder),
                cuvid_destroy_decoder: sym!(cuvid, s!("cuvidDestroyDecoder"), FnCuvidDestroyDecoder),
                cuvid_decode_picture: sym!(cuvid, s!("cuvidDecodePicture"), FnCuvidDecodePicture),
                cuvid_map_video_frame64: sym!(cuvid, s!("cuvidMapVideoFrame64"), FnCuvidMapVideoFrame64),
                cuvid_unmap_video_frame64: sym!(cuvid, s!("cuvidUnmapVideoFrame64"), FnCuvidUnmapVideoFrame64),
            };
            let rc = (api.cu_init)(0);
            if rc != 0 {
                return Err(format!("cuInit failed with code {rc}"));
            }
            Ok(api)
        })
        .as_ref()
        .map_err(|e| e.clone())
}

#[cfg(not(windows))]
fn load_nv_api() -> Result<&'static NvApi, String> {
    Err("NVDEC is Windows-only".to_string())
}

pub fn nvdec_available() -> bool {
    load_nv_api().is_ok()
}

struct CtxGuard<'a> {
    api: &'a NvApi,
}

impl<'a> CtxGuard<'a> {
    unsafe fn push(api: &'a NvApi, ctx: *mut c_void) -> Result<Self, String> {
        let rc = (api.cu_ctx_push_current)(ctx);
        if rc != 0 {
            return Err(format!("cuCtxPushCurrent_v2 failed: {rc}"));
        }
        Ok(Self { api })
    }
}

impl<'a> Drop for CtxGuard<'a> {
    fn drop(&mut self) {
        unsafe {
            let mut prev: *mut c_void = ptr::null_mut();
            let _ = (self.api.cu_ctx_pop_current)(&mut prev);
        }
    }
}

/// Pinned (page-locked) host buffer for fast PCIe NV12 D2H transfers.
/// Falls back cleanly to a regular `Vec<u8>` if `cuMemHostAlloc` is unavailable.
struct HostBuffer {
    pinned: *mut u8,
    pinned_len: usize,
    fallback: Vec<u8>,
}

impl HostBuffer {
    fn empty() -> Self {
        Self {
            pinned: ptr::null_mut(),
            pinned_len: 0,
            fallback: Vec::new(),
        }
    }

    unsafe fn ensure(&mut self, api: &NvApi, bytes: usize) {
        if self.pinned_len == bytes && !self.pinned.is_null() {
            return;
        }
        self.free_pinned(api);
        if let (Some(alloc), Some(_)) = (api.cu_mem_host_alloc, api.cu_mem_free_host) {
            let mut ptr_out: *mut c_void = ptr::null_mut();
            if alloc(&mut ptr_out, bytes, 0) == 0 && !ptr_out.is_null() {
                self.pinned = ptr_out as *mut u8;
                self.pinned_len = bytes;
                self.fallback.clear();
                return;
            }
        }
        if self.fallback.len() != bytes {
            self.fallback.resize(bytes, 0);
        }
    }

    unsafe fn as_mut_ptr(&mut self) -> *mut u8 {
        if !self.pinned.is_null() {
            self.pinned
        } else {
            self.fallback.as_mut_ptr()
        }
    }

    unsafe fn as_slice(&self, bytes: usize) -> &[u8] {
        if !self.pinned.is_null() {
            std::slice::from_raw_parts(self.pinned, bytes)
        } else {
            &self.fallback[..bytes]
        }
    }

    unsafe fn free_pinned(&mut self, api: &NvApi) {
        if !self.pinned.is_null() {
            if let Some(free) = api.cu_mem_free_host {
                let _ = free(self.pinned as *mut c_void);
            }
            self.pinned = ptr::null_mut();
            self.pinned_len = 0;
        }
    }
}

struct CallbackState {
    api: &'static NvApi,
    decoder: *mut c_void,
    coded_w: u32,
    coded_h: u32,
    display_w: u32,
    display_h: u32,
    color: VideoColorInfo,
    pending_disp: Vec<CuvidParserDispInfo>,
    last_error: Option<String>,
}

unsafe extern "system" fn on_sequence(user: *mut c_void, pfmt: *mut CuVideoFormat) -> c_int {
    let st = &mut *(user as *mut CallbackState);
    if pfmt.is_null() {
        st.last_error = Some("NVDEC sequence callback received null format".into());
        return 0;
    }
    let fmt = *pfmt;
    let dw = (fmt.display_area.right - fmt.display_area.left).max(0) as u32;
    let dh = (fmt.display_area.bottom - fmt.display_area.top).max(0) as u32;
    let out_w = if dw > 0 { dw } else { fmt.coded_width } & !1;
    let out_h = if dh > 0 { dh } else { fmt.coded_height } & !1;
    let num_surfaces = (fmt.min_num_decode_surfaces as u32).max(4) + 2;

    st.color = VideoColorInfo {
        full_range: ((fmt.video_signal_description.bits >> 3) & 1) != 0,
        color_primaries: fmt.video_signal_description.color_primaries,
        transfer_characteristics: fmt.video_signal_description.transfer_characteristics,
        matrix_coefficients: fmt.video_signal_description.matrix_coefficients,
    };

    if !st.decoder.is_null() && st.coded_w == fmt.coded_width && st.coded_h == fmt.coded_height
        && st.display_w == out_w && st.display_h == out_h
    {
        return num_surfaces as c_int;
    }

    if !st.decoder.is_null() {
        let _ = (st.api.cuvid_destroy_decoder)(st.decoder);
        st.decoder = ptr::null_mut();
    }

    let mut ci = CuvidDecodeCreateInfo {
        ul_width: fmt.coded_width,
        ul_height: fmt.coded_height,
        ul_num_decode_surfaces: num_surfaces,
        codec_type: fmt.codec,
        chroma_format: fmt.chroma_format,
        ul_creation_flags: CUDA_VIDEO_CREATE_PREFER_CUVID,
        bit_depth_minus8: fmt.bit_depth_luma_minus8 as u32,
        ul_max_width: fmt.coded_width,
        ul_max_height: fmt.coded_height,
        display_area: Rect16 {
            left: fmt.display_area.left as i16,
            top: fmt.display_area.top as i16,
            right: fmt.display_area.right as i16,
            bottom: fmt.display_area.bottom as i16,
        },
        output_format: CUDA_VIDEO_SURFACE_FORMAT_NV12,
        deinterlace_mode: CUDA_VIDEO_DEINTERLACE_WEAVE,
        ul_target_width: out_w,
        ul_target_height: out_h,
        ul_num_output_surfaces: 2,
        ..Default::default()
    };

    let mut dec: *mut c_void = ptr::null_mut();
    let rc = (st.api.cuvid_create_decoder)(&mut dec, &mut ci);
    if rc != 0 || dec.is_null() {
        st.last_error = Some(format!(
            "cuvidCreateDecoder failed (rc={rc}) for {}x{} codec={}",
            fmt.coded_width, fmt.coded_height, fmt.codec
        ));
        return 0;
    }
    st.decoder = dec;
    st.coded_w = fmt.coded_width;
    st.coded_h = fmt.coded_height;
    st.display_w = out_w;
    st.display_h = out_h;
    num_surfaces as c_int
}

unsafe extern "system" fn on_decode(user: *mut c_void, ppic: *mut c_void) -> c_int {
    let st = &mut *(user as *mut CallbackState);
    if st.decoder.is_null() {
        return 0;
    }
    let rc = (st.api.cuvid_decode_picture)(st.decoder, ppic);
    if rc != 0 {
        st.last_error = Some(format!("cuvidDecodePicture failed (rc={rc})"));
        return 0;
    }
    1
}

unsafe extern "system" fn on_display(user: *mut c_void, pdisp: *mut CuvidParserDispInfo) -> c_int {
    let st = &mut *(user as *mut CallbackState);
    if !pdisp.is_null() {
        st.pending_disp.push(*pdisp);
    }
    1
}

pub struct NvdecDecodedFrame<'a> {
    pub width: u32,
    pub height: u32,
    pub nv12: &'a [u8],
    pub color: VideoColorInfo,
}

pub struct NvdecD3D11Meta {
    pub width: u32,
    pub height: u32,
    pub color: VideoColorInfo,
}

struct RegisteredPair {
    tex_y_raw: *mut c_void,
    tex_uv_raw: *mut c_void,
    res_y: *mut c_void,
    res_uv: *mut c_void,
}

pub struct NvdecDecoder {
    api: &'static NvApi,
    ctx: *mut c_void,
    parser: *mut c_void,
    cb_state: Box<CallbackState>,
    host_buf: HostBuffer,
    reg_pair: Option<RegisteredPair>,
    pub gpu_name: String,
    pub codec: RtspCodec,
    pub decode_errors: u64,
    pub interop_failed: bool,
}

unsafe impl Send for NvdecDecoder {}

impl NvdecDecoder {
    pub fn new(codec: RtspCodec) -> Result<Self, String> {
        let api = load_nv_api()?;
        unsafe {
            let mut dev: c_int = 0;
            let rc = (api.cu_device_get)(&mut dev, 0);
            if rc != 0 {
                return Err(format!("cuDeviceGet(0) failed: {rc}"));
            }
            let mut name_buf = [0u8; 128];
            let gpu_name = if (api.cu_device_get_name)(name_buf.as_mut_ptr() as *mut c_char, 127, dev) == 0 {
                let end = name_buf.iter().position(|&b| b == 0).unwrap_or(127);
                String::from_utf8_lossy(&name_buf[..end]).to_string()
            } else {
                "NVIDIA GPU".to_string()
            };

            let mut ctx: *mut c_void = ptr::null_mut();
            let rc = (api.cu_ctx_create)(&mut ctx, CU_CTX_SCHED_BLOCKING_SYNC, dev);
            if rc != 0 || ctx.is_null() {
                return Err(format!("cuCtxCreate_v2 failed: {rc}"));
            }
            // Keep context floating until pushed per call.
            let mut popped: *mut c_void = ptr::null_mut();
            let _ = (api.cu_ctx_pop_current)(&mut popped);

            let mut cb_state = Box::new(CallbackState {
                api,
                decoder: ptr::null_mut(),
                coded_w: 0,
                coded_h: 0,
                display_w: 0,
                display_h: 0,
                color: VideoColorInfo::default(),
                pending_disp: Vec::with_capacity(4),
                last_error: None,
            });

            let codec_enum = match codec {
                RtspCodec::H264 => CUDA_VIDEO_CODEC_H264,
                RtspCodec::H265 => CUDA_VIDEO_CODEC_HEVC,
            };

            let mut pp = CuvidParserParams {
                codec_type: codec_enum,
                ul_max_num_decode_surfaces: 8,
                ul_clock_rate: 1_000_000,
                ul_error_threshold: 0,
                // Zero display delay for B-frame-free webcam streams (lowest latency).
                ul_max_display_delay: 0,
                p_user_data: (&mut *cb_state as *mut CallbackState) as *mut c_void,
                pfn_sequence_callback: Some(on_sequence),
                pfn_decode_picture: Some(on_decode),
                pfn_display_picture: Some(on_display),
                ..Default::default()
            };

            let mut parser: *mut c_void = ptr::null_mut();
            let rc = {
                let _g = CtxGuard::push(api, ctx)?;
                (api.cuvid_create_parser)(&mut parser, &mut pp)
            };
            if rc != 0 || parser.is_null() {
                let _ = (api.cu_ctx_destroy)(ctx);
                return Err(format!("cuvidCreateVideoParser failed: {rc}"));
            }

            println!("[NVDEC] Initialized {codec:?} hardware decoder on {gpu_name} (display_delay=0)");
            Ok(Self {
                api,
                ctx,
                parser,
                cb_state,
                host_buf: HostBuffer::empty(),
                reg_pair: None,
                gpu_name,
                codec,
                decode_errors: 0,
                interop_failed: false,
            })
        }
    }

    pub fn has_interop(&self) -> bool {
        !self.interop_failed
            && self.api.cu_gfx_reg_d3d11.is_some()
            && self.api.cu_gfx_unreg.is_some()
            && self.api.cu_gfx_map.is_some()
            && self.api.cu_gfx_unmap.is_some()
            && self.api.cu_gfx_sub_array.is_some()
    }

    pub fn unregister_d3d11(&mut self) {
        if let Some(pair) = self.reg_pair.take() {
            unsafe {
                if let (Ok(_g), Some(unreg)) = (CtxGuard::push(self.api, self.ctx), self.api.cu_gfx_unreg) {
                    let _ = unreg(pair.res_y);
                    let _ = unreg(pair.res_uv);
                }
            }
        }
    }

    /// Zero-copy VRAM decode: copies decoded NV12 directly from NVDEC device memory
    /// into registered D3D11 `R8_UNORM` (Y) and `R8G8_UNORM` (UV) textures via CUDA
    /// graphics interop — avoiding the D2H + H2D PCIe roundtrip completely.
    ///
    /// Returns `Ok(Some(meta))` when written into the textures; caller ensures the
    /// textures match `(meta.width, meta.height)` before invoking `copy_into`.
    pub fn decode_annexb_no_copy_meta(
        &mut self,
        data: &[u8],
        pts_us: u64,
        skip_output: bool,
    ) -> Result<Option<(NvdecD3D11Meta, i32, i32)>, String> {
        if data.is_empty() {
            return Ok(None);
        }
        unsafe {
            let _g = CtxGuard::push(self.api, self.ctx)?;
            self.cb_state.pending_disp.clear();
            self.cb_state.last_error = None;

            let mut pkt = CuvidSourceDataPacket {
                flags: CUVID_PKT_TIMESTAMP | CUVID_PKT_ENDOFPICTURE,
                payload_size: data.len() as u32,
                payload: data.as_ptr(),
                timestamp: pts_us as i64,
            };
            let rc = (self.api.cuvid_parse_video_data)(self.parser, &mut pkt);
            if rc != 0 {
                self.decode_errors += 1;
                return Err(format!("cuvidParseVideoData failed: rc={rc}"));
            }
            if let Some(err) = self.cb_state.last_error.take() {
                self.decode_errors += 1;
                return Err(err);
            }
            if skip_output || self.cb_state.pending_disp.is_empty() || self.cb_state.decoder.is_null() {
                return Ok(None);
            }
            let latest = *self.cb_state.pending_disp.last().unwrap();
            Ok(Some((
                NvdecD3D11Meta {
                    width: self.cb_state.display_w,
                    height: self.cb_state.display_h,
                    color: self.cb_state.color,
                },
                latest.picture_index,
                latest.progressive_frame,
            )))
        }
    }

    pub fn copy_picture_to_d3d11(
        &mut self,
        pic_idx: i32,
        progressive: i32,
        w: u32,
        h: u32,
        tex_y_raw: *mut c_void,
        tex_uv_raw: *mut c_void,
    ) -> Result<(), String> {
        if !self.has_interop() {
            return Err("CUDA-D3D11 interop unavailable".into());
        }
        unsafe {
            let _g = CtxGuard::push(self.api, self.ctx)?;
            let reg_fn = self.api.cu_gfx_reg_d3d11.unwrap();
            let map_fn = self.api.cu_gfx_map.unwrap();
            let unmap_fn = self.api.cu_gfx_unmap.unwrap();
            let sub_fn = self.api.cu_gfx_sub_array.unwrap();
            let unreg_fn = self.api.cu_gfx_unreg.unwrap();

            let need_reg = match &self.reg_pair {
                Some(p) => p.tex_y_raw != tex_y_raw || p.tex_uv_raw != tex_uv_raw,
                None => true,
            };
            if need_reg {
                if let Some(old) = self.reg_pair.take() {
                    let _ = unreg_fn(old.res_y);
                    let _ = unreg_fn(old.res_uv);
                }
                let mut res_y: *mut c_void = ptr::null_mut();
                let mut res_uv: *mut c_void = ptr::null_mut();
                let r1 = reg_fn(&mut res_y, tex_y_raw, CU_GRAPHICS_REGISTER_FLAGS_WRITE_DISCARD);
                if r1 != 0 || res_y.is_null() {
                    self.interop_failed = true;
                    return Err(format!("cuGraphicsD3D11RegisterResource(Y) rc={r1}"));
                }
                let r2 = reg_fn(&mut res_uv, tex_uv_raw, CU_GRAPHICS_REGISTER_FLAGS_WRITE_DISCARD);
                if r2 != 0 || res_uv.is_null() {
                    let _ = unreg_fn(res_y);
                    self.interop_failed = true;
                    return Err(format!("cuGraphicsD3D11RegisterResource(UV) rc={r2}"));
                }
                self.reg_pair = Some(RegisteredPair {
                    tex_y_raw,
                    tex_uv_raw,
                    res_y,
                    res_uv,
                });
            }

            let pair = self.reg_pair.as_ref().unwrap();
            let mut vpp = CuvidProcParams {
                progressive_frame: progressive,
                ..Default::default()
            };
            let mut dev_ptr: u64 = 0;
            let mut pitch: c_uint = 0;
            let rc_m = (self.api.cuvid_map_video_frame64)(
                self.cb_state.decoder,
                pic_idx,
                &mut dev_ptr,
                &mut pitch,
                &mut vpp,
            );
            if rc_m != 0 {
                return Err(format!("cuvidMapVideoFrame64 failed: rc={rc_m}"));
            }

            let mut resources = [pair.res_y, pair.res_uv];
            let rc_map = map_fn(2, resources.as_mut_ptr(), ptr::null_mut());
            if rc_map != 0 {
                let _ = (self.api.cuvid_unmap_video_frame64)(self.cb_state.decoder, dev_ptr);
                self.interop_failed = true;
                return Err(format!("cuGraphicsMapResources failed: rc={rc_map}"));
            }

            let mut arr_y: *mut c_void = ptr::null_mut();
            let mut arr_uv: *mut c_void = ptr::null_mut();
            let rc_s = sub_fn(&mut arr_y, pair.res_y, 0, 0) | sub_fn(&mut arr_uv, pair.res_uv, 0, 0);
            let rc_cpy = if rc_s == 0 {
                let cpy_y = CudaMemcpy2D {
                    src_memory_type: CU_MEMORYTYPE_DEVICE,
                    src_device: dev_ptr,
                    src_pitch: pitch as usize,
                    dst_memory_type: CU_MEMORYTYPE_ARRAY,
                    dst_array: arr_y,
                    width_in_bytes: w as usize,
                    height: h as usize,
                    ..Default::default()
                };
                let cpy_uv = CudaMemcpy2D {
                    src_y: h as usize,
                    src_memory_type: CU_MEMORYTYPE_DEVICE,
                    src_device: dev_ptr,
                    src_pitch: pitch as usize,
                    dst_memory_type: CU_MEMORYTYPE_ARRAY,
                    dst_array: arr_uv,
                    width_in_bytes: w as usize,
                    height: (h / 2) as usize,
                    ..Default::default()
                };
                let ry = (self.api.cu_memcpy_2d)(&cpy_y);
                if ry == 0 { (self.api.cu_memcpy_2d)(&cpy_uv) } else { ry }
            } else {
                rc_s
            };

            let _ = unmap_fn(2, resources.as_mut_ptr(), ptr::null_mut());
            let _ = (self.api.cuvid_unmap_video_frame64)(self.cb_state.decoder, dev_ptr);
            if rc_cpy != 0 {
                self.interop_failed = true;
                return Err(format!("CUDA->D3D11 VRAM copy failed: rc={rc_cpy}"));
            }
            Ok(())
        }
    }

    pub fn copy_picture_to_host(
        &mut self,
        pic_idx: i32,
        progressive: i32,
        w: usize,
        h: usize,
    ) -> Result<&[u8], String> {
        unsafe {
            let _g = CtxGuard::push(self.api, self.ctx)?;
            let nv12_bytes = w * h * 3 / 2;
            self.host_buf.ensure(self.api, nv12_bytes);
            let mut vpp = CuvidProcParams {
                progressive_frame: progressive,
                ..Default::default()
            };
            let mut dev_ptr: u64 = 0;
            let mut pitch: c_uint = 0;
            let rc = (self.api.cuvid_map_video_frame64)(
                self.cb_state.decoder,
                pic_idx,
                &mut dev_ptr,
                &mut pitch,
                &mut vpp,
            );
            if rc != 0 {
                return Err(format!("cuvidMapVideoFrame64 failed: rc={rc}"));
            }
            let dst_base = self.host_buf.as_mut_ptr();
            let copy_y = CudaMemcpy2D {
                src_memory_type: CU_MEMORYTYPE_DEVICE,
                src_device: dev_ptr,
                src_pitch: pitch as usize,
                dst_memory_type: CU_MEMORYTYPE_HOST,
                dst_host: dst_base as *mut c_void,
                dst_pitch: w,
                width_in_bytes: w,
                height: h,
                ..Default::default()
            };
            let ry = (self.api.cu_memcpy_2d)(&copy_y);
            let copy_uv = CudaMemcpy2D {
                src_y: h,
                src_memory_type: CU_MEMORYTYPE_DEVICE,
                src_device: dev_ptr,
                src_pitch: pitch as usize,
                dst_memory_type: CU_MEMORYTYPE_HOST,
                dst_host: dst_base.add(w * h) as *mut c_void,
                dst_pitch: w,
                width_in_bytes: w,
                height: h / 2,
                ..Default::default()
            };
            let ruv = if ry == 0 { (self.api.cu_memcpy_2d)(&copy_uv) } else { ry };
            let _ = (self.api.cuvid_unmap_video_frame64)(self.cb_state.decoder, dev_ptr);
            if ruv != 0 {
                return Err(format!("cuMemcpy2D_v2 failed: rc={ruv}"));
            }
            Ok(self.host_buf.as_slice(nv12_bytes))
        }
    }

    pub fn prime(&mut self, parameter_sets: &[Vec<u8>]) {
        for ps in parameter_sets {
            let _ = self.feed_internal(ps, 0, false, true);
        }
    }

    /// Parses and submits a complete Annex-B access unit to NVDEC.
    ///
    /// When `skip_copy` is true (live-edge catch-up), reference frames are still
    /// decoded on the GPU so the DPB never corrupts, but PCIe D2H copy is skipped.
    pub fn decode_annexb(
        &mut self,
        data: &[u8],
        pts_us: u64,
        skip_copy: bool,
    ) -> Result<Option<NvdecDecodedFrame<'_>>, String> {
        self.feed_internal(data, pts_us, true, skip_copy)
    }

    fn feed_internal(
        &mut self,
        data: &[u8],
        pts_us: u64,
        end_of_picture: bool,
        skip_copy: bool,
    ) -> Result<Option<NvdecDecodedFrame<'_>>, String> {
        if data.is_empty() {
            return Ok(None);
        }
        unsafe {
            let _g = CtxGuard::push(self.api, self.ctx)?;
            self.cb_state.pending_disp.clear();
            self.cb_state.last_error = None;

            let mut flags = CUVID_PKT_TIMESTAMP;
            if end_of_picture {
                flags |= CUVID_PKT_ENDOFPICTURE;
            }
            let mut pkt = CuvidSourceDataPacket {
                flags,
                payload_size: data.len() as u32,
                payload: data.as_ptr(),
                timestamp: pts_us as i64,
            };
            let rc = (self.api.cuvid_parse_video_data)(self.parser, &mut pkt);
            if rc != 0 {
                self.decode_errors += 1;
                return Err(format!("cuvidParseVideoData failed: rc={rc}"));
            }
            if let Some(err) = self.cb_state.last_error.take() {
                self.decode_errors += 1;
                return Err(err);
            }
            if skip_copy || self.cb_state.pending_disp.is_empty() || self.cb_state.decoder.is_null() {
                return Ok(None);
            }

            // Live-edge: if multiple decoded pictures popped in one call, copy only the newest.
            let latest = *self.cb_state.pending_disp.last().unwrap();
            let w = self.cb_state.display_w as usize;
            let h = self.cb_state.display_h as usize;
            let nv12_bytes = w * h * 3 / 2;
            self.host_buf.ensure(self.api, nv12_bytes);

            let mut vpp = CuvidProcParams {
                progressive_frame: latest.progressive_frame,
                ..Default::default()
            };
            let mut dev_ptr: u64 = 0;
            let mut pitch: c_uint = 0;
            let rc = (self.api.cuvid_map_video_frame64)(
                self.cb_state.decoder,
                latest.picture_index,
                &mut dev_ptr,
                &mut pitch,
                &mut vpp,
            );
            if rc != 0 {
                self.decode_errors += 1;
                return Err(format!("cuvidMapVideoFrame64 failed: rc={rc}"));
            }

            let dst_base = self.host_buf.as_mut_ptr();
            let copy_y = CudaMemcpy2D {
                src_memory_type: CU_MEMORYTYPE_DEVICE,
                src_device: dev_ptr,
                src_pitch: pitch as usize,
                dst_memory_type: CU_MEMORYTYPE_HOST,
                dst_host: dst_base as *mut c_void,
                dst_pitch: w,
                width_in_bytes: w,
                height: h,
                ..Default::default()
            };
            let rc_y = (self.api.cu_memcpy_2d)(&copy_y);
            let copy_uv = CudaMemcpy2D {
                src_y: h,
                src_memory_type: CU_MEMORYTYPE_DEVICE,
                src_device: dev_ptr,
                src_pitch: pitch as usize,
                dst_memory_type: CU_MEMORYTYPE_HOST,
                dst_host: dst_base.add(w * h) as *mut c_void,
                dst_pitch: w,
                width_in_bytes: w,
                height: h / 2,
                ..Default::default()
            };
            let rc_uv = if rc_y == 0 {
                (self.api.cu_memcpy_2d)(&copy_uv)
            } else {
                rc_y
            };
            let _ = (self.api.cuvid_unmap_video_frame64)(self.cb_state.decoder, dev_ptr);

            if rc_uv != 0 {
                self.decode_errors += 1;
                return Err(format!("cuMemcpy2D_v2 failed: rc={rc_uv}"));
            }

            Ok(Some(NvdecDecodedFrame {
                width: self.cb_state.display_w,
                height: self.cb_state.display_h,
                nv12: self.host_buf.as_slice(nv12_bytes),
                color: self.cb_state.color,
            }))
        }
    }
}

impl Drop for NvdecDecoder {
    fn drop(&mut self) {
        unsafe {
            if let Ok(_g) = CtxGuard::push(self.api, self.ctx) {
                if let Some(pair) = self.reg_pair.take() {
                    if let Some(unreg) = self.api.cu_gfx_unreg {
                        let _ = unreg(pair.res_y);
                        let _ = unreg(pair.res_uv);
                    }
                }
                self.host_buf.free_pinned(self.api);
                if !self.parser.is_null() {
                    let _ = (self.api.cuvid_destroy_parser)(self.parser);
                    self.parser = ptr::null_mut();
                }
                if !self.cb_state.decoder.is_null() {
                    let _ = (self.api.cuvid_destroy_decoder)(self.cb_state.decoder);
                    self.cb_state.decoder = ptr::null_mut();
                }
            }
            if !self.ctx.is_null() {
                let _ = (self.api.cu_ctx_destroy)(self.ctx);
                self.ctx = ptr::null_mut();
            }
        }
    }
}

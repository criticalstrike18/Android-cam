pub mod gpu_proc;
pub mod mf;
pub mod nvdec;
pub mod nvvfx;
pub mod pipeline;
pub mod raw_client;
pub mod rtsp;
pub mod rtsp_client;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::core::config::{CAM_HEIGHT, CAM_WIDTH, RAW_PORT, RTSP_PORT};
use crate::core::state::{PreviewFrame, SharedAppState, StreamStage};
use crate::platform::virtual_cam::VirtualCamera;
use crate::stream::gpu_proc::{matte_dims_for, GpuVideoProcessor};
use crate::stream::mf::MfRtspDecoder;
use crate::stream::nvdec::{NvdecDecoder, VideoColorInfo};
use crate::stream::nvvfx::{BlurMode, NvVfxMatte};
use crate::stream::pipeline::{rotate_nv12, rotate_rgba, rotated_dims};
use crate::stream::raw_client::{split_annexb_nalus, RawStreamSession};
use crate::stream::rtsp::{is_keyframe_or_parameter, DecodeResult, DecoderHealth, InProcessRtspDecoder};
use crate::stream::rtsp_client::{RtpStats, RtspCodec, RtspSession};

/// Unified incoming video session: prefers the low-latency `awa-raw-v1` TCP stream
/// (port 8555) and falls back to legacy RTSP (port 8554) for older AWA builds.
enum ActiveSession {
    Raw(RawStreamSession),
    Rtsp(RtspSession),
}

enum IncomingChunk {
    Config(Vec<Vec<u8>>),
    Nalu(Vec<u8>),
}

impl ActiveSession {
    fn connect(ip: &str) -> Result<Self, String> {
        match RawStreamSession::connect(ip, RAW_PORT, Duration::from_millis(600)) {
            Ok(raw) => {
                println!(
                    "[StreamWorker] Connected via raw awa-raw-v1 TCP ({}:{} {}x{} {:?} rot={}°)",
                    ip, RAW_PORT, raw.width, raw.height, raw.codec, raw.rotation_deg
                );
                return Ok(Self::Raw(raw));
            }
            Err(raw_err) => {
                println!(
                    "[StreamWorker] Raw TCP unavailable on {}:{} ({raw_err}); trying RTSP :{RTSP_PORT}",
                    ip, RAW_PORT
                );
            }
        }
        RtspSession::connect(ip, RTSP_PORT).map(Self::Rtsp)
    }

    fn codec(&self) -> RtspCodec {
        match self {
            Self::Raw(r) => r.codec,
            Self::Rtsp(r) => r.codec,
        }
    }

    fn sps_pps(&self) -> &[Vec<u8>] {
        match self {
            Self::Raw(r) => &r.sps_pps,
            Self::Rtsp(r) => &r.sps_pps,
        }
    }

    fn rotation_deg(&self) -> u16 {
        match self {
            Self::Raw(r) => r.rotation_deg,
            Self::Rtsp(_) => 0, // Legacy RTSP rotates on Android OpenGlView
        }
    }

    fn initial_dims(&self) -> (u32, u32) {
        match self {
            Self::Raw(r) if r.width > 0 && r.height > 0 => (r.width as u32, r.height as u32),
            _ => (CAM_WIDTH, CAM_HEIGHT),
        }
    }

    fn stats(&self) -> RtpStats {
        match self {
            Self::Raw(_) => RtpStats::default(),
            Self::Rtsp(r) => r.stats,
        }
    }

    fn has_backlog(&self) -> bool {
        match self {
            Self::Raw(r) => r.has_backlog(),
            Self::Rtsp(r) => r.has_backlog(),
        }
    }

    fn reader_buffer_len(&self) -> usize {
        match self {
            Self::Raw(r) => r.reader_buffer_len(),
            Self::Rtsp(r) => r.reader_buffer_len(),
        }
    }

    fn pending_bytes(&self) -> usize {
        match self {
            Self::Raw(r) => r.pending_bytes(),
            Self::Rtsp(r) => r.reader_buffer_len(),
        }
    }

    fn last_pts_us(&self) -> u64 {
        match self {
            Self::Raw(r) => r.last_pts_us,
            Self::Rtsp(_) => 0,
        }
    }

    fn read_next_chunk(&mut self) -> Result<Option<IncomingChunk>, String> {
        match self {
            Self::Raw(raw) => match raw.read_next_frame()? {
                Some(frame) => {
                    if frame.is_config() {
                        Ok(Some(IncomingChunk::Config(split_annexb_nalus(&frame.data))))
                    } else {
                        Ok(Some(IncomingChunk::Nalu(frame.data)))
                    }
                }
                None => Ok(None),
            },
            Self::Rtsp(rtsp) => Ok(rtsp.read_next_nalu()?.map(IncomingChunk::Nalu)),
        }
    }

    fn is_key_or_param(&self, nalu: &[u8]) -> bool {
        let codec = self.codec();
        if is_keyframe_or_parameter(nalu, codec) {
            return true;
        }
        // Raw frames may contain multiple concatenated Annex-B NALUs (e.g. SPS+PPS+IDR).
        if matches!(self, Self::Raw(_)) {
            return split_annexb_nalus(nalu)
                .iter()
                .any(|part| is_keyframe_or_parameter(part, codec));
        }
        false
    }
}

/// Hardware-first decoder:
/// 1. Direct NVDEC (`nvcuvid.dll`) + CUDA-D3D11 zero-copy interop + HLSL GPU
///    rotate/scale/color + optional NVIDIA GreenScreen / Dual-Kawase blur
/// 2. Optional Media Foundation HW experiment (`MF_ENABLE_HW=1`)
/// 3. Software fallback (`openh264` / `rusty_h265`)
///
/// Field declaration order keeps `dec` dropped BEFORE `gpu` so CUDA graphics
/// interop resources unregister while D3D11 textures are still alive.
enum ActiveDecoder {
    Nvdec {
        dec: Box<NvdecDecoder>,
        gpu: Option<GpuVideoProcessor>,
        matte: Option<NvVfxMatte>,
        matte_failed: bool,
        mask_bgr_buf: Vec<u8>,
        mask_alpha_buf: Vec<u8>,
        interop_active: bool,
        last_color: VideoColorInfo,
    },
    Hw(Box<MfRtspDecoder>),
    Sw(Box<InProcessRtspDecoder>),
}

struct DecodedOutput {
    result: DecodeResult,
    already_processed: bool,
    dec_ms: f32,
    gpu_ms: f32,
    blur_ms: f32,
}

fn preview_dims_for(out_w: u32, out_h: u32) -> (u32, u32) {
    let max_dim = out_w.max(out_h);
    if max_dim == 0 {
        return (0, 0);
    }
    let scale = if max_dim > 960 { 960.0 / max_dim as f32 } else { 1.0 };
    let pw = ((out_w as f32 * scale).round() as u32).max(2) & !1;
    let ph = ((out_h as f32 * scale).round() as u32).max(2) & !1;
    (pw, ph)
}

#[inline]
fn live_edge_bytes(w: u32, h: u32) -> usize {
    // Strictly above a single typical P-frame so live-edge catch-up never triggers falsely.
    (((w as usize) * (h as usize)) / 6).clamp(128 * 1024, 512 * 1024)
}

impl ActiveDecoder {
    fn create(codec: crate::stream::rtsp_client::RtspCodec, sps_pps: &[Vec<u8>]) -> Self {
        let force_sw = std::env::var("AWC_FORCE_SW").is_ok();
        if !force_sw {
            match NvdecDecoder::new(codec) {
                Ok(mut dec) => {
                    dec.prime(sps_pps);
                    let gpu = match GpuVideoProcessor::new() {
                        Ok(g) => Some(g),
                        Err(e) => {
                            eprintln!("[StreamWorker] D3D11 HLSL processor unavailable ({e}); using CPU post-proc");
                            None
                        }
                    };
                    return Self::Nvdec {
                        dec: Box::new(dec),
                        gpu,
                        matte: None,
                        matte_failed: false,
                        mask_bgr_buf: Vec::new(),
                        mask_alpha_buf: Vec::new(),
                        interop_active: false,
                        last_color: VideoColorInfo::default(),
                    };
                }
                Err(e) => {
                    println!("[StreamWorker] NVDEC unavailable ({e}); trying fallback decoder");
                }
            }
        }
        // MF hardware decode is EXPERIMENTAL (MFT stays silent on the live NALU
        // feed path; see tests/test_mf_debug.rs). Opt in with MF_ENABLE_HW=1.
        if !force_sw && std::env::var("MF_ENABLE_HW").is_ok() {
            match MfRtspDecoder::new(codec) {
                Ok(mut mf) => {
                    mf.prime(sps_pps);
                    println!("[StreamWorker] Using Media Foundation hardware decoder ({codec:?}) [experimental]");
                    return Self::Hw(Box::new(mf));
                }
                Err(e) => {
                    println!("[StreamWorker] MF hardware decoder unavailable ({e}); using software decoder");
                }
            }
        }
        let mut sw =
            InProcessRtspDecoder::new(codec).expect("software decoder init must succeed");
        sw.set_parameter_sets(sps_pps);
        Self::Sw(Box::new(sw))
    }

    fn backend_label(&self) -> &'static str {
        match self {
            Self::Nvdec { gpu: Some(_), .. } => "nvdec+d3d11",
            Self::Nvdec { gpu: None, .. } => "nvdec+cpu",
            Self::Hw(_) => "mf",
            Self::Sw(_) => "sw",
        }
    }

    fn color_label(&self) -> &'static str {
        match self {
            Self::Nvdec { last_color, .. } => last_color.label(),
            _ => "sw",
        }
    }

    fn interop_label(&self) -> &'static str {
        match self {
            Self::Nvdec { interop_active: true, .. } => "on",
            Self::Nvdec { interop_active: false, .. } => "off",
            _ => "n/a",
        }
    }

    fn reset_blur_failure(&mut self) {
        if let Self::Nvdec { matte_failed, .. } = self {
            *matte_failed = false;
        }
    }

    fn set_parameter_sets(&mut self, sps_pps: &[Vec<u8>]) {
        match self {
            Self::Nvdec { dec, .. } => dec.prime(sps_pps),
            Self::Hw(mf) => mf.prime(sps_pps),
            Self::Sw(sw) => sw.set_parameter_sets(sps_pps),
        }
    }

    fn health(&self) -> DecoderHealth {
        match self {
            Self::Nvdec { .. } | Self::Hw(_) => DecoderHealth::default(),
            Self::Sw(sw) => sw.health(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_frame(
        &mut self,
        nalu: &[u8],
        pts_us: u64,
        rot_deg: u16,
        vcam_w: u32,
        vcam_h: u32,
        blur_mode: BlurMode,
        blur_strength: f32,
        out_nv12: &mut Vec<u8>,
        out_rgba: &mut Vec<u8>,
        skip_output: bool,
    ) -> Result<Option<DecodedOutput>, String> {
        let t0 = Instant::now();
        match self {
            Self::Nvdec {
                dec,
                gpu,
                matte,
                matte_failed,
                mask_bgr_buf,
                mask_alpha_buf,
                interop_active,
                last_color,
            } => {
                // Attempt zero-copy VRAM decode via CUDA-D3D11 interop when available.
                let mut src_info: Option<(u32, u32, VideoColorInfo)> = None;
                let mut fallback_cpu_slice = false;
                let mut dec_ms = 0.0f32;
                let mut fallback_pic: Option<(i32, i32, u32, u32)> = None;

                if gpu.is_some() && dec.has_interop() {
                    let meta_opt = dec.decode_annexb_no_copy_meta(nalu, pts_us, skip_output)?;
                    dec_ms = t0.elapsed().as_secs_f32() * 1000.0;
                    let (meta, pic_idx, prog) = match meta_opt {
                        Some(v) => v,
                        None => return Ok(None),
                    };
                    *last_color = meta.color;
                    let (out_w, out_h) = rotated_dims(meta.width, meta.height, rot_deg);
                    if out_w != vcam_w || out_h != vcam_h {
                        return Ok(Some(DecodedOutput {
                            result: DecodeResult {
                                src_w: meta.width,
                                src_h: meta.height,
                                prev_w: 0,
                                prev_h: 0,
                            },
                            already_processed: true,
                            dec_ms,
                            gpu_ms: 0.0,
                            blur_ms: 0.0,
                        }));
                    }

                    let proc_gpu = gpu.as_mut().unwrap();
                    if proc_gpu.src_dims() != Some((meta.width & !1, meta.height & !1)) {
                        // Unregister old CUDA handles before D3D11 releases old textures.
                        dec.unregister_d3d11();
                    }
                    let (tex_y_raw, tex_uv_raw) = proc_gpu.ensure_src_raw(meta.width, meta.height)?;
                    match dec.copy_picture_to_d3d11(pic_idx, prog, meta.width, meta.height, tex_y_raw, tex_uv_raw) {
                        Ok(()) => {
                            *interop_active = true;
                            src_info = Some((meta.width, meta.height, meta.color));
                        }
                        Err(e) => {
                            eprintln!("[StreamWorker] CUDA-D3D11 interop unavailable ({e}); falling back to pinned D2H");
                            *interop_active = false;
                            fallback_pic = Some((pic_idx, prog, meta.width, meta.height));
                        }
                    }
                } else {
                    *interop_active = false;
                    fallback_cpu_slice = true;
                }

                if let Some((pic_idx, prog, fw, fh)) = fallback_pic {
                    let nv12 = dec.copy_picture_to_host(pic_idx, prog, fw as usize, fh as usize)?;
                    let proc_gpu = gpu.as_mut().unwrap();
                    proc_gpu.upload_src_nv12(nv12, fw, fh)?;
                    src_info = Some((fw, fh, *last_color));
                } else if fallback_cpu_slice {
                    let frame_opt = dec.decode_annexb(nalu, pts_us, skip_output)?;
                    dec_ms = t0.elapsed().as_secs_f32() * 1000.0;
                    let frame = match frame_opt {
                        Some(f) => f,
                        None => return Ok(None),
                    };
                    *last_color = frame.color;
                    let (out_w, out_h) = rotated_dims(frame.width, frame.height, rot_deg);
                    if out_w != vcam_w || out_h != vcam_h {
                        return Ok(Some(DecodedOutput {
                            result: DecodeResult {
                                src_w: frame.width,
                                src_h: frame.height,
                                prev_w: 0,
                                prev_h: 0,
                            },
                            already_processed: true,
                            dec_ms,
                            gpu_ms: 0.0,
                            blur_ms: 0.0,
                        }));
                    }
                    if let Some(proc_gpu) = gpu.as_mut() {
                        proc_gpu.upload_src_nv12(frame.nv12, frame.width, frame.height)?;
                        src_info = Some((frame.width, frame.height, frame.color));
                    } else {
                        if out_nv12.len() != frame.nv12.len() {
                            out_nv12.resize(frame.nv12.len(), 0);
                        }
                        out_nv12.copy_from_slice(frame.nv12);
                        return Ok(Some(DecodedOutput {
                            result: DecodeResult {
                                src_w: frame.width,
                                src_h: frame.height,
                                prev_w: 0,
                                prev_h: 0,
                            },
                            already_processed: false,
                            dec_ms,
                            gpu_ms: 0.0,
                            blur_ms: 0.0,
                        }));
                    }
                }

                let (src_w, src_h, frame_color) = src_info.unwrap();
                let (out_w, out_h) = rotated_dims(src_w, src_h, rot_deg);
                let (prev_w, prev_h) = if !skip_output {
                    preview_dims_for(out_w, out_h)
                } else {
                    (0, 0)
                };

                let proc_gpu = gpu.as_mut().unwrap();
                let mut blur_ms = 0.0f32;
                let mut mask_dims: Option<(u32, u32)> = None;

                if blur_mode != BlurMode::Off && blur_strength > 0.001 && !*matte_failed && !skip_output {
                    let (mw, mh) = matte_dims_for(out_w, out_h);
                    if matte.as_ref().map(|m| m.dims()) != Some((mw, mh)) {
                        match NvVfxMatte::new(mw, mh) {
                            Ok(m) => *matte = Some(m),
                            Err(e) => {
                                eprintln!(
                                    "[Blur] Matte backend unavailable ({e}); continuing without blur."
                                );
                                *matte = None;
                                *matte_failed = true;
                            }
                        }
                    }
                    if let Some(m) = matte.as_mut() {
                        let tb = Instant::now();
                        match proc_gpu
                            .render_mask_bgr(src_w, src_h, mw, mh, rot_deg, frame_color, mask_bgr_buf)
                            .and_then(|_| m.compute_mask(mask_bgr_buf, mask_alpha_buf))
                        {
                            Ok(()) => {
                                blur_ms = tb.elapsed().as_secs_f32() * 1000.0;
                                mask_dims = Some((mw, mh));
                            }
                            Err(e) => {
                                eprintln!("[Blur] Matte frame error ({e}); disabling blur for this session.");
                                *matte = None;
                                *matte_failed = true;
                            }
                        }
                    }
                }

                let tg = Instant::now();
                let mask_arg = mask_dims.map(|(mw, mh)| (mask_alpha_buf.as_slice(), mw, mh, blur_strength));
                proc_gpu.process_from_src_gpu(
                    src_w,
                    src_h,
                    out_w,
                    out_h,
                    prev_w,
                    prev_h,
                    rot_deg,
                    frame_color,
                    mask_arg,
                    out_nv12,
                    out_rgba,
                    !skip_output,
                )?;
                let gpu_ms = tg.elapsed().as_secs_f32() * 1000.0;
                Ok(Some(DecodedOutput {
                    result: DecodeResult {
                        src_w,
                        src_h,
                        prev_w,
                        prev_h,
                    },
                    already_processed: true,
                    dec_ms,
                    gpu_ms,
                    blur_ms,
                }))
            }
            Self::Hw(mf) => {
                let (tw, th) = rotated_dims(vcam_w, vcam_h, rot_deg);
                let res = mf.decode_into_target(nalu, tw, th, out_nv12, out_rgba, skip_output)?;
                let dec_ms = t0.elapsed().as_secs_f32() * 1000.0;
                Ok(res.map(|result| DecodedOutput {
                    result,
                    already_processed: false,
                    dec_ms,
                    gpu_ms: 0.0,
                    blur_ms: 0.0,
                }))
            }
            Self::Sw(sw) => {
                let (tw, th) = rotated_dims(vcam_w, vcam_h, rot_deg);
                let res = sw.decode_into_target(nalu, tw, th, out_nv12, out_rgba, skip_output)?;
                let dec_ms = t0.elapsed().as_secs_f32() * 1000.0;
                Ok(res.map(|result| DecodedOutput {
                    result,
                    already_processed: false,
                    dec_ms,
                    gpu_ms: 0.0,
                    blur_ms: 0.0,
                }))
            }
        }
    }
}

/// Writes a limited-range BT.709 packed NV12 frame as a zero-dependency binary PPM (`P6`).
fn save_nv12_bt709_ppm(path: &str, nv12: &[u8], w: u32, h: u32) -> Result<(), String> {
    use std::io::Write;
    let w_u = w as usize;
    let h_u = h as usize;
    let y_len = w_u * h_u;
    if nv12.len() < y_len * 3 / 2 {
        return Err("NV12 frame shorter than expected".into());
    }
    let y_plane = &nv12[..y_len];
    let uv_plane = &nv12[y_len..];
    let mut rgb = vec![0u8; y_len * 3];
    for r in 0..h_u {
        let uv_row = (r / 2) * w_u;
        for c in 0..w_u {
            let y = ((y_plane[r * w_u + c] as f32) - 16.0) * (255.0 / 219.0);
            let uv_idx = uv_row + (c & !1);
            let cb = ((uv_plane[uv_idx] as f32) - 128.0) * (255.0 / 224.0);
            let cr = ((uv_plane[uv_idx + 1] as f32) - 128.0) * (255.0 / 224.0);
            let rr = (y + 1.5748 * cr).clamp(0.0, 255.0) as u8;
            let gg = (y - 0.1873 * cb - 0.4681 * cr).clamp(0.0, 255.0) as u8;
            let bb = (y + 1.8556 * cb).clamp(0.0, 255.0) as u8;
            let di = (r * w_u + c) * 3;
            rgb[di] = rr;
            rgb[di + 1] = gg;
            rgb[di + 2] = bb;
        }
    }
    let mut f = std::fs::File::create(path).map_err(|e| format!("create {path}: {e}"))?;
    write!(f, "P6\n{w} {h}\n255\n").map_err(|e| e.to_string())?;
    f.write_all(&rgb).map_err(|e| e.to_string())?;
    Ok(())
}

/// Offers a preview frame to the UI without ever blocking the stream thread.
///
/// `try_send` on a full bounded channel returns `Err(Full)` and leaves the queued
/// frame in place, so this actually drops the *newest* frame, not the oldest. That
/// is the desired behaviour for live preview: the UI always renders the most
/// recent frame it managed to accept, and stale frames are never re-rendered.
#[inline]
fn send_preview_best_effort(sender: &SyncSender<PreviewFrame>, frame: PreviewFrame) {
    let _ = sender.try_send(frame);
}

// ---------------------------------------------------------------------------
// Transport-switch racing (make-before-break).
//
// When a different endpoint is requested while a session is serving, the old
// session keeps publishing and a background racer dials the new endpoint,
// handshakes, and drains to its first keyframe (live edge). Cutover swaps the
// session and feeds that keyframe straight into a fresh decoder — no teardown
// gap, no second keyframe wait, no vcam rebuild (same phone session, same dims).
// A completion from a superseded generation or a stale IP is dropped, so rapid
// re-clicks resolve latest-wins with no transition lock and no ignored clicks.
// ---------------------------------------------------------------------------

/// Total budget for one race: bounded dial (~1.5 s) + handshake + keyframe wait
/// (IDR interval ~2 s) + margin. Exceeding it means the candidate is unusable.
const RACER_BUDGET: Duration = Duration::from_secs(6);
/// Quiet period before re-racing a candidate that just failed, while the old
/// session is still healthy. Prevents a hot dial loop against a dead endpoint.
const RACER_RETRY_COOLDOWN: Duration = Duration::from_secs(10);

struct RacerTarget {
    ip: String,
    generation: u64,
}

enum RacerOutcome {
    Ready {
        session: ActiveSession,
        /// The keyframe the racer stopped at. Travels with the session so the
        /// serving thread publishes it immediately — no second keyframe wait.
        keyframe: Vec<u8>,
        generation: u64,
        ip: String,
    },
    Failed {
        reason: String,
        generation: u64,
        ip: String,
    },
}

struct Racer {
    target: RacerTarget,
    rx: Receiver<RacerOutcome>,
}

fn set_stream_stage(state: &Arc<Mutex<SharedAppState>>, stage: StreamStage) {
    if let Ok(mut s) = state.lock() {
        s.stream_stage = stage;
    }
}

fn spawn_racer(ip: &str, generation: u64) -> Racer {
    let (tx, rx) = mpsc::channel();
    let ip_owned = ip.to_string();
    thread::spawn(move || {
        let outcome = race_session(&ip_owned, generation);
        // A superseded race has no receiver left; send failure just ends it.
        let _ = tx.send(outcome);
    });
    Racer {
        target: RacerTarget {
            ip: ip.to_string(),
            generation,
        },
        rx,
    }
}

/// Dial `ip`, run the RTSP handshake, and drain NALUs until the first keyframe
/// or the budget expires. No decoding happens here (cheap NALU-type peeks only);
/// no vcam or preview contact — the serving session owns all outputs.
fn race_session(ip: &str, generation: u64) -> RacerOutcome {
    let fail = |reason: String| RacerOutcome::Failed {
        reason,
        generation,
        ip: ip.to_string(),
    };
    let t0 = Instant::now();
    let mut session = match ActiveSession::connect(ip) {
        Ok(s) => s,
        Err(e) => return fail(format!("dial: {e}")),
    };
    loop {
        if t0.elapsed() >= RACER_BUDGET {
            return fail(format!("keyframe wait exceeded {:?} budget", RACER_BUDGET));
        }
        match session.read_next_chunk() {
            Ok(Some(IncomingChunk::Config(_))) => {
                // Config stored inside ActiveSession; keep waiting for first keyframe.
            }
            Ok(Some(IncomingChunk::Nalu(nalu))) => {
                if session.is_key_or_param(&nalu) {
                    println!(
                        "[StreamWorker] racer locked keyframe on {} after {:.1}s",
                        ip,
                        t0.elapsed().as_secs_f32()
                    );
                    return RacerOutcome::Ready {
                        session,
                        keyframe: nalu,
                        generation,
                        ip: ip.to_string(),
                    };
                }
                // Pre-keyframe deltas: stale by definition, keep draining.
            }
            Ok(None) => thread::sleep(Duration::from_millis(1)),
            Err(e) => return fail(format!("read: {e}")),
        }
    }
}

pub fn stream_worker(
    state: Arc<Mutex<SharedAppState>>,
    running: Arc<AtomicBool>,
    frames_counter: Arc<AtomicU64>,
    preview_tx: SyncSender<PreviewFrame>,
) {
    // Defer virtual camera creation until the first AWAV session header reveals
    // the exact upright `(w, h)` — eliminates the startup 1280x720 -> 4K double-open.
    let mut vcam: Option<VirtualCamera> = None;

    let mut frame_count_period = 0u32;
    let mut last_fps_time = Instant::now();
    // Hoisted out of the reconnect loop so allocations are reused across sessions
    // and the final frame remains available after the loop exits.
    let mut nv12_buf = Vec::new();
    let mut nv12_rot_buf = Vec::new();
    let mut rgba_rot_buf = Vec::new();
    let mut vcam_errors: u64 = 0;
    let mut last_blur_mode = BlurMode::Off;
    // Race state lives across sessions: a racer started while session A served
    // is still adoptable after A breaks, instead of being discarded for a dial.
    let mut racer: Option<Racer> = None;
    let mut racer_cooldown_until: Option<Instant> = None;
    // Last successful vcam publish, across sessions: cutover gaps are measured
    // against it, so a gap that spans a dead session reads honestly.
    let mut last_published = Instant::now();
    let mut ever_live = false;

    while running.load(Ordering::SeqCst) {
        let (phone_ip, is_connected, generation, idle_timeout_secs, conn_mode) = {
            let s = state.lock().unwrap();
            (
                s.phone_ip.clone(),
                s.connected,
                s.switch_generation,
                s.idle_timeout_secs,
                s.connection_mode.clone(),
            )
        };

        if !is_connected {
            racer = None;
            set_stream_stage(&state, StreamStage::Idle);
            thread::sleep(Duration::from_millis(100));
            continue;
        }

        // If dedicated MF camera (`AWC Camera`) has had zero consuming apps past
        // the idle timeout (default 10 min), keep `:8555` disconnected so the
        // phone closes Camera2/ISP completely, and wake instantly on Start().
        if let Some(ref vc) = vcam {
            if idle_timeout_secs > 0
                && vc.supports_consumer_idle()
                && vc.consumer_idle_duration() >= Duration::from_secs(idle_timeout_secs)
            {
                set_stream_stage(&state, StreamStage::Idle);
                if vc.wait_for_consumer_wake(Duration::from_millis(500), &running) {
                    println!("[StreamWorker] App opened AWC Camera — waking phone camera!");
                    if conn_mode == "usb" {
                        let _ = crate::platform::adb::run_adb_forward();
                        if ActiveSession::connect(&phone_ip).is_err() {
                            let _ = crate::platform::adb::launch_awa_app();
                            thread::sleep(Duration::from_millis(900));
                        }
                    }
                } else {
                    continue;
                }
            }
        }

        // Adopt a racer that already locked the requested endpoint (the serving
        // session died mid-race): skip the fresh dial entirely.
        let mut adopted: Option<(ActiveSession, Vec<u8>)> = None;
        if let Some(r) = racer.take() {
            if r.target.ip == phone_ip && r.target.generation == generation {
                match r.rx.recv_timeout(RACER_BUDGET) {
                    Ok(RacerOutcome::Ready { session: s, keyframe: k, .. }) => {
                        adopted = Some((s, k));
                    }
                    Ok(RacerOutcome::Failed { reason, .. }) => {
                        eprintln!("[StreamWorker] racer for {} failed: {}", phone_ip, reason);
                    }
                    Err(_) => {
                        eprintln!("[StreamWorker] racer for {} produced nothing in budget", phone_ip);
                    }
                }
            }
            // Else: superseded race dropped; its thread exits on send failure.
        }

        let mut cutover_nalu: Option<Vec<u8>> = None;
        let mut waiting_for_keyframe = true;
        let mut session;
        if let Some((s, k)) = adopted {
            let gap_ms = last_published.elapsed().as_millis() as u64;
            println!("[StreamWorker] adopting racer-locked session at {}:{} (gap {}ms)...", phone_ip, RTSP_PORT, gap_ms);
            session = s;
            cutover_nalu = Some(k);
            waiting_for_keyframe = false;
            if let Ok(mut st) = state.lock() {
                st.last_cutover_gap_ms = gap_ms;
            }
            set_stream_stage(&state, StreamStage::WaitingKeyframe);
        } else {
            set_stream_stage(&state, if ever_live { StreamStage::Reconnecting } else { StreamStage::Connecting });
            println!("[StreamWorker] Connecting to video stream at {}...", phone_ip);
            session = match ActiveSession::connect(&phone_ip) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("[StreamWorker] Connection failed: {}", e);
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
            };
            set_stream_stage(&state, StreamStage::WaitingKeyframe);
        }

        println!("[StreamWorker] Stream active. Initializing decoder for codec: {:?}...", session.codec());

        if vcam.is_none() {
            let (sw, sh) = session.initial_dims();
            let (init_w, init_h) = rotated_dims(sw, sh, session.rotation_deg());
            let vcam_pref = state.lock().unwrap().vcam_backend.clone();
            let created = VirtualCamera::new_with_backend(init_w, init_h, 30.0, vcam_pref.as_deref());
            let active = created.is_active();
            if let Ok(mut s) = state.lock() {
                s.virtual_cam_active = active;
            }
            vcam = Some(created);
        }

        let mut decoder = ActiveDecoder::create(session.codec(), session.sps_pps());

        let mut serving_ip = phone_ip.clone();
        let mut live_announced = false;
        let mut rgba_buf = Vec::new();
        let mut last_frame_received = Instant::now();
        let mut reported = (RtpStats::default(), DecoderHealth::default());
        let mut last_health_report = Instant::now();
        let mut last_perf_report = Instant::now();
        let mut perf_frames = 0u32;
        let mut perf_dec_ms = 0.0f32;
        let mut perf_gpu_ms = 0.0f32;
        let mut perf_blur_ms = 0.0f32;
        let mut perf_drop_stale = 0u64;
        let mut perf_drop_init = 0u64;
        let mut live_frames_this_session = 0u64;

        while running.load(Ordering::SeqCst) {
            let (connected_now, want_ip, want_gen, blur_mode_str, blur_strength, idle_timeout_secs) = {
                let s = state.lock().unwrap();
                (
                    s.connected,
                    s.phone_ip.clone(),
                    s.switch_generation,
                    s.blur_mode.clone(),
                    s.blur_strength,
                    s.idle_timeout_secs,
                )
            };
            if let Some(ref vc) = vcam {
                if idle_timeout_secs > 0
                    && vc.supports_consumer_idle()
                    && vc.consumer_idle_duration() >= Duration::from_secs(idle_timeout_secs)
                {
                    println!(
                        "[StreamWorker] No app used AWC Camera for {}s — disconnecting stream so phone releases camera.",
                        idle_timeout_secs
                    );
                    racer = None;
                    set_stream_stage(&state, StreamStage::Idle);
                    break;
                }
            }
            let blur_mode = BlurMode::parse(&blur_mode_str).unwrap_or(BlurMode::Off);
            if blur_mode != last_blur_mode {
                if blur_mode != BlurMode::Off {
                    decoder.reset_blur_failure();
                }
                last_blur_mode = blur_mode;
            }
            if !connected_now {
                racer = None;
                set_stream_stage(&state, StreamStage::Idle);
                println!("[StreamWorker] Disconnected. Closing RTSP session.");
                break;
            }
            if want_ip != serving_ip {
                // Transport switch requested: race the new endpoint for its live
                // edge while the current session keeps publishing. No teardown,
                // no gap, no vcam rebuild.
                let stale_racer = match racer.as_ref() {
                    Some(r) => r.target.ip != want_ip || r.target.generation != want_gen,
                    None => true,
                };
                let cooled = racer_cooldown_until
                    .map(|t| Instant::now() < t)
                    .unwrap_or(false);
                if stale_racer && !cooled {
                    println!("[StreamWorker] switch requested ({} -> {}, gen {}): racing for keyframe, current session keeps publishing...",
                        serving_ip, want_ip, want_gen);
                    racer = Some(spawn_racer(&want_ip, want_gen));
                }
                // Poll without blocking the serving session.
                let mut outcome: Option<RacerOutcome> = None;
                if let Some(r) = racer.as_ref() {
                    match r.rx.try_recv() {
                        Ok(o) => outcome = Some(o),
                        Err(TryRecvError::Empty) => {}
                        Err(TryRecvError::Disconnected) => {
                            outcome = Some(RacerOutcome::Failed {
                                reason: "racer thread died".to_string(),
                                generation: r.target.generation,
                                ip: r.target.ip.clone(),
                            });
                        }
                    }
                }
                if let Some(o) = outcome {
                    racer = None;
                    match o {
                        RacerOutcome::Ready { session: new_session, keyframe, generation: g, ip: new_ip } => {
                            if g == want_gen && new_ip == want_ip {
                                let gap_ms = last_published.elapsed().as_millis() as u64;
                                session = new_session;
                                decoder = ActiveDecoder::create(session.codec(), session.sps_pps());
                                cutover_nalu = Some(keyframe);
                                waiting_for_keyframe = false;
                                serving_ip = new_ip.clone();
                                // Fresh counters on both sides; otherwise the old
                                // baseline would trip damage reports spuriously.
                                reported = (RtpStats::default(), DecoderHealth::default());
                                last_health_report = Instant::now();
                                if let Ok(mut s) = state.lock() {
                                    s.last_cutover_gap_ms = gap_ms;
                                }
                                let vc = vcam.as_ref().unwrap();
                                println!("[StreamWorker] cutover to {} complete: gap {}ms, codec {:?}, vcam stays {}x{}",
                                    new_ip, gap_ms, session.codec(), vc.width, vc.height);
                            }
                            // Else superseded mid-race: drop.
                        }
                        RacerOutcome::Failed { reason, generation: g, ip } => {
                            if g == want_gen && ip == want_ip {
                                eprintln!("[StreamWorker] racer for {} failed ({}); serving session unaffected, retry in {:?}...",
                                    want_ip, reason, RACER_RETRY_COOLDOWN);
                                racer_cooldown_until = Some(Instant::now() + RACER_RETRY_COOLDOWN);
                            } else {
                                println!("[StreamWorker] stale racer failure ({} gen {}) ignored; current request is {} gen {}",
                                    ip, g, want_ip, want_gen);
                            }
                        }
                    }
                }
            }

            // Report depacketizer and decoder damage as it happens. Previously the
            // HEVC path swallowed every failure, so a dead stream looked identical
            // to a healthy one; these counters make the difference visible.
            {
                let (rtp, dec) = (session.stats(), decoder.health());
                let changed = rtp != reported.0 || dec != reported.1;
                let stale = last_health_report.elapsed() >= Duration::from_secs(10);
                if changed || stale {
                    if rtp.seq_gaps > reported.0.seq_gaps
                        || rtp.dropped_partial_nalus > reported.0.dropped_partial_nalus
                        || rtp.malformed_packets > reported.0.malformed_packets
                        || rtp.overflow_drops > reported.0.overflow_drops
                        || dec.h265_decode_errors > reported.1.h265_decode_errors
                        || dec.h265_panics > reported.1.h265_panics
                        || dec.decoder_resets > reported.1.decoder_resets
                    {
                        println!(
                            "[StreamWorker] health: rtp gaps={} dropped_partial={} padded={} malformed={} overflow={} | hevc errors={} panics={} resets={}",
                            rtp.seq_gaps,
                            rtp.dropped_partial_nalus,
                            rtp.padded_packets,
                            rtp.malformed_packets,
                            rtp.overflow_drops,
                            dec.h265_decode_errors,
                            dec.h265_panics,
                            dec.decoder_resets,
                        );
                    }
                    reported = (rtp, dec);
                    last_health_report = Instant::now();
                }
            }

            // A cutover keyframe injected by the racer flows through the exact same
            // decode/publish path as a wire-read NALU: no second keyframe wait, no
            // special cases downstream.
            let chunk_read: Result<Option<IncomingChunk>, String> = if cutover_nalu.is_some() {
                Ok(cutover_nalu.take().map(IncomingChunk::Nalu))
            } else {
                session.read_next_chunk()
            };
            match chunk_read {
                Ok(Some(IncomingChunk::Config(sets))) => {
                    last_frame_received = Instant::now();
                    decoder.set_parameter_sets(&sets);
                }
                Ok(Some(IncomingChunk::Nalu(nalu))) => {
                    last_frame_received = Instant::now();
                    let vc = vcam.as_mut().unwrap();
                    let is_raw = matches!(session, ActiveSession::Raw(_));
                    let is_backlog = session.has_backlog();
                    let catchup_skip = is_raw && session.pending_bytes() > live_edge_bytes(vc.width, vc.height);
                    let is_key = session.is_key_or_param(&nalu);

                    // Drop initial stale backlog packets until first clean keyframe at live edge
                    if waiting_for_keyframe {
                        if is_key {
                            waiting_for_keyframe = false;
                            println!("[StreamWorker] Live edge keyframe locked. Real-time playback started.");
                        } else {
                            continue;
                        }
                    }

                    // If legacy RTSP TCP buffer accumulated heavy backlog (>64KB), snap to next keyframe
                    if !is_raw && is_backlog && session.reader_buffer_len() > 64 * 1024 {
                        waiting_for_keyframe = true;
                        continue;
                    }

                    let rot_deg = session.rotation_deg();
                    let (dec_target_w, dec_target_h) = rotated_dims(vc.width, vc.height, rot_deg);
                    let skip_output = is_backlog || catchup_skip;
                    if catchup_skip {
                        if waiting_for_keyframe || live_frames_this_session < 5 {
                            perf_drop_init += 1;
                        } else {
                            perf_drop_stale += 1;
                        }
                    }

                    match decoder.decode_frame(
                        &nalu,
                        session.last_pts_us(),
                        rot_deg,
                        vc.width,
                        vc.height,
                        blur_mode,
                        blur_strength,
                        &mut nv12_buf,
                        &mut rgba_buf,
                        skip_output,
                    ) {
                        Ok(Some(decoded)) => {
                            let res = decoded.result;
                            perf_dec_ms += decoded.dec_ms;
                            perf_gpu_ms += decoded.gpu_ms;
                            perf_blur_ms += decoded.blur_ms;
                            perf_frames += 1;
                            let (out_w, out_h) = rotated_dims(res.src_w, res.src_h, rot_deg);
                            // The virtual camera publishes at the stream's native (rotated)
                            // resolution. When the source or rotation changes, rebuild it so
                            // consumers receive upright full-resolution frames.
                            if out_w != vc.width || out_h != vc.height {
                                vc.recreate(out_w, out_h, 30.0);
                                if let Ok(mut s) = state.lock() {
                                    s.virtual_cam_active = vc.is_active();
                                }
                                // Skip this transitional frame; buffers self-correct on next decode.
                                continue;
                            }
                            let (nv12_out, preview_already_rotated): (&[u8], bool) = if decoded.already_processed || rot_deg == 0 {
                                (&nv12_buf, decoded.already_processed)
                            } else {
                                rotate_nv12(
                                    &nv12_buf,
                                    dec_target_w as usize,
                                    dec_target_h as usize,
                                    rot_deg,
                                    &mut nv12_rot_buf,
                                );
                                (&nv12_rot_buf, false)
                            };
                            // Desktop preview always flows, even when the virtual camera
                            // is unavailable (driver missing or held by another app).
                            if !skip_output && res.prev_w > 0 && res.prev_h > 0 {
                                let preview = if preview_already_rotated || rot_deg == 0 {
                                    PreviewFrame {
                                        width: res.prev_w as usize,
                                        height: res.prev_h as usize,
                                        rgba: rgba_buf.clone(),
                                    }
                                } else {
                                    rotate_rgba(
                                        &rgba_buf,
                                        res.prev_w as usize,
                                        res.prev_h as usize,
                                        rot_deg,
                                        &mut rgba_rot_buf,
                                    );
                                    let (pw, ph) = rotated_dims(res.prev_w, res.prev_h, rot_deg);
                                    PreviewFrame {
                                        width: pw as usize,
                                        height: ph as usize,
                                        rgba: rgba_rot_buf.clone(),
                                    }
                                };
                                send_preview_best_effort(&preview_tx, preview);
                            }
                            // Publish to the virtual camera, and only count the
                            // frame as sent when that actually succeeded.
                            match vc.send_nv12(nv12_out) {
                                Ok(()) => {
                                    let total_f = frames_counter.fetch_add(1, Ordering::Relaxed) + 1;
                                    frame_count_period += 1;
                                    live_frames_this_session += 1;
                                    last_published = Instant::now();
                                    if !live_announced {
                                        live_announced = true;
                                        ever_live = true;
                                        set_stream_stage(&state, StreamStage::Live);
                                    }

                                    // One-shot full-res snapshot after 30 live frames (temporal matte settled).
                                    if live_frames_this_session == 30 {
                                        let save_path = state.lock().ok().and_then(|mut s| s.save_frame_path.take());
                                        if let Some(p) = save_path {
                                            match save_nv12_bt709_ppm(&p, nv12_out, out_w, out_h) {
                                                Ok(()) => println!("[CLI] saved processed frame ({out_w}x{out_h}) to {p}"),
                                                Err(e) => eprintln!("[CLI] save-frame failed: {e}"),
                                            }
                                        }
                                    }

                                    if last_fps_time.elapsed() >= Duration::from_secs(1) {
                                        let elapsed = last_fps_time.elapsed().as_secs_f32();
                                        let fps = frame_count_period as f32 / elapsed;
                                        last_fps_time = Instant::now();
                                        frame_count_period = 0;
                                        if let Ok(mut s) = state.lock() {
                                            s.fps = fps;
                                            s.frames_sent = total_f;
                                            s.source_w = out_w;
                                            s.source_h = out_h;
                                        }
                                    }
                                    if last_perf_report.elapsed() >= Duration::from_secs(5) {
                                        let n = perf_frames.max(1) as f32;
                                        let dt = last_perf_report.elapsed().as_secs_f32().max(0.001);
                                        println!(
                                            "[Perf] backend={} interop={} vcam={} fps={:.1} dec_ms={:.2} gpu_ms={:.2} blur_ms={:.2} drop_stale={} init_skip={} src={}x{} color={}",
                                            decoder.backend_label(),
                                            decoder.interop_label(),
                                            vc.backend_name(),
                                            perf_frames as f32 / dt,
                                            perf_dec_ms / n,
                                            perf_gpu_ms / n,
                                            perf_blur_ms / n,
                                            perf_drop_stale,
                                            perf_drop_init,
                                            out_w,
                                            out_h,
                                            decoder.color_label(),
                                        );
                                        last_perf_report = Instant::now();
                                        perf_frames = 0;
                                        perf_dec_ms = 0.0;
                                        perf_gpu_ms = 0.0;
                                        perf_blur_ms = 0.0;
                                    }
                                }
                                Err(e) => {
                                    // Rate-limit: a missing driver fails on every frame.
                                    if vcam_errors == 0 {
                                        eprintln!(
                                            "[StreamWorker] Virtual camera publish failed ({}); frames will not be counted.",
                                            e
                                        );
                                    }
                                    vcam_errors += 1;
                                    if let Ok(mut s) = state.lock() {
                                        s.virtual_cam_active = false;
                                    }
                                    continue;
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            eprintln!("[StreamWorker] NAL decode notice: {}", e);
                        }
                    }
                }
                Ok(None) => {
                    // Watchdog: If no frames arrive for over 800ms, camera restarted or stream dropped
                    if last_frame_received.elapsed() > Duration::from_millis(800) {
                        println!("[StreamWorker] Stream stall detected (>800ms without packets). Reconnecting...");
                        break;
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                Err(e) => {
                    println!("[StreamWorker] RTSP socket disconnected: {}. Reconnecting...", e);
                    break;
                }
            }
        }
    }

    // Leave the last real frame on the virtual camera so consumers do not show a
    // stale or empty buffer after the stream stops. Sending a zero-length frame
    // was always a driver error and is no longer used as an implicit flush.
    let final_frame = if !nv12_rot_buf.is_empty() { &nv12_rot_buf } else { &nv12_buf };
    if !final_frame.is_empty() {
        if let Some(ref mut vc) = vcam {
            if let Err(e) = vc.send_nv12(final_frame) {
                eprintln!("[StreamWorker] Final virtual camera frame failed: {}", e);
            }
        }
    }
    if vcam_errors > 0 {
        eprintln!(
            "[StreamWorker] {} virtual camera publish failures during this session.",
            vcam_errors
        );
    }
    println!("[StreamWorker] Stream worker stopped.");
}

pub mod mf;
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
use crate::stream::mf::MfRtspDecoder;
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

/// Decoder with Media Foundation hardware fast-path and software fallback.
///
/// The software decoder is boxed: it is several kilobytes, and inlining it here
/// made every `ActiveDecoder` that much larger for no benefit. One allocation per
/// session is irrelevant next to a decoder that runs all session.
enum ActiveDecoder {
    Hw(Box<MfRtspDecoder>),
    Sw(Box<InProcessRtspDecoder>),
}

impl ActiveDecoder {
    fn create(codec: crate::stream::rtsp_client::RtspCodec, sps_pps: &[Vec<u8>]) -> Self {
        // MF hardware decode is EXPERIMENTAL (MFT stays silent on the live NALU
        // feed path; see tests/test_mf_debug.rs). Default to proven software
        // decode; opt into the HW experiment with MF_ENABLE_HW=1.
        if std::env::var("MF_ENABLE_HW").is_ok() {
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

    /// Decoder failure counters, for logging and health display. The MF decoder
    /// has no comparable counters, so it reports none.
    fn set_parameter_sets(&mut self, sps_pps: &[Vec<u8>]) {
        match self {
            Self::Hw(mf) => mf.prime(sps_pps),
            Self::Sw(sw) => sw.set_parameter_sets(sps_pps),
        }
    }

    fn health(&self) -> DecoderHealth {
        match self {
            Self::Hw(_) => DecoderHealth::default(),
            Self::Sw(sw) => sw.health(),
        }
    }

    fn decode_into_target(
        &mut self,
        nalu: &[u8],
        target_w: u32,
        target_h: u32,
        out_nv12: &mut Vec<u8>,
        out_rgba: &mut Vec<u8>,
        skip_preview: bool,
    ) -> Result<Option<DecodeResult>, String> {
        match self {
            Self::Hw(mf) => mf.decode_into_target(nalu, target_w, target_h, out_nv12, out_rgba, skip_preview),
            Self::Sw(sw) => sw.decode_into_target(nalu, target_w, target_h, out_nv12, out_rgba, skip_preview),
        }
    }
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
    let mut vcam = VirtualCamera::new(CAM_WIDTH, CAM_HEIGHT, 30.0);
    let vcam_init = vcam.is_active();
    if let Ok(mut s) = state.lock() {
        s.virtual_cam_active = vcam_init;
    }

    let mut frame_count_period = 0u32;
    let mut last_fps_time = Instant::now();
    // Hoisted out of the reconnect loop so allocations are reused across sessions
    // and the final frame remains available after the loop exits.
    let mut nv12_buf = Vec::new();
    let mut nv12_rot_buf = Vec::new();
    let mut rgba_rot_buf = Vec::new();
    let mut vcam_errors: u64 = 0;
    // Race state lives across sessions: a racer started while session A served
    // is still adoptable after A breaks, instead of being discarded for a dial.
    let mut racer: Option<Racer> = None;
    let mut racer_cooldown_until: Option<Instant> = None;
    // Last successful vcam publish, across sessions: cutover gaps are measured
    // against it, so a gap that spans a dead session reads honestly.
    let mut last_published = Instant::now();
    let mut ever_live = false;

    while running.load(Ordering::SeqCst) {
        let (phone_ip, is_connected, generation) = {
            let s = state.lock().unwrap();
            (s.phone_ip.clone(), s.connected, s.switch_generation)
        };

        if !is_connected {
            racer = None;
            set_stream_stage(&state, StreamStage::Idle);
            thread::sleep(Duration::from_millis(100));
            continue;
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

        let mut decoder = ActiveDecoder::create(session.codec(), session.sps_pps());

        let mut serving_ip = phone_ip.clone();
        let mut live_announced = false;
        let mut rgba_buf = Vec::new();
        let mut last_frame_received = Instant::now();
        let mut reported = (RtpStats::default(), DecoderHealth::default());
        let mut last_health_report = Instant::now();

        while running.load(Ordering::SeqCst) {
            let (connected_now, want_ip, want_gen) = {
                let s = state.lock().unwrap();
                (s.connected, s.phone_ip.clone(), s.switch_generation)
            };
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
                                println!("[StreamWorker] cutover to {} complete: gap {}ms, codec {:?}, vcam stays {}x{}",
                                    new_ip, gap_ms, session.codec(), vcam.width, vcam.height);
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
                    let is_backlog = session.has_backlog();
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

                    // If TCP buffer accumulated heavy backlog (>64KB), drop non-keyframes to snap back to live edge
                    if is_backlog && session.reader_buffer_len() > 64 * 1024 {
                        waiting_for_keyframe = true;
                        continue;
                    }

                    let rot_deg = session.rotation_deg();
                    let (dec_target_w, dec_target_h) = rotated_dims(vcam.width, vcam.height, rot_deg);

                    // Decode directly to pre-rotation VirtualCamera dimensions without allocating full 4K intermediate NV12
                    match decoder.decode_into_target(
                        &nalu,
                        dec_target_w,
                        dec_target_h,
                        &mut nv12_buf,
                        &mut rgba_buf,
                        is_backlog,
                    ) {
                        Ok(Some(res)) => {
                            let (out_w, out_h) = rotated_dims(res.src_w, res.src_h, rot_deg);
                            // The virtual camera publishes at the stream's native (rotated)
                            // resolution. When the source or rotation changes, rebuild it so
                            // consumers receive upright full-resolution frames.
                            if out_w != vcam.width || out_h != vcam.height {
                                vcam.recreate(out_w, out_h, 30.0);
                                if let Ok(mut s) = state.lock() {
                                    s.virtual_cam_active = vcam.is_active();
                                }
                                // Skip this transitional frame; buffers self-correct on next decode.
                                continue;
                            }
                            // Apply zero-phone-cost metadata rotation (moved to HLSL GPU shader in Phase 2).
                            let nv12_out: &[u8] = if rot_deg == 0 {
                                &nv12_buf
                            } else {
                                rotate_nv12(
                                    &nv12_buf,
                                    dec_target_w as usize,
                                    dec_target_h as usize,
                                    rot_deg,
                                    &mut nv12_rot_buf,
                                );
                                &nv12_rot_buf
                            };
                            // Desktop preview always flows, even when the virtual camera
                            // is unavailable (driver missing or held by another app).
                            if !is_backlog && res.prev_w > 0 && res.prev_h > 0 {
                                let preview = if rot_deg == 0 {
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
                            match vcam.send_nv12(nv12_out) {
                                Ok(()) => {
                                    let total_f = frames_counter.fetch_add(1, Ordering::Relaxed) + 1;
                                    frame_count_period += 1;
                                    last_published = Instant::now();
                                    if !live_announced {
                                        live_announced = true;
                                        ever_live = true;
                                        set_stream_stage(&state, StreamStage::Live);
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
    if !nv12_buf.is_empty() {
        if let Err(e) = vcam.send_nv12(&nv12_buf) {
            eprintln!("[StreamWorker] Final virtual camera frame failed: {}", e);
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

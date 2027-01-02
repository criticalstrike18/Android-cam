//! Dedicated Windows 11 Media Foundation virtual camera (`AWC Camera`) via
//! `MFCreateVirtualCamera` + our registered `awc_mf_vcam.dll` (`IMFMediaSource2`)
//! loaded by Windows Camera Frame Server (`LOCAL SERVICE`, Session 0).
//!
//! Frames flow over an outbound Named Pipe (`\\.\pipe\AWC_MF_VCam_v1`) with an
//! explicit SDDL granting `LOCAL SERVICE` read access — zero admin privileges
//! needed at runtime, zero `SeCreateGlobalPrivilege` needed, and zero collision
//! with `OBS Virtual Camera`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const AWC_VCAM_CLSID_STR: &str = "{7A8E2B41-9D3C-4E5F-B2A1-6C4D8E0F1A23}";
pub const AWC_VCAM_FRIENDLY_NAME: &str = "AWC Camera";
pub const AWC_VCAM_PIPE_NAME: &str = r"\\.\pipe\AWC_MF_VCam_v1";
pub const AWC_VCAM_CTRL_PIPE_NAME: &str = r"\\.\pipe\AWC_MF_VCam_Ctrl_v1";
pub const AWC_FRAME_MAGIC: &[u8; 4] = b"AWCF";
pub const AWC_FRAME_VERSION: u32 = 1;
pub const AWC_FRAME_HEADER_BYTES: usize = 24;

/// Packed 24-byte little-endian IPC header matching `vcam/awc_mf_vcam.h`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AwcFrameHeader {
    pub width: u32,
    pub height: u32,
    pub pts_100ns: u64,
}

impl AwcFrameHeader {
    pub fn to_bytes(self) -> [u8; AWC_FRAME_HEADER_BYTES] {
        let mut b = [0u8; AWC_FRAME_HEADER_BYTES];
        b[0..4].copy_from_slice(AWC_FRAME_MAGIC);
        b[4..8].copy_from_slice(&AWC_FRAME_VERSION.to_le_bytes());
        b[8..12].copy_from_slice(&self.width.to_le_bytes());
        b[12..16].copy_from_slice(&self.height.to_le_bytes());
        b[16..24].copy_from_slice(&self.pts_100ns.to_le_bytes());
        b
    }

    pub fn from_bytes(b: &[u8; AWC_FRAME_HEADER_BYTES]) -> Result<Self, String> {
        if &b[0..4] != AWC_FRAME_MAGIC {
            return Err("Invalid AWCF magic".into());
        }
        let ver = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
        if ver != AWC_FRAME_VERSION {
            return Err(format!("Unsupported AWCF version: {ver}"));
        }
        let width = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
        let height = u32::from_le_bytes([b[12], b[13], b[14], b[15]]);
        let pts_100ns = u64::from_le_bytes([
            b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23],
        ]);
        Ok(Self {
            width,
            height,
            pts_100ns,
        })
    }
}

/// Non-blocking single-slot latest-frame mailbox: publishing always overwrites
/// any unconsumed frame so the stream thread never blocks and latency never builds.
#[derive(Default)]
pub struct LatestFrameSlot<T> {
    inner: Mutex<Option<T>>,
    cv: Condvar,
    pub overwritten: AtomicU64,
}

impl<T> LatestFrameSlot<T> {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(None),
            cv: Condvar::new(),
            overwritten: AtomicU64::new(0),
        }
    }

    pub fn publish(&self, item: T) {
        let mut guard = self.inner.lock().unwrap();
        if guard.replace(item).is_some() {
            self.overwritten.fetch_add(1, Ordering::Relaxed);
        }
        self.cv.notify_one();
    }

    pub fn take_wait(&self, running: &AtomicBool) -> Option<T> {
        let mut guard = self.inner.lock().unwrap();
        while guard.is_none() && running.load(Ordering::Relaxed) {
            let (g, _) = self
                .cv
                .wait_timeout(guard, std::time::Duration::from_millis(100))
                .unwrap();
            guard = g;
        }
        guard.take()
    }

    pub fn wake_all(&self) {
        self.cv.notify_all();
    }
}

/// Tracks whether any Windows Camera Frame Server client (Meet, Teams, Zoom,
/// Instagram, Camera app) currently has `AWC Camera` started.
pub struct ConsumerActivity {
    active: AtomicBool,
    last_inactive_at: Mutex<Instant>,
    wake_cv: Condvar,
}

impl Default for ConsumerActivity {
    fn default() -> Self {
        Self::new()
    }
}

impl ConsumerActivity {
    pub fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            last_inactive_at: Mutex::new(Instant::now()),
            wake_cv: Condvar::new(),
        }
    }

    pub fn set_active(&self, is_active: bool) {
        self.active.store(is_active, Ordering::SeqCst);
        let mut t = self.last_inactive_at.lock().unwrap();
        if !is_active {
            *t = Instant::now();
        }
        self.wake_cv.notify_all();
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    pub fn idle_duration(&self) -> Duration {
        if self.is_active() {
            Duration::ZERO
        } else {
            self.last_inactive_at.lock().unwrap().elapsed()
        }
    }

    pub fn wait_for_active(&self, max_wait: Duration, running: &AtomicBool) -> bool {
        let guard = self.last_inactive_at.lock().unwrap();
        if self.is_active() {
            return true;
        }
        if !running.load(Ordering::SeqCst) {
            return false;
        }
        let _ = self.wake_cv.wait_timeout(guard, max_wait).unwrap();
        self.is_active()
    }

    pub fn wake_all(&self) {
        self.wake_cv.notify_all();
    }
}

struct PendingFrame {
    header: AwcFrameHeader,
    nv12: Vec<u8>,
}

fn now_100ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_nanos() / 100) as u64)
        .unwrap_or(0)
}

#[cfg(windows)]
pub fn is_mf_vcam_registered() -> bool {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{RegCloseKey, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ};

    let subkey = HSTRING::from(format!(r"SOFTWARE\Classes\CLSID\{AWC_VCAM_CLSID_STR}\InprocServer32"));
    let mut hkey = HKEY::default();
    unsafe {
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, &subkey, Some(0), KEY_READ, &mut hkey).is_ok() {
            let _ = RegCloseKey(hkey);
            true
        } else {
            false
        }
    }
}

#[cfg(not(windows))]
pub fn is_mf_vcam_registered() -> bool {
    false
}

#[cfg(windows)]
pub struct MfVirtualCamera {
    vcam: Option<windows::Win32::Media::MediaFoundation::IMFVirtualCamera>,
    slot: Arc<LatestFrameSlot<PendingFrame>>,
    recycle_buf: Arc<Mutex<Vec<Vec<u8>>>>,
    consumer: Arc<ConsumerActivity>,
    running: Arc<AtomicBool>,
    writer: Option<JoinHandle<()>>,
    ctrl_reader: Option<JoinHandle<()>>,
    pub frames_written: Arc<AtomicU64>,
}

#[cfg(windows)]
unsafe impl Send for MfVirtualCamera {}

#[cfg(windows)]
impl MfVirtualCamera {
    pub fn start() -> Result<Self, String> {
        use windows::core::w;
        use windows::Win32::Media::MediaFoundation::{
            MFCreateVirtualCamera, MFStartup, MFVirtualCameraAccess_CurrentUser,
            MFVirtualCameraLifetime_Session, MFVirtualCameraType_SoftwareCameraSource,
            MFSTARTUP_FULL, MF_VERSION,
        };
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

        if !is_mf_vcam_registered() {
            return Err(format!(
                "awc_mf_vcam.dll ({AWC_VCAM_CLSID_STR}) is not registered in HKLM"
            ));
        }

        let slot = Arc::new(LatestFrameSlot::new());
        let recycle_buf = Arc::new(Mutex::new(Vec::with_capacity(2)));
        let consumer = Arc::new(ConsumerActivity::new());
        let running = Arc::new(AtomicBool::new(true));
        let frames_written = Arc::new(AtomicU64::new(0));

        let writer = {
            let slot_c = slot.clone();
            let rec_c = recycle_buf.clone();
            let run_c = running.clone();
            let fw_c = frames_written.clone();
            thread::Builder::new()
                .name("awc-mf-vcam-pipe".into())
                .spawn(move || pipe_writer_loop(slot_c, rec_c, run_c, fw_c))
                .map_err(|e| format!("spawn pipe writer: {e}"))?
        };
        let ctrl_reader = {
            let cons_c = consumer.clone();
            let run_c = running.clone();
            thread::Builder::new()
                .name("awc-mf-vcam-ctrl".into())
                .spawn(move || ctrl_pipe_reader_loop(cons_c, run_c))
                .map_err(|e| format!("spawn ctrl pipe reader: {e}"))?
        };

        let init_res: Result<windows::Win32::Media::MediaFoundation::IMFVirtualCamera, String> = (|| unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
            let cam = MFCreateVirtualCamera(
                MFVirtualCameraType_SoftwareCameraSource,
                MFVirtualCameraLifetime_Session,
                MFVirtualCameraAccess_CurrentUser,
                w!("AWC Camera"),
                w!("{7A8E2B41-9D3C-4E5F-B2A1-6C4D8E0F1A23}"),
                None,
            )
            .map_err(|e| format!("MFCreateVirtualCamera failed: {e:?}"))?;
            cam.Start(None)
                .map_err(|e| format!("IMFVirtualCamera::Start failed: {e:?}"))?;
            Ok(cam)
        })();
        let vcam = match init_res {
            Ok(cam) => cam,
            Err(e) => {
                running.store(false, Ordering::SeqCst);
                slot.wake_all();
                consumer.wake_all();
                wake_named_pipes();
                let _ = writer.join();
                let _ = ctrl_reader.join();
                return Err(e);
            }
        };

        println!(
            "[VirtualCam] Dedicated Media Foundation camera active: '{AWC_VCAM_FRIENDLY_NAME}' (universal UWP/Win32)"
        );
        Ok(Self {
            vcam: Some(vcam),
            slot,
            recycle_buf,
            consumer,
            running,
            writer: Some(writer),
            ctrl_reader: Some(ctrl_reader),
            frames_written,
        })
    }

    pub fn is_consumer_active(&self) -> bool {
        self.consumer.is_active()
    }

    pub fn consumer_idle_duration(&self) -> Duration {
        self.consumer.idle_duration()
    }

    pub fn wait_for_consumer_wake(&self, max_wait: Duration, running: &AtomicBool) -> bool {
        self.consumer.wait_for_active(max_wait, running)
    }

    /// Non-blocking latest-frame publish with recycled NV12 buffers (zero per-frame
    /// 12.4 MB heap churn at 4K30).
    pub fn send_nv12(&self, width: u32, height: u32, nv12: &[u8]) -> Result<(), String> {
        let expected = (width as usize) * (height as usize) * 3 / 2;
        if nv12.len() < expected {
            return Err("NV12 buffer smaller than width*height*3/2".into());
        }
        let mut buf = self
            .recycle_buf
            .lock()
            .unwrap()
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(expected));
        if buf.len() != expected {
            buf.resize(expected, 0);
        }
        buf.copy_from_slice(&nv12[..expected]);
        self.slot.publish(PendingFrame {
            header: AwcFrameHeader {
                width,
                height,
                pts_100ns: now_100ns(),
            },
            nv12: buf,
        });
        Ok(())
    }

    pub fn overwritten_frames(&self) -> u64 {
        self.slot.overwritten.load(Ordering::Relaxed)
    }
}

#[cfg(windows)]
fn wake_named_pipes() {
    // Wake ConnectNamedPipe on both frame & control pipes so worker threads exit promptly.
    unsafe {
        use windows::core::w;
        use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE};
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        };
        if let Ok(h) = CreateFileW(
            w!(r"\\.\pipe\AWC_MF_VCam_v1"),
            GENERIC_READ.0,
            FILE_SHARE_READ,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        ) {
            let _ = CloseHandle(h);
        }
        if let Ok(h) = CreateFileW(
            w!(r"\\.\pipe\AWC_MF_VCam_Ctrl_v1"),
            GENERIC_WRITE.0,
            FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        ) {
            let _ = CloseHandle(h);
        }
    }
}

#[cfg(windows)]
impl Drop for MfVirtualCamera {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        self.slot.wake_all();
        self.consumer.wake_all();
        if let Some(cam) = self.vcam.take() {
            unsafe {
                let _ = cam.Stop();
                let _ = cam.Shutdown();
            }
        }
        wake_named_pipes();
        if let Some(h) = self.writer.take() {
            let _ = h.join();
        }
        if let Some(h) = self.ctrl_reader.take() {
            let _ = h.join();
        }
    }
}

#[cfg(windows)]
fn ctrl_pipe_reader_loop(consumer: Arc<ConsumerActivity>, running: Arc<AtomicBool>) {
    use windows::core::w;
    use windows::Win32::Foundation::{CloseHandle, LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::Storage::FileSystem::{ReadFile, PIPE_ACCESS_INBOUND};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    unsafe {
        // Grant LOCAL SERVICE (FrameServer Session 0) write access for 1-byte Start/Stop signals.
        let sddl = w!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;LS)(A;;GA;;;OW)");
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let sd_ok = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl,
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .is_ok();
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: if sd_ok { sd.0 } else { std::ptr::null_mut() },
            bInheritHandle: false.into(),
        };

        let pipe = CreateNamedPipeW(
            w!(r"\\.\pipe\AWC_MF_VCam_Ctrl_v1"),
            PIPE_ACCESS_INBOUND,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            4,
            4096,
            4096,
            0,
            if sd_ok { Some(&sa) } else { None },
        );
        if pipe.is_invalid() {
            eprintln!(
                "[VirtualCam] Ctrl pipe creation failed: {:?}",
                windows::Win32::Foundation::GetLastError()
            );
            if sd_ok {
                let _ = LocalFree(Some(HLOCAL(sd.0)));
            }
            return;
        }
        if sd_ok {
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }

        while running.load(Ordering::Relaxed) {
            let connected = ConnectNamedPipe(pipe, None).is_ok()
                || windows::Win32::Foundation::GetLastError()
                    == windows::Win32::Foundation::ERROR_PIPE_CONNECTED;
            if !connected {
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            let mut b = [0u8; 1];
            let mut read = 0u32;
            if running.load(Ordering::Relaxed)
                && ReadFile(pipe, Some(&mut b), Some(&mut read), None).is_ok()
                && read == 1
            {
                let active = b[0] != 0;
                consumer.set_active(active);
            }
            let _ = DisconnectNamedPipe(pipe);
        }

        let _ = CloseHandle(pipe);
    }
}

#[cfg(windows)]
fn pipe_writer_loop(
    slot: Arc<LatestFrameSlot<PendingFrame>>,
    recycle_buf: Arc<Mutex<Vec<Vec<u8>>>>,
    running: Arc<AtomicBool>,
    frames_written: Arc<AtomicU64>,
) {
    use windows::core::w;
    use windows::Win32::Foundation::{CloseHandle, LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::Storage::FileSystem::{WriteFile, PIPE_ACCESS_OUTBOUND};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    unsafe {
        // Grant SYSTEM, Administrators, LOCAL SERVICE (FrameServer Session 0), and Owner access.
        let sddl = w!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;LS)(A;;GA;;;OW)");
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let sd_ok = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl,
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .is_ok();
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: if sd_ok { sd.0 } else { std::ptr::null_mut() },
            bInheritHandle: false.into(),
        };

        let pipe = CreateNamedPipeW(
            w!(r"\\.\pipe\AWC_MF_VCam_v1"),
            PIPE_ACCESS_OUTBOUND,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            1,
            16 * 1024 * 1024, // 16 MB fits a full 4K NV12 frame cleanly
            4096,
            0,
            if sd_ok { Some(&sa) } else { None },
        );
        if pipe.is_invalid() {
            eprintln!(
                "[VirtualCam] CreateNamedPipeW failed: {:?}",
                windows::Win32::Foundation::GetLastError()
            );
            if sd_ok {
                let _ = LocalFree(Some(HLOCAL(sd.0)));
            }
            return;
        }
        if sd_ok {
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }

        while running.load(Ordering::Relaxed) {
            // Wait for FrameServer DLL to connect (unblocked in Drop via dummy client open).
            let connected = ConnectNamedPipe(pipe, None).is_ok()
                || windows::Win32::Foundation::GetLastError()
                    == windows::Win32::Foundation::ERROR_PIPE_CONNECTED;
            if !connected {
                thread::sleep(std::time::Duration::from_millis(50));
                continue;
            }

            while running.load(Ordering::Relaxed) {
                let Some(frame) = slot.take_wait(&running) else {
                    break;
                };
                let hdr = frame.header.to_bytes();
                let mut written = 0u32;
                if WriteFile(pipe, Some(&hdr), Some(&mut written), None).is_err()
                    || written as usize != hdr.len()
                {
                    break;
                }
                let mut off = 0usize;
                let mut failed = false;
                while off < frame.nv12.len() {
                    let end = (off + 4 * 1024 * 1024).min(frame.nv12.len());
                    let mut n = 0u32;
                    if WriteFile(pipe, Some(&frame.nv12[off..end]), Some(&mut n), None).is_err()
                        || n == 0
                    {
                        failed = true;
                        break;
                    }
                    off += n as usize;
                }
                if failed {
                    break;
                }
                frames_written.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut pool) = recycle_buf.lock() {
                    if pool.len() < 2 {
                        pool.push(frame.nv12);
                    }
                }
            }
            let _ = DisconnectNamedPipe(pipe);
        }

        let _ = CloseHandle(pipe);
    }
}

#[cfg(not(windows))]
pub struct MfVirtualCamera;

#[cfg(not(windows))]
impl MfVirtualCamera {
    pub fn start() -> Result<Self, String> {
        Err("MFVirtualCamera is Windows-only".into())
    }
    pub fn send_nv12(&self, _w: u32, _h: u32, _nv12: &[u8]) -> Result<(), String> {
        Err("MFVirtualCamera is Windows-only".into())
    }
    pub fn overwritten_frames(&self) -> u64 {
        0
    }
    pub fn is_consumer_active(&self) -> bool {
        false
    }
    pub fn consumer_idle_duration(&self) -> Duration {
        Duration::ZERO
    }
    pub fn wait_for_consumer_wake(&self, _max_wait: Duration, _running: &AtomicBool) -> bool {
        false
    }
}

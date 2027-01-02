use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use virtualcam::camera::available_backends;
use virtualcam::pixel_format::PixelFormat;
use virtualcam::Camera;

use crate::platform::mf_vcam::MfVirtualCamera;

const OBS_GUID: &str = "{A3FCE0F5-3493-419F-958A-ABA1250EC20B}";

enum Backend {
    Mf(MfVirtualCamera),
    Obs(Camera),
    None,
}

pub struct VirtualCamera {
    backend: Backend,
    pub width: u32,
    pub height: u32,
}

fn is_driver_registered() -> bool {
    Command::new("reg")
        .args(["query", &format!("HKCR\\CLSID\\{}", OBS_GUID)])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn get_bundled_driver_dir() -> Option<PathBuf> {
    // 1. Current executable directory (production)
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            let driver_dir = exe_dir.join("drivers").join("obs-virtualcam");
            if driver_dir.join("obs-virtualcam-module64.dll").exists() {
                return Some(driver_dir);
            }
        }
    }

    // 2. Cargo manifest directory (development)
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dev_driver_dir = manifest_dir.join("drivers").join("obs-virtualcam");
    if dev_driver_dir.join("obs-virtualcam-module64.dll").exists() {
        return Some(dev_driver_dir);
    }

    None
}

fn ensure_bundled_driver_installed() {
    if is_driver_registered() {
        return;
    }

    println!("[VirtualCam] OBS Virtual Camera driver not registered. Attempting auto-registration from bundled files...");

    let driver_dir = match get_bundled_driver_dir() {
        Some(d) => d,
        None => {
            eprintln!("[VirtualCam] Bundled driver directory not found. Skipping auto-install.");
            return;
        }
    };

    let dll_path = driver_dir.join("obs-virtualcam-module64.dll");
    let install_script = driver_dir.join("install.ps1");

    if !dll_path.exists() {
        eprintln!("[VirtualCam] Driver DLL not found at: {}", dll_path.display());
        return;
    }

    // Attempt direct regsvr32 silent registration first
    let reg_status = Command::new("regsvr32.exe")
        .args(["/s", &dll_path.to_string_lossy()])
        .status();

    if let Ok(status) = reg_status {
        if status.success() && is_driver_registered() {
            println!("[VirtualCam] Successfully registered bundled virtual camera driver via regsvr32!");
            return;
        }
    }

    // If direct registration failed (e.g. requires elevation), trigger elevated install.ps1
    if install_script.exists() {
        println!("[VirtualCam] Requesting elevation to register virtual camera driver...");
        #[cfg(target_os = "windows")]
        {
            let escaped = install_script.to_string_lossy().replace('\'', "''");
            let ps_cmd = format!(
                "$p = '{escaped}'; Start-Process powershell -ArgumentList @('-ExecutionPolicy', 'Bypass', '-NoProfile', '-WindowStyle', 'Hidden', '-File', ('\"' + $p + '\"')) -Verb RunAs -Wait"
            );
            let _ = Command::new("powershell")
                .args(["-WindowStyle", "Hidden", "-Command", &ps_cmd])
                .status();
        }
    }

    if is_driver_registered() {
        println!("[VirtualCam] Bundled virtual camera driver successfully installed and registered!");
    } else {
        eprintln!("[VirtualCam] Driver installation script completed.");
    }
}

impl VirtualCamera {
    pub fn new(width: u32, height: u32, fps: f64) -> Self {
        Self::new_with_backend(width, height, fps, None)
    }

    pub fn new_with_backend(width: u32, height: u32, fps: f64, backend_pref: Option<&str>) -> Self {
        let env_pref = std::env::var("AWC_VCAM_BACKEND").ok();
        let pref = backend_pref
            .map(|s| s.trim().to_ascii_lowercase())
            .or_else(|| env_pref.map(|s| s.trim().to_ascii_lowercase()))
            .unwrap_or_else(|| "auto".to_string());

        if pref != "obs" {
            match MfVirtualCamera::start() {
                Ok(mf) => {
                    return Self {
                        backend: Backend::Mf(mf),
                        width,
                        height,
                    };
                }
                Err(e) => {
                    if pref == "mf" {
                        eprintln!(
                            "[VirtualCam] Dedicated MF camera requested (--vcam mf) but unavailable ({e})."
                        );
                        return Self {
                            backend: Backend::None,
                            width,
                            height,
                        };
                    }
                    println!(
                        "[VirtualCam] Dedicated MF camera unavailable ({e}); falling back to OBS Virtual Camera."
                    );
                }
            }
        }

        ensure_bundled_driver_installed();
        let backends = available_backends();
        println!("[VirtualCam] Available virtual camera backends: {:?}", backends);

        let mut cam = Self {
            backend: Backend::None,
            width,
            height,
        };
        cam.build_obs_camera(fps);
        cam
    }

    pub fn backend_name(&self) -> &'static str {
        match self.backend {
            Backend::Mf(_) => "mf:AWC Camera",
            Backend::Obs(_) => "obs:OBS Virtual Camera",
            Backend::None => "none",
        }
    }

    /// Rebuilds the camera at new dimensions when required.
    /// The dedicated Media Foundation backend (`AWC Camera`) carries `(w, h)` in
    /// every frame header and scales on the fly — zero teardown, zero stall.
    pub fn recreate(&mut self, width: u32, height: u32, fps: f64) {
        if self.width == width && self.height == height {
            return;
        }
        if matches!(self.backend, Backend::Mf(_)) {
            self.width = width;
            self.height = height;
            println!(
                "[VirtualCam] AWC Camera seamless resolution switch -> {}x{} (no rebuild)",
                width, height
            );
            return;
        }
        println!(
            "[VirtualCam] Output resolution change {}x{} -> {}x{}; rebuilding virtual camera.",
            self.width, self.height, width, height
        );
        // Drop the old camera BEFORE building the new one: the OBS driver holds
        // the device exclusively, so building while the old instance is alive
        // always fails with "already in use".
        self.backend = Backend::None;
        self.width = width;
        self.height = height;
        self.build_obs_camera(fps);
        if matches!(self.backend, Backend::None) {
            eprintln!("[VirtualCam] Rebuild failed; publishing paused until the driver recovers.");
        }
    }

    fn build_obs_camera(&mut self, fps: f64) {
        // Build with native NV12 format for zero-overhead direct shared-memory publishing
        self.backend = match Camera::builder(self.width, self.height, fps)
            .format(PixelFormat::NV12)
            .build()
        {
            Ok(c) => {
                println!(
                    "[VirtualCam] Virtual camera active via OBS Virtual Camera / Media Foundation ({}x{} @ {:.1} fps, native NV12)",
                    self.width, self.height, fps
                );
                Backend::Obs(c)
            }
            Err(e) => {
                eprintln!(
                    "[VirtualCam] Warning: Could not initialize virtual camera driver: {}. Desktop preview will continue.",
                    e
                );
                Backend::None
            }
        };
    }

    /// Publishes packed NV12 to the active virtual camera backend.
    pub fn send_nv12(&mut self, nv12_data: &[u8]) -> Result<(), String> {
        match &mut self.backend {
            Backend::Mf(mf) => mf.send_nv12(self.width, self.height, nv12_data),
            Backend::Obs(cam) => cam.send(nv12_data).map_err(|e| e.to_string()),
            Backend::None => Err("no virtual camera available (driver not initialised)".to_string()),
        }
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.backend, Backend::None)
    }

    pub fn supports_consumer_idle(&self) -> bool {
        matches!(self.backend, Backend::Mf(_))
    }

    pub fn is_consumer_active(&self) -> bool {
        match &self.backend {
            Backend::Mf(mf) => mf.is_consumer_active(),
            _ => true,
        }
    }

    pub fn consumer_idle_duration(&self) -> Duration {
        match &self.backend {
            Backend::Mf(mf) => mf.consumer_idle_duration(),
            _ => Duration::ZERO,
        }
    }

    pub fn wait_for_consumer_wake(&self, max_wait: Duration, running: &AtomicBool) -> bool {
        match &self.backend {
            Backend::Mf(mf) => mf.wait_for_consumer_wake(max_wait, running),
            _ => true,
        }
    }
}

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod core;
mod network;
mod platform;
mod stream;
mod ui;

use std::io::IsTerminal;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::core::cli::{parse_cli_args, CliArgs};
use crate::core::config::{DEFAULT_PHONE_IP, HTTP_PORT};
use crate::core::state::SharedAppState;
use crate::network::sync_worker;
use crate::platform::adb::run_adb_forward;
use crate::stream::stream_worker;
use crate::ui::AwcApp;

const CLI_USAGE: &str = "\
AWC Desktop Client
Usage:
  awc-gui.exe [options]

Mode options:
  --headless              Stream straight to virtual camera without GUI window.
  --status                Query phone /settings and /features as JSON and exit.
  --set                   Apply phone settings flags and exit without streaming.
  --duration-secs <N>     Stop headless streaming after N seconds.

Transport options:
  --mode usb|wifi         Transport mode (default usb; auto-runs adb forward).
  --phone-ip <ip>         Phone endpoint (default 127.0.0.1 over ADB forward).
  --wifi-ip <ip>          Fallback address for USB<->Wi-Fi failover.

Phone control options:
  --camera front|back     Select front or back sensor.
  --res <preset|WxH>      480p, 720p, 1080p, 1440p, 4k, or WxH.
  --fps <N>               Target frame rate (e.g. 15, 30).
  --codec h264|h265       Encoder codec (default on phone: h265).
  --rotation <mode>       auto, 0, 90, 180, or 270.
  --zoom <float>          Digital zoom ratio.
  --exposure <int>        Exposure compensation index.
  --flash on|off          Torch / flash LED toggle.
  --bitrate-kbps <int>    Bitrate override in kbps (0 = auto ladder).

Desktop pipeline options:
  --vcam auto|mf|obs      Virtual camera backend (default auto).
  --blur off|auto|nvidia  Background blur matte backend (default off).
  --blur-strength <0..1>  Dual-Kawase bokeh strength (default 0.65).
  --idle-timeout-secs <N> Disconnect phone after N seconds with no AWC Camera app
                          active (default 600 = 10 min; 0 disables cutoff).
  --save-frame <path.ppm> Save one full-res processed frame after 30 live frames.
";

/// Release builds set windows_subsystem="windows", so stdout may not exist.
/// Preserve redirected pipes/files (GetStdHandle + GetFileType) and only attach
/// to the parent console when launched interactively with no valid stdout handle.
#[cfg(windows)]
fn ensure_console() {
    unsafe {
        use windows::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_UNKNOWN};
        use windows::Win32::System::Console::{
            AllocConsole, AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
        };
        if let Ok(h) = GetStdHandle(STD_OUTPUT_HANDLE) {
            if !h.is_invalid() && GetFileType(h) != FILE_TYPE_UNKNOWN {
                return;
            }
        }
        if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
            let _ = AllocConsole();
        }
    }
}

#[cfg(not(windows))]
fn ensure_console() {}

fn resolve_endpoint(cli: &CliArgs) -> (String, String, String) {
    let wifi_ip = cli
        .wifi_ip
        .clone()
        .unwrap_or_else(|| SharedAppState::default().wifi_ip);
    let mut mode = cli.mode.clone().unwrap_or_else(|| "usb".to_string());
    let mut phone_ip = DEFAULT_PHONE_IP.to_string();

    if mode == "wifi" {
        phone_ip = wifi_ip.clone();
    }
    if let Some(ref ip) = cli.phone_ip {
        phone_ip = ip.clone();
        if cli.mode.is_none() && ip != DEFAULT_PHONE_IP {
            mode = "wifi".to_string();
        }
    }
    (phone_ip, wifi_ip, mode)
}

fn ensure_usb_forward(mode: &str, phone_ip: &str) {
    if mode == "usb" && phone_ip == DEFAULT_PHONE_IP {
        match run_adb_forward() {
            Ok(msg) => println!("[CLI] {msg}"),
            Err(e) => eprintln!("[CLI] adb forward warning: {e}"),
        }
    }
}

fn http_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap_or_default()
}

fn apply_phone_settings_http(phone_ip: &str, cli: &CliArgs) -> Result<(), String> {
    if !cli.has_phone_settings() {
        return Ok(());
    }
    let url = format!("http://{phone_ip}:{HTTP_PORT}/settings");
    let body = cli.to_settings_json();
    let client = http_client();
    let resp = client
        .post(&url)
        .json(&body)
        .send()
        .map_err(|e| format!("POST {url} failed: {e}"))?;
    if !resp.status().is_success() {
        let code = resp.status();
        let text = resp.text().unwrap_or_default();
        return Err(format!("POST {url} returned {code}: {text}"));
    }
    println!("[CLI] applied settings: {body}");
    Ok(())
}

fn query_phone_status_http(phone_ip: &str) -> Result<serde_json::Value, String> {
    let client = http_client();
    let s_url = format!("http://{phone_ip}:{HTTP_PORT}/settings");
    let settings: serde_json::Value = client
        .get(&s_url)
        .send()
        .map_err(|e| format!("GET {s_url} failed: {e}"))?
        .json()
        .map_err(|e| format!("parse {s_url} failed: {e}"))?;
    let f_url = format!("http://{phone_ip}:{HTTP_PORT}/features");
    let features: serde_json::Value = client
        .get(&f_url)
        .send()
        .ok()
        .and_then(|r| r.json().ok())
        .unwrap_or(serde_json::Value::Null);
    Ok(serde_json::json!({
        "settings": settings,
        "features": features,
    }))
}

fn seed_state(cli: &CliArgs) -> Arc<Mutex<SharedAppState>> {
    let (phone_ip, wifi_ip, mode) = resolve_endpoint(cli);
    let mut s = SharedAppState::default();
    s.phone_ip = phone_ip;
    s.wifi_ip = wifi_ip;
    s.connection_mode = mode;
    if let Some(ref vc) = cli.vcam {
        s.vcam_backend = Some(vc.clone());
    }
    if let Some(blur) = cli.blur {
        s.blur_mode = blur.as_str().to_string();
    }
    if let Some(bs) = cli.blur_strength {
        s.blur_strength = bs;
    }
    if let Some(ref p) = cli.save_frame {
        s.save_frame_path = Some(p.clone());
    }
    if let Some(t) = cli.idle_timeout_secs {
        s.idle_timeout_secs = t;
    }
    Arc::new(Mutex::new(s))
}

fn run_headless(cli: &CliArgs) -> eframe::Result<()> {
    let (phone_ip, _wifi_ip, mode) = resolve_endpoint(cli);
    ensure_usb_forward(&mode, &phone_ip);
    if cli.has_phone_settings() {
        if let Err(e) = apply_phone_settings_http(&phone_ip, cli) {
            eprintln!("[Headless] {e}");
            std::process::exit(1);
        }
        // Brief settle so Camera2 opens at the newly requested dimensions before AWAV peek.
        thread::sleep(Duration::from_millis(250));
    }

    let state = seed_state(cli);
    {
        let s = state.lock().unwrap();
        println!(
            "[Headless] endpoint {} (mode {}) blur={}({:.2}) vcam={}",
            s.phone_ip,
            s.connection_mode,
            s.blur_mode,
            s.blur_strength,
            s.vcam_backend.as_deref().unwrap_or("auto"),
        );
    }

    let running = Arc::new(AtomicBool::new(true));
    let frames_counter = Arc::new(AtomicU64::new(0));
    let (preview_tx, preview_rx) = sync_channel(1);

    let stream_handle = {
        let s = state.clone();
        let r = running.clone();
        let fc = frames_counter.clone();
        thread::spawn(move || stream_worker(s, r, fc, preview_tx))
    };
    let sync_handle = {
        let s = state.clone();
        let r = running.clone();
        thread::spawn(move || sync_worker(s, r))
    };

    if std::io::stdin().is_terminal() {
        let r = running.clone();
        thread::spawn(move || {
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            r.store(false, Ordering::SeqCst);
        });
    } else {
        eprintln!("[Headless] stdin is not a terminal; running until --duration-secs or kill.");
    }

    println!("=== AWC headless: publishing to virtual camera. Press Enter to stop. ===");
    let t0 = Instant::now();
    let mut last_status = Instant::now() - Duration::from_secs(5);
    let mut preview_frames = 0u64;
    loop {
        match preview_rx.recv_timeout(Duration::from_millis(500)) {
            Ok(_) => preview_frames += 1,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        if !running.load(Ordering::SeqCst) {
            break;
        }
        if let Some(d) = cli.duration_secs {
            if t0.elapsed() >= Duration::from_secs(d) {
                println!("[Headless] duration limit ({}s) reached.", d);
                break;
            }
        }
        if last_status.elapsed() >= Duration::from_secs(5) {
            last_status = Instant::now();
            if let Ok(s) = state.lock() {
                println!(
                    "[Headless] t={:>4}s connected={} mode={} vcam={} fps={:>5.1} vcam_frames={} preview={} src={}x{} blur={}",
                    t0.elapsed().as_secs(),
                    s.connected,
                    s.connection_mode,
                    s.virtual_cam_active,
                    s.fps,
                    s.frames_sent,
                    preview_frames,
                    s.source_w,
                    s.source_h,
                    s.blur_mode,
                );
            }
        }
    }

    running.store(false, Ordering::SeqCst);
    let _ = stream_handle.join();
    let _ = sync_handle.join();
    println!(
        "=== AWC headless exiting after {}s: {} vcam frames, {} preview frames drained ===",
        t0.elapsed().as_secs(),
        frames_counter.load(Ordering::SeqCst),
        preview_frames,
    );
    Ok(())
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let is_cli = args.len() > 1;
    if is_cli {
        ensure_console();
    }

    let cli = match parse_cli_args(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[CLI] error: {e}\n{CLI_USAGE}");
            std::process::exit(2);
        }
    };

    if cli.help {
        println!("{CLI_USAGE}");
        return Ok(());
    }

    if cli.status || cli.set_only {
        let (phone_ip, _wifi_ip, mode) = resolve_endpoint(&cli);
        ensure_usb_forward(&mode, &phone_ip);
        if cli.set_only {
            if !cli.has_phone_settings() {
                eprintln!("[CLI] --set requires at least one phone setting flag");
                std::process::exit(2);
            }
            if let Err(e) = apply_phone_settings_http(&phone_ip, &cli) {
                eprintln!("[CLI] {e}");
                std::process::exit(1);
            }
            thread::sleep(Duration::from_millis(120));
        }
        match query_phone_status_http(&phone_ip) {
            Ok(val) => {
                println!("{}", serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string()));
                return Ok(());
            }
            Err(e) => {
                eprintln!("[CLI] {e}");
                std::process::exit(1);
            }
        }
    }

    if cli.headless {
        return run_headless(&cli);
    }

    let (phone_ip, _wifi_ip, mode) = resolve_endpoint(&cli);
    ensure_usb_forward(&mode, &phone_ip);
    if cli.has_phone_settings() {
        let _ = apply_phone_settings_http(&phone_ip, &cli);
    }

    println!("=== Starting AWC Desktop Client (Pure Native Rust) ===");
    let state = seed_state(&cli);
    let running = Arc::new(AtomicBool::new(true));
    let frames_counter = Arc::new(AtomicU64::new(0));

    // Bounded channel (capacity 1) for lock-free UI texture decoupling
    let (preview_tx, preview_rx) = sync_channel(1);

    {
        let s = state.clone();
        let r = running.clone();
        let fc = frames_counter.clone();
        thread::spawn(move || {
            stream_worker(s, r, fc, preview_tx);
        });
    }

    {
        let s = state.clone();
        let r = running.clone();
        thread::spawn(move || {
            sync_worker(s, r);
        });
    }

    let app_icon = egui::IconData {
        rgba: include_bytes!("../assets/awc_icon_64.rgba").to_vec(),
        width: 64,
        height: 64,
    };
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([720.0, 480.0])
            .with_icon(Arc::new(app_icon))
            .with_title("AWC Desktop - Android Webcam Client"),
        ..Default::default()
    };

    let r_cleanup = running.clone();
    let res = eframe::run_native(
        "AWC Desktop Client",
        native_options,
        Box::new(|_cc| Ok(Box::new(AwcApp::new(state, preview_rx)))),
    );

    r_cleanup.store(false, Ordering::SeqCst);
    println!("=== AWC Desktop Client exiting: {:?} ===", res);
    res
}

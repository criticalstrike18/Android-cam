<p align="center">
  <img src="assets/brand/awa_logo.png" width="96" alt="AWA Mobile Logo" />
  &nbsp;&nbsp;&nbsp;&nbsp;
  <img src="assets/brand/awc_logo.png" width="96" alt="AWC Desktop Logo" />
</p>

<h1 align="center">Android-cam (AWA + AWC)</h1>

<p align="center">
  Turn an Android phone into a low-heat, low-latency, up-to-<strong>4K30</strong> hardware-accelerated Windows webcam with built-in AI background bokeh blur — 100% local, zero cloud, no OBS required.
</p>

<p align="center">
  <strong>Release:</strong> <a href="https://github.com/criticalstrike18/Android-cam/releases"><img src="https://img.shields.io/github/v/release/criticalstrike18/Android-cam?display_name=tag" alt="Latest Release" /></a> &nbsp;|&nbsp;
  <strong>License:</strong> GPL-3.0 &nbsp;|&nbsp;
  <strong>UI:</strong> Pure Rust + Slint 1.9 (Skia) &nbsp;|&nbsp;
  <strong>Protocol:</strong> <code>awa-raw-v1</code> TCP (:8555)
</p>

---

## Architecture

Android-cam is a three-component end-to-end hardware pipeline engineered to eliminate CPU encoding/decoding, intermediate display rendering, and unnecessary GPU copies:

```text
Android Phone (AWA v1.1.0)
  Camera2 (HQ Spectra ISP, 50Hz/AUTO antibanding, EIS off)
    -> MediaCodec InputSurface (OMX.qcom QTI-LL-CBR, B=0, GOP=2s, HEVC default)
    -> awa-raw-v1 framed TCP (:8555, 1 MB buffers, 3-frame live-edge queue)
    -> HTTP/WS control plane (:8080)
          |
          v  USB (auto adb forward) or 5 GHz Wi-Fi
Windows PC (awc-gui.exe, Rust + Slint 1.9 / Skia)
  Raw TCP reader (ioctlsocket FIONREAD live-edge catch-up)
    -> NVDEC HW decode (nvcuda.dll + nvcuvid.dll, display_delay=0)
    -> Zero-copy CUDA-D3D11 VRAM interop (no D2H->H2D roundtrip)
    -> D3D11 HLSL pipeline: rotate (0/90/180/270), 4-tap supersample,
       full/BT.601 -> limited/BT.709 color normalization
    -> Optional Blur: NVIDIA Maxine GreenScreen m0 matte + Half-Res 4-level
       Dual-Kawase bokeh blur (8.3-8.8 ms matte+blur @ 4K30)
          |
          +--> Native Windows 11 IMFVirtualCamera ("AWC Camera", awc_mf_vcam.dll)
          |    Named Pipe IPC (\\.\pipe\AWC_MF_VCam_v1), bilinear NV12 scaler,
          |    landscape + portrait modes, recycled 4K buffer pool
          +--> Automatic fallback: OBS Virtual Camera (native NV12)
```

| Component | Path | Purpose |
| --- | --- | --- |
| **AWA** (Android app) | [`AWA/`](AWA/) | Direct Camera2 -> MediaCodec streamer, unlocks front & rear `1440p30` / `4K30`, screen-off foreground service, `BootReceiver` idle listener, 10s idle auto-pause (**no root required**). |
| **AWC Desktop** (Rust client) | [`CLIENT/awc-gui/`](CLIENT/awc-gui/) | Pure Rust + Slint 1.9 (Sotto-inspired obsidian UI) + full CLI, NVDEC + CUDA-D3D11 interop, HLSL shaders, bokeh blur, PE icon & version resource. |
| **AWC Camera** (MF DLL) | [`CLIENT/awc-vcam/`](CLIENT/awc-vcam/) | Pure Win32 C++ `IMFVirtualCamera` COM DLL (`awc_mf_vcam.dll`) exposing `AWC Camera` across Win32 and UWP apps with `Start`/`Stop` idle wake signaling. |
| **CI & Releases** | [`.github/workflows/`](.github/workflows/) | Cached builds (`ci.yml`) + tag-triggered GitHub Releases (`release.yml`) publishing `awc-windows-x64.zip`, `awc-gui.exe`, and `awa-release.apk`. |

---

## Key Features

### Mobile Transmitter (`AWA`)
- **Direct Zero-Copy Hardware Encoding**: Removed legacy `RootEncoder`/`OpenGlView`/`RTSP-Server`. Camera2 renders straight to `MediaCodec.createInputSurface()` using Qualcomm `vendor.qti-ext-enc-low-latency.enable=1` (`QTI-LL-CBR`, `B=0`, `GOP=2s`), defaulting to **H.265 (HEVC Main)** for lower bandwidth and decode load (switchable to H.264 High).
- **Front & Rear 2K/4K Unlock**: Exposes `640x480`, `1280x720`, `1920x1080`, `2560x1440`, and `3840x2160` on both cameras when the physical sensor array supports them (bypassing Samsung's default Camera2 JPEG/preview front-cam 1080p cap).
- **Zero-CPU ISP & Color Tuning**: Requests hardware `HIGH_QUALITY` noise reduction, edge, aberration, hot-pixel, and shading modes plus `AUTO`/`50Hz` antibanding and BT.709 color format tags; disables EIS to remove stabilization crop/buffer latency.
- **True Screen-Off Streaming + Idle Auto-Pause**: Streams reliably with the display off via `StreamService`. When zero TCP clients are connected and on-device preview is detached for 10 seconds, Camera2/ISP/encoder automatically pause to **`0.0%` CPU** and wake immediately on client connect, preview attach, or `/control` (**does not touch USB charging**).
- **Metadata Rotation & Auto-Recovery**: Rotation (`auto`/`0`/`90`/`180`/`270`) travels as 1-byte per-frame metadata (zero phone GPU cost). Fatal camera errors trigger backoff auto-recovery.

### Desktop Receiver (`awc-gui.exe`)
- **Zero-Copy Hardware Decode (`interop=on`)**: Dynamically loads `nvcuda.dll` + `nvcuvid.dll` at runtime (zero bundled CUDA SDK DLLs; graceful software fallback to `openh264` / `rusty_h265` on non-NVIDIA systems) and copies NV12 straight into registered D3D11 textures in VRAM.
- **D3D11 HLSL GPU Post-Processing**: Performs rotation, 4-tap supersampled downscaling, and `full/BT.601 -> limited/BT.709` color normalization on the NVIDIA adapter (`0x10DE`).
- **Pre-Open `AWAV` Header Peek & Live-Edge Catch-Up**: Connects first to read the exact upright dimensions before opening the virtual camera (avoiding startup `1280x720 -> 4K` double-opens) and uses `ioctlsocket(FIONREAD)` to keep steady-state drops at `0`.
- **Decoupled AI Background Bokeh Blur (`--blur`)**:
  - Uses NVIDIA Maxine Video Effects SDK (`NVVideoEffects.dll`, `GreenScreen` `Mode=0` quality + temporal `State`) **only for the matte** (~`7.8 ms` TensorRT compute + `0.1 ms` transfer on RTX 3050).
  - Applies our own **half-res 4-level D3D11 HLSL Dual-Kawase bokeh blur** + 5-tap feathered mask composite (foreground sampled directly from NV12 Y/UV — no 33 MB full-res RGBA8 scratch buffer).
  - Adjustable `--blur-strength 0.0..1.0`.
- **Full CLI Control**: Every setting is controllable headlessly via command line with automatic `adb forward` on `--mode usb`, JSON `--status`, `--set`, and `--save-frame <path.ppm>` snapshots.
- **Make-Before-Break Transport Racing**: Switching USB ↔ Wi-Fi races the new endpoint to its first keyframe before cutover while keeping the live session publishing.
- **Redesigned Original Brand Identity**: Custom obsidian + electric-teal/emerald "aperture link" logos for both mobile (broadcast arcs + adaptive/monochrome icons + notification icon) and desktop (16:9 viewfinder brackets + embedded PE `.ico` + Slint window/header icon).
- **10-Minute On-Demand Camera Sleep & Wake**: Listens on `\\.\pipe\AWC_MF_VCam_Ctrl_v1` for `AWC Camera` `Start()` / `Stop()` events; disconnects `:8555` after `--idle-timeout-secs` (default `600`, `0` disables) so the phone closes Camera2 completely (`0.0%` CPU) and wakes immediately when an app opens the camera (with `adb shell am start` cold-wake fallback).

### Dedicated Virtual Camera (`awc_mf_vcam.dll`)
- Pure Win32 C++ `IMFMediaSource2` COM DLL registered for Windows 11 `MFCreateVirtualCamera` (`AWC Camera`).
- Streams NV12 from `awc-gui.exe` (Session 1) to Windows Camera Frame Server (Session 0, `LOCAL SERVICE`) over a Named Pipe (`\\.\pipe\AWC_MF_VCam_v1`) with an explicit SDDL — zero admin rights needed at runtime.
- Includes fixed-point bilinear NV12 cross-resolution scaling and both landscape (`1280x720`, `1920x1080`, `3840x2160`) and portrait (`720x1280`, `1080x1920`, `2160x3840`) media types.
- Uses a 2-slot recycled NV12 buffer pool on the Rust sender to eliminate per-frame 12.4 MB heap churn at 4K30.

---

## Measured Improvements (Phases 1–5)

Measured live on **Samsung Galaxy M51 (`SM-M515F`, Snapdragon 730G, USB)** + **NVIDIA GeForce RTX 3050 Laptop GPU (Windows 11)**:

| Metric | Baseline (Pre-Phase-1 / SW) | Final (Phase 5) | Change |
| --- | --- | --- | --- |
| Phone idle CPU (screen off, 0 clients) | `33.0%` | **`0.0%`** (10s auto-pause) | **`-100.0%`** |
| Steady-state `4K30` dropped frames | Stalled / `39` per 3s (OBS blur) | **`0`** (`init_skip` separated) | **`-100.0%`** |
| First-keyframe join latency (`4K30`) | `~1,181 ms` (RTSP `:8554`) | **`64–102 ms`** (`32–102 ms` all) | **`-93.0%`** (mid) |
| `4K30` HEVC decode + GPU pipeline | `69.02 ms/f` (CPU `openh264`) | **`5.02–9.75 ms/f`** (`interop=on`) | **`-89.3%`** (mid) |
| `4K30` H.264 decode + GPU pipeline | `69.02 ms/f` (CPU `openh264`) | **`4.91–10.23 ms/f`** (`interop=on`) | **`-89.0%`** (mid) |
| Background blur frame time | `59.98 ms/f` (OBS `2880x1800`) | **`14.20 ms/f`** (`4K30` `GreenScreen m0` + Dual-Kawase) | **`-76.3%`** |
| Blur pyramid top-level VRAM (P4 -> P5) | `33.2 MB` (`full_rgb`) | **`8.3 MB`** (`half_rgb`) | **`-75.0%`** |
| PC 1-core CPU @ `4K30` HEVC (no blur) | `103.1%` (SW H.264) | **`35.6%`** | **`-65.5%`** |
| PC 1-core CPU @ `4K30` HEVC (+ blur) | `103.1%` (SW H.264, no blur) | **`51.9%`** | **`-49.7%`** |
| `4K30` desktop frame rate | `13.9–14.3 fps` (SW decode) | **`29.8–30.1 fps`** | **`+112.8%`** |
| Front camera max resolution | `1080p` (`2.07 MP`) | **`4K` (`8.29 MP`, `2160x3840`)** | **`+300.0%`** |
| `720p` H.264 / HEVC bitrate ceiling | `2.36 Mbps` (Baseline L10) | **`8.0 Mbps` H.264 / `5.0 Mbps` HEVC** | **`+239%` / `+112%`** |
| Android APK size | `23.48 MB` | **`21.41 MB`** | **`-8.8%`** |

### Background Blur: NVIDIA vs Non-NVIDIA Options
| Option | Quality (Hair/Glasses) | RTX 3050 Cost | GPU Vendor | Status |
| --- | --- | --- | --- | --- |
| **NVVideoEffects `GreenScreen m0` + Dual-Kawase** | Best (temporal state, zero flicker) | `~8.5 ms` matte+blur (`14.2 ms` total @ 4K30) | NVIDIA RTX + Maxine SDK | **Implemented** |
| **Robust Video Matting (RVM MobileNetV3 ONNX/DirectML)** | Strong (continuous alpha matte, GPL-3.0) | `<5 ms` typical GPU (~15 MB model download) | AMD / Intel / NVIDIA | Recommended non-NVIDIA option |
| **MediaPipe Selfie Segmentation** | Softer edges (~250 KB model) | Fastest on weak CPU/iGPU | Any | Lightweight fallback concept |

### Honest Limitations
- **HAL parameter latency**: On Galaxy M51, `exposure`/`zoom` changes take `~294–332 ms` (`+8–9` frames) because Camera2 reports `android.request.pipelineMaxDepth = 8` (`267 ms` hardware floor).
- **Rear camera dim-light FPS**: M51 `Camera 0` lacks a fixed `[30, 30]` AE range (only `[7, 30]`, `[15, 15]`, etc.), so AE can lower framerate in very dim rooms. `Camera 1` (front) supports fixed `[30, 30]`.
- **`AWC Camera` activation**: `awc_mf_vcam.dll` compiles cleanly and passes COM export checks in CI, but requires a **one-time Admin PowerShell run** of `install-vcam.ps1` to register in `HKLM`. Until then, `awc-gui.exe` falls back cleanly to **OBS Virtual Camera**.
- **Blur visual check**: Live `2160x3840` snapshots confirmed crisp raw color/detail and banding-free full-frame bokeh; cutout hair/glasses edges should be visually checked with a person in frame.

---

## Installation

### 1. Build / Download Artifacts (GitHub Actions)
This repository builds all three components automatically on GitHub Actions ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) whenever you push to `main` or `phase-*`:
- `awc-gui-windows-x64` → `awc-gui.exe`
- `awa-debug-apk` → `app-debug.apk`
- `awc-mf-vcam-windows-x64` → `awc_mf_vcam.dll` + `install-vcam.ps1`

*(Repository visibility on GitHub: **PUBLIC** — `https://github.com/criticalstrike18/Android-cam`.)*

### 2. Install on Windows PC
Place `awc-gui.exe` in `%LOCALAPPDATA%\Programs\AWC\awc-gui.exe` (no admin required) and create a shortcut, or launch it directly.

To enable the dedicated universal **`AWC Camera`** across Teams, Google Meet, Zoom, Discord, Instagram, and Windows Camera (one-time Admin PowerShell step):
```powershell
powershell -ExecutionPolicy Bypass -File "path\to\install-vcam.ps1"
```

*(Note: Background blur requires the NVIDIA Video Effects SDK `0.7.x` installed at `C:\Program Files\NVIDIA Corporation\NVIDIA Video Effects\` or `NV_VIDEO_EFFECTS_PATH`.)*

### 3. Install on Android Phone
```powershell
# If switching between locally signed and CI-signed debug builds, uninstall first:
adb uninstall com.sjbtechnologies.awa
adb install app-debug.apk
adb shell pm grant com.sjbtechnologies.awa android.permission.CAMERA
adb shell am start -n com.sjbtechnologies.awa/.MainActivity
```

---

## CLI Reference (`awc-gui.exe`)

```powershell
# Query phone settings and capabilities as JSON (auto-runs adb forward)
.\awc-gui.exe --status --mode usb

# Apply phone settings and exit without streaming
.\awc-gui.exe --set --mode usb --camera front --res 4k --codec h265 --zoom 1.0 --rotation auto

# Stream headless 4K30 over USB with NVIDIA GreenScreen m0 + Dual-Kawase bokeh blur
.\awc-gui.exe --headless --mode usb --camera front --res 4k --codec h265 --blur nvidia --blur-strength 0.7

# Capture one full-resolution processed frame snapshot (BT.709 PPM) after 30 live frames
.\awc-gui.exe --headless --mode usb --camera front --res 4k --blur nvidia --save-frame out.ppm --duration-secs 12
```

| Flag | Values / Description |
| --- | --- |
| `--headless` | Stream directly to virtual camera with console `[Perf]` telemetry (no GUI window). |
| `--status` | Query phone `/settings` and `/features` JSON and exit. |
| `--set` | Apply phone setting flags via HTTP `POST /settings` and exit. |
| `--duration-secs <N>` | Stop headless streaming after `N` seconds. |
| `--mode usb\|wifi` | Transport mode (default `usb`; auto-runs `adb forward`). |
| `--phone-ip <ip>` | Phone IP override (default `127.0.0.1` over ADB). |
| `--wifi-ip <ip>` | Fallback Wi-Fi address for USB ↔ Wi-Fi failover. |
| `--camera front\|back` | Select front or rear sensor. |
| `--res <preset\|WxH>` | `480p`, `720p`, `1080p`, `1440p`, `4k`, or even `WxH`. |
| `--fps <N>` | Target frame rate (`15`, `30`). |
| `--codec h264\|h265` | Hardware encoder codec (`h265` default on phone). |
| `--rotation <mode>` | `auto`, `0`, `90`, `180`, or `270`. |
| `--zoom <float>` | Digital zoom ratio (clamped to device `/features` bounds). |
| `--exposure <int>` | Exposure compensation index (clamped to `/features` bounds). |
| `--flash on\|off` | Torch / flash LED toggle. |
| `--bitrate-kbps <int>` | Manual bitrate override (`0` = auto ladder: `4K` 28M HEVC / 45M H.264). |
| `--vcam auto\|mf\|obs` | Force virtual camera backend (default `auto`: tries `AWC Camera`, falls back to OBS). |
| `--blur off\|auto\|nvidia` | Background blur matte backend (default `off`). |
| `--blur-strength <0..1>` | Dual-Kawase bokeh strength (default `0.65`). |
| `--idle-timeout-secs <N>` | Disconnect phone after `N` seconds with no `AWC Camera` app active (default `600`; `0` disables). |
| `--save-frame <path.ppm>` | Save one upright processed snapshot after 30 live frames. |

> **Tip for scripting piped stdout on Windows:** When calling `awc-gui.exe --status --mode usb` inside a PowerShell pipe (`| Out-String`), run `adb start-server` beforehand so a cold `adb` daemon does not inherit and hold the redirected stdout pipe open.

---

## Building from Source Locally (Optional)

- **Desktop (`awc-gui`)**: `cd CLIENT\awc-gui && cargo build --release` (requires Windows SDK `rc.exe` on `PATH` to embed `assets/awc.ico`; warns and skips if absent).
- **Virtual Cam DLL**: From x64 Native Tools Command Prompt in `CLIENT\awc-vcam\`:
  ```bat
  cl /nologo /std:c++17 /O2 /EHsc /MT /LD /DUNICODE /D_UNICODE awc_mf_vcam.cpp /Fe:awc_mf_vcam.dll /link /DEF:awc_mf_vcam.def mf.lib mfplat.lib mfuuid.lib mfsensorgroup.lib ole32.lib advapi32.lib propsys.lib ksuser.lib
  ```
- **Android (`AWA`)**: `cd AWA && ./gradlew assembleDebug` (JDK 17, Android SDK).

---

## Root vs External Requirements

- **Android root required:** **None.** Every shipped feature (including front `1440p30`/`4K30` unlock, `QTI-LL-CBR`, screen-off streaming, 10s camera auto-pause, `BootReceiver`, metadata rotation) runs on unrooted Android.
- **External / one-time setup requirements:**
  - `AWC Camera` (`awc_mf_vcam.dll` + 10-min app-triggered sleep/wake): Windows 11 + one-time Admin `install-vcam.ps1`.
  - OBS Virtual Camera fallback: OBS Studio or `regsvr32` registration (Admin).
  - Background blur (`--blur nvidia`): NVIDIA RTX GPU + Maxine Video Effects SDK `0.7.x`.
  - `NVDEC` + `CUDA-D3D11` interop: NVIDIA GPU + standard display driver (CPU fallback otherwise).
  - USB mode (`--mode usb`): `adb.exe` on `PATH` + USB Debugging authorized (Wi-Fi mode needs none).
  - Doze reliability: `adb shell dumpsys deviceidle whitelist +com.sjbtechnologies.awa` (or *Battery → Unrestricted*).

## Release Cycles (Sotto-Style)

Push a version tag to trigger [`.github/workflows/release.yml`](.github/workflows/release.yml):
```powershell
git tag v1.2.0
git push origin v1.2.0
```
This builds and publishes `awc-gui.exe`, `awc-windows-x64.zip` (`awc-gui.exe` + `awc_mf_vcam.dll` + `install-vcam.ps1` + `awc.ico`), and `awa-release.apk` with auto-generated release notes. Set optional repository secrets `ANDROID_KEYSTORE_BASE64`, `ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS`, and `ANDROID_KEY_PASSWORD` for production APK signing (otherwise falls back to debug signing with a CI warning).

---

## License

GPL-3.0 License. See [`LICENSE`](LICENSE).

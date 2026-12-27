<p align="center">
  <img src="assets/brand/awa_logo.png" width="88" alt="AWA Mobile Logo" />
  &nbsp;&nbsp;&nbsp;&nbsp;
  <img src="assets/brand/awc_logo.png" width="88" alt="AWC Desktop Logo" />
</p>

<h1 align="center">Android-cam</h1>

<p align="center">
  Turn an Android phone into a low-heat, low-latency, up-to-<strong>4K30</strong> hardware-accelerated Windows webcam with AI background bokeh blur — 100% local, zero cloud, no OBS required.
</p>

<p align="center">
  <a href="https://github.com/criticalstrike18/Android-cam/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/criticalstrike18/Android-cam/ci.yml?branch=main&label=CI" alt="CI Status" /></a>
  <a href="https://github.com/criticalstrike18/Android-cam/releases"><img src="https://img.shields.io/github/v/release/criticalstrike18/Android-cam?display_name=tag" alt="Latest Release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-blue.svg" alt="GPL-3.0 License" /></a>
  <img src="https://img.shields.io/badge/UI-Rust%20%2B%20Slint%201.9-00b8d4" alt="Rust + Slint 1.9" />
  <img src="https://img.shields.io/badge/protocol-awa--raw--v1%20(%3A8555)-10b981" alt="awa-raw-v1" />
</p>

<p align="center">
  <img src="assets/screenshots/desktop-live.png" width="68%" alt="AWC Desktop Slint UI streaming live 4K30 HEVC" />
  &nbsp;&nbsp;
  <img src="assets/screenshots/android-app.png" width="21%" alt="AWA Android app live preview" />
</p>

---

## Architecture

```text
Android Phone (android/ — AWA v1.2.0)
  Camera2 (HQ Spectra ISP, 50Hz/AUTO antibanding, EIS off)
    -> MediaCodec InputSurface (OMX.qcom QTI-LL-CBR, B=0, GOP=2s, HEVC default)
    -> awa-raw-v1 framed TCP (:8555, 1 MB buffers, 3-frame live-edge queue)
    -> HTTP/WS control plane (:8080)
          |
          v  USB (auto adb forward) or 5 GHz Wi-Fi
Windows PC (desktop/ — awc-gui.exe, Rust + Slint 1.9 / Skia)
  Raw TCP reader (ioctlsocket FIONREAD live-edge catch-up)
    -> NVDEC HW decode (nvcuda.dll + nvcuvid.dll, display_delay=0)
    -> Zero-copy CUDA-D3D11 VRAM interop (no D2H->H2D roundtrip)
    -> D3D11 HLSL pipeline: rotate (0/90/180/270), 4-tap supersample,
       full/BT.601 -> limited/BT.709 color normalization
    -> Optional Blur: NVIDIA Maxine GreenScreen m0 matte + Half-Res 4-level
       Dual-Kawase bokeh blur (8.1-8.8 ms matte+blur @ 4K30)
          |
          +--> Native Windows 11 IMFVirtualCamera ("AWC Camera", vcam/awc_mf_vcam.dll)
          |    Named Pipe IPC (\\.\pipe\AWC_MF_VCam_v1), bilinear NV12 scaler,
          |    landscape + portrait modes, recycled 4K buffer pool
          +--> Automatic fallback: OBS Virtual Camera (native NV12)
```

## Repository Structure

| Path | Component | Description |
| --- | --- | --- |
| [`android/`](android/) | **AWA** (Android) | Kotlin + Jetpack Compose direct Camera2 → MediaCodec streamer, unlocks front & rear `1440p30`/`4K30`, screen-off foreground service, `BootReceiver`, 10s idle auto-pause (**no root required**). |
| [`desktop/`](desktop/) | **AWC Desktop** (Windows) | Rust + Slint 1.9 (Skia) GUI + full CLI, NVDEC + CUDA-D3D11 interop, HLSL shaders, bokeh blur, and Inno Setup installer ([`desktop/installer/`](desktop/installer/)). |
| [`vcam/`](vcam/) | **AWC Camera** (MF DLL) | Win32 C++17 `IMFVirtualCamera` COM DLL (`awc_mf_vcam.dll`) + `install-vcam.ps1` exposing `AWC Camera` across Win32 and UWP apps with `Start`/`Stop` wake signaling. |
| [`docs/`](docs/) | **Documentation** | [`USB_SETUP.md`](docs/USB_SETUP.md) and full [`BENCHMARKS.md`](docs/BENCHMARKS.md). |
| [`.github/`](.github/) | **CI & Releases** | Automated cached builds (`ci.yml`), Inno Setup verification, tag-triggered GitHub Releases (`release.yml`), issue & PR templates. |

---

## Highlights

- **Up to `4K30` with `0` steady-state drops**: Unlocks front & rear `2560x1440` and `3840x2160` where sensor arrays support them; hardware HEVC default (`H.264` switchable) with Qualcomm low-latency CBR (`QTI-LL-CBR`).
- **Low heat & `0.0%` idle CPU**: Screen-off streaming via `StreamService`, 10-second camera auto-pause when no clients are attached, and optional 10-minute `AWC Camera` consumer-idle disconnect (`--idle-timeout-secs 600`) with automatic wake on camera open (**never touches USB charging**).
- **Zero-copy GPU pipeline**: Dynamically loads `nvcuda.dll` + `nvcuvid.dll` at runtime (graceful software fallback on non-NVIDIA PCs), copies NV12 directly in VRAM to D3D11 HLSL, and keeps `4K30` HEVC decode + GPU processing at **`5.0 ms/f`**.
- **Decoupled AI bokeh blur (`--blur`)**: Runs NVIDIA Maxine `GreenScreen m0` only for the temporal matte (~`7.8 ms` TensorRT) plus a half-res 4-level D3D11 Dual-Kawase bokeh blur (`14.2–14.9 ms/f` total @ `4K30`).
- **Universal Windows virtual camera**: Dedicated `IMFVirtualCamera` (`AWC Camera`) works in Teams, Google Meet, Zoom, Discord, Instagram, and Windows Camera, with automatic OBS Virtual Camera fallback.
- **Scriptable CLI & make-before-break failover**: Full headless control (`--status`, `--set`, `--headless`, `--save-frame`) and zero-gap USB ↔ Wi-Fi switching.

See [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md) for full Phase 1–5 and `v1.2.0` measurements (`-100%` idle CPU, `-93%` first-keyframe latency, `-89%` `4K30` decode+GPU time, `-76%` blur frame time, `+300%` front camera resolution) and honest hardware limits.

---

## Quick Start

### 1. Download & Install on Windows
Download the latest release from [GitHub Releases](https://github.com/criticalstrike18/Android-cam/releases):
- **Recommended — Setup Installer**: `AWC-Setup-v<version>-windows-x64.exe` (installs `AWC Desktop`, Start Menu/Desktop shortcuts, and optionally registers **`AWC Camera`** in Windows 11 Media Foundation in one step).
- **Portable (No Admin)**: `awc-windows-x64.zip` or standalone `awc-gui.exe` (run [`vcam/install-vcam.ps1`](vcam/install-vcam.ps1) in an Admin PowerShell later if you want `AWC Camera`).

> **Note:** Unsigned open-source binaries trigger Windows SmartScreen (*More info → Run anyway*) until EV code signing is added. AI background blur requires the NVIDIA Maxine Video Effects SDK `0.7.x`.

### 2. Install on Android
Install `awa-release.apk` from [GitHub Releases](https://github.com/criticalstrike18/Android-cam/releases) (or `adb install -r awa-release.apk`):

```powershell
adb install -r awa-release.apk
adb shell pm grant com.sjbtechnologies.awa android.permission.CAMERA
adb shell dumpsys deviceidle whitelist +com.sjbtechnologies.awa
adb shell am start -n com.sjbtechnologies.awa/.MainActivity
```

### 3. Connect
Follow [`docs/USB_SETUP.md`](docs/USB_SETUP.md) for USB (auto `adb forward`) or 5 GHz Wi-Fi setup.

---

## CLI Reference (`awc-gui.exe`)

```powershell
# Query phone settings & capabilities as JSON (auto-runs adb forward)
awc-gui.exe --status --mode usb

# Apply phone settings and exit
awc-gui.exe --set --mode usb --camera front --res 4k --codec h265 --rotation auto

# Stream headless 4K30 HEVC with NVIDIA GreenScreen m0 + Dual-Kawase blur
awc-gui.exe --headless --mode usb --camera front --res 4k --codec h265 --blur nvidia --blur-strength 0.7

# Capture one upright processed snapshot after 30 live frames
awc-gui.exe --headless --mode usb --camera front --res 4k --blur nvidia --save-frame out.ppm --duration-secs 12
```

| Flag | Values / Description |
| --- | --- |
| `--headless` | Stream directly to virtual camera with console `[Perf]` telemetry (no GUI). |
| `--status` / `--set` | Query `/settings` + `/features` JSON, or apply flags via `POST /settings` and exit. |
| `--duration-secs <N>` | Stop headless streaming after `N` seconds. |
| `--mode usb\|wifi` | Transport mode (default `usb`; auto-runs `adb forward`). |
| `--phone-ip <ip>` / `--wifi-ip <ip>` | Endpoint override and failover Wi-Fi address. |
| `--camera front\|back` | Select front or rear sensor. |
| `--res <preset\|WxH>` | `480p`, `720p`, `1080p`, `1440p`, `4k`, or even `WxH`. |
| `--fps <N>` | Target frame rate (`15`, `30`). |
| `--codec h264\|h265` | Hardware encoder codec (`h265` default on phone). |
| `--rotation <mode>` | `auto`, `0`, `90`, `180`, or `270`. |
| `--zoom <float>` / `--exposure <int>` | Clamped to device `/features` bounds. |
| `--flash on\|off` | Torch / flash LED toggle. |
| `--bitrate-kbps <int>` | Manual bitrate override (`0` = auto ladder). |
| `--vcam auto\|mf\|obs` | Force virtual camera backend (default `auto`). |
| `--blur off\|auto\|nvidia` | Background blur matte backend (default `off`). |
| `--blur-strength <0..1>` | Dual-Kawase bokeh strength (default `0.65`). |
| `--idle-timeout-secs <N>` | Disconnect phone after `N` seconds with no `AWC Camera` app active (default `600`; `0` disables). |
| `--save-frame <path.ppm>` | Save one full-res upright processed snapshot after 30 live frames. |

> **PowerShell scripting tip:** Run `adb start-server` before piping `awc-gui.exe --status --mode usb | Out-String` so a cold `adb` daemon does not hold stdout open.

---

## Root vs External Requirements

- **Android root required:** **None.** Every shipped feature runs on unrooted Android.
- **External / one-time setup:**
  - `AWC Camera` (`awc_mf_vcam.dll` + 10-min sleep/wake): Windows 11 + Admin install (handled automatically by `AWC-Setup-*.exe` or [`vcam/install-vcam.ps1`](vcam/install-vcam.ps1)).
  - OBS fallback: OBS Studio virtual camera registration.
  - Background blur (`--blur nvidia`): NVIDIA RTX GPU + Maxine Video Effects SDK `0.7.x`.
  - `NVDEC` + `CUDA-D3D11` interop: NVIDIA GPU + display driver (CPU fallback otherwise).
  - USB mode: `adb.exe` on `PATH` + USB Debugging authorized (Wi-Fi mode needs none).

---

## Building from Source

```powershell
# Desktop client (requires Rust stable + Windows SDK)
cd desktop && cargo build --release

# Virtual Camera COM DLL (x64 Native Tools Command Prompt)
cd vcam && cl /nologo /std:c++17 /O2 /EHsc /MT /LD /DUNICODE /D_UNICODE awc_mf_vcam.cpp /Fe:awc_mf_vcam.dll /link /DEF:awc_mf_vcam.def mf.lib mfplat.lib mfuuid.lib mfsensorgroup.lib ole32.lib advapi32.lib propsys.lib ksuser.lib

# Android APK (JDK 17 + Android SDK)
cd android && ./gradlew assembleDebug
```

## Releases

Push a version tag to trigger [`.github/workflows/release.yml`](.github/workflows/release.yml):

```powershell
git tag v1.2.0
git push origin v1.2.0
```

Publishes `AWC-Setup-v1.2.0-windows-x64.exe`, `awc-windows-x64.zip`, `awc-gui.exe`, and `awa-release.apk` with auto-generated release notes. Configure `ANDROID_KEYSTORE_BASE64`, `ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS`, and `ANDROID_KEY_PASSWORD` in repository secrets for signed release APKs (otherwise CI falls back to debug signing with a warning).

## Contributing & Security

- Contributions welcome — see [`CONTRIBUTING.md`](CONTRIBUTING.md).
- Report security issues privately — see [`SECURITY.md`](SECURITY.md).

## License

GNU General Public License v3.0. See [`LICENSE`](LICENSE). Originally forked from `soubhagyajit/Android-Webcam-Project` (GPL-3.0).

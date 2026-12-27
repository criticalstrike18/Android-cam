# Benchmarks & Technical Notes

Measured live on:
- **Phone**: Samsung Galaxy M51 (`SM-M515F`, Snapdragon 730G, unrooted Android API 36, USB)
- **PC**: Windows 11, NVIDIA GeForce RTX 3050 Laptop GPU (`NVDEC` + `CUDA-D3D11` interop)

## Summary Improvements (Baseline → v1.2.0)

| Metric | Baseline (Pre-Phase-1 / SW) | Final (Phase 5 / v1.2.0) | Change |
| --- | --- | --- | --- |
| Phone idle CPU (screen off, 0 clients) | `33.0%` | **`0.0%`** (10s auto-pause) | **`-100.0%`** |
| Steady-state `4K30` dropped frames | Stalled / `39` per 3s (OBS blur) | **`0`** (`init_skip` separated) | **`-100.0%`** |
| First-keyframe join latency (`4K30`) | `~1,181 ms` (RTSP `:8554`) | **`64–102 ms`** (`32–102 ms` all) | **`-93.0%`** (mid) |
| `4K30` HEVC decode + GPU pipeline | `69.02 ms/f` (CPU `openh264`) | **`5.02–9.75 ms/f`** (`interop=on`) | **`-89.3%`** (mid) |
| `4K30` H.264 decode + GPU pipeline | `69.02 ms/f` (CPU `openh264`) | **`4.91–10.23 ms/f`** (`interop=on`) | **`-89.0%`** (mid) |
| Background blur frame time | `59.98 ms/f` (OBS `2880x1800`) | **`14.20–14.90 ms/f`** (`4K30` `GreenScreen m0` + Dual-Kawase) | **`-76.3%`** |
| Blur pyramid top-level VRAM (P4 → P5) | `33.2 MB` (`full_rgb`) | **`8.3 MB`** (`half_rgb`) | **`-75.0%`** |
| PC 1-core CPU @ `4K30` HEVC (no blur) | `103.1%` (SW H.264) | **`35.6%`** | **`-65.5%`** |
| PC 1-core CPU @ `4K30` HEVC (+ blur) | `103.1%` (SW H.264, no blur) | **`51.9%`** | **`-49.7%`** |
| `4K30` desktop frame rate | `13.9–14.3 fps` (SW decode) | **`29.8–30.2 fps`** | **`+112.8%`** |
| Front camera max resolution | `1080p` (`2.07 MP`) | **`4K` (`8.29 MP`, `2160x3840`)** | **`+300.0%`** |
| `720p` H.264 / HEVC bitrate ceiling | `2.36 Mbps` (Baseline L10) | **`8.0 Mbps` H.264 / `5.0 Mbps` HEVC** | **`+239%` / `+112%`** |
| Android APK size | `23.48 MB` | **`21.41 MB`** | **`-8.8%`** |

## v1.2.0 Live Verification (Slint 1.9 Release Binary)

- **Binary size** (`opt-level = "s"`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `strip = true`): `20,809,728` bytes (`19.8 MB`).
- **`4K30` HEVC, blur off (`8s` headless USB)**:
  - `fps=30.1 dec_ms=0.31 gpu_ms=4.72 blur_ms=0.00 drop_stale=0 init_skip=21 src=2160x3840 color=full/bt601`
- **`4K30` HEVC, `--blur nvidia --blur-strength 0.7` (`12s` headless USB)**:
  - `fps=30.0 dec_ms=0.31 gpu_ms=6.53 blur_ms=8.06 drop_stale=0 init_skip=46 src=2160x3840 color=full/bt601`
  - Matte stage (`NvVFX GreenScreen m0`, `288x512`) profiled at `h265/cuda` `h2d=0.04 ms`, `run=7.82 ms`, `d2h=0.06 ms` (`98.7%` pure TensorRT compute).

## Background Blur: NVIDIA vs Non-NVIDIA

| Backend | Quality (Hair / Glasses) | RTX 3050 Cost | Vendor | Status |
| --- | --- | --- | --- | --- |
| **NVVideoEffects `GreenScreen m0` + Dual-Kawase** | Best (temporal state, low flicker) | `~8.1–8.8 ms` matte+blur (`14.2–14.9 ms` total @ `4K30`) | NVIDIA RTX + Maxine SDK `0.7.x` | **Implemented** |
| **Robust Video Matting (RVM MobileNetV3 ONNX/DirectML)** | Strong (continuous alpha matte, GPL-3.0) | `<5 ms` typical GPU (`~15 MB` model) | AMD / Intel / NVIDIA | Recommended non-NVIDIA path |
| **MediaPipe Selfie Segmentation** | Softer edges (`~250 KB` model) | Fastest on weak CPU/iGPU | Any | Lightweight fallback concept |

## Known Hardware & Verification Limits

- **Camera2 HAL control latency**: On Galaxy M51, `exposure`/`zoom` updates settle in `~294–332 ms` (`+8–9` frames) because Camera2 reports `android.request.pipelineMaxDepth = 8` (`267 ms` hardware floor).
- **Rear camera dim-light FPS**: M51 `Camera 0` exposes `[7, 30]` and `[15, 15]` (no fixed `[30, 30]`), so AE can lower framerate in very dim rooms. `Camera 1` (front) supports fixed `[30, 30]`.
- **`AWC Camera` end-to-end activation**: `awc_mf_vcam.dll` builds cleanly and passes all 4 COM export checks in CI, and ships inside `AWC-Setup-*-windows-x64.exe` + `install-vcam.ps1`. It requires Administrator privileges once to register in `HKLM`; until registered, `awc-gui.exe` falls back cleanly to **OBS Virtual Camera**.
- **Human-subject blur edge check**: Live `2160x3840` snapshots verified sharp raw detail/color and banding-free full-frame Dual-Kawase bokeh; hair/glasses cutout edges have not yet been visually inspected with a person in frame.

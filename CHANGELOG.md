# Changelog

All notable changes to Android-cam (`AWA` + `AWC Desktop` + `awc_mf_vcam.dll`) are documented here.

## [1.2.0] — 2026-12-27

### Added
- **Sotto-inspired Slint 1.9 Desktop UI (`awc-gui.exe`)**: Rebuilt the Windows client in pure Rust + Slint (`renderer-skia-opengl` + software fallback) using the obsidian zinc design tokens, Inter / Playfair Display / Consolas typography, animated sliding switches, segmented `Stream` / `Camera` / `Effects` tabs, custom precision sliders, and clean aspect-preserving live preview stage.
- **Sotto-style GitHub Release workflow**: Tag-triggered releases (`v*`, `desktop-v*`, `android-v*`) build and publish `awc-windows-x64.zip` (`awc-gui.exe` + `awc_mf_vcam.dll` + `install-vcam.ps1` + `awc.ico`), standalone `awc-gui.exe`, and `awa-release.apk` with auto-generated release notes and optional GitHub-Secrets keystore signing.
- **On-demand 10-minute camera sleep & instant wake**: `awc_mf_vcam.dll` signals `Start()` / `Stop()` over `\\.\pipe\AWC_MF_VCam_Ctrl_v1`; after `--idle-timeout-secs` (default `600`, `0` disables) with no app using `AWC Camera`, `awc-gui.exe` disconnects `:8555` so the phone releases Camera2 (`0.0%` CPU) and auto-wakes on next camera open (with `adb shell am start` cold-wake fallback).
- **Android `BootReceiver`**: Initializes lightweight idle `:8555` / `:8080` listeners after boot/update with camera off (`0.0%` CPU).
- **Redesigned AWA & AWC brand logos**: Original obsidian + electric-teal/emerald aperture-link icons across Android adaptive/round/monochrome/notification drawables, Windows PE `.ico`, window icon, and README/app headers.

### Changed
- **Public-readiness cleanup**: Removed `~118.7 MB` of stale prebuilt APKs/EXE from git tracking, replaced the old `ic_launcher-playstore.png`, scrubbed personal LAN IP/serial from tests and docs, and added env-var-driven Android release signing.
- **Release binary profile**: Enabled `opt-level = "s"`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, and `strip = true` in `CLIENT/awc-gui/Cargo.toml`.

## [1.1.0] — Phases 1–5
- Direct Camera2 -> MediaCodec (`OMX.qcom` `QTI-LL-CBR`, `B=0`, `GOP=2s`, HEVC default) over `awa-raw-v1` TCP (`:8555`), unlocking front & rear `1440p30` / `4K30`.
- Zero-copy `NVDEC` + `CUDA-D3D11` interop + D3D11 HLSL rotate/supersample/`full/BT.601 -> limited/BT.709` color normalization (`0` steady-state drops at 4K30).
- Dedicated Windows 11 `IMFVirtualCamera` (`AWC Camera`) COM DLL with bilinear NV12 scaling, portrait+landscape modes, and recycled 4K buffer pool.
- Decoupled NVIDIA Maxine `GreenScreen m0` matte + half-res 4-level Dual-Kawase bokeh blur (`14.20 ms/f` total @ 4K30 HEVC).
- Full scriptable CLI (`--headless`, `--status`, `--set`, `--blur`, `--vcam`, `--save-frame`, auto `adb forward`).

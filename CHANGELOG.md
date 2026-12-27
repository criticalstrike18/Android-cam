# Changelog

All notable changes to Android-cam (`AWA` + `AWC Desktop` + `awc_mf_vcam.dll`) are documented here.

## [0.1.0] — 2026-12-27

### Added
- **Sotto-inspired Slint 1.9 Desktop UI (`awc-gui.exe`)**: Rebuilt the Windows client in pure Rust + Slint (`renderer-skia-opengl` + software fallback) using obsidian zinc tokens, Inter / Playfair Display / Consolas typography, animated sliding switches, segmented `Stream` / `Camera` / `Effects` tabs, custom sliders, and aspect-preserving live preview.
- **Inno Setup 6 Windows Installer (`AWC-Setup-v*-windows-x64.exe`)**: One-click installer (`desktop/installer/awc-setup.iss`) bundling `awc-gui.exe`, `awc.ico`, `awc_mf_vcam.dll`, and `install-vcam.ps1` with optional `AWC Camera` Media Foundation registration, Desktop/Start Menu shortcuts, and clean uninstaller.
- **GitHub Release workflow & community templates**: Tag-triggered releases (`v*`, `desktop-v*`, `android-v*`) publishing installer, portable zip, standalone exe, and release APK, plus `CONTRIBUTING.md`, `SECURITY.md`, `.editorconfig`, `.gitattributes`, issue templates, and PR template.
- **On-demand 10-minute camera sleep & instant wake**: `awc_mf_vcam.dll` signals `Start()` / `Stop()` over `\\.\pipe\AWC_MF_VCam_Ctrl_v1`; after `--idle-timeout-secs` (default `600`, `0` disables) with no app using `AWC Camera`, `awc-gui.exe` disconnects `:8555` (`0.0%` CPU on phone) and auto-wakes on next camera open (with `adb shell am start` cold-wake fallback).
- **Android `BootReceiver`**: Initializes lightweight idle `:8555` / `:8080` listeners after boot/update with camera off (`0.0%` CPU).
- **Redesigned AWA & AWC brand logos**: Original obsidian + electric-teal/emerald aperture-link icons across Android adaptive/round/monochrome/notification drawables, Windows PE `.ico`, window/header icons, and README.

### Changed
- **Standardized repository layout**: Renamed `AWA/` → `android/`, `CLIENT/awc-gui/` → `desktop/`, `CLIENT/awc-vcam/` → `vcam/`, and organized docs under `docs/` (`USB_SETUP.md`, `BENCHMARKS.md`) and screenshots under `assets/screenshots/`.
- **Purged unneeded files & history bloat**: Removed dead `egui` UI files and uncompilable slider tests, `android/.idea/`, `CppProperties.json`, stale `QUICKSTART.md` / `USB_CONNECTION.md` / `STATUS.md`, unused `obs-virtualcam-module*.dll`, obsolete `awc.rc` / `awc_icon_64.rgba`, old `Screenshot_*` files, and `thumb.jpg`; replaced with fresh `v0.1.0` screenshots (LAN IP redacted).
- **Updated in-app API docs & signing**: Updated `HelpActivity.kt` and `help.html` from legacy RTSP `:8554` / old repo link to `awa-raw-v1` `:8555` and `criticalstrike18/Android-cam`; enabled env-var-driven Android release signing and Rust `lto = "fat"` + `strip = true` (`19.8 MB`).

## [1.1.0] — Phases 1–5
- Direct Camera2 -> MediaCodec (`OMX.qcom` `QTI-LL-CBR`, `B=0`, `GOP=2s`, HEVC default) over `awa-raw-v1` TCP (`:8555`), unlocking front & rear `1440p30` / `4K30`.
- Zero-copy `NVDEC` + `CUDA-D3D11` interop + D3D11 HLSL rotate/supersample/`full/BT.601 -> limited/BT.709` color normalization (`0` steady-state drops at 4K30).
- Dedicated Windows 11 `IMFVirtualCamera` (`AWC Camera`) COM DLL with bilinear NV12 scaling, portrait+landscape modes, and recycled 4K buffer pool.
- Decoupled NVIDIA Maxine `GreenScreen m0` matte + half-res 4-level Dual-Kawase bokeh blur (`14.20 ms/f` total @ 4K30 HEVC).
- Full scriptable CLI (`--headless`, `--status`, `--set`, `--blur`, `--vcam`, `--save-frame`, auto `adb forward`).

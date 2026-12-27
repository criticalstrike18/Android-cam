# Contributing to Android-cam

Thank you for contributing to **Android-cam** (`AWA` + `AWC Desktop` + `awc_mf_vcam.dll`).

## Repository Layout

| Directory | Component | Stack |
| --- | --- | --- |
| `android/` | `AWA` mobile transmitter | Kotlin, Jetpack Compose, Camera2, MediaCodec, Ktor |
| `desktop/` | `AWC Desktop` receiver + CLI | Rust, Slint 1.9 (Skia), NVDEC/CUDA-D3D11, HLSL |
| `vcam/` | `AWC Camera` virtual camera COM DLL | Win32 C++17, `IMFVirtualCamera` |
| `docs/` | Architecture, USB setup, and benchmarks | Markdown |
| `assets/` | Brand logos and screenshots | PNG |

## Development Workflow

1. Fork the repository and create a branch from `main` (e.g. `feat/my-change` or `fix/my-bug`).
2. Keep pull requests focused and scoped to one logical change.
3. Run the relevant checks (or push to let GitHub Actions verify them):
   - **Desktop**: `cd desktop && cargo test -- --skip test_mf_roundtrip && cargo build --release`
   - **Android**: `cd android && ./gradlew assembleDebug`
   - **Virtual Cam**: Build `vcam/awc_mf_vcam.cpp` with MSVC x64 and verify `DllGetClassObject`, `DllCanUnloadNow`, `DllRegisterServer`, and `DllUnregisterServer` exports.
4. Never commit prebuilt binaries (`.exe`, `.apk`, `.dll`), keystores (`.jks`, `.keystore`), IDE folders (`.idea/`, `.vs/`, `.vscode/`), or personal IP addresses / device serials.

## Pull Request Checklist

- Clear summary of what changed and why.
- Measured results for performance, latency, or GPU changes (device model, GPU, resolution, codec).
- Screenshots or frame comparisons for UI or blur changes.
- Zero warnings/regressions introduced in GitHub Actions CI.

## License

By contributing, you agree that your contributions will be licensed under the [GPL-3.0 License](LICENSE).

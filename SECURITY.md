# Security Policy

## Supported Versions

| Version | Supported |
| --- | --- |
| `0.1.x` | Yes |
| `< 0.1.0` | No |

## Reporting a Vulnerability

If you discover a security issue (for example, in the HTTP/WebSocket control plane, `awa-raw-v1` TCP parser, Named Pipe SDDL permissions, or installer script):

1. **Do not** open a public issue with exploit details.
2. Open a private GitHub Security Advisory via the **Security** tab of [`criticalstrike18/Android-cam`](https://github.com/criticalstrike18/Android-cam/security/advisories/new).
3. Include the affected component (`android/`, `desktop/`, or `vcam/`), version, reproduction steps, and expected impact.

## Security Model Notes

- `AWA` binds local HTTP (`:8080`) and raw video TCP (`:8555`) listeners for LAN/USB webcam streaming. Only expose them on trusted local networks or prefer USB (`adb forward` on `127.0.0.1`).
- `awc_mf_vcam.dll` uses an explicit SDDL on `\\.\pipe\AWC_MF_VCam_v1` and `\\.\pipe\AWC_MF_VCam_Ctrl_v1` so Windows Camera Frame Server (`LOCAL SERVICE`) can connect without granting broad remote access.
- Release APKs should be signed with a private keystore stored only in GitHub Actions Secrets (`ANDROID_KEYSTORE_*`), never committed to git.

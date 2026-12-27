# USB & Wi-Fi Connection Guide

USB (`adb forward`) is the recommended transport for **Android-cam**: it delivers the lowest latency, zero Wi-Fi jitter, and full `4K30` headroom while keeping the phone powered.

---

## 1. Enable USB Debugging on Android

1. Open **Settings → About Phone** and tap **Build Number** 7 times.
2. Go to **Settings → Developer Options** and enable **USB Debugging**.
3. Connect the phone to your PC using a USB data cable and tap **Allow** (*Always allow from this computer*).

## 2. Prevent Doze from Killing Idle Listeners

Run once (or choose **App info → Battery → Unrestricted** on Android):

```powershell
adb shell dumpsys deviceidle whitelist +com.sjbtechnologies.awa
```

## 3. Forward Ports (Automatic or Manual)

`awc-gui.exe` automatically runs `adb forward` on `--mode usb` (pinned to the USB serial so Wi-Fi ADB can stay attached simultaneously).

To forward manually:

```powershell
adb start-server
adb forward tcp:8080 tcp:8080   # HTTP / WebSocket control plane
adb forward tcp:8555 tcp:8555   # awa-raw-v1 framed video stream
```

Verify from the CLI:

```powershell
awc-gui.exe --status --mode usb
```

## 4. Wi-Fi Mode & Automatic Failover

1. Connect both the phone and PC to the same 5 GHz Wi-Fi network.
2. Read the IP displayed at the top of `AWA` on your phone (e.g. `192.168.1.100`).
3. In **AWC Desktop → Stream**, choose **Wi-Fi**, enter the phone IP, and click **Connect** (or pass `--mode wifi --phone-ip <ip>`).
4. Leave **Auto Wi-Fi failover** enabled with your phone's Wi-Fi IP set as fallback for make-before-break USB ↔ Wi-Fi cutovers.

## 5. Power & Heat Notes

- When zero video clients are connected and the on-device preview is detached for 10 seconds, `AWA` pauses Camera2/ISP/encoder to **`0.0%` CPU** and resumes immediately when a client connects.
- When using `AWC Camera` (`awc_mf_vcam.dll`), `awc-gui.exe` disconnects `:8555` after `--idle-timeout-secs` (default `600` = 10 minutes; `0` disables) whenever no app holds the virtual camera open.
- USB charging is **never** modified or cut off.

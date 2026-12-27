//! Shared CLI argument parsing and validation helpers for `awc-gui`.
//!
//! Kept pure inside the library crate so unit tests cover presets, clamping,
//! and JSON payload generation without spawning GUI or network stacks.

use serde_json::{Map, Number, Value};

use crate::stream::nvvfx::BlurMode;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CliArgs {
    pub help: bool,
    pub headless: bool,
    pub status: bool,
    pub set_only: bool,
    pub phone_ip: Option<String>,
    pub wifi_ip: Option<String>,
    pub mode: Option<String>,
    pub duration_secs: Option<u64>,
    pub camera: Option<String>,
    pub resolution: Option<String>,
    pub fps: Option<u32>,
    pub codec: Option<String>,
    pub rotation: Option<String>,
    pub zoom: Option<f32>,
    pub exposure: Option<i32>,
    pub flash: Option<bool>,
    pub bitrate_kbps: Option<i32>,
    pub vcam: Option<String>,
    pub blur: Option<BlurMode>,
    pub blur_strength: Option<f32>,
    pub save_frame: Option<String>,
    pub idle_timeout_secs: Option<u64>,
}

impl CliArgs {
    pub fn has_phone_settings(&self) -> bool {
        self.camera.is_some()
            || self.resolution.is_some()
            || self.fps.is_some()
            || self.codec.is_some()
            || self.rotation.is_some()
            || self.zoom.is_some()
            || self.exposure.is_some()
            || self.flash.is_some()
            || self.bitrate_kbps.is_some()
    }

    pub fn to_settings_json(&self) -> Value {
        let mut m = Map::new();
        if let Some(ref c) = self.camera {
            m.insert("camera".into(), Value::String(c.clone()));
        }
        if let Some(ref r) = self.resolution {
            m.insert("resolution_str".into(), Value::String(r.clone()));
        }
        if let Some(f) = self.fps {
            m.insert("fps".into(), Value::Number(Number::from(f)));
        }
        if let Some(ref vc) = self.codec {
            m.insert("video_codec".into(), Value::String(vc.clone()));
        }
        if let Some(ref rot) = self.rotation {
            m.insert("rotation".into(), Value::String(rot.clone()));
        }
        if let Some(z) = self.zoom {
            if let Some(n) = Number::from_f64(z as f64) {
                m.insert("zoom".into(), Value::Number(n));
            }
        }
        if let Some(e) = self.exposure {
            m.insert("exposure_index".into(), Value::Number(Number::from(e)));
        }
        if let Some(fl) = self.flash {
            m.insert("flash".into(), Value::Bool(fl));
        }
        if let Some(bk) = self.bitrate_kbps {
            m.insert("bitrate_kbps".into(), Value::Number(Number::from(bk)));
        }
        Value::Object(m)
    }
}

pub fn clamp_blur_strength(v: f32) -> f32 {
    if v.is_nan() {
        0.65
    } else {
        v.clamp(0.0, 1.0)
    }
}

pub fn parse_bool_flag(s: &str) -> Result<bool, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Ok(true),
        "off" | "false" | "0" | "no" => Ok(false),
        other => Err(format!("invalid boolean '{other}' (expected on|off|true|false)")),
    }
}

/// Normalizes resolution presets (`480p`, `720p`, `1080p`, `1440p`, `4k`, `WxH`).
pub fn parse_resolution_preset(s: &str) -> Result<String, String> {
    let clean = s.trim().to_ascii_lowercase();
    let preset = match clean.as_str() {
        "480p" | "p480" => Some("640x480"),
        "720p" | "p720" => Some("1280x720"),
        "1080p" | "p1080" | "fhd" => Some("1920x1080"),
        "1440p" | "p1440" | "2k" | "qhd" => Some("2560x1440"),
        "4k" | "2160p" | "p2160" | "uhd" => Some("3840x2160"),
        _ => None,
    };
    if let Some(p) = preset {
        return Ok(p.to_string());
    }
    if let Some((w_s, h_s)) = clean.split_once('x') {
        let w = w_s.parse::<u32>().map_err(|_| format!("invalid width in '{s}'"))?;
        let h = h_s.parse::<u32>().map_err(|_| format!("invalid height in '{s}'"))?;
        if w > 0 && h > 0 && w % 2 == 0 && h % 2 == 0 {
            return Ok(format!("{w}x{h}"));
        }
        return Err(format!("resolution '{s}' must have positive even dimensions"));
    }
    Err(format!(
        "unknown resolution '{s}' (expected 480p|720p|1080p|1440p|4k or WxH)"
    ))
}

pub fn parse_cli_args(args: &[String]) -> Result<CliArgs, String> {
    let mut out = CliArgs::default();
    let mut idx = 1usize;

    let take_val = |flag: &str, inline: Option<&str>, idx: &mut usize| -> Result<String, String> {
        if let Some(v) = inline {
            return Ok(v.to_string());
        }
        *idx += 1;
        args.get(*idx)
            .cloned()
            .ok_or_else(|| format!("missing value for {flag}"))
    };

    while idx < args.len() {
        let raw = args[idx].as_str();
        let (flag, inline) = match raw.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v)),
            _ => (raw, None),
        };
        match flag {
            "--help" | "-h" => out.help = true,
            "--headless" => out.headless = true,
            "--status" => out.status = true,
            "--set" => out.set_only = true,
            "--phone-ip" => out.phone_ip = Some(take_val(flag, inline, &mut idx)?),
            "--wifi-ip" => out.wifi_ip = Some(take_val(flag, inline, &mut idx)?),
            "--mode" => {
                let v = take_val(flag, inline, &mut idx)?.to_ascii_lowercase();
                if v != "usb" && v != "wifi" {
                    return Err(format!("invalid --mode '{v}' (expected usb|wifi)"));
                }
                out.mode = Some(v);
            }
            "--duration-secs" => {
                let v = take_val(flag, inline, &mut idx)?;
                out.duration_secs = Some(
                    v.parse::<u64>()
                        .map_err(|_| format!("invalid --duration-secs '{v}'"))?,
                );
            }
            "--camera" => {
                let v = take_val(flag, inline, &mut idx)?.to_ascii_lowercase();
                if v != "front" && v != "back" {
                    return Err(format!("invalid --camera '{v}' (expected front|back)"));
                }
                out.camera = Some(v);
            }
            "--res" | "--resolution" => {
                let v = take_val(flag, inline, &mut idx)?;
                out.resolution = Some(parse_resolution_preset(&v)?);
            }
            "--fps" => {
                let v = take_val(flag, inline, &mut idx)?;
                out.fps = Some(v.parse::<u32>().map_err(|_| format!("invalid --fps '{v}'"))?);
            }
            "--codec" => {
                let v = take_val(flag, inline, &mut idx)?.to_ascii_lowercase();
                match v.as_str() {
                    "h264" | "avc" => out.codec = Some("h264".to_string()),
                    "h265" | "hevc" => out.codec = Some("h265".to_string()),
                    _ => return Err(format!("invalid --codec '{v}' (expected h264|h265)")),
                }
            }
            "--rotation" => {
                let v = take_val(flag, inline, &mut idx)?.to_ascii_lowercase();
                if !matches!(v.as_str(), "auto" | "0" | "90" | "180" | "270") {
                    return Err(format!("invalid --rotation '{v}' (expected auto|0|90|180|270)"));
                }
                out.rotation = Some(v);
            }
            "--zoom" => {
                let v = take_val(flag, inline, &mut idx)?;
                out.zoom = Some(v.parse::<f32>().map_err(|_| format!("invalid --zoom '{v}'"))?);
            }
            "--exposure" => {
                let v = take_val(flag, inline, &mut idx)?;
                out.exposure = Some(
                    v.parse::<i32>()
                        .map_err(|_| format!("invalid --exposure '{v}'"))?,
                );
            }
            "--flash" => {
                let v = take_val(flag, inline, &mut idx)?;
                out.flash = Some(parse_bool_flag(&v)?);
            }
            "--bitrate-kbps" => {
                let v = take_val(flag, inline, &mut idx)?;
                out.bitrate_kbps = Some(
                    v.parse::<i32>()
                        .map_err(|_| format!("invalid --bitrate-kbps '{v}'"))?,
                );
            }
            "--vcam" => {
                let v = take_val(flag, inline, &mut idx)?.to_ascii_lowercase();
                if !matches!(v.as_str(), "auto" | "mf" | "obs") {
                    return Err(format!("invalid --vcam '{v}' (expected auto|mf|obs)"));
                }
                out.vcam = Some(v);
            }
            "--blur" => {
                let v = take_val(flag, inline, &mut idx)?;
                out.blur = Some(BlurMode::parse(&v)?);
            }
            "--blur-strength" => {
                let v = take_val(flag, inline, &mut idx)?;
                let parsed = v
                    .parse::<f32>()
                    .map_err(|_| format!("invalid --blur-strength '{v}'"))?;
                out.blur_strength = Some(clamp_blur_strength(parsed));
            }
            "--save-frame" => out.save_frame = Some(take_val(flag, inline, &mut idx)?),
            "--idle-timeout-secs" => {
                let v = take_val(flag, inline, &mut idx)?;
                out.idle_timeout_secs = Some(
                    v.parse::<u64>()
                        .map_err(|_| format!("invalid --idle-timeout-secs '{v}'"))?,
                );
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        idx += 1;
    }

    Ok(out)
}

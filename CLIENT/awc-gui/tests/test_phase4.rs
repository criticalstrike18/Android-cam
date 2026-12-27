use std::mem::size_of;

use awc_gui::core::cli::{clamp_blur_strength, parse_bool_flag, parse_cli_args, parse_resolution_preset};
use awc_gui::stream::gpu_proc::matte_dims_for;
use awc_gui::stream::nvvfx::{BlurMode, NvCVImage};

#[test]
fn nvcvimage_layout_matches_win64_abi() {
    assert_eq!(size_of::<NvCVImage>(), 64);
}

#[test]
fn blur_mode_parsing() {
    assert_eq!(BlurMode::parse("off").unwrap(), BlurMode::Off);
    assert_eq!(BlurMode::parse("AUTO").unwrap(), BlurMode::Auto);
    assert_eq!(BlurMode::parse("nvidia").unwrap(), BlurMode::Nvidia);
    assert_eq!(BlurMode::parse("maxine").unwrap(), BlurMode::Nvidia);
    assert!(BlurMode::parse("bogus").is_err());
}

#[test]
fn resolution_presets_and_validation() {
    assert_eq!(parse_resolution_preset("480p").unwrap(), "640x480");
    assert_eq!(parse_resolution_preset("720p").unwrap(), "1280x720");
    assert_eq!(parse_resolution_preset("1080p").unwrap(), "1920x1080");
    assert_eq!(parse_resolution_preset("1440p").unwrap(), "2560x1440");
    assert_eq!(parse_resolution_preset("4K").unwrap(), "3840x2160");
    assert_eq!(parse_resolution_preset("1920x1080").unwrap(), "1920x1080");
    assert!(parse_resolution_preset("123x456").is_err());
    assert!(parse_resolution_preset("8k").is_err());
}

#[test]
fn blur_strength_clamping() {
    assert_eq!(clamp_blur_strength(-0.5), 0.0);
    assert_eq!(clamp_blur_strength(0.7), 0.7);
    assert_eq!(clamp_blur_strength(2.5), 1.0);
    assert_eq!(clamp_blur_strength(f32::NAN), 0.65);
}

#[test]
fn cli_flags_and_json_payload() {
    let args = vec![
        "awc-gui.exe",
        "--headless",
        "--mode=usb",
        "--camera",
        "front",
        "--res",
        "4k",
        "--codec",
        "hevc",
        "--fps",
        "30",
        "--rotation",
        "auto",
        "--zoom",
        "1.5",
        "--exposure",
        "-2",
        "--flash",
        "on",
        "--bitrate-kbps",
        "30000",
        "--vcam",
        "mf",
        "--blur",
        "nvidia",
        "--blur-strength",
        "1.4",
        "--save-frame",
        "out.ppm",
        "--idle-timeout-secs",
        "600",
    ]
    .into_iter()
    .map(String::from)
    .collect::<Vec<_>>();

    let parsed = parse_cli_args(&args).unwrap();
    assert!(parsed.headless);
    assert!(parsed.has_phone_settings());
    assert_eq!(parsed.mode.as_deref(), Some("usb"));
    assert_eq!(parsed.camera.as_deref(), Some("front"));
    assert_eq!(parsed.resolution.as_deref(), Some("3840x2160"));
    assert_eq!(parsed.codec.as_deref(), Some("h265"));
    assert_eq!(parsed.vcam.as_deref(), Some("mf"));
    assert_eq!(parsed.blur, Some(BlurMode::Nvidia));
    assert_eq!(parsed.blur_strength, Some(1.0));
    assert_eq!(parsed.save_frame.as_deref(), Some("out.ppm"));
    assert_eq!(parsed.idle_timeout_secs, Some(600));
    assert!(parse_bool_flag("on").unwrap());
    assert!(!parse_bool_flag("off").unwrap());

    let j = parsed.to_settings_json();
    assert_eq!(j["camera"], "front");
    assert_eq!(j["resolution_str"], "3840x2160");
    assert_eq!(j["video_codec"], "h265");
    assert_eq!(j["fps"], 30);
    assert_eq!(j["exposure_index"], -2);
    assert_eq!(j["flash"], true);
    assert_eq!(j["bitrate_kbps"], 30000);
}

#[test]
fn matte_dims_respect_orientation() {
    assert_eq!(matte_dims_for(3840, 2160), (512, 288));
    assert_eq!(matte_dims_for(2160, 3840), (288, 512));
}

use std::mem::size_of;

use awc_gui::stream::gpu_proc::{
    rgb_to_bt709_limited, rotate_uv, rotation_code, yuv_to_rgb,
};
use awc_gui::stream::nvdec::{
    CuVideoFormat, CudaMemcpy2D, CuvidDecodeCreateInfo, CuvidParserParams, CuvidProcParams,
    CuvidSourceDataPacket, VideoColorInfo,
};

#[test]
fn nvdec_abi_sizes_match_windows_x64() {
    assert_eq!(size_of::<CuVideoFormat>(), 64);
    assert_eq!(size_of::<CuvidDecodeCreateInfo>(), 112);
    assert_eq!(size_of::<CuvidParserParams>(), 136);
    assert_eq!(size_of::<CuvidSourceDataPacket>(), 24);
    assert_eq!(size_of::<CuvidProcParams>(), 264);
    assert_eq!(size_of::<CudaMemcpy2D>(), 128);
}

#[test]
fn rotation_uv_maps_clockwise_corners() {
    assert_eq!(rotate_uv(0.0, 0.0, 0), (0.0, 0.0));
    assert_eq!(rotate_uv(1.0, 0.0, 90), (0.0, 0.0));
    assert_eq!(rotate_uv(1.0, 1.0, 90), (1.0, 0.0));
    assert_eq!(rotate_uv(0.0, 0.0, 180), (1.0, 1.0));
    assert_eq!(rotate_uv(0.0, 1.0, 270), (0.0, 0.0));
    assert_eq!(rotation_code(0), 0);
    assert_eq!(rotation_code(90), 1);
    assert_eq!(rotation_code(180), 2);
    assert_eq!(rotation_code(270), 3);
}

#[test]
fn color_pipeline_bt601_full_to_bt709_limited_roundtrip() {
    let bt601_full = VideoColorInfo {
        full_range: true,
        color_primaries: 5,
        transfer_characteristics: 6,
        matrix_coefficients: 5,
    };
    let bt709_lim = VideoColorInfo {
        full_range: false,
        color_primaries: 1,
        transfer_characteristics: 1,
        matrix_coefficients: 1,
    };

    for rgb in [
        [0.0f32, 0.0, 0.0],
        [1.0, 1.0, 1.0],
        [1.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, 0.0, 1.0],
        [0.76, 0.57, 0.48],
    ] {
        // Encode RGB into full-range BT.601 (matching OMX.qcom SPS VUI).
        let y601 = 0.299 * rgb[0] + 0.587 * rgb[1] + 0.114 * rgb[2];
        let u601 = (rgb[2] - y601) / (2.0 * (1.0 - 0.114)) + 0.5;
        let v601 = (rgb[0] - y601) / (2.0 * (1.0 - 0.299)) + 0.5;

        let dec_rgb = yuv_to_rgb(y601, u601, v601, bt601_full);
        let out_yuv709 = rgb_to_bt709_limited(dec_rgb);
        let rt_rgb = yuv_to_rgb(out_yuv709[0], out_yuv709[1], out_yuv709[2], bt709_lim);

        for ch in 0..3 {
            let err = (rt_rgb[ch] - rgb[ch]).abs();
            assert!(err < 0.015, "rgb={rgb:?} ch={ch} rt={rt_rgb:?} err={err}");
        }
    }
}

#[test]
fn black_and_white_hit_exact_limited_range_levels() {
    let black = rgb_to_bt709_limited([0.0, 0.0, 0.0]);
    let white = rgb_to_bt709_limited([1.0, 1.0, 1.0]);
    assert!((black[0] - 16.0 / 255.0).abs() < 1e-4);
    assert!((white[0] - 235.0 / 255.0).abs() < 1e-4);
    assert!((black[1] - 128.0 / 255.0).abs() < 1e-4);
    assert!((black[2] - 128.0 / 255.0).abs() < 1e-4);
}

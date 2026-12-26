use awc_gui::stream::pipeline::{rotate_nv12, rotated_dims};
use awc_gui::stream::raw_client::{
    parse_frame_header, parse_session_header, split_annexb_nalus, RAW_FLAG_KEYFRAME,
};
use awc_gui::stream::rtsp_client::RtspCodec;

#[test]
fn parses_valid_session_headers() {
    let hdr_h264 = [b'A', b'W', b'A', b'V', 1, 0, 2, 0, 0x0F, 0x00, 0x08, 0x70];
    let info = parse_session_header(&hdr_h264).unwrap();
    assert_eq!(info.codec, RtspCodec::H264);
    assert_eq!(info.rotation_deg, 180);
    assert_eq!(info.width, 3840);
    assert_eq!(info.height, 2160);

    let hdr_hevc = [b'A', b'W', b'A', b'V', 1, 1, 3, 0, 0x05, 0x00, 0x02, 0xD0];
    let info2 = parse_session_header(&hdr_hevc).unwrap();
    assert_eq!(info2.codec, RtspCodec::H265);
    assert_eq!(info2.rotation_deg, 270);
    assert_eq!(info2.width, 1280);
    assert_eq!(info2.height, 720);
}

#[test]
fn rejects_bad_session_headers() {
    assert!(parse_session_header(&[0; 12]).is_err());
    assert!(parse_session_header(&[b'A', b'W', b'A', b'V', 9, 0, 0, 0, 5, 0, 2, 0]).is_err());
    assert!(parse_session_header(&[b'A', b'W', b'A', b'V', 1, 7, 0, 0, 5, 0, 2, 0]).is_err());
    assert!(parse_session_header(&[b'A', b'W', b'A', b'V', 1, 0, 0, 0, 0, 0, 2, 0]).is_err());
}

#[test]
fn parses_frame_header_and_bounds_size() {
    let mut hdr = [0u8; 16];
    hdr[0..8].copy_from_slice(&1_234_567u64.to_be_bytes());
    hdr[8] = RAW_FLAG_KEYFRAME;
    hdr[9] = 1; // 90 deg
    hdr[12..16].copy_from_slice(&65_536u32.to_be_bytes());
    let fh = parse_frame_header(&hdr).unwrap();
    assert_eq!(fh.pts_us, 1_234_567);
    assert_eq!(fh.flags, RAW_FLAG_KEYFRAME);
    assert_eq!(fh.rotation_deg, 90);
    assert_eq!(fh.size, 65_536);

    hdr[12..16].copy_from_slice(&0u32.to_be_bytes());
    assert!(parse_frame_header(&hdr).is_err());
    hdr[12..16].copy_from_slice(&(9_000_000u32).to_be_bytes());
    assert!(parse_frame_header(&hdr).is_err());
}

#[test]
fn splits_mixed_annexb_start_codes() {
    let stream = [
        0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, // SPS (4-byte sc)
        0, 0, 1, 0x68, 0xCE, 0x38,          // PPS (3-byte sc)
        0, 0, 0, 1, 0x65, 0x88,             // IDR
    ];
    let nalus = split_annexb_nalus(&stream);
    assert_eq!(nalus.len(), 3);
    assert_eq!(nalus[0], vec![0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28]);
    assert_eq!(nalus[1], vec![0, 0, 0, 1, 0x68, 0xCE, 0x38]);
    assert_eq!(nalus[2], vec![0, 0, 0, 1, 0x65, 0x88]);
}

#[test]
fn rotates_nv12_all_angles() {
    // 4x2 Y + 2x1 interleaved UV
    let src = vec![
        1, 2, 3, 4,
        5, 6, 7, 8,
        10, 20, 30, 40,
    ];
    assert_eq!(rotated_dims(4, 2, 0), (4, 2));
    assert_eq!(rotated_dims(4, 2, 90), (2, 4));
    assert_eq!(rotated_dims(4, 2, 180), (4, 2));
    assert_eq!(rotated_dims(4, 2, 270), (2, 4));

    let mut dst = Vec::new();
    rotate_nv12(&src, 4, 2, 90, &mut dst);
    assert_eq!(dst[..8], [5, 1, 6, 2, 7, 3, 8, 4]);
    assert_eq!(dst[8..], [10, 20, 30, 40]);

    rotate_nv12(&src, 4, 2, 180, &mut dst);
    assert_eq!(dst[..8], [8, 7, 6, 5, 4, 3, 2, 1]);
    assert_eq!(dst[8..], [30, 40, 10, 20]);

    rotate_nv12(&src, 4, 2, 270, &mut dst);
    assert_eq!(dst[..8], [4, 8, 3, 7, 2, 6, 1, 5]);
    assert_eq!(dst[8..], [30, 40, 10, 20]);
}

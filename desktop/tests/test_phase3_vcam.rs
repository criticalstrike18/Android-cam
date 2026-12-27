use std::sync::atomic::AtomicBool;

use awc_gui::platform::mf_vcam::{
    AwcFrameHeader, LatestFrameSlot, AWC_FRAME_HEADER_BYTES, AWC_FRAME_MAGIC,
};

#[test]
fn awcf_frame_header_roundtrip_is_24_bytes() {
    let hdr = AwcFrameHeader {
        width: 3840,
        height: 2160,
        pts_100ns: 0x0102_0304_0506_0708,
    };
    let raw = hdr.to_bytes();
    assert_eq!(raw.len(), AWC_FRAME_HEADER_BYTES);
    assert_eq!(&raw[0..4], AWC_FRAME_MAGIC);
    let parsed = AwcFrameHeader::from_bytes(&raw).expect("valid AWCF header");
    assert_eq!(parsed, hdr);
}

#[test]
fn awcf_frame_header_rejects_bad_magic_and_version() {
    let mut bad_magic = AwcFrameHeader {
        width: 1280,
        height: 720,
        pts_100ns: 1,
    }
    .to_bytes();
    bad_magic[0] = b'X';
    assert!(AwcFrameHeader::from_bytes(&bad_magic).is_err());

    let mut bad_ver = AwcFrameHeader {
        width: 1280,
        height: 720,
        pts_100ns: 1,
    }
    .to_bytes();
    bad_ver[4] = 9;
    assert!(AwcFrameHeader::from_bytes(&bad_ver).is_err());
}

#[test]
fn latest_frame_slot_overwrites_stale_without_blocking() {
    let slot = LatestFrameSlot::new();
    let running = AtomicBool::new(true);
    slot.publish(1u32);
    slot.publish(2u32);
    slot.publish(3u32);
    assert_eq!(slot.overwritten.load(std::sync::atomic::Ordering::Relaxed), 2);
    assert_eq!(slot.take_wait(&running), Some(3u32));
}

//! WiFi oracle: same 4s decode check as test_live_4k but over WiFi (no ADB forwards).
//! Phone must be on WiFi ADB (set `AWC_WIFI_IP`, defaults to 192.168.1.100) with AWA streaming.
//! Run with: cargo test --test test_live_wifi -- --ignored --nocapture
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use awc_gui::core::state::SharedAppState;
use awc_gui::stream::stream_worker;

fn wifi_ip() -> String {
    std::env::var("AWC_WIFI_IP").unwrap_or_else(|_| "192.168.1.100".to_string())
}

#[test]
#[ignore = "requires phone on WiFi (set AWC_WIFI_IP) with AWA streaming"]
fn test_live_wifi_streaming_realtime() {
    let ip = wifi_ip();
    println!("\n==========================================================================");
    println!("  TESTING LIVE STREAMING OVER WIFI ({ip})");
    println!("==========================================================================\n");

    let state = Arc::new(Mutex::new(SharedAppState {
        connected: true,
        phone_ip: ip,
        ..Default::default()
    }));
    let running = Arc::new(AtomicBool::new(true));
    let frames_counter = Arc::new(AtomicU64::new(0));
    let (preview_tx, preview_rx) = sync_channel(2);

    let state_clone = state.clone();
    let running_clone = running.clone();
    let frames_clone = frames_counter.clone();

    let worker_handle = std::thread::spawn(move || {
        stream_worker(state_clone, running_clone, frames_clone, preview_tx);
    });

    let mut last_dims = (0usize, 0usize);
    let mut preview_count = 0u64;
    let t0 = Instant::now();

    while t0.elapsed() < Duration::from_millis(4000) {
        if let Ok(frame) = preview_rx.recv_timeout(Duration::from_millis(100)) {
            last_dims = (frame.width, frame.height);
            preview_count += 1;
        }
    }

    running.store(false, Ordering::SeqCst);
    let _ = worker_handle.join();

    let total_decoded = frames_counter.load(Ordering::Relaxed);
    println!(">>> Results:");
    println!("  Total frames processed: {}", total_decoded);
    println!("  Preview frames rendered: {}", preview_count);
    println!("  Preview frame dimensions: {}x{}", last_dims.0, last_dims.1);

    assert!(total_decoded >= 20, "Expected at least 20 frames, got {}", total_decoded);
    println!("\n==========================================================================");
    println!("  WIFI STREAMING TEST PASSED SUCCESSFULLY!");
    println!("==========================================================================\n");
}

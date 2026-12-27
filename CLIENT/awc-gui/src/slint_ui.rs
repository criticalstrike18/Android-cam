use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode};

use crate::core::config::DEFAULT_PHONE_IP;
use crate::core::state::{PreviewFrame, SharedAppState, StreamStage};
use crate::platform::adb::run_adb_forward;

slint::include_modules!();

pub fn run_gui(
    state: Arc<Mutex<SharedAppState>>,
    preview_rx: Receiver<PreviewFrame>,
) -> Result<(), slint::PlatformError> {
    let win = AwcWindow::new()?;

    // Seed initial UI state from CLI overrides / defaults.
    {
        let s = state.lock().unwrap();
        win.set_connection_mode(SharedString::from(s.connection_mode.as_str()));
        win.set_phone_ip(SharedString::from(s.phone_ip.as_str()));
        win.set_wifi_ip(SharedString::from(s.wifi_ip.as_str()));
        win.set_auto_failover(s.auto_fallback);
        win.set_vcam_backend(SharedString::from(
            s.vcam_backend.as_deref().unwrap_or("auto"),
        ));
        win.set_idle_timeout_secs(s.idle_timeout_secs as i32);
        win.set_blur_mode(SharedString::from(s.blur_mode.as_str()));
        win.set_blur_strength(s.blur_strength);
        win.set_blur_strength_text(SharedString::from(format!(
            "{:.0}%",
            s.blur_strength * 100.0
        )));
    }

    let forward_status = Arc::new(Mutex::new(String::new()));
    let zoom_drag: Arc<Mutex<Option<(f32, Instant)>>> = Arc::new(Mutex::new(None));
    let exp_drag: Arc<Mutex<Option<(i32, Instant)>>> = Arc::new(Mutex::new(None));

    // --- Transport & Virtual Camera Callbacks ---
    {
        let st = state.clone();
        let w_weak = win.as_weak();
        win.on_mode_selected(move |mode| {
            let m = mode.to_string();
            let mut s = st.lock().unwrap();
            s.connection_mode = m.clone();
            if m == "usb" {
                s.phone_ip = DEFAULT_PHONE_IP.to_string();
                s.switch_generation = s.switch_generation.wrapping_add(1);
                if let Some(w) = w_weak.upgrade() {
                    w.set_phone_ip(SharedString::from(DEFAULT_PHONE_IP));
                    w.set_status_msg(SharedString::from("Switched to USB (ADB)"));
                }
            } else {
                let target = s.wifi_ip.clone();
                if !target.is_empty() {
                    s.phone_ip = target.clone();
                    s.switch_generation = s.switch_generation.wrapping_add(1);
                }
                if let Some(w) = w_weak.upgrade() {
                    w.set_phone_ip(SharedString::from(target.as_str()));
                    w.set_status_msg(SharedString::from("Switched to Wi-Fi"));
                }
            }
        });
    }

    {
        let st = state.clone();
        let w_weak = win.as_weak();
        win.on_connect_clicked(move |ip| {
            let clean = ip.trim().to_string();
            if clean.is_empty() {
                return;
            }
            let mut s = st.lock().unwrap();
            s.phone_ip = clean.clone();
            if clean != DEFAULT_PHONE_IP {
                s.wifi_ip = clean.clone();
                s.connection_mode = "wifi".to_string();
            }
            s.switch_generation = s.switch_generation.wrapping_add(1);
            if let Some(w) = w_weak.upgrade() {
                w.set_status_msg(SharedString::from(format!("Connecting to {clean}...")));
            }
        });
    }

    {
        let st = state.clone();
        win.on_wifi_ip_edited(move |ip| {
            let clean = ip.trim().to_string();
            if !clean.is_empty() {
                if let Ok(mut s) = st.lock() {
                    s.wifi_ip = clean;
                }
            }
        });
    }

    {
        let fw = forward_status.clone();
        let w_weak = win.as_weak();
        win.on_forward_adb_clicked(move || {
            if let Some(w) = w_weak.upgrade() {
                w.set_status_msg(SharedString::from("Forwarding ADB ports..."));
            }
            let fw_c = fw.clone();
            thread::spawn(move || {
                let msg = match run_adb_forward() {
                    Ok(ok) => ok,
                    Err(e) => format!("ADB error: {e}"),
                };
                if let Ok(mut m) = fw_c.lock() {
                    *m = msg;
                }
            });
        });
    }

    {
        let st = state.clone();
        win.on_auto_failover_toggled(move |val| {
            if let Ok(mut s) = st.lock() {
                s.auto_fallback = val;
            }
        });
    }

    {
        let st = state.clone();
        let w_weak = win.as_weak();
        win.on_vcam_selected(move |pref| {
            let p = pref.to_string();
            if let Ok(mut s) = st.lock() {
                s.vcam_backend = if p == "auto" { None } else { Some(p.clone()) };
            }
            if let Some(w) = w_weak.upgrade() {
                w.set_vcam_backend(pref);
                w.set_status_msg(SharedString::from("VCam preference saved (applies on reconnect)"));
            }
        });
    }

    {
        let st = state.clone();
        let w_weak = win.as_weak();
        win.on_idle_timeout_selected(move |secs| {
            let clamped = secs.max(0) as u64;
            if let Ok(mut s) = st.lock() {
                s.idle_timeout_secs = clamped;
            }
            if let Some(w) = w_weak.upgrade() {
                w.set_idle_timeout_secs(clamped as i32);
            }
        });
    }

    // --- Camera Callbacks ---
    {
        let st = state.clone();
        win.on_camera_selected(move |side| {
            if let Ok(mut s) = st.lock() {
                s.pending_command = Some(format!("camera={side}"));
            }
        });
    }

    {
        let st = state.clone();
        win.on_codec_selected(move |c| {
            if let Ok(mut s) = st.lock() {
                s.pending_command = Some(format!("video_codec={c}"));
            }
        });
    }

    {
        let st = state.clone();
        win.on_resolution_selected(move |r| {
            if let Ok(mut s) = st.lock() {
                s.pending_command = Some(format!("resolution_str={r}"));
            }
        });
    }

    {
        let st = state.clone();
        win.on_rotation_selected(move |rot| {
            if let Ok(mut s) = st.lock() {
                s.pending_command = Some(format!("rotation={rot}"));
            }
        });
    }

    {
        let st = state.clone();
        let zd = zoom_drag.clone();
        let w_weak = win.as_weak();
        win.on_zoom_changed(move |val| {
            let rounded = (val * 10.0).round() / 10.0;
            if let Some(w) = w_weak.upgrade() {
                w.set_zoom_text(SharedString::from(format!("{rounded:.1}×")));
            }
            let should_send = {
                let mut g = zd.lock().unwrap();
                let now = Instant::now();
                let send = g
                    .map(|(_, t)| now.duration_since(t) >= Duration::from_millis(60))
                    .unwrap_or(true);
                if send {
                    *g = Some((rounded, now));
                } else if let Some((ref mut v, _)) = *g {
                    *v = rounded;
                }
                send
            };
            if should_send {
                if let Ok(mut s) = st.lock() {
                    s.pending_command = Some(format!("zoom={rounded:.1}"));
                }
            }
        });
    }

    {
        let st = state.clone();
        let ed = exp_drag.clone();
        let w_weak = win.as_weak();
        win.on_exposure_changed(move |val| {
            let idx = val.round() as i32;
            if let Some(w) = w_weak.upgrade() {
                let txt = if idx > 0 { format!("+{idx}") } else { format!("{idx}") };
                w.set_exposure_text(SharedString::from(txt));
            }
            let should_send = {
                let mut g = ed.lock().unwrap();
                let now = Instant::now();
                let send = g
                    .map(|(_, t)| now.duration_since(t) >= Duration::from_millis(60))
                    .unwrap_or(true);
                if send {
                    *g = Some((idx, now));
                } else if let Some((ref mut v, _)) = *g {
                    *v = idx;
                }
                send
            };
            if should_send {
                if let Ok(mut s) = st.lock() {
                    s.pending_command = Some(format!("exposure_index={idx}"));
                }
            }
        });
    }

    {
        let st = state.clone();
        win.on_flash_toggled(move |on| {
            if let Ok(mut s) = st.lock() {
                s.pending_command = Some(format!("flash={on}"));
            }
        });
    }

    // --- Effects Callbacks ---
    {
        let st = state.clone();
        let w_weak = win.as_weak();
        win.on_blur_mode_selected(move |mode| {
            let m = mode.to_string();
            if let Ok(mut s) = st.lock() {
                s.blur_mode = m.clone();
            }
            if let Some(w) = w_weak.upgrade() {
                w.set_blur_mode(mode);
            }
        });
    }

    {
        let st = state.clone();
        let w_weak = win.as_weak();
        win.on_blur_strength_changed(move |val| {
            let clamped = val.clamp(0.0, 1.0);
            if let Ok(mut s) = st.lock() {
                s.blur_strength = clamped;
            }
            if let Some(w) = w_weak.upgrade() {
                w.set_blur_strength_text(SharedString::from(format!("{:.0}%", clamped * 100.0)));
            }
        });
    }

    // --- 60 Hz UI Sync & Lock-Free Preview Frame Pump ---
    let timer = Timer::default();
    let w_weak = win.as_weak();
    let st_poll = state.clone();
    let fw_poll = forward_status;
    let zd_poll = zoom_drag;
    let ed_poll = exp_drag;

    timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
        let Some(w) = w_weak.upgrade() else {
            return;
        };

        // Drain bounded preview mailbox, keep only newest frame.
        let mut newest: Option<PreviewFrame> = None;
        while let Ok(f) = preview_rx.try_recv() {
            newest = Some(f);
        }
        if let Some(frame) = newest {
            let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                &frame.rgba,
                frame.width as u32,
                frame.height as u32,
            );
            w.set_preview_frame(Image::from_rgba8(buf));
            w.set_has_frame(true);
        }

        // Flush async ADB forward status message.
        if let Ok(mut fw_msg) = fw_poll.lock() {
            if !fw_msg.is_empty() {
                w.set_status_msg(SharedString::from(fw_msg.as_str()));
                fw_msg.clear();
            }
        }

        // Expire drag-local slider overrides after 400 ms so phone telemetry takes over.
        let zoom_override = zd_poll.lock().ok().and_then(|mut g| {
            if let Some((v, t)) = *g {
                if t.elapsed() < Duration::from_millis(400) {
                    return Some(v);
                }
                *g = None;
            }
            None
        });
        let exp_override = ed_poll.lock().ok().and_then(|mut g| {
            if let Some((v, t)) = *g {
                if t.elapsed() < Duration::from_millis(400) {
                    return Some(v);
                }
                *g = None;
            }
            None
        });

        let s = match st_poll.lock() {
            Ok(g) => g.clone(),
            Err(_) => return,
        };

        w.set_connected(s.connected);
        w.set_vcam_active(s.virtual_cam_active);
        w.set_vcam_label(SharedString::from(if s.virtual_cam_active {
            match s.vcam_backend.as_deref() {
                Some("mf") => "AWC Camera",
                Some("obs") => "OBS VCam",
                _ => "VCam Active",
            }
        } else {
            "VCam Standby"
        }));
        w.set_stage_label(SharedString::from(s.stream_stage.as_str()));
        w.set_fps_label(SharedString::from(
            if s.stream_stage == StreamStage::Live && s.fps > 0.0 {
                format!("{:.1} FPS", s.fps)
            } else {
                format!("{}...", s.stream_stage.as_str())
            },
        ));
        w.set_connection_mode(SharedString::from(s.connection_mode.as_str()));
        w.set_camera_side(SharedString::from(s.camera.as_str()));
        w.set_video_codec(SharedString::from(s.video_codec.as_str()));
        w.set_resolution(SharedString::from(s.resolution.as_str()));
        w.set_rotation(SharedString::from(s.rotation.as_str()));
        w.set_has_flash(s.has_flash);
        w.set_flash_enabled(s.flash_enabled);
        w.set_zoom_min(s.features.zoom_min);
        w.set_zoom_max(s.features.zoom_max);
        w.set_exposure_min(s.features.exposure_lower as f32);
        w.set_exposure_max(s.features.exposure_upper as f32);

        if zoom_override.is_none() {
            w.set_zoom(s.zoom);
            w.set_zoom_text(SharedString::from(format!("{:.1}×", s.zoom)));
        }
        if exp_override.is_none() {
            w.set_exposure(s.exposure as f32);
            let txt = if s.exposure > 0 {
                format!("+{}", s.exposure)
            } else {
                format!("{}", s.exposure)
            };
            w.set_exposure_text(SharedString::from(txt));
        }

        let codec_upper = if s.video_codec == "h265" { "H.265" } else { "H.264" };
        let blur_tag = if s.blur_mode == "off" {
            "Off".to_string()
        } else {
            format!("GreenScreen m0 + Kawase ({:.0}%)", s.blur_strength * 100.0)
        };
        w.set_pipeline_blur(SharedString::from(blur_tag));
        if s.stream_stage == StreamStage::Live && s.source_w > 0 && s.source_h > 0 {
            w.set_telemetry_pill(SharedString::from(format!(
                "{}×{} · {} · {:.1} fps",
                s.source_w, s.source_h, codec_upper, s.fps
            )));
        } else {
            w.set_telemetry_pill(SharedString::from(""));
        }
    });

    win.run()
}

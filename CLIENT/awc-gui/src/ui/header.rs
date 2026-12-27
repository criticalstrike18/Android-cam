use eframe::egui::{self, Margin, Rounding, Stroke, Vec2};
use crate::core::state::SharedAppState;
use super::theme::{badge, colors};

pub fn render_header(ctx: &egui::Context, state: &SharedAppState) {
    egui::TopBottomPanel::top("header")
        .frame(
            egui::Frame::none()
                .fill(colors::CARD_BG)
                .stroke(Stroke::new(1.0_f32, colors::BORDER_SUBTLE))
                .inner_margin(Margin::symmetric(16.0, 10.0)),
        )
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                // App Logo & Brand (custom inline vector aperture-link mark)
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 0.0);
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(20.0), egui::Sense::hover());
                    let painter = ui.painter_at(rect);
                    let c = rect.center();
                    let teal = egui::Color32::from_rgb(34, 211, 238);
                    let mint = egui::Color32::from_rgb(16, 185, 129);
                    let bg = egui::Color32::from_rgb(11, 13, 18);
                    painter.rect_filled(rect, Rounding::same(5.0), bg);
                    painter.rect_stroke(rect, Rounding::same(5.0), Stroke::new(0.8_f32, egui::Color32::from_white_alpha(28)));
                    let r = 5.9_f32;
                    let arc_pts = |start_deg: f32, end_deg: f32| -> Vec<egui::Pos2> {
                        (0..=14)
                            .map(|i| {
                                let t = i as f32 / 14.0;
                                let a = (start_deg + (end_deg - start_deg) * t).to_radians();
                                egui::pos2(c.x + a.cos() * r, c.y + a.sin() * r)
                            })
                            .collect()
                    };
                    painter.add(egui::Shape::line(arc_pts(18.0, 152.0), Stroke::new(1.9_f32, mint)));
                    painter.add(egui::Shape::line(arc_pts(198.0, 332.0), Stroke::new(1.9_f32, teal)));
                    painter.circle_filled(c, 2.5_f32, egui::Color32::from_rgb(16, 22, 31));
                    painter.circle_filled(egui::pos2(c.x - 0.8, c.y - 0.8), 0.9_f32, egui::Color32::from_rgb(165, 243, 252));
                    ui.label(
                        egui::RichText::new("AWC Desktop")
                            .size(15.0)
                            .strong()
                            .color(colors::TEXT_PRIMARY),
                    );
                    ui.label(
                        egui::RichText::new("v1.1")
                            .size(11.0)
                            .color(colors::TEXT_MUTED),
                    );
                });

                // Status Badges (Right-Aligned)
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(10.0, 0.0);

                    // Telemetry badge: live FPS, or the real connection stage while
                    // establishing (connecting / waiting for keyframe / reconnecting).
                    // A bare "Phone Offline → Phone Connected" flip hides a ~10 s
                    // CamX bring-up; the stage tells the truth about the wait.
                    if state.connected && state.fps > 0.0 && state.stream_stage == crate::core::state::StreamStage::Live {
                        let frame = egui::Frame::none()
                            .fill(colors::BADGE_BG)
                            .stroke(Stroke::new(1.0_f32, colors::BORDER_SUBTLE))
                            .rounding(Rounding::same(12.0))
                            .inner_margin(Margin::symmetric(10.0, 3.0));

                        frame.show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(format!("{:.1} FPS", state.fps))
                                    .size(11.0)
                                    .strong()
                                    .color(colors::ACCENT_PRIMARY),
                            );
                        });
                    } else if state.connected {
                        let frame = egui::Frame::none()
                            .fill(colors::BADGE_BG)
                            .stroke(Stroke::new(1.0_f32, colors::BORDER_SUBTLE))
                            .rounding(Rounding::same(12.0))
                            .inner_margin(Margin::symmetric(10.0, 3.0));

                        frame.show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(format!("{}…", state.stream_stage.as_str()))
                                    .size(11.0)
                                    .strong()
                                    .color(colors::TEXT_SECONDARY),
                            );
                        });
                    }

                    // Virtual Camera Status
                    badge(
                        ui,
                        state.virtual_cam_active,
                        "Virtual Cam Active",
                        "Virtual Cam Standby",
                    );

                    // Phone Connection Status
                    badge(
                        ui,
                        state.connected,
                        "Phone Connected",
                        "Phone Offline",
                    );
                });
            });
        });
}

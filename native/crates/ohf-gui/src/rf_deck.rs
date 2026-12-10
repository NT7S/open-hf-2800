//! Synchronized High-Refresh Spectrum Scope, GPU Waterfall, Constellation & Audio Meters.

use std::sync::Arc;

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use eframe::egui_wgpu;
use ohf_app::{AppController, ColormapKind};
use ohf_proto::{q12_to_f32, state_flags, GearId, DEFAULT_NARROW_SLOTS_HZ, USB_CARRIER_HZ};

use crate::waterfall_gpu::WaterfallPaintCallback;

pub fn show_rf_deck(ui: &mut egui::Ui, ctrl: &Arc<AppController>, deck_height: f32) {
    let available = ui.available_width();
    let right_w = (available * 0.24).clamp(210.0, 290.0);
    let left_w = (available - right_w - 10.0).max(320.0);

    ui.horizontal_top(|ui| {
        // LEFT: Spectrum Scope + GPU Ring-Buffer Waterfall + Controls
        ui.vertical(|ui| {
            ui.set_width(left_w);
            show_spectrum_and_waterfall(ui, ctrl, left_w, deck_height);
        });

        ui.add_space(6.0);

        // RIGHT: Constellation + Audio Level Meters
        ui.vertical(|ui| {
            ui.set_width(right_w);
            show_constellation_and_meters(ui, ctrl, right_w, deck_height);
        });
    });
}

fn show_spectrum_and_waterfall(
    ui: &mut egui::Ui,
    ctrl: &Arc<AppController>,
    width: f32,
    total_h: f32,
) {
    let controls_h = 26.0;
    let body_h = (total_h - controls_h - 6.0).max(160.0);
    let spec_h = (body_h * 0.34).clamp(72.0, 140.0);
    let wf_h = (body_h - spec_h - 2.0).max(90.0);

    let (
        spec_db,
        peak_db,
        max_hz,
        ref_db,
        dyn_db,
        peak_hold,
        narrow_only,
        slots_active,
        active_slot,
        total_rows,
        tags,
        measured_fps,
        wf_fps_cfg,
        cmap,
    ) = {
        let st = ctrl.state.lock().unwrap();
        let slots_active = match st.link_status.as_ref() {
            Some(ls) => ls.narrow_only || !ls.narrow_slots_hz.is_empty(),
            None => st.config.narrow_only || st.config.narrow_slots_enabled,
        };
        (
            st.waterfall.spectrum_db.clone(),
            st.waterfall.peak_hold_db.clone(),
            st.waterfall.max_display_hz(),
            st.config.ref_level_db,
            st.config.dyn_range_db,
            st.config.peak_hold,
            st.config.narrow_only,
            slots_active,
            st.active_slot_hz,
            st.waterfall.total_rows,
            st.waterfall.tags.clone(),
            st.waterfall.measured_fps,
            st.config.waterfall_fps,
            st.config.colormap,
        )
    };

    let hz_to_x = |rect: Rect, hz: f32| -> f32 {
        rect.left() + (hz / max_hz.max(1.0)).clamp(0.0, 1.0) * rect.width()
    };
    let x_to_hz = |rect: Rect, x: f32| -> f32 {
        ((x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0) * max_hz
    };

    // 1. SPECTRUM SCOPE
    let (spec_rect, spec_resp) =
        ui.allocate_exact_size(Vec2::new(width, spec_h), Sense::click_and_drag());
    let sp = ui.painter_at(spec_rect);
    sp.rect_filled(spec_rect, 2.0, Color32::from_rgb(10, 14, 22));

    let floor_db = ref_db - dyn_db.max(10.0);
    let db_to_y = |db: f32| -> f32 {
        let t = ((db - floor_db) / dyn_db.max(10.0)).clamp(0.0, 1.0);
        spec_rect.bottom() - t * spec_rect.height()
    };

    // Horizontal dB grid
    let mut g_db = (ref_db / 20.0).floor() * 20.0;
    while g_db >= floor_db {
        let y = db_to_y(g_db);
        sp.line_segment(
            [Pos2::new(spec_rect.left(), y), Pos2::new(spec_rect.right(), y)],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(120, 140, 170, 32)),
        );
        sp.text(
            Pos2::new(spec_rect.left() + 4.0, y - 1.0),
            Align2::LEFT_BOTTOM,
            format!("{g_db:.0}"),
            FontId::monospace(9.5),
            Color32::from_rgb(115, 130, 150),
        );
        g_db -= 20.0;
    }

    // Vertical Hz grid (every 500 Hz)
    for hz in (500..=(max_hz as i32)).step_by(500) {
        let x = hz_to_x(spec_rect, hz as f32);
        sp.line_segment(
            [Pos2::new(x, spec_rect.top()), Pos2::new(x, spec_rect.bottom())],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(120, 140, 170, 32)),
        );
        sp.text(
            Pos2::new(x + 2.0, spec_rect.top() + 2.0),
            Align2::LEFT_TOP,
            format!("{hz}"),
            FontId::monospace(9.5),
            Color32::from_rgb(120, 136, 160),
        );
    }

    // Passband / 4-Slot overlay on spectrum
    draw_slot_overlays(&sp, spec_rect, max_hz, narrow_only, slots_active, active_slot, true);

    // Peak-hold & live spectrum traces
    if spec_db.len() >= 2 {
        let n = spec_db.len();
        if peak_hold && peak_db.len() == n {
            let pts: Vec<Pos2> = peak_db
                .iter()
                .enumerate()
                .map(|(i, &db)| {
                    let x = spec_rect.left() + (i as f32 / (n - 1) as f32) * spec_rect.width();
                    Pos2::new(x, db_to_y(db))
                })
                .collect();
            sp.add(egui::Shape::line(
                pts,
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(245, 190, 75, 140)),
            ));
        }

        let live_pts: Vec<Pos2> = spec_db
            .iter()
            .enumerate()
            .map(|(i, &db)| {
                let x = spec_rect.left() + (i as f32 / (n - 1) as f32) * spec_rect.width();
                Pos2::new(x, db_to_y(db))
            })
            .collect();
        sp.add(egui::Shape::line(
            live_pts,
            Stroke::new(1.5_f32, Color32::from_rgb(65, 220, 245)),
        ));
    }

    sp.rect_stroke(
        spec_rect,
        2.0,
        Stroke::new(1.0_f32, Color32::from_rgb(45, 58, 76)),
        egui::StrokeKind::Inside,
    );

    // 2. GPU RING-BUFFER WATERFALL (60-144+ Hz)
    ui.add_space(2.0);
    let (wf_rect, wf_resp) =
        ui.allocate_exact_size(Vec2::new(width, wf_h), Sense::click_and_drag());

    ui.painter().add(egui_wgpu::Callback::new_paint_callback(
        wf_rect,
        WaterfallPaintCallback {
            state: Arc::clone(&ctrl.state),
            rect_height_px: wf_rect.height(),
        },
    ));

    let wp = ui.painter_at(wf_rect);
    draw_slot_overlays(&wp, wf_rect, max_hz, narrow_only, slots_active, active_slot, false);

    // Draw scrolling decoded callsign tags anchored to `row_seq`
    for stamped in &tags {
        let age_rows = total_rows.saturating_sub(stamped.row_seq) as f32;
        if age_rows >= wf_rect.height() {
            continue;
        }
        let y = wf_rect.top() + age_rows;
        let x = hz_to_x(wf_rect, stamped.tag.carrier_hz);
        let text = format!("{} {}", stamped.tag.callsign, stamped.tag.label);
        let pill = Rect::from_min_size(
            Pos2::new((x - 42.0).clamp(wf_rect.left() + 2.0, wf_rect.right() - 120.0), y),
            Vec2::new(118.0, 15.0),
        );
        wp.rect_filled(pill, 3.0, Color32::from_rgba_unmultiplied(12, 18, 28, 205));
        wp.rect_stroke(
            pill,
            3.0,
            Stroke::new(1.0_f32, Color32::from_rgb(80, 210, 140)),
            egui::StrokeKind::Inside,
        );
        wp.text(
            pill.center(),
            Align2::CENTER_CENTER,
            text,
            FontId::monospace(10.0),
            Color32::from_rgb(230, 250, 240),
        );
    }

    // Interactive click-to-tune slot selection on either spectrum or waterfall
    for resp in [&spec_resp, &wf_resp] {
        if resp.clicked() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let rect = if resp.id == spec_resp.id { spec_rect } else { wf_rect };
                let clicked_hz = x_to_hz(rect, pos.x);
                // Snap to nearest of the 4x500 Hz slots if close, or 1500 Hz wide center
                let mut best = USB_CARRIER_HZ;
                let mut best_d = f32::MAX;
                for &slot in &DEFAULT_NARROW_SLOTS_HZ {
                    let d = (clicked_hz - slot).abs();
                    if d < best_d {
                        best_d = d;
                        best = slot;
                    }
                }
                let chosen = if !slots_active {
                    USB_CARRIER_HZ
                } else if narrow_only || best_d < 230.0 {
                    best
                } else {
                    USB_CARRIER_HZ
                };
                ctrl.state.lock().unwrap().active_slot_hz = chosen;
            }
        }
        if let Some(pos) = resp.hover_pos() {
            let rect = if resp.id == spec_resp.id { spec_rect } else { wf_rect };
            let hz = x_to_hz(rect, pos.x);
            let p = ui.painter_at(rect);
            p.line_segment(
                [Pos2::new(pos.x, rect.top()), Pos2::new(pos.x, rect.bottom())],
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 110)),
            );
            p.text(
                Pos2::new((pos.x + 6.0).min(rect.right() - 70.0), rect.top() + 14.0),
                Align2::LEFT_TOP,
                format!("{hz:.0} Hz"),
                FontId::monospace(10.0),
                Color32::WHITE,
            );
        }
    }

    wp.rect_stroke(
        wf_rect,
        2.0,
        Stroke::new(1.0_f32, Color32::from_rgb(45, 58, 76)),
        egui::StrokeKind::Inside,
    );

    // 3. COMPACT WATERFALL CONTROLS BAR
    ui.add_space(3.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let mut selected_fps = wf_fps_cfg;
        egui::ComboBox::from_id_salt("wf_fps")
            .width(68.0)
            .selected_text(format!("{selected_fps} Hz"))
            .show_ui(ui, |ui| {
                for &f in &[15u16, 20, 30, 60, 90, 120, 144] {
                    if ui.selectable_value(&mut selected_fps, f, format!("{f} Hz")).changed() {
                        ctrl.set_waterfall_fps(f);
                    }
                }
            });
        ui.label(
            egui::RichText::new(format!("({measured_fps:.0} fps)"))
                .monospace()
                .size(10.5)
                .color(Color32::from_rgb(130, 155, 180)),
        );

        let mut new_ref = ref_db;
        ui.label("Ref");
        if ui
            .add(egui::DragValue::new(&mut new_ref).range(-60.0..=10.0).speed(0.5).suffix(" dB"))
            .changed()
        {
            ctrl.state.lock().unwrap().config.ref_level_db = new_ref;
        }

        let mut new_dyn = dyn_db;
        ui.label("Span");
        if ui
            .add(egui::DragValue::new(&mut new_dyn).range(25.0..=120.0).speed(0.5).suffix(" dB"))
            .changed()
        {
            ctrl.state.lock().unwrap().config.dyn_range_db = new_dyn;
        }

        let mut new_cmap = cmap;
        egui::ComboBox::from_id_salt("wf_cmap")
            .width(88.0)
            .selected_text(new_cmap.label())
            .show_ui(ui, |ui| {
                for c in ColormapKind::ALL {
                    if ui.selectable_value(&mut new_cmap, c, c.label()).changed() {
                        ctrl.state.lock().unwrap().config.colormap = c;
                    }
                }
            });

        let mut ph = peak_hold;
        if ui.checkbox(&mut ph, "Peak").changed() {
            ctrl.state.lock().unwrap().config.peak_hold = ph;
        }
        if ui.small_button("Clr").clicked() {
            ctrl.state.lock().unwrap().waterfall.reset_peak_hold();
        }
    });
}

fn draw_slot_overlays(
    p: &egui::Painter,
    rect: Rect,
    max_hz: f32,
    narrow_only: bool,
    slots_active: bool,
    active_slot_hz: f32,
    show_labels: bool,
) {
    let hz_to_x = |hz: f32| rect.left() + (hz / max_hz.max(1.0)).clamp(0.0, 1.0) * rect.width();

    if !narrow_only {
        // Wide 2.8 kHz passband edges (100..2900 Hz / active 300..2700 Hz)
        let x0 = hz_to_x(200.0);
        let x1 = hz_to_x(2800.0);
        let is_wide_active = (active_slot_hz - USB_CARRIER_HZ).abs() < 50.0;
        let col = if is_wide_active {
            Color32::from_rgba_unmultiplied(65, 220, 245, 22)
        } else {
            Color32::from_rgba_unmultiplied(150, 165, 190, 10)
        };
        p.rect_filled(
            Rect::from_min_max(Pos2::new(x0, rect.top()), Pos2::new(x1, rect.bottom())),
            0.0,
            col,
        );
        for x in [x0, x1] {
            p.line_segment(
                [Pos2::new(x, rect.top()), Pos2::new(x, rect.bottom())],
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(240, 120, 80, 110)),
            );
        }
    }

    // 4x500 Hz narrowband slots (only draw S1..S4 guides when 4-Slot RX or narrow-only is active,
    // or if a specific narrow slot is explicitly selected for TX)
    for (idx, &slot_hz) in DEFAULT_NARROW_SLOTS_HZ.iter().enumerate() {
        let selected = (active_slot_hz - slot_hz).abs() < 40.0;
        if !slots_active && !selected {
            continue;
        }
        let x0 = hz_to_x(slot_hz - 225.0);
        let x1 = hz_to_x(slot_hz + 225.0);
        let r = Rect::from_min_max(Pos2::new(x0, rect.top()), Pos2::new(x1, rect.bottom()));
        if selected {
            p.rect_filled(r, 0.0, Color32::from_rgba_unmultiplied(70, 230, 145, 34));
            p.rect_stroke(
                r,
                0.0,
                Stroke::new(1.2_f32, Color32::from_rgba_unmultiplied(70, 230, 145, 180)),
                egui::StrokeKind::Inside,
            );
        } else if narrow_only {
            p.rect_stroke(
                r,
                0.0,
                Stroke::new(0.8_f32, Color32::from_rgba_unmultiplied(120, 180, 160, 75)),
                egui::StrokeKind::Inside,
            );
        }
        if show_labels {
            p.text(
                Pos2::new(hz_to_x(slot_hz), rect.bottom() - 3.0),
                Align2::CENTER_BOTTOM,
                format!("S{}", idx + 1),
                FontId::monospace(9.5),
                if selected {
                    Color32::from_rgb(100, 245, 170)
                } else {
                    Color32::from_rgba_unmultiplied(160, 185, 200, 150)
                },
            );
        }
    }
}

fn show_constellation_and_meters(
    ui: &mut egui::Ui,
    ctrl: &Arc<AppController>,
    width: f32,
    total_h: f32,
) {
    let (constellation, rx_rms, rx_peak, tx_rms, tx_peak, flags) = {
        let st = ctrl.state.lock().unwrap();
        (
            st.waterfall.constellation.clone(),
            st.waterfall.rx_rms_dbfs,
            st.waterfall.rx_peak_dbfs,
            st.waterfall.tx_rms_dbfs,
            st.waterfall.tx_peak_dbfs,
            st.waterfall.state_flags,
        )
    };

    let meter_h = 58.0;
    let scope_h = (total_h - meter_h - 6.0).max(120.0);

    // 1. CONSTELLATION SCOPE
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, scope_h), Sense::hover());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 4.0, Color32::from_rgb(10, 14, 22));

    let center = rect.center();
    let rad = (rect.width().min(rect.height()) * 0.41).max(24.0);

    // Crosshairs & unit circle
    let grid_col = Color32::from_rgba_unmultiplied(120, 140, 170, 50);
    p.line_segment(
        [Pos2::new(rect.left() + 6.0, center.y), Pos2::new(rect.right() - 6.0, center.y)],
        Stroke::new(1.0_f32, grid_col),
    );
    p.line_segment(
        [Pos2::new(center.x, rect.top() + 6.0), Pos2::new(center.x, rect.bottom() - 6.0)],
        Stroke::new(1.0_f32, grid_col),
    );
    p.circle_stroke(center, rad * 0.65, Stroke::new(1.0_f32, grid_col));
    p.circle_stroke(center, rad, Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(120, 155, 190, 75)));

    if let Some(c) = constellation {
        let gear = GearId::from_idx(c.gear_idx).map(|g| g.as_str()).unwrap_or("?");
        for &(qi, qq) in &c.pts {
            let x = center.x + (q12_to_f32(qi) / 1.5).clamp(-1.15, 1.15) * rad;
            let y = center.y - (q12_to_f32(qq) / 1.5).clamp(-1.15, 1.15) * rad;
            p.circle_filled(Pos2::new(x, y), 1.8, Color32::from_rgb(70, 235, 220));
        }
        p.text(
            Pos2::new(rect.left() + 6.0, rect.top() + 4.0),
            Align2::LEFT_TOP,
            format!("{gear}  SNR {:+.1} dB", c.snr_db),
            FontId::monospace(10.5),
            Color32::from_rgb(185, 230, 245),
        );
        p.text(
            Pos2::new(rect.left() + 6.0, rect.bottom() - 4.0),
            Align2::LEFT_BOTTOM,
            format!("EVM {:.1} dB  @{:.0} Hz", c.evm_db, c.carrier_hz),
            FontId::monospace(10.0),
            Color32::from_rgb(145, 220, 165),
        );
    } else {
        p.text(
            center,
            Align2::CENTER_CENTER,
            "Waiting for burst...",
            FontId::monospace(10.5),
            Color32::from_rgb(100, 118, 140),
        );
    }
    p.rect_stroke(
        rect,
        4.0,
        Stroke::new(1.0_f32, Color32::from_rgb(45, 58, 76)),
        egui::StrokeKind::Inside,
    );

    // 2. RX & TX AUDIO LEVEL METERS
    ui.add_space(4.0);
    egui::Frame::group(ui.style())
        .fill(Color32::from_rgb(14, 19, 28))
        .inner_margin(6.0)
        .show(ui, |ui| {
            let clip = (flags & state_flags::RX_CLIP) != 0;
            draw_level_bar(ui, "RX", rx_rms, Some(rx_peak), clip);
            ui.add_space(3.0);
            let tx_pk = (tx_peak > -115.0).then_some(tx_peak);
            draw_level_bar(ui, "TX", tx_rms, tx_pk, (flags & state_flags::PTT) != 0);
        });
}

fn draw_level_bar(ui: &mut egui::Ui, label: &str, rms_db: f32, peak_db: Option<f32>, hot: bool) {
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(label)
                .monospace()
                .strong()
                .size(10.5)
                .color(if hot { Color32::from_rgb(255, 95, 85) } else { Color32::from_rgb(175, 195, 215) }),
        );
        let w = (ui.available_width() - 46.0).max(60.0);
        let (r, _) = ui.allocate_exact_size(Vec2::new(w, 12.0), Sense::hover());
        let p = ui.painter_at(r);
        p.rect_filled(r, 2.0, Color32::from_rgb(22, 28, 38));

        // Map -90..0 dBFS onto bar width
        let norm = ((rms_db + 90.0) / 90.0).clamp(0.0, 1.0);
        let bar_col = if rms_db > -3.0 {
            Color32::from_rgb(245, 75, 65)
        } else if rms_db > -36.0 {
            Color32::from_rgb(65, 215, 130)
        } else {
            Color32::from_rgb(75, 155, 225)
        };
        let fill = Rect::from_min_max(r.min, Pos2::new(r.left() + norm * r.width(), r.bottom()));
        p.rect_filled(fill, 2.0, bar_col);

        if let Some(pk) = peak_db {
            let pk_norm = ((pk + 90.0) / 90.0).clamp(0.0, 1.0);
            let x = r.left() + pk_norm * r.width();
            p.line_segment(
                [Pos2::new(x, r.top()), Pos2::new(x, r.bottom())],
                Stroke::new(2.0_f32, Color32::from_rgb(250, 220, 95)),
            );
        }

        ui.label(
            egui::RichText::new(format!("{rms_db:>5.0}dB"))
                .monospace()
                .size(10.0)
                .color(Color32::from_rgb(155, 170, 190)),
        );
    });
}

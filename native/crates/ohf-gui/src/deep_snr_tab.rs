//! Dedicated Deep-SNR (`OHFD30` / `OHFD60` / `OHFD120`) operator tab:
//! zoomed slow-scrolling sub-band waterfall (`±100 Hz`, `0.78 Hz/bin`, `1 s` or `2 s/row`),
//! beacon/short-text TX controls, and scrollable OHFD heard/decodes table.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, ColorImage, FontId, Pos2, Rect, RichText, Sense, Stroke, TextureHandle, TextureOptions, Vec2};
use ohf_app::{
    colormap_rgb, config::DEFAULT_OHFD_DIRECTORY_URL, format_hop_dwell_label,
    ohfd_tier_max_offset_hz, AppController, ColormapKind, OhfdHopConfig, OhfdHopMode, OhfdHopPhase,
    OhfdOffsetPlan, OhfdPowerStep, OhfdRepeatConfig, OhfdRepeatPhase, OhfdRxRecord, OhfdTierPlan,
    OhfdTxPowerMode, OhfdTxRecord,
};
use ohf_proto::{
    dbm_to_watts, format_ohfd_drive_db, format_ohfd_power_dbm, format_power_watts,
    quantize_ohfd_power_dbm, u8_to_dbfs, OHFD_MAX_TX_BACKOFF_DB, OHFD_POWER_TABLE_DBM,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OhfdTxSchema {
    Beacon,
    ShortText,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatPlanChoice {
    Single,
    CycleAll,
    Cycle60_120,
    Cycle30_60,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatOffsetChoice {
    Random,
    Spread,
    Fixed,
}

pub struct DeepSnrTabState {
    pub tx_tier: String,
    pub tx_schema: OhfdTxSchema,
    pub tx_text: String,
    pub tx_offset_input: String,
    pub tx_offset_err: Option<String>,
    pub rep_plan: RepeatPlanChoice,
    pub rep_gap_sec: u32,
    pub rep_jitter_sec: u32,
    pub rep_offset: RepeatOffsetChoice,
    pub rep_power_step: OhfdPowerStep,
    pub rep_max_tx: Option<u32>,
    pub hop_tx_confirm_until: Option<Instant>,
    /// Monotonic cached outer width of each `Hop Bands` pill, keyed by `(band_name, shape_key)`
    /// (`rx_enabled | show_tx << 1 | show_periods << 2`), cleared whenever `pixels_per_point`
    /// changes so multi-row wrapping packs pills accurately across profile reorders and DPI/zoom
    /// changes without repaint oscillation.
    hop_pill_widths: HashMap<(String, u8), f32>,
    hop_pill_cache_ppp_bits: u32,
    pub wf_tex: Option<TextureHandle>,
    last_uploaded_seq: u64,
    last_colormap: Option<ColormapKind>,
    last_ref_bits: u32,
    last_dyn_bits: u32,
    last_bins: usize,
    last_rows: usize,
    last_center_bits: u32,
    last_span_bits: u32,
}

impl Default for DeepSnrTabState {
    fn default() -> Self {
        Self {
            tx_tier: "OHFD30".to_owned(),
            tx_schema: OhfdTxSchema::Beacon,
            tx_text: String::new(),
            tx_offset_input: String::new(),
            tx_offset_err: None,
            rep_plan: RepeatPlanChoice::Single,
            rep_gap_sec: 120,
            rep_jitter_sec: 15,
            rep_offset: RepeatOffsetChoice::Random,
            rep_power_step: OhfdPowerStep::Constant,
            rep_max_tx: Some(10),
            hop_tx_confirm_until: None,
            hop_pill_widths: HashMap::new(),
            hop_pill_cache_ppp_bits: 0,
            wf_tex: None,
            last_uploaded_seq: u64::MAX,
            last_colormap: None,
            last_ref_bits: 0,
            last_dyn_bits: 0,
            last_bins: 0,
            last_rows: 0,
            last_center_bits: 0,
            last_span_bits: 0,
        }
    }
}

/// Renders a `ComboBox` that participates directly in `ui.horizontal_wrapped` when enabled or
/// disabled without introducing a nested `add_enabled_ui` child `Ui` (which breaks line wrapping).
fn wrapping_combo_box<R>(
    ui: &mut egui::Ui,
    enabled: bool,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    width: f32,
    selected_text: impl Into<egui::WidgetText>,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) {
    if enabled {
        egui::ComboBox::from_id_salt(id_salt)
            .width(width)
            .selected_text(selected_text)
            .show_ui(ui, add_contents);
    } else {
        ui.add_enabled(
            false,
            egui::Button::new(selected_text).min_size(Vec2::new(width, 0.0)),
        );
    }
}

/// Conservative Frame-0 upper-bound width for a single `Hop Bands` pill before its exact rendered
/// `Rect` width is measured and cached in `DeepSnrTabState::hop_pill_widths`.
fn estimate_hop_pill_width(band_len: usize, show_tx: bool, show_periods: bool) -> f32 {
    let base = 64.0 + (band_len as f32) * 9.0;
    let tx_w = if show_tx { 56.0 } else { 0.0 };
    let period_w = if show_periods { 136.0 } else { 0.0 };
    base + tx_w + period_w
}

/// Renders a visually distinct external-link pill button (rounded blue-outlined
/// web badge with underlined link text and pointing-hand cursor) so operators can
/// tell at a glance it opens `https://ohfd.org` in their default browser rather
/// than triggering a radio/modem control.
fn show_ohfd_directory_link_button(ui: &mut egui::Ui) -> egui::Response {
    let label = RichText::new("ohfd.org ↗")
        .strong()
        .underline()
        .size(11.5)
        .color(Color32::from_rgb(138, 214, 255));
    let btn = egui::Button::new(label)
        .fill(Color32::from_rgb(14, 38, 60))
        .stroke(Stroke::new(1.2, Color32::from_rgb(76, 172, 240)))
        .corner_radius(12.0);
    let resp = ui
        .add(btn)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(
            "External website — open https://ohfd.org (OHFD live map & directory) in your default web browser",
        );
    if resp.clicked() {
        ui.ctx()
            .open_url(egui::OpenUrl::new_tab(DEFAULT_OHFD_DIRECTORY_URL));
    }
    resp
}

pub fn show_deep_snr_tab(
    ui: &mut egui::Ui,
    ctrl: &Arc<AppController>,
    tab: &mut DeepSnrTabState,
    center_input: &mut String,
    center_err: &mut Option<String>,
    is_connected: bool,
) {
    let _ = show_deep_snr_tab_inner(ui, ctrl, tab, center_input, center_err, is_connected);
}

fn show_deep_snr_tab_inner(
    ui: &mut egui::Ui,
    ctrl: &Arc<AppController>,
    tab: &mut DeepSnrTabState,
    center_input: &mut String,
    center_err: &mut Option<String>,
    is_connected: bool,
) -> egui::scroll_area::ScrollAreaOutput<f32> {
    let viewport_size = egui::vec2(
        ui.available_width().max(320.0),
        ui.available_height().max(0.0),
    );
    egui::ScrollArea::vertical()
        .id_salt("deep_snr_tab_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            show_deep_snr_tab_contents(
                ui,
                viewport_size,
                ctrl,
                tab,
                center_input,
                center_err,
                is_connected,
            )
        })
}

fn show_deep_snr_tab_contents(
    ui: &mut egui::Ui,
    viewport_size: egui::Vec2,
    ctrl: &Arc<AppController>,
    tab: &mut DeepSnrTabState,
    center_input: &mut String,
    center_err: &mut Option<String>,
    is_connected: bool,
) -> f32 {
    let viewport_w = viewport_size.x;
    let viewport_h = viewport_size.y;
    let content_top = ui.cursor().top();
    let mut deferred_cfg: Option<(Option<bool>, Option<f32>)> = None;
    let mut deferred_tx: Option<(String, bool, String, Option<f32>)> = None;
    let mut deferred_repeat_start: Option<OhfdRepeatConfig> = None;
    let mut stop_repeat_clicked = false;
    let mut deferred_hop_cfg: Option<OhfdHopConfig> = None;
    let mut deferred_hop_start: Option<(OhfdHopConfig, bool, String)> = None;
    let mut stop_hop_clicked = false;
    let mut abort_tx_clicked = false;
    let mut deferred_backoff: Option<(f32, bool)> = None;
    let mut deferred_pwr_setting: Option<(OhfdTxPowerMode, Option<i8>)> = None;
    let mut dump_clicked = false;
    let mut clear_log_clicked = false;
    let mut clear_tx_log_clicked = false;
    let mut clear_wf_clicked = false;
    let mut set_slow_factor: Option<usize> = None;

    let (
        mut enabled,
        cfg_center_hz,
        rx_count,
        tx_count,
        tx_active,
        scan_ms,
        last_err,
        log_path,
        spec_db,
        peak_db,
        wf_center_hz,
        wf_span_hz,
        wf_bins,
        wf_hist_rows,
        wf_total_rows,
        wf_row_sec,
        wf_slow_factor,
        wf_hz_per_bin,
        wf_tags,
        ref_db,
        dyn_db,
        colormap,
        peak_hold,
        records,
        tx_records,
        igate_snap,
        rig_pwr_dbm,
        cfg_backoff_db,
        cfg_pwr_mode,
        cfg_fixed_pwr_dbm,
        auto_pwr_dbm,
        est_tx_watts,
        repeat_snap,
        hop_snap,
        mut hop_cfg,
        has_live_cat,
        fast_qso_in_flight,
    ) = {
        let st = ctrl.state.lock().unwrap();
        let ls = st.link_status.as_ref();
        let en = ls
            .and_then(|l| l.ohfd_enabled)
            .unwrap_or(st.config.ohfd_enabled);
        let chz = ls
            .and_then(|l| l.ohfd_center_hz)
            .unwrap_or(st.config.ohfd_center_hz);
        let recs: Vec<OhfdRxRecord> = st.ohfd_rx_log.iter().rev().cloned().collect();
        let tx_recs: Vec<OhfdTxRecord> = st.ohfd_tx_log.iter().rev().cloned().collect();
        let wf = &st.ohfd_waterfall;
        let mut hcfg = st.config.ohfd_hop.clone().sanitized();
        hcfg.sync_with_profile(&st.active_bandplan().profile);
        (
            en,
            chz,
            ls.map(|l| l.ohfd_rx_count).unwrap_or(0),
            ls.map(|l| l.ohfd_tx_count).unwrap_or(0),
            ls.map(|l| l.ohfd_tx_active).unwrap_or(false),
            ls.and_then(|l| l.ohfd_last_scan_ms).unwrap_or(0.0),
            ls.and_then(|l| l.ohfd_last_error.clone()),
            ls.and_then(|l| l.ohfd_log_path.clone()),
            wf.spectrum_db.clone(),
            wf.peak_hold_db.clone(),
            wf.center_hz,
            wf.span_hz,
            wf.n_bins,
            wf.history_rows,
            wf.total_rows,
            wf.effective_row_sec(),
            wf.slow_factor,
            wf.hz_per_bin(),
            wf.tags.clone(),
            st.config.ref_level_db,
            st.config.dyn_range_db,
            st.config.colormap,
            st.config.peak_hold,
            recs,
            tx_recs,
            ls.map(|l| {
                (
                    l.igate_active.unwrap_or(false),
                    l.igate_aprs_sent,
                    l.igate_sondehub_sent,
                    l.igate_psk_forwarded,
                    l.igate_last_error.clone(),
                )
            }),
            st.config.pwr_dbm.min(60),
            st.config.ohfd_tx_backoff_db_clamped(),
            st.config.ohfd_tx_power_mode,
            quantize_ohfd_power_dbm(st.config.ohfd_tx_power_dbm.clamp(-30, 60)),
            st.config.auto_ohfd_tx_power_dbm(),
            st.config.estimated_ohfd_tx_watts(),
            st.ohfd_repeat.clone(),
            st.ohfd_hop.clone(),
            hcfg,
            ls.and_then(|l| l.cat_live).unwrap_or(false),
            st.pota_qso.in_flight_peer().map(str::to_owned),
        )
    };
    let repeat_active = repeat_snap.active;
    let repeat_in_tx = repeat_active
        && matches!(
            repeat_snap.phase,
            OhfdRepeatPhase::Launching { .. } | OhfdRepeatPhase::Transmitting { .. }
        );
    let hop_active = hop_snap.active;
    let hop_in_tx = hop_active && hop_snap.phase == OhfdHopPhase::Transmitting;
    if repeat_active || hop_active {
        ui.ctx().request_repaint_after(Duration::from_secs(1));
    }

    // 1. Top Status & Sub-band Controls Strip (external ohfd.org link pinned right)
    egui::Sides::new().shrink_left().show(
        ui,
        |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .checkbox(&mut enabled, "RX Listening")
                    .on_hover_text("Enable or disable the parallel Deep-SNR OHFD30/60/120 background decoder")
                    .changed()
                {
                    deferred_cfg = Some((Some(enabled), None));
                }

                ui.separator();
                ui.label("Center (Hz):");
                let hz_resp = ui
                    .add(
                        egui::TextEdit::singleline(center_input)
                            .desired_width(60.0)
                            .hint_text("2600"),
                    )
                    .on_hover_text("Sub-band center audio frequency (default 2600 Hz = 2500–2700 Hz, clear of S1–S4)");
                if hz_resp.changed() {
                    match center_input.trim().parse::<f32>() {
                        Ok(v) if v.is_finite() && (400.0..=3_200.0).contains(&v) => {
                            *center_err = None;
                        }
                        _ => {
                            *center_err = Some("400..3200 Hz".to_owned());
                        }
                    }
                }
                if ui
                    .small_button("Apply")
                    .on_hover_text("Apply center frequency live")
                    .clicked()
                {
                    if let Ok(v) = center_input.trim().parse::<f32>() {
                        if v.is_finite() && (400.0..=3_200.0).contains(&v) {
                            *center_err = None;
                            deferred_cfg = Some((deferred_cfg.and_then(|(e, _)| e), Some(v)));
                        } else {
                            *center_err = Some("400..3200 Hz".to_owned());
                        }
                    }
                }
                if let Some(err) = center_err.as_deref() {
                    ui.label(RichText::new(err).small().color(Color32::from_rgb(255, 130, 120)));
                }

                ui.separator();
                ui.label("Scroll:");
                for &(fac, lbl) in &[(1usize, "1s/row (4m)"), (2usize, "2s/row (8m)")] {
                    if ui.selectable_label(wf_slow_factor == fac, lbl).clicked() && wf_slow_factor != fac {
                        set_slow_factor = Some(fac);
                    }
                }
                if ui.small_button("Clear WF").clicked() {
                    clear_wf_clicked = true;
                }
                if ui
                    .add_enabled(is_connected, egui::Button::new("Dump IQ").small())
                    .on_hover_text("Save the rolling 800 Hz OHFD IQ buffer into <log_dir>/ohfd_debug/")
                    .clicked()
                {
                    dump_clicked = true;
                }

                ui.separator();
                if tx_active {
                    ui.label(
                        RichText::new("● TX ACTIVE")
                            .strong()
                            .monospace()
                            .size(10.5)
                            .color(Color32::from_rgb(255, 95, 85)),
                    );
                    ui.separator();
                }
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "Span {wf_span_hz:.0} Hz ({wf_hz_per_bin:.2} Hz/bin) · RX {rx_count} · TX {tx_count} · {cfg_center_hz:.0} Hz · scan {scan_ms:.0} ms"
                        ))
                        .monospace()
                        .size(10.5)
                        .color(Color32::from_rgb(175, 200, 220)),
                    )
                    .wrap(),
                );
            });
        },
        |ui| {
            show_ohfd_directory_link_button(ui);
        },
    );

    if let Some(err) = last_err {
        ui.add(
            egui::Label::new(
                RichText::new(format!("OHFD status: {err}"))
                    .size(10.5)
                    .color(Color32::from_rgb(245, 180, 100)),
            )
            .wrap(),
        );
    }
    if let Some((true, aprs_n, sh_n, psk_n, ig_err)) = igate_snap {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!(
                    "iGate ON · APRS {aprs_n} · SondeHub {sh_n} · PSK {psk_n}"
                ))
                .monospace()
                .size(10.0)
                .color(Color32::from_rgb(130, 225, 155)),
            );
            if let Some(err) = ig_err {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("({err})"))
                            .size(10.0)
                            .color(Color32::from_rgb(245, 180, 100)),
                    )
                    .wrap(),
                );
            }
        });
    }

    // 2. Zoomed Slow-Scroll OHFD Waterfall & Fine Spectrum Scope
    let avail_w = ui.available_width().max(320.0);
    let spec_h = 68.0;
    let wf_h = (viewport_h * 0.38).clamp(120.0, 240.0);

    // Fine Spectrum
    let (spec_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, spec_h), Sense::hover());
    let sp = ui.painter_at(spec_rect);
    sp.rect_filled(spec_rect, 2.0, Color32::from_rgb(10, 14, 20));
    let floor_db = ref_db - dyn_db.max(10.0);
    let min_hz = wf_center_hz - 0.5 * wf_span_hz;
    let max_hz = wf_center_hz + 0.5 * wf_span_hz;
    let hz_to_x = |r: Rect, hz: f32| -> f32 {
        r.left() + ((hz - min_hz) / wf_span_hz.max(1.0)).clamp(0.0, 1.0) * r.width()
    };
    let db_to_y = |db: f32| -> f32 {
        let norm = ((db - floor_db) / dyn_db.max(10.0)).clamp(0.0, 1.0);
        spec_rect.bottom() - norm * (spec_rect.height() - 14.0) - 2.0
    };

    // Vertical grid lines every 25 Hz (or 50 Hz on narrow viewports) plus center marker.
    // Measure each tick label so labels never collide or clip past spec_rect.right().
    let tick_step: usize = if spec_rect.width() >= 560.0 { 25 } else { 50 };
    let tick_step_f = tick_step as f32;
    let first_tick = ((min_hz / tick_step_f).ceil() * tick_step_f) as i32;
    let last_tick = max_hz.floor() as i32;
    let mut last_lbl_right = f32::NEG_INFINITY;
    for hz in (first_tick..=last_tick).step_by(tick_step) {
        let x = hz_to_x(spec_rect, hz as f32);
        let is_center = (hz as f32 - wf_center_hz).abs() < 1.0;
        sp.line_segment(
            [Pos2::new(x, spec_rect.top()), Pos2::new(x, spec_rect.bottom())],
            Stroke::new(
                if is_center { 1.2 } else { 0.7 },
                if is_center {
                    Color32::from_rgba_unmultiplied(245, 195, 85, 120)
                } else {
                    Color32::from_rgba_unmultiplied(120, 145, 175, 42)
                },
            ),
        );
        let rel = hz as f32 - wf_center_hz;
        let lbl_col = if is_center {
            Color32::from_rgb(245, 195, 85)
        } else {
            Color32::from_rgb(125, 145, 168)
        };
        let galley = sp.layout_no_wrap(format!("{hz} ({rel:+.0})"), FontId::monospace(9.0), lbl_col);
        let lbl_w = galley.size().x;
        let left_x = x + 2.0;
        let paint_x = if left_x + lbl_w <= spec_rect.right() - 2.0 {
            Some(left_x)
        } else {
            let right_aligned_x = x - 2.0 - lbl_w;
            if right_aligned_x >= spec_rect.left() + 2.0 {
                Some(right_aligned_x)
            } else {
                None
            }
        };
        if let Some(px) = paint_x {
            if px >= last_lbl_right + 4.0 {
                sp.galley(Pos2::new(px, spec_rect.top() + 2.0), galley, lbl_col);
                last_lbl_right = px + lbl_w;
            }
        }
    }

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
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(245, 190, 75, 140)),
            ));
        }
        let pts: Vec<Pos2> = spec_db
            .iter()
            .enumerate()
            .map(|(i, &db)| {
                let x = spec_rect.left() + (i as f32 / (n - 1) as f32) * spec_rect.width();
                Pos2::new(x, db_to_y(db))
            })
            .collect();
        sp.add(egui::Shape::line(
            pts,
            Stroke::new(1.4, Color32::from_rgb(245, 195, 85)),
        ));
    }
    sp.rect_stroke(
        spec_rect,
        2.0,
        Stroke::new(1.0, Color32::from_rgb(45, 58, 76)),
        egui::StrokeKind::Inside,
    );

    // Slow zoomed waterfall image (only re-uploaded when a new slow row or setting changes)
    let needs_upload = tab.wf_tex.is_none()
        || tab.last_uploaded_seq != wf_total_rows
        || tab.last_colormap != Some(colormap)
        || tab.last_ref_bits != ref_db.to_bits()
        || tab.last_dyn_bits != dyn_db.to_bits()
        || tab.last_bins != wf_bins
        || tab.last_rows != wf_hist_rows
        || tab.last_center_bits != wf_center_hz.to_bits()
        || tab.last_span_bits != wf_span_hz.to_bits();
    if needs_upload && wf_bins > 0 && wf_hist_rows > 0 {
        let mut rgba = vec![0u8; wf_bins * wf_hist_rows * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[0] = 6;
            px[1] = 10;
            px[2] = 18;
            px[3] = 255;
        }
        {
            let st = ctrl.state.lock().unwrap();
            let wf = &st.ohfd_waterfall;
            let span_db = dyn_db.max(10.0);
            for age in 0..wf_hist_rows {
                let Some(row) = wf.row_by_age(age) else {
                    break;
                };
                let dst_off = age * wf_bins * 4;
                for (c, &b) in row.iter().enumerate() {
                    let db = u8_to_dbfs(b);
                    let norm = ((db - floor_db) / span_db).clamp(0.0, 1.0);
                    let [r, g, bl] = colormap_rgb(norm, colormap);
                    let o = dst_off + c * 4;
                    rgba[o] = r;
                    rgba[o + 1] = g;
                    rgba[o + 2] = bl;
                    rgba[o + 3] = 255;
                }
            }
        }
        let img = ColorImage::from_rgba_unmultiplied([wf_bins, wf_hist_rows], &rgba);
        match &mut tab.wf_tex {
            Some(tex) => tex.set(img, TextureOptions::LINEAR),
            None => {
                tab.wf_tex = Some(ui.ctx().load_texture(
                    "ohfd_slow_waterfall",
                    img,
                    TextureOptions::LINEAR,
                ));
            }
        }
        tab.last_uploaded_seq = wf_total_rows;
        tab.last_colormap = Some(colormap);
        tab.last_ref_bits = ref_db.to_bits();
        tab.last_dyn_bits = dyn_db.to_bits();
        tab.last_bins = wf_bins;
        tab.last_rows = wf_hist_rows;
        tab.last_center_bits = wf_center_hz.to_bits();
        tab.last_span_bits = wf_span_hz.to_bits();
    }

    ui.add_space(2.0);
    let (wf_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, wf_h), Sense::hover());
    let wp = ui.painter_at(wf_rect);
    if let Some(tex) = &tab.wf_tex {
        wp.image(
            tex.id(),
            wf_rect,
            Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        wp.rect_filled(wf_rect, 2.0, Color32::from_rgb(6, 10, 18));
    }

    // Center guide + time tick labels on the zoomed slow waterfall
    let cx = hz_to_x(wf_rect, wf_center_hz);
    wp.line_segment(
        [Pos2::new(cx, wf_rect.top()), Pos2::new(cx, wf_rect.bottom())],
        Stroke::new(0.8, Color32::from_rgba_unmultiplied(245, 195, 85, 80)),
    );
    let total_vis_sec = wf_hist_rows as f32 * wf_row_sec;
    for frac in [0.25_f32, 0.5, 0.75] {
        let y = wf_rect.top() + frac * wf_rect.height();
        let secs_ago = total_vis_sec * frac;
        wp.text(
            Pos2::new(wf_rect.left() + 4.0, y),
            Align2::LEFT_CENTER,
            format!("-{secs_ago:.0}s"),
            FontId::monospace(9.0),
            Color32::from_rgba_unmultiplied(200, 215, 230, 150),
        );
    }

    // Decoded callsign markers anchored to slow-waterfall row age
    let px_per_row = wf_rect.height() / (wf_hist_rows.max(1) as f32);
    for t in &wf_tags {
        let age = wf_total_rows.saturating_sub(t.row_seq) as f32;
        if age >= wf_hist_rows as f32 {
            continue;
        }
        let y = wf_rect.top() + age * px_per_row;
        let x0 = hz_to_x(wf_rect, t.carrier_hz);
        let x1 = hz_to_x(wf_rect, t.carrier_hz + t.bandwidth_hz);
        wp.line_segment(
            [Pos2::new(x0, y), Pos2::new(x1.max(x0 + 6.0), y)],
            Stroke::new(1.5, Color32::from_rgb(100, 245, 170)),
        );
        let tag_col = Color32::from_rgb(130, 255, 190);
        let tag_galley = wp.layout_no_wrap(t.label.clone(), FontId::monospace(9.5), tag_col);
        let tag_max_x = (wf_rect.right() - tag_galley.size().x - 2.0).max(wf_rect.left() + 2.0);
        wp.galley(
            Pos2::new((x0 + 2.0).clamp(wf_rect.left() + 2.0, tag_max_x), y + 2.0),
            tag_galley,
            tag_col,
        );
    }
    if wf_total_rows == 0 {
        let wait_col = Color32::from_rgba_unmultiplied(180, 195, 215, 180);
        let wait_galley = wp.layout(
            "Waiting for OHFD 800 Hz sub-band stream (updates every 1 s)...".to_owned(),
            FontId::monospace(11.0),
            wait_col,
            (wf_rect.width() - 16.0).max(80.0),
        );
        let pos = wf_rect.center() - 0.5 * wait_galley.size();
        wp.galley(pos, wait_galley, wait_col);
    }
    wp.rect_stroke(
        wf_rect,
        2.0,
        Stroke::new(1.0, Color32::from_rgb(45, 58, 76)),
        egui::StrokeKind::Inside,
    );

    ui.add_space(6.0);

    // 3. TX Controls Bar
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("TX:").strong());
            let max_off = ohfd_tier_max_offset_hz(&tab.tx_tier);
            wrapping_combo_box(
                ui,
                !repeat_active,
                "ohfd_tx_tier",
                160.0,
                match tab.tx_tier.as_str() {
                    "OHFD60" => "OHFD60 (55s · 25Hz)",
                    "OHFD120" => "OHFD120 (110s · 12.5Hz)",
                    _ => "OHFD30 (27.5s · 50Hz)",
                },
                |ui| {
                    ui.selectable_value(&mut tab.tx_tier, "OHFD30".into(), "OHFD30 (27.5s · 50Hz)");
                    ui.selectable_value(&mut tab.tx_tier, "OHFD60".into(), "OHFD60 (55s · 25Hz)");
                    ui.selectable_value(&mut tab.tx_tier, "OHFD120".into(), "OHFD120 (110s · 12.5Hz)");
                },
            );

            ui.horizontal(|ui| {
                ui.label(RichText::new("Type:").strong());
                egui::Frame::NONE
                    .fill(Color32::from_rgb(18, 25, 36))
                    .stroke(egui::Stroke::new(1.0, Color32::from_rgb(56, 76, 102)))
                    .corner_radius(5.0)
                    .inner_margin(egui::Margin::symmetric(3, 2))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 2.0;
                            let is_beacon = tab.tx_schema == OhfdTxSchema::Beacon;
                            let b_btn = egui::Button::new(
                                RichText::new(if is_beacon { "● Beacon" } else { "○ Beacon" })
                                    .color(if is_beacon {
                                        Color32::from_rgb(235, 246, 255)
                                    } else {
                                        Color32::from_rgb(148, 165, 185)
                                    }),
                            )
                            .fill(if is_beacon {
                                Color32::from_rgb(28, 92, 162)
                            } else {
                                Color32::TRANSPARENT
                            })
                            .stroke(egui::Stroke::NONE);
                            if ui
                                .add_enabled(!repeat_active, b_btn)
                                .on_hover_text(
                                    "Select Schema 0 Beacon payload type (does not transmit)",
                                )
                                .on_disabled_hover_text(
                                    "Stop OHFD Repeat to change payload type.",
                                )
                                .clicked()
                            {
                                tab.tx_schema = OhfdTxSchema::Beacon;
                            }
                            let is_short = tab.tx_schema == OhfdTxSchema::ShortText;
                            let s_btn = egui::Button::new(
                                RichText::new(if is_short {
                                    "● Short Text"
                                } else {
                                    "○ Short Text"
                                })
                                .color(if is_short {
                                    Color32::from_rgb(235, 246, 255)
                                } else {
                                    Color32::from_rgb(148, 165, 185)
                                }),
                            )
                            .fill(if is_short {
                                Color32::from_rgb(28, 92, 162)
                            } else {
                                Color32::TRANSPARENT
                            })
                            .stroke(egui::Stroke::NONE);
                            if ui
                                .add_enabled(!repeat_active, s_btn)
                                .on_hover_text(
                                    "Select Schema 4 Short Text payload type (does not transmit)",
                                )
                                .on_disabled_hover_text(
                                    "Stop OHFD Repeat to change payload type.",
                                )
                                .clicked()
                            {
                                tab.tx_schema = OhfdTxSchema::ShortText;
                            }
                        });
                    });
            });

            let hint = match tab.tx_schema {
                OhfdTxSchema::Beacon => "tag (opt, max 5 chars)",
                OhfdTxSchema::ShortText => "short text (max 6 chars)",
            };
            ui.add_enabled(
                !repeat_active,
                egui::TextEdit::singleline(&mut tab.tx_text)
                    .desired_width(160.0)
                    .hint_text(hint),
            );

            ui.label("Offset Hz:");
            ui.add_enabled(
                !repeat_active,
                egui::TextEdit::singleline(&mut tab.tx_offset_input)
                    .desired_width(58.0)
                    .hint_text("auto"),
            )
            .on_hover_text(format!(
                "Optional tone-0 offset from center (-90..+{max_off:.1} Hz for {}). Leave blank for random ±80 Hz spread.",
                tab.tx_tier
            ));

            // Re-validate offset every frame so switching tx_tier updates bounds immediately.
            let max_off = ohfd_tier_max_offset_hz(&tab.tx_tier);
            {
                let s = tab.tx_offset_input.trim();
                if s.is_empty() {
                    tab.tx_offset_err = None;
                } else {
                    match s.parse::<f32>() {
                        Ok(v) if v.is_finite() && (-90.0..=max_off).contains(&v) => {
                            tab.tx_offset_err = None;
                        }
                        _ => {
                            tab.tx_offset_err = Some(format!("-90..+{max_off:.1} Hz"));
                        }
                    }
                }
            }
            if let Some(err) = &tab.tx_offset_err {
                ui.label(RichText::new(err).small().color(Color32::from_rgb(255, 130, 120)));
            }

            let can_tx = is_connected
                && !tx_active
                && !repeat_active
                && !hop_active
                && fast_qso_in_flight.is_none()
                && tab.tx_offset_err.is_none();
            let tx_disabled_tip = fast_qso_in_flight
                .as_deref()
                .map(|p| {
                    format!(
                        "Fast-QSO TX / Chase RV3 ACK wait to {p} is in progress — wait for ACK/timeout or cancel TX on Tab 2."
                    )
                })
                .unwrap_or_else(|| {
                    "Connect the modem and stop any active OHFD TX/repeat/hop first.".into()
                });
            if ui
                .add_enabled(can_tx, egui::Button::new("Transmit"))
                .on_hover_text(
                    "Transmit a single asynchronous Deep-SNR frame on the configured sub-band",
                )
                .on_disabled_hover_text(tx_disabled_tip)
                .clicked()
            {
                let off = {
                    let s = tab.tx_offset_input.trim();
                    if s.is_empty() {
                        None
                    } else {
                        s.parse::<f32>().ok().filter(|v| v.is_finite())
                    }
                };
                let is_short_text = tab.tx_schema == OhfdTxSchema::ShortText;
                deferred_tx = Some((tab.tx_tier.clone(), is_short_text, tab.tx_text.clone(), off));
            }

            if tx_active || repeat_in_tx || hop_in_tx {
                let stop_btn = egui::Button::new(
                    RichText::new("Stop TX").strong().color(Color32::WHITE),
                )
                .fill(Color32::from_rgb(185, 45, 45));
                if ui
                    .add(stop_btn)
                    .on_hover_text("Immediately abort the active OHFD transmission, stop any active repeat sequence, and unkey PTT (without latching TX Hold)")
                    .clicked()
                {
                    abort_tx_clicked = true;
                }
            }
        });

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("OHFD Drive:").strong())
                .on_hover_text(
                    "OHFD-only audio drive attenuation (0 to -30 dB). Does not change your normal OFDM Digital TX Gain. Constant-envelope OHFD runs at 100% duty cycle for 27.5–110 s, so dialing back -6 to -15 dB protects your PA.",
                );
            let mut drive_db = if cfg_backoff_db < 0.05 {
                0.0_f32
            } else {
                -cfg_backoff_db
            };
            let slider_resp = ui.add(
                egui::Slider::new(&mut drive_db, -(OHFD_MAX_TX_BACKOFF_DB)..=0.0)
                    .step_by(1.0)
                    .fixed_decimals(0)
                    .suffix(" dB"),
            );
            if slider_resp.changed() {
                let raw = (-drive_db).clamp(0.0, OHFD_MAX_TX_BACKOFF_DB);
                let new_backoff = if raw == 0.0 { 0.0 } else { raw };
                let persist = !slider_resp.dragged();
                deferred_backoff = Some((new_backoff, persist));
            } else if slider_resp.drag_stopped() {
                deferred_backoff = Some((cfg_backoff_db, true));
            }

            let rig_watts_str = format_power_watts(dbm_to_watts(rig_pwr_dbm as f64));
            let est_watts_str = format_power_watts(est_tx_watts);
            let drive_str = format_ohfd_drive_db(cfg_backoff_db);
            let est_color = if est_tx_watts >= 25.0 {
                Color32::from_rgb(245, 175, 85)
            } else {
                Color32::from_rgb(130, 225, 165)
            };
            ui.label(
                RichText::new(format!("Est. out: ~{est_watts_str}"))
                    .monospace()
                    .strong()
                    .color(est_color),
            )
            .on_hover_text(format!(
                "Estimated RF output assuming your Station Setup power ({rig_pwr_dbm} dBm / {rig_watts_str}) at 0 dB drive and linear SSB-DATA audio scaling ({drive_str} drive). Always verify actual output and ALC on your rig's meter."
            ));
            ui.label(
                RichText::new(format!("(from {rig_watts_str} rig)"))
                    .small()
                    .color(Color32::from_rgb(145, 165, 185)),
            );

            ui.separator();
            ui.label(RichText::new("Payload Pwr:").strong())
                .on_hover_text(
                    "TX power encoded into the outgoing OHFD frame header (quantized to the 5-bit OHFD power table). Choose Auto to follow Est. out, or pick an explicit value if you turned down your rig's RF Power knob.",
                );
            let pwr_selected_label = match cfg_pwr_mode {
                OhfdTxPowerMode::Auto => format!("Auto ({})", format_ohfd_power_dbm(auto_pwr_dbm)),
                OhfdTxPowerMode::Fixed => format_ohfd_power_dbm(cfg_fixed_pwr_dbm),
                OhfdTxPowerMode::Omit => "N/A (omit)".to_owned(),
            };
            egui::ComboBox::from_id_salt("ohfd_tx_power_dbm")
                .width(175.0)
                .selected_text(pwr_selected_label)
                .show_ui(ui, |ui| {
                    let auto_lbl = format!("Auto ({})", format_ohfd_power_dbm(auto_pwr_dbm));
                    if ui
                        .selectable_label(cfg_pwr_mode == OhfdTxPowerMode::Auto, auto_lbl)
                        .clicked()
                    {
                        deferred_pwr_setting = Some((OhfdTxPowerMode::Auto, None));
                    }
                    if ui
                        .selectable_label(cfg_pwr_mode == OhfdTxPowerMode::Omit, "N/A (omit)")
                        .clicked()
                    {
                        deferred_pwr_setting = Some((OhfdTxPowerMode::Omit, None));
                    }
                    ui.separator();
                    for &dbm in OHFD_POWER_TABLE_DBM.iter().rev() {
                        let sel = cfg_pwr_mode == OhfdTxPowerMode::Fixed && cfg_fixed_pwr_dbm == dbm;
                        if ui
                            .selectable_label(sel, format_ohfd_power_dbm(dbm))
                            .clicked()
                        {
                            deferred_pwr_setting = Some((OhfdTxPowerMode::Fixed, Some(dbm)));
                        }
                    }
                });
        });

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Repeat:").strong()).on_hover_text(
                "Attended repeating OHFD TX sequencer. Pause is measured end-of-TX to start-of-next-TX for PA cool-down, and stops automatically on disconnect, TX Hold, link activity, or Stop TX.",
            );

            let plan_lbl = match tab.rep_plan {
                RepeatPlanChoice::Single => format!("Single ({})", tab.tx_tier),
                RepeatPlanChoice::CycleAll => "Cycle 30→60→120".to_owned(),
                RepeatPlanChoice::Cycle60_120 => "Cycle 60→120".to_owned(),
                RepeatPlanChoice::Cycle30_60 => "Cycle 30→60".to_owned(),
            };
            wrapping_combo_box(ui, !repeat_active, "ohfd_rep_plan", 128.0, plan_lbl, |ui| {
                ui.selectable_value(
                    &mut tab.rep_plan,
                    RepeatPlanChoice::Single,
                    format!("Single ({})", tab.tx_tier),
                );
                ui.selectable_value(
                    &mut tab.rep_plan,
                    RepeatPlanChoice::CycleAll,
                    "Cycle 30→60→120",
                );
                ui.selectable_value(
                    &mut tab.rep_plan,
                    RepeatPlanChoice::Cycle60_120,
                    "Cycle 60→120",
                );
                ui.selectable_value(
                    &mut tab.rep_plan,
                    RepeatPlanChoice::Cycle30_60,
                    "Cycle 30→60",
                );
            });

            ui.label("Pause:");
            let gap_lbl = |s: u32| -> String {
                if s < 60 {
                    format!("{s}s")
                } else {
                    format!("{}m", s / 60)
                }
            };
            wrapping_combo_box(
                ui,
                !repeat_active,
                "ohfd_rep_gap",
                56.0,
                gap_lbl(tab.rep_gap_sec),
                |ui| {
                    for s in [30u32, 60, 120, 180, 300, 600, 900] {
                        ui.selectable_value(&mut tab.rep_gap_sec, s, gap_lbl(s));
                    }
                },
            );

            ui.label("Jitter:");
            let jit_lbl = |s: u32| -> String {
                if s == 0 {
                    "0s".to_owned()
                } else {
                    format!("+0..{s}s")
                }
            };
            wrapping_combo_box(
                ui,
                !repeat_active,
                "ohfd_rep_jitter",
                68.0,
                jit_lbl(tab.rep_jitter_sec),
                |ui| {
                    for s in [0u32, 15, 30, 60] {
                        ui.selectable_value(&mut tab.rep_jitter_sec, s, jit_lbl(s));
                    }
                },
            );

            ui.label("Freq:");
            let off_lbl = match tab.rep_offset {
                RepeatOffsetChoice::Random => "Random",
                RepeatOffsetChoice::Spread => "Spread",
                RepeatOffsetChoice::Fixed => "Fixed",
            };
            wrapping_combo_box(ui, !repeat_active, "ohfd_rep_offset", 74.0, off_lbl, |ui| {
                ui.selectable_value(&mut tab.rep_offset, RepeatOffsetChoice::Random, "Random");
                ui.selectable_value(&mut tab.rep_offset, RepeatOffsetChoice::Spread, "Spread");
                ui.selectable_value(&mut tab.rep_offset, RepeatOffsetChoice::Fixed, "Fixed");
            });

            ui.label("Step:");
            wrapping_combo_box(
                ui,
                !repeat_active,
                "ohfd_rep_pwr_step",
                104.0,
                tab.rep_power_step.label(),
                |ui| {
                    for stp in [
                        OhfdPowerStep::Constant,
                        OhfdPowerStep::StepDown3dB,
                        OhfdPowerStep::StepDown6dB,
                    ] {
                        ui.selectable_value(&mut tab.rep_power_step, stp, stp.label());
                    }
                },
            );

            ui.label("Count:");
            let max_lbl = |m: Option<u32>| -> String {
                match m {
                    Some(n) => format!("{n} TX"),
                    None => "∞".to_owned(),
                }
            };
            wrapping_combo_box(
                ui,
                !repeat_active,
                "ohfd_rep_max",
                66.0,
                max_lbl(tab.rep_max_tx),
                |ui| {
                    for m in [Some(3), Some(5), Some(10), Some(20), Some(50), None] {
                        ui.selectable_value(&mut tab.rep_max_tx, m, max_lbl(m));
                    }
                },
            );

            let tier_plan = match tab.rep_plan {
                RepeatPlanChoice::Single => OhfdTierPlan::Single(tab.tx_tier.clone()),
                RepeatPlanChoice::CycleAll => OhfdTierPlan::CycleAll,
                RepeatPlanChoice::Cycle60_120 => OhfdTierPlan::Cycle60_120,
                RepeatPlanChoice::Cycle30_60 => OhfdTierPlan::Cycle30_60,
            };
            let duty_pct = tier_plan.estimated_duty_cycle_pct(tab.rep_gap_sec, tab.rep_jitter_sec);

            if repeat_active {
                let stop_rep_btn = egui::Button::new(
                    RichText::new("Stop Repeat").strong().color(Color32::WHITE),
                )
                .fill(Color32::from_rgb(185, 110, 35));
                if ui
                    .add(stop_rep_btn)
                    .on_hover_text("Stop further repeats (use Stop TX to immediately abort an on-air burst)")
                    .clicked()
                {
                    stop_repeat_clicked = true;
                }
                let summary = repeat_snap.summary_line(Instant::now());
                let status_col = if tx_active || repeat_in_tx {
                    Color32::from_rgb(255, 130, 120)
                } else {
                    Color32::from_rgb(130, 225, 165)
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(summary).monospace().strong().color(status_col),
                    )
                    .wrap(),
                );
            } else {
                let rep_max_off = tier_plan.max_offset_hz();
                let fixed_offset_parsed = if tab.rep_offset == RepeatOffsetChoice::Fixed {
                    let s = tab.tx_offset_input.trim();
                    if s.is_empty() {
                        Err("Enter Offset Hz for Fixed mode".to_owned())
                    } else {
                        match s.parse::<f32>() {
                            Ok(v) if v.is_finite() && (-90.0..=rep_max_off).contains(&v) => Ok(Some(v)),
                            _ => Err(format!("Fixed offset must be -90..+{rep_max_off:.1} Hz for {}", tier_plan.label())),
                        }
                    }
                } else {
                    Ok(None)
                };
                let can_start_rep = is_connected && !tx_active && fixed_offset_parsed.is_ok();
                let start_hover = match &fixed_offset_parsed {
                    Err(msg) => msg.clone(),
                    Ok(_) => format!(
                        "Start attended repeating OHFD transmissions (~{duty_pct:.0}% avg TX duty cycle). First frame transmits immediately; subsequent frames wait Pause + Jitter after each TX completes."
                    ),
                };
                if ui
                    .add_enabled(can_start_rep, egui::Button::new("Start Repeat"))
                    .on_hover_text(start_hover)
                    .clicked()
                {
                    let offset_plan = match tab.rep_offset {
                        RepeatOffsetChoice::Random => OhfdOffsetPlan::Random,
                        RepeatOffsetChoice::Spread => OhfdOffsetPlan::Spread,
                        RepeatOffsetChoice::Fixed => OhfdOffsetPlan::Fixed(
                            fixed_offset_parsed
                                .as_ref()
                                .ok()
                                .copied()
                                .flatten()
                                .unwrap_or(0.0),
                        ),
                    };
                    deferred_repeat_start = Some(OhfdRepeatConfig {
                        tier_plan,
                        is_short_text: tab.tx_schema == OhfdTxSchema::ShortText,
                        text: tab.tx_text.clone(),
                        gap_sec: tab.rep_gap_sec,
                        jitter_max_sec: tab.rep_jitter_sec,
                        offset_plan,
                        power_step: tab.rep_power_step,
                        max_tx: tab.rep_max_tx,
                    });
                }
                if let Err(msg) = &fixed_offset_parsed {
                    ui.add(
                        egui::Label::new(
                            RichText::new(msg)
                                .small()
                                .color(Color32::from_rgb(255, 130, 120)),
                        )
                        .wrap(),
                    );
                } else {
                    let duty_col = if duty_pct >= 50.0 {
                        Color32::from_rgb(245, 175, 85)
                    } else {
                        Color32::from_rgb(145, 165, 185)
                    };
                    ui.label(
                        RichText::new(format!("(~{duty_pct:.0}% duty)"))
                            .small()
                            .color(duty_col),
                    );
                    if let Some(ref reason) = repeat_snap.last_stop_reason {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Last stop: {reason}"))
                                    .small()
                                    .color(Color32::from_rgb(245, 195, 110)),
                            )
                            .wrap(),
                        );
                    }
                }
            }
        });

        ui.add_space(4.0);
        ui.separator();
        ui.add_space(2.0);
        let mut hop_cfg_dirty = false;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Band Hop:").strong()).on_hover_text(
                "Automatic CAT band hopping for OHFD (single-rig skimmer or RX+TX). Any manual QSY, VFO spin, or active QSO immediately stops hopping.",
            );

            wrapping_combo_box(
                ui,
                !hop_active,
                "ohfd_hop_mode",
                126.0,
                hop_cfg.mode.label(),
                |ui| {
                    for m in [
                        OhfdHopMode::RoundRobin,
                        OhfdHopMode::CoordinatedUtc,
                        OhfdHopMode::MlSmart,
                    ] {
                        if ui
                            .selectable_value(&mut hop_cfg.mode, m, m.label())
                            .changed()
                        {
                            hop_cfg_dirty = true;
                        }
                    }
                },
            );

            ui.label("Dwell:");
            wrapping_combo_box(
                ui,
                !hop_active,
                "ohfd_hop_dwell",
                54.0,
                format_hop_dwell_label(hop_cfg.dwell_sec),
                |ui| {
                    for s in [60u32, 120, 180, 300, 600, 900, 1800] {
                        if ui
                            .selectable_value(
                                &mut hop_cfg.dwell_sec,
                                s,
                                format_hop_dwell_label(s),
                            )
                            .changed()
                        {
                            hop_cfg_dirty = true;
                        }
                    }
                },
            );

            ui.label("Settle:");
            wrapping_combo_box(
                ui,
                !hop_active,
                "ohfd_hop_settle",
                50.0,
                format!("{}s", hop_cfg.settle_sec),
                |ui| {
                    for s in [2u32, 3, 5, 10, 15] {
                        if ui
                            .selectable_value(&mut hop_cfg.settle_sec, s, format!("{s}s"))
                            .changed()
                        {
                            hop_cfg_dirty = true;
                        }
                    }
                },
            );

            if ui
                .add_enabled(
                    !hop_active,
                    egui::Checkbox::new(&mut hop_cfg.tx_enabled, "TX"),
                )
                .on_hover_text(
                    "Off = safe RX-only skimmer. On = transmit once per band dwell (after listen-in + random stagger) only on bands with TX checked below.",
                )
                .changed()
            {
                hop_cfg_dirty = true;
            }

            if hop_cfg.mode == OhfdHopMode::MlSmart
                && ui
                    .add_enabled(
                        !hop_active,
                        egui::Checkbox::new(&mut hop_cfg.sticky_on_activity, "Sticky"),
                    )
                    .on_hover_text(
                        "Extend dwell by +1 slot (up to 2x) when fresh OHFD decodes arrive on the active band.",
                    )
                    .changed()
            {
                hop_cfg_dirty = true;
            }

            if hop_active {
                tab.hop_tx_confirm_until = None;
                let stop_hop_btn = egui::Button::new(
                    RichText::new("Stop Hop").strong().color(Color32::WHITE),
                )
                .fill(Color32::from_rgb(185, 110, 35));
                if ui
                    .add(stop_hop_btn)
                    .on_hover_text("Stop automatic OHFD band hopping (aborts any active hop TX)")
                    .clicked()
                {
                    stop_hop_clicked = true;
                }
                let summary = hop_snap.summary_line(Instant::now());
                let col = if tx_active || hop_in_tx {
                    Color32::from_rgb(255, 130, 120)
                } else {
                    Color32::from_rgb(130, 225, 165)
                };
                ui.add(
                    egui::Label::new(RichText::new(summary).monospace().strong().color(col))
                        .wrap(),
                );
            } else {
                let rx_cnt_sel = hop_cfg.bands.iter().filter(|b| b.rx_enabled).count();
                let can_start_hop = is_connected && has_live_cat && rx_cnt_sel > 0 && !tx_active;
                let now_btn = Instant::now();
                if !hop_cfg.tx_enabled
                    || !can_start_hop
                    || tab
                        .hop_tx_confirm_until
                        .is_some_and(|until| now_btn >= until)
                {
                    tab.hop_tx_confirm_until = None;
                }
                let tx_armed = hop_cfg.tx_enabled && tab.hop_tx_confirm_until.is_some();
                if tx_armed {
                    ui.ctx().request_repaint_after(Duration::from_millis(250));
                }
                let hop_hover = if !is_connected {
                    "Connect or start the modem first."
                } else if !has_live_cat {
                    "Requires live CAT frequency control (configure rigctld / flrig / Kenwood CAT in Setup)."
                } else if rx_cnt_sel == 0 {
                    "Enable at least one band below."
                } else if tx_armed {
                    "Click again within 4 s to confirm automated multi-band RF transmissions."
                } else if hop_cfg.tx_enabled {
                    "Start TX-enabled OHFD band hopping (requires second click to confirm RF transmission)."
                } else {
                    "Start RX-only automatic OHFD band hopping across enabled bands. Manual QSY or VFO change stops hopping immediately."
                };
                let start_btn = if tx_armed {
                    egui::Button::new(
                        RichText::new("Confirm TX Hop").strong().color(Color32::WHITE),
                    )
                    .fill(Color32::from_rgb(195, 115, 25))
                } else {
                    egui::Button::new("Start Hop")
                };
                if ui
                    .add_enabled(can_start_hop, start_btn)
                    .on_hover_text(hop_hover)
                    .clicked()
                {
                    if hop_cfg.tx_enabled && !tx_armed {
                        tab.hop_tx_confirm_until = Some(now_btn + Duration::from_secs(4));
                    } else {
                        tab.hop_tx_confirm_until = None;
                        let mut start_cfg = hop_cfg.clone();
                        start_cfg.tx_tier = tab.tx_tier.clone();
                        start_cfg.tx_is_short_text = tab.tx_schema == OhfdTxSchema::ShortText;
                        start_cfg.tx_text = tab.tx_text.clone();
                        deferred_hop_start = Some((
                            start_cfg,
                            tab.tx_schema == OhfdTxSchema::ShortText,
                            tab.tx_text.clone(),
                        ));
                    }
                }
                if !has_live_cat {
                    ui.label(
                        RichText::new("CAT required")
                            .small()
                            .color(Color32::from_rgb(235, 175, 95)),
                    );
                } else if let Some(ref reason) = hop_snap.last_stop_reason {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Last: {reason}"))
                                .small()
                                .color(Color32::from_rgb(245, 195, 110)),
                        )
                        .wrap(),
                    );
                }
            }
        });

        let rx_sel = hop_cfg.bands.iter().filter(|b| b.rx_enabled).count();
        let tx_sel = hop_cfg
            .bands
            .iter()
            .filter(|b| b.rx_enabled && b.tx_enabled)
            .count();
        let bands_hdr = if hop_cfg.tx_enabled {
            format!("Hop Bands ({rx_sel} RX · {tx_sel} TX)")
        } else {
            format!("Hop Bands ({rx_sel} RX · RX-only)")
        };
        egui::CollapsingHeader::new(RichText::new(bands_hdr).small().strong())
            .id_salt("ohfd_hop_bands_hdr")
            .default_open(false)
            .show(ui, |ui| {
                ui.add_enabled_ui(!hop_active, |ui| {
                    // egui::Frame::show() does not wrap inside ui.horizontal_wrapped(), so pack
                    // band pills into explicit horizontal rows using monotonic per-(band, shape)
                    // measured widths (reset on DPI/zoom changes).
                    let ppp_bits = ui.ctx().pixels_per_point().to_bits();
                    if tab.hop_pill_cache_ppp_bits != ppp_bits {
                        tab.hop_pill_widths.clear();
                        tab.hop_pill_cache_ppp_bits = ppp_bits;
                    }
                    let row_avail_w = ui.available_width().max(120.0);
                    let gap = ui.spacing().item_spacing.x;
                    struct PlannedPill {
                        idx: usize,
                        key: u8,
                        show_tx: bool,
                        show_periods: bool,
                        used_w: f32,
                        was_cached: bool,
                    }
                    let mut rows: Vec<Vec<PlannedPill>> = Vec::new();
                    let mut cur_row: Vec<PlannedPill> = Vec::new();
                    let mut cur_w = 0.0_f32;
                    for (idx, b) in hop_cfg.bands.iter().enumerate() {
                        let show_tx = hop_cfg.tx_enabled && b.rx_enabled;
                        let show_periods =
                            hop_cfg.mode == OhfdHopMode::CoordinatedUtc && b.rx_enabled;
                        let key = (b.rx_enabled as u8)
                            | ((show_tx as u8) << 1)
                            | ((show_periods as u8) << 2);
                        let cached = tab
                            .hop_pill_widths
                            .get(&(b.band.clone(), key))
                            .copied()
                            .filter(|w| *w > 10.0);
                        let was_cached = cached.is_some();
                        let used_w = cached.unwrap_or_else(|| {
                            estimate_hop_pill_width(b.band.len(), show_tx, show_periods)
                        });
                        let needed = if cur_row.is_empty() {
                            used_w
                        } else {
                            gap + used_w
                        };
                        if !cur_row.is_empty() && cur_w + needed > row_avail_w {
                            rows.push(std::mem::take(&mut cur_row));
                            cur_w = 0.0;
                        }
                        cur_w += if cur_row.is_empty() {
                            used_w
                        } else {
                            gap + used_w
                        };
                        cur_row.push(PlannedPill {
                            idx,
                            key,
                            show_tx,
                            show_periods,
                            used_w,
                            was_cached,
                        });
                    }
                    if !cur_row.is_empty() {
                        rows.push(cur_row);
                    }

                    let mut needs_relayout = false;
                    for row in rows {
                        ui.horizontal(|ui| {
                            for pill in row {
                                let b = &mut hop_cfg.bands[pill.idx];
                                let pill_col = if b.rx_enabled {
                                    Color32::from_rgb(24, 62, 46)
                                } else {
                                    Color32::from_rgb(36, 40, 48)
                                };
                                // Keep pill layout frozen to pre-click `show_tx`/`show_periods`
                                // for this frame so toggling `rx_enabled` never overflows the row
                                // mid-frame or writes a mismatched width under `pill.key`.
                                let frame_resp = egui::Frame::NONE
                                    .fill(pill_col)
                                    .corner_radius(4.0)
                                    .inner_margin(egui::Margin::symmetric(5, 2))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            if ui.checkbox(&mut b.rx_enabled, &b.band).changed() {
                                                hop_cfg_dirty = true;
                                                needs_relayout = true;
                                            }
                                            if pill.show_tx
                                                && ui
                                                    .checkbox(
                                                        &mut b.tx_enabled,
                                                        RichText::new("TX").small(),
                                                    )
                                                    .on_hover_text(format!(
                                                        "Allow OHFD TX on {}",
                                                        b.band
                                                    ))
                                                    .changed()
                                            {
                                                hop_cfg_dirty = true;
                                            }
                                            if pill.show_periods {
                                                for (flag, lbl, tip) in [
                                                    (&mut b.sunrise, "Sr", "Sunrise"),
                                                    (&mut b.day, "Dy", "Day"),
                                                    (&mut b.sunset, "Ss", "Sunset"),
                                                    (&mut b.night, "Nt", "Night"),
                                                ] {
                                                    let txt = RichText::new(lbl).small().color(
                                                        if *flag {
                                                            Color32::from_rgb(160, 230, 190)
                                                        } else {
                                                            Color32::from_rgb(100, 105, 115)
                                                        },
                                                    );
                                                    if ui
                                                        .selectable_label(*flag, txt)
                                                        .on_hover_text(format!(
                                                            "{tip} period on {}",
                                                            b.band
                                                        ))
                                                        .clicked()
                                                    {
                                                        *flag = !*flag;
                                                        hop_cfg_dirty = true;
                                                    }
                                                }
                                            }
                                        });
                                    });
                                let measured = frame_resp.response.rect.width().ceil();
                                if measured > 10.0 {
                                    let cache_key = (b.band.clone(), pill.key);
                                    let updated = tab
                                        .hop_pill_widths
                                        .get(&cache_key)
                                        .copied()
                                        .map_or(measured, |prev| prev.max(measured));
                                    tab.hop_pill_widths.insert(cache_key, updated);
                                    if (!pill.was_cached && (updated - pill.used_w).abs() > 0.5)
                                        || updated > pill.used_w
                                    {
                                        needs_relayout = true;
                                    }
                                }
                            }
                        });
                    }
                    if needs_relayout {
                        ui.ctx().request_repaint();
                    }
                });
            });
        if hop_cfg_dirty {
            deferred_hop_cfg = Some(hop_cfg);
        }
    });

    ui.add_space(4.0);

    // 4. OHFD Heard / Decodes (left) & Transmissions Sent (right)
    let total_w = ui.available_width().min(viewport_w).max(320.0);
    let remaining_h =
        viewport_h - (ui.cursor().top() - content_top) - ui.spacing().item_spacing.y;
    let side_by_side = total_w >= 720.0;
    let heard_h = if side_by_side {
        let sep_gap = 12.0_f32;
        let spacing_x = ui.spacing().item_spacing.x;
        let sep_total = 2.0 * spacing_x + sep_gap;
        let left_w = ((total_w - sep_total) * 0.58).floor().max(240.0);
        let right_w = (total_w - left_w - sep_total).max(200.0);
        // Decide inner vertical scrolling ONCE for both panes so a wrapped JSONL header on the
        // left never causes Heard and Sent to disagree on inner vs outer vertical scroll.
        let use_inner_vscroll = remaining_h >= 220.0;
        let pane_alloc_h = if use_inner_vscroll { remaining_h } else { 0.0 };
        let mut h_left = 0.0_f32;
        let mut sep_x = 0.0_f32;
        let row_resp = ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, pane_alloc_h),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.set_min_width(left_w);
                    ui.set_max_width(left_w);
                    h_left = show_ohfd_heard_pane(
                        ui,
                        left_w,
                        remaining_h,
                        use_inner_vscroll,
                        &records,
                        log_path.as_deref(),
                        &mut clear_log_clicked,
                    );
                },
            );
            let (sep_rect, _) =
                ui.allocate_exact_size(Vec2::new(sep_gap, 1.0), Sense::hover());
            sep_x = sep_rect.center().x;
            ui.allocate_ui_with_layout(
                Vec2::new(right_w, pane_alloc_h),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.set_min_width(right_w);
                    ui.set_max_width(right_w);
                    let _ = show_ohfd_sent_pane(
                        ui,
                        right_w,
                        remaining_h,
                        use_inner_vscroll,
                        &tx_records,
                        &mut clear_tx_log_clicked,
                    );
                },
            );
        });
        // Paint full-height vertical divider spanning whichever pane is taller.
        let row_rect = row_resp.response.rect;
        ui.painter().line_segment(
            [
                Pos2::new(sep_x, row_rect.top()),
                Pos2::new(sep_x, row_rect.bottom()),
            ],
            Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color),
        );
        h_left
    } else {
        // Stacked narrow layout: budget the separator and derive Sent's height from remaining
        // viewport space after Heard renders so tall stacked viewports never overflow vertically.
        let use_inner_vscroll = remaining_h >= 320.0;
        let sep_h = 18.0_f32;
        let heard_rem = if use_inner_vscroll {
            ((remaining_h - sep_h) * 0.52).max(120.0)
        } else {
            0.0
        };
        let h_left = show_ohfd_heard_pane(
            ui,
            total_w,
            heard_rem,
            use_inner_vscroll,
            &records,
            log_path.as_deref(),
            &mut clear_log_clicked,
        );
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(4.0);
        let sent_rem = if use_inner_vscroll {
            (viewport_h - (ui.cursor().top() - content_top) - ui.spacing().item_spacing.y)
                .max(100.0)
        } else {
            0.0
        };
        let _ = show_ohfd_sent_pane(
            ui,
            total_w,
            sent_rem,
            use_inner_vscroll,
            &tx_records,
            &mut clear_tx_log_clicked,
        );
        h_left
    };

    // Apply deferred actions outside locks
    if let Some(fac) = set_slow_factor {
        ctrl.state.lock().unwrap().ohfd_waterfall.set_slow_factor(fac);
    }
    if clear_wf_clicked {
        ctrl.state.lock().unwrap().ohfd_waterfall.clear();
        tab.last_uploaded_seq = u64::MAX;
    }
    if clear_log_clicked {
        ctrl.clear_ohfd_rx_log();
    }
    if clear_tx_log_clicked {
        ctrl.clear_ohfd_tx_log();
    }
    if let Some((en, hz)) = deferred_cfg {
        ctrl.set_ohfd_config_live(en, hz, None);
    }
    if let Some((tier, is_short_text, text, off)) = deferred_tx {
        ctrl.send_ohfd_beacon_or_text(&tier, is_short_text, &text, off);
    }
    if let Some(cfg) = deferred_repeat_start {
        ctrl.start_ohfd_repeat(cfg);
    }
    if stop_repeat_clicked {
        ctrl.stop_ohfd_repeat("Stopped by operator", false);
    }
    if let Some(cfg) = deferred_hop_cfg {
        ctrl.update_ohfd_hop_config(cfg, true);
    }
    if let Some((cfg, is_short_text, text)) = deferred_hop_start {
        ctrl.start_ohfd_hop(cfg, is_short_text, text);
    }
    if stop_hop_clicked {
        ctrl.stop_ohfd_hop("Stopped by operator", true);
    }
    if abort_tx_clicked {
        ctrl.abort_ohfd_tx();
    }
    if let Some((backoff_db, persist)) = deferred_backoff {
        ctrl.set_ohfd_tx_backoff_db(backoff_db, persist);
    }
    if let Some((mode, fixed_dbm)) = deferred_pwr_setting {
        ctrl.set_ohfd_tx_power_setting(mode, fixed_dbm);
    }
    if dump_clicked {
        ctrl.dump_ohfd_capture();
    }
    heard_h
}

fn ohfd_tx_state_style(state: &str) -> (&'static str, Color32) {
    match state {
        "sending" => ("SENDING", Color32::from_rgb(255, 200, 95)),
        "sent" => ("SENT", Color32::from_rgb(120, 230, 155)),
        "aborted" => ("ABORTED", Color32::from_rgb(245, 180, 95)),
        "failed" => ("FAILED", Color32::from_rgb(255, 115, 110)),
        _ => ("TX", Color32::from_rgb(180, 195, 215)),
    }
}

fn show_ohfd_heard_pane(
    ui: &mut egui::Ui,
    pane_w: f32,
    remaining_h: f32,
    inner_vscroll: bool,
    records: &[OhfdRxRecord],
    log_path: Option<&str>,
    clear_log_clicked: &mut bool,
) -> f32 {
    let pane_top = ui.cursor().top();
    egui::Sides::new().shrink_left().show(
        ui,
        |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("Heard / Decodes ({})", records.len())).strong());
                if let Some(lp) = log_path {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("JSONL: {lp}"))
                                .monospace()
                                .size(10.0)
                                .color(Color32::from_rgb(130, 150, 170)),
                        )
                        .wrap(),
                    );
                }
            });
        },
        |ui| {
            if ui.small_button("Clear List").clicked() {
                *clear_log_clicked = true;
            }
        },
    );

    let header_h = (ui.cursor().top() - pane_top).max(0.0);
    let scroll_h = (remaining_h - header_h - ui.spacing().item_spacing.y).max(100.0);
    let payload_wrap_w = (pane_w - 575.0).max(200.0);
    let heard_scroll = if inner_vscroll {
        egui::ScrollArea::new([true, true])
            .id_salt("ohfd_heard_scroll")
            .max_width(pane_w)
            .max_height(scroll_h)
            .auto_shrink([false, true])
    } else {
        egui::ScrollArea::new([true, false])
            .id_salt("ohfd_heard_scroll")
            .max_width(pane_w)
            .auto_shrink([false, true])
    };
    let heard_out = heard_scroll.show(ui, |ui| {
        if records.is_empty() {
            ui.scope(|ui| {
                ui.set_max_width((pane_w - 8.0).max(120.0));
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "No OHFD decodes yet. Listening asynchronously across the 200 Hz sub-band...",
                        )
                        .color(Color32::from_rgb(145, 160, 180)),
                    )
                    .wrap(),
                );
            });
            return;
        }
        egui::Grid::new("ohfd_heard_table")
            .num_columns(10)
            .striped(true)
            .spacing([10.0, 4.0])
            .show(ui, |ui| {
                for h in [
                    "UTC", "Tier", "Callsign", "Grid", "Pwr", "SNR", "Drift", "Stage",
                    "Audio Hz", "Payload",
                ] {
                    ui.label(RichText::new(h).strong().monospace().size(10.5));
                }
                ui.end_row();

                for r in records {
                    let ts = r.ts_utc.get(11..19).unwrap_or(&r.ts_utc);
                    let pwr = r
                        .power_dbm
                        .map(|p| format!("{p:+} dBm"))
                        .unwrap_or_else(|| "N/A".to_owned());
                    ui.label(RichText::new(ts).monospace().size(10.5));
                    ui.label(
                        RichText::new(&r.tier)
                            .monospace()
                            .size(10.5)
                            .color(Color32::from_rgb(245, 195, 85)),
                    );
                    ui.label(RichText::new(&r.full_callsign).monospace().strong().size(10.5));
                    ui.label(
                        RichText::new(r.grid.as_deref().unwrap_or("NO_FIX"))
                            .monospace()
                            .size(10.5),
                    );
                    ui.label(RichText::new(pwr).monospace().size(10.5));
                    ui.label(
                        RichText::new(format!("{:+.1} dB", r.snr_2500_db))
                            .monospace()
                            .size(10.5),
                    );
                    ui.label(
                        RichText::new(format!("{:+.2} Hz/m", r.drift_hz_per_min))
                            .monospace()
                            .size(10.5),
                    );
                    ui.label(RichText::new(&r.decoder_stage).monospace().size(10.5));
                    ui.label(
                        RichText::new(format!("{:.1}", r.carrier_hz))
                            .monospace()
                            .size(10.5),
                    );
                    ui.scope(|ui| {
                        ui.set_max_width(payload_wrap_w);
                        ui.add(
                            egui::Label::new(
                                RichText::new(r.payload_summary()).monospace().size(10.5),
                            )
                            .wrap(),
                        );
                    });
                    ui.end_row();
                }
            });
    });
    heard_out.inner_rect.height()
}

fn show_ohfd_sent_pane(
    ui: &mut egui::Ui,
    pane_w: f32,
    remaining_h: f32,
    inner_vscroll: bool,
    tx_records: &[OhfdTxRecord],
    clear_tx_log_clicked: &mut bool,
) -> f32 {
    let pane_top = ui.cursor().top();
    let sent_ok = tx_records.iter().filter(|r| r.state == "sent").count();
    let failed_cnt = tx_records
        .iter()
        .filter(|r| matches!(r.state.as_str(), "aborted" | "failed"))
        .count();
    egui::Sides::new().shrink_left().show(
        ui,
        |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!("Transmissions Sent ({})", tx_records.len())).strong(),
                );
                if failed_cnt > 0 {
                    ui.label(
                        RichText::new(format!("({sent_ok} sent · {failed_cnt} err)"))
                            .small()
                            .color(Color32::from_rgb(245, 180, 100)),
                    );
                }
            });
        },
        |ui| {
            if ui.small_button("Clear TX").clicked() {
                *clear_tx_log_clicked = true;
            }
        },
    );

    let header_h = (ui.cursor().top() - pane_top).max(0.0);
    let scroll_h = (remaining_h - header_h - ui.spacing().item_spacing.y).max(100.0);
    let payload_wrap_w = (pane_w - 430.0).max(160.0);
    let sent_scroll = if inner_vscroll {
        egui::ScrollArea::new([true, true])
            .id_salt("ohfd_sent_scroll")
            .max_width(pane_w)
            .max_height(scroll_h)
            .auto_shrink([false, true])
    } else {
        egui::ScrollArea::new([true, false])
            .id_salt("ohfd_sent_scroll")
            .max_width(pane_w)
            .auto_shrink([false, true])
    };
    let sent_out = sent_scroll.show(ui, |ui| {
        if tx_records.is_empty() {
            ui.scope(|ui| {
                ui.set_max_width((pane_w - 8.0).max(120.0));
                ui.add(
                    egui::Label::new(
                        RichText::new("No OHFD transmissions sent yet.")
                            .color(Color32::from_rgb(145, 160, 180)),
                    )
                    .wrap(),
                );
            });
            return;
        }
        egui::Grid::new("ohfd_sent_table")
            .num_columns(9)
            .striped(true)
            .spacing([8.0, 4.0])
            .show(ui, |ui| {
                for h in [
                    "UTC", "Status", "Tier", "Band", "Pwr / Drive", "Tone Hz", "Dur", "Src",
                    "Payload",
                ] {
                    ui.label(RichText::new(h).strong().monospace().size(10.5));
                }
                ui.end_row();

                for r in tx_records {
                    let ts = r.ts_utc.get(11..19).unwrap_or(&r.ts_utc);
                    let ts_tip = match r.completed_utc.as_deref() {
                        Some(done) => format!("Started: {}\nFinished: {}", r.ts_utc, done),
                        None => format!("Started: {}", r.ts_utc),
                    };
                    ui.label(RichText::new(ts).monospace().size(10.5))
                        .on_hover_text(ts_tip);

                    let (st_lbl, st_col) = ohfd_tx_state_style(&r.state);
                    let st_resp = ui.label(
                        RichText::new(st_lbl)
                            .monospace()
                            .strong()
                            .size(10.5)
                            .color(st_col),
                    );
                    if let Some(reason) = r.reason.as_deref() {
                        st_resp.on_hover_text(reason);
                    }

                    ui.label(
                        RichText::new(&r.tier)
                            .monospace()
                            .size(10.5)
                            .color(Color32::from_rgb(245, 195, 85)),
                    );

                    let band_lbl = r.band_label();
                    let band_tip = match (r.dial_freq_hz, r.rf_freq_hz) {
                        (Some(d), Some(rf)) => {
                            format!("Dial: {:.4} MHz\nRF tone0: {:.6} MHz", d / 1e6, rf / 1e6)
                        }
                        (Some(d), None) => format!("Dial: {:.4} MHz", d / 1e6),
                        _ => "Dial frequency unavailable".to_owned(),
                    };
                    ui.label(RichText::new(band_lbl).monospace().size(10.5))
                        .on_hover_text(band_tip);

                    let pwr_str = match r.power_dbm {
                        Some(p) => format!("{p:+}dBm"),
                        None => "N/A".to_owned(),
                    };
                    let drive_str = format_ohfd_drive_db(r.tx_backoff_db);
                    ui.label(
                        RichText::new(format!("{pwr_str} ({drive_str})"))
                            .monospace()
                            .size(10.5),
                    );

                    let tone_str = if r.tone0_hz > 0.0 {
                        format!("{:.1}", r.tone0_hz)
                    } else {
                        "--".to_owned()
                    };
                    ui.label(RichText::new(tone_str).monospace().size(10.5))
                        .on_hover_text(format!(
                            "Tone-0 audio frequency · seq={} · call={}{}",
                            r.seq,
                            r.full_callsign,
                            r.grid
                                .as_deref()
                                .map(|g| format!(" · grid={g}"))
                                .unwrap_or_default()
                        ));

                    let dur_str = if r.duration_sec > 0.05 {
                        format!("{:.1}s", r.duration_sec)
                    } else {
                        "--".to_owned()
                    };
                    ui.label(RichText::new(dur_str).monospace().size(10.5));

                    let src_lbl = r.source.as_deref().unwrap_or("Daemon");
                    ui.label(
                        RichText::new(src_lbl)
                            .monospace()
                            .size(10.5)
                            .color(Color32::from_rgb(155, 185, 210)),
                    );

                    let mut payload_txt = r.payload_summary();
                    if let Some(reason) = r.reason.as_deref() {
                        if !reason.is_empty() {
                            payload_txt.push_str(&format!(" — {reason}"));
                        }
                    }
                    ui.scope(|ui| {
                        ui.set_max_width(payload_wrap_w);
                        ui.add(
                            egui::Label::new(RichText::new(payload_txt).monospace().size(10.5))
                                .wrap(),
                        );
                    });
                    ui.end_row();
                }
            });
    });
    sent_out.inner_rect.height()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ohfd_directory_link_button_opens_ohfd_org_on_click() {
        let ctx = egui::Context::default();
        let mut btn_rect = Rect::NOTHING;

        // Frame 1: render button without clicking — no URL opened.
        let out1 = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                btn_rect = show_ohfd_directory_link_button(ui).rect;
            });
        });
        assert!(btn_rect.width() > 40.0 && btn_rect.height() > 14.0);
        assert!(
            !out1
                .platform_output
                .commands
                .iter()
                .any(|c| matches!(c, egui::OutputCommand::OpenUrl(_))),
            "must not open URL without click"
        );

        // Verify the external-link arrow glyph resolves to a real glyph (not a missing-glyph tofu box).
        ctx.fonts_mut(|f| {
            let font_id = egui::FontId::proportional(11.5);
            let missing_g = f.layout_no_wrap("\u{E000}".to_owned(), font_id.clone(), Color32::WHITE);
            let missing_uv = missing_g.rows[0].glyphs[0].uv_rect;
            let galley = f.layout_no_wrap("ohfd.org ↗".to_owned(), font_id, Color32::WHITE);
            let g = galley
                .rows
                .iter()
                .flat_map(|r| r.glyphs.iter())
                .find(|g| g.chr == '↗')
                .expect("external-link arrow glyph not laid out");
            assert_ne!(
                g.uv_rect, missing_uv,
                "default egui proportional font renders '↗' as a missing-glyph tofu box"
            );
        });

        // Frame 2: press and release primary pointer on the button center.
        let center = btn_rect.center();
        let mut click_input = egui::RawInput::default();
        click_input.events.push(egui::Event::PointerMoved(center));
        click_input.events.push(egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run_ui(click_input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                show_ohfd_directory_link_button(ui);
            });
        });

        let mut release_input = egui::RawInput::default();
        release_input.events.push(egui::Event::PointerMoved(center));
        release_input.events.push(egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        let out_click = ctx.run_ui(release_input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                show_ohfd_directory_link_button(ui);
            });
        });

        let opened: Vec<&egui::OpenUrl> = out_click
            .platform_output
            .commands
            .iter()
            .filter_map(|c| match c {
                egui::OutputCommand::OpenUrl(u) => Some(u),
                _ => None,
            })
            .collect();
        assert_eq!(opened.len(), 1, "expected exactly one OpenUrl command");
        assert_eq!(opened[0].url, "https://ohfd.org");
        assert!(opened[0].new_tab);
    }

    #[test]
    fn deep_snr_tab_ohfd_link_fits_inside_window_at_min_and_default_widths() {
        for win_w in [920.0_f32, 1240.0] {
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
            let ctrl = Arc::new(AppController::with_profile(
                ohf_app::ClientConfig::default(),
                None,
                wake,
            ));
            let mut tab = DeepSnrTabState::default();
            let mut center_input = "2600".to_owned();
            let mut center_err = None;
            let ctx = egui::Context::default();
            let mut max_right = 0.0_f32;
            let mut panel_right = win_w;
            for _ in 0..3 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(win_w, 720.0),
                    )),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(input, |ui| {
                    let resp = egui::CentralPanel::default().show(ui, |ui| {
                        let avail_right = ui.max_rect().right();
                        show_deep_snr_tab(
                            ui,
                            &ctrl,
                            &mut tab,
                            &mut center_input,
                            &mut center_err,
                            true,
                        );
                        (ui.min_rect().right(), avail_right)
                    });
                    max_right = resp.inner.0;
                    panel_right = resp.inner.1;
                });
                out.textures_delta.clear();
            }
            assert!(
                max_right <= panel_right + 0.5,
                "win_w={win_w}: Deep-SNR tab content right edge {max_right:.1} overflows inner right margin {panel_right:.1}"
            );
        }
    }

    fn seed_ohfd_records(ctrl: &AppController, count: usize) {
        let mut st = ctrl.state.lock().unwrap();
        for i in 0..count {
            st.ohfd_rx_log.push_back(OhfdRxRecord {
                ts_utc: format!("2026-12-27T23:{:02}:{:02}.000Z", (i / 60) % 60, i % 60),
                tier: "OHFD30".to_owned(),
                full_callsign: format!("NT7S-{i}"),
                grid: Some("CN85kc".to_owned()),
                power_dbm: Some(10),
                seq: (i % 8) as u8,
                schema: 0,
                payload: Default::default(),
                carrier_hz: 2600.0 + (i as f32 * 0.5),
                rf_freq_hz: Some(14_087_600.0),
                snr_2500_db: -18.5,
                drift_hz_per_min: 0.12,
                decoder_stage: "BP".to_owned(),
                raw_hex: "00".to_owned(),
            });
        }
    }

    fn find_painted_text_rects(
        shapes: &[egui::epaint::ClippedShape],
        needle: &str,
    ) -> Vec<(egui::Rect, egui::Rect)> {
        fn walk(
            shape: &egui::Shape,
            clip: egui::Rect,
            needle: &str,
            out: &mut Vec<(egui::Rect, egui::Rect)>,
        ) {
            match shape {
                egui::Shape::Text(ts) => {
                    if ts.galley.text().contains(needle) {
                        out.push((ts.visual_bounding_rect(), clip));
                    }
                }
                egui::Shape::Vec(v) => {
                    for s in v {
                        walk(s, clip, needle, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for cs in shapes {
            walk(&cs.shape, cs.clip_rect, needle, &mut out);
        }
        out
    }

    struct DeepSnrTestHarness {
        ctx: egui::Context,
        screen: egui::Rect,
        t: f64,
        ctrl: Arc<AppController>,
        tab: DeepSnrTabState,
        center_input: String,
        center_err: Option<String>,
    }

    impl DeepSnrTestHarness {
        fn new(ctrl: Arc<AppController>, width: f32, height: f32) -> Self {
            Self {
                ctx: egui::Context::default(),
                screen: egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, height)),
                t: 0.0,
                ctrl,
                tab: DeepSnrTabState::default(),
                center_input: "2600".to_owned(),
                center_err: None,
            }
        }

        fn run_frame_full(
            &mut self,
            events: Vec<egui::Event>,
        ) -> (
            Vec<egui::epaint::ClippedShape>,
            egui::scroll_area::ScrollAreaOutput<f32>,
            egui::Rect,
            Duration,
        ) {
            self.t += 0.016;
            let input = egui::RawInput {
                screen_rect: Some(self.screen),
                time: Some(self.t),
                events,
                ..Default::default()
            };
            let mut outer_so = None;
            let mut tab_rect = egui::Rect::NOTHING;
            let mut out = self.ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    // Realistic window chrome matching OhfGuiApp: top HUD (~56 px) + default 270 px
                    // RF deck + splitter + tab bar.
                    ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 56.0 + 270.0),
                        egui::Sense::hover(),
                    );
                    ui.horizontal(|ui| {
                        ui.label("Deep-SNR (OHFD)");
                    });
                    ui.separator();
                    tab_rect = ui.available_rect_before_wrap();
                    outer_so = Some(show_deep_snr_tab_inner(
                        ui,
                        &self.ctrl,
                        &mut self.tab,
                        &mut self.center_input,
                        &mut self.center_err,
                        true,
                    ));
                });
            });
            out.textures_delta.clear();
            let repaint_delay = out
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|v| v.repaint_delay)
                .unwrap_or(Duration::MAX);
            (out.shapes, outer_so.unwrap(), tab_rect, repaint_delay)
        }

        fn run_frame(
            &mut self,
            events: Vec<egui::Event>,
        ) -> (
            Vec<egui::epaint::ClippedShape>,
            egui::scroll_area::ScrollAreaOutput<f32>,
            egui::Rect,
        ) {
            let (shapes, so, tab_rect, _) = self.run_frame_full(events);
            (shapes, so, tab_rect)
        }
    }

    #[test]
    fn deep_snr_tab_default_1240x820_with_chrome_reveals_hop_bands_and_last_decode() {
        // Default 1240 x 820 window with top HUD + 270 px RF deck + tab bar (~440 px tab viewport)
        // and 25 populated decodes ("NT7S-0" is the oldest / bottom-most row).
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let ctrl = Arc::new(AppController::with_profile(
            ohf_app::ClientConfig::default(),
            None,
            wake,
        ));
        seed_ohfd_records(&ctrl, 25);
        let mut h = DeepSnrTestHarness::new(ctrl, 1240.0, 820.0);

        let (_, _, tab_rect) = h.run_frame(vec![]);
        let (_, so1, _) = h.run_frame(vec![]);
        let max_scroll = (so1.content_size.y - so1.inner_rect.height()).max(0.0);
        assert!(
            max_scroll > 200.0,
            "expected populated default 1240x820 window to overflow tab viewport (content={:.1}, viewport={:.1})",
            so1.content_size.y,
            so1.inner_rect.height()
        );

        // Scroll downward in steps hovering the lower half of the tab so we verify:
        // (1) Hop Bands becomes fully visible inside tab_rect,
        // (2) nested Heard table does not hijack vertical scroll on compact viewports, and
        // (3) the bottom-most decode row ("NT7S-0") becomes visibly painted inside tab_rect.
        let hover_lower = egui::pos2(tab_rect.center().x, tab_rect.bottom() - 36.0);
        let mut hop_bands_visible = false;
        let mut shapes = Vec::new();
        let mut scrolled_y = 0.0_f32;
        for _ in 0..10 {
            let _ = h.run_frame(vec![
                egui::Event::PointerMoved(hover_lower),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -(max_scroll / 6.0 + 40.0)),
                    modifiers: egui::Modifiers::NONE,
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Trackpad,
                },
            ]);
            for _ in 0..4 {
                let (s, so, _) = h.run_frame(vec![]);
                shapes = s;
                scrolled_y = so.state.clamped_offset().y;
                if find_painted_text_rects(&shapes, "Hop Bands").iter().any(|(r, c)| {
                    r.intersects(*c)
                        && r.top() >= tab_rect.top() - 1.0
                        && r.bottom() <= tab_rect.bottom() + 1.0
                }) {
                    hop_bands_visible = true;
                }
            }
        }
        assert!(
            hop_bands_visible,
            "Hop Bands header must become fully visible inside tab_rect ({tab_rect:?}) on default 1240x820 window"
        );
        assert!(
            scrolled_y >= max_scroll - 1.0,
            "expected outer ScrollArea to reach bottom (max_scroll={max_scroll:.1}), got offset.y={scrolled_y:.1}"
        );
        let last_row_hits = find_painted_text_rects(&shapes, "NT7S-0");
        assert!(
            last_row_hits.iter().any(|(r, c)| {
                r.intersects(*c)
                    && r.top() >= tab_rect.top() - 1.0
                    && r.bottom() <= tab_rect.bottom() + 2.0
            }),
            "bottom-most decode row NT7S-0 must be visibly painted inside tab_rect ({tab_rect:?}); hits={last_row_hits:?}"
        );
    }

    #[test]
    fn deep_snr_tab_fills_remaining_height_without_outer_scroll_on_tall_desktop() {
        // Tall 1440p desktop window with realistic HUD + 270 px RF deck + tab bar (~880 px tab area).
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let ctrl = Arc::new(AppController::with_profile(
            ohf_app::ClientConfig::default(),
            None,
            wake,
        ));
        seed_ohfd_records(&ctrl, 30);
        let mut h = DeepSnrTestHarness::new(ctrl, 1440.0, 1260.0);

        let mut content_h = 0.0_f32;
        let mut viewport_h = 0.0_f32;
        let mut heard_h = 0.0_f32;
        for _ in 0..3 {
            let (_, so, _) = h.run_frame(vec![]);
            content_h = so.content_size.y;
            viewport_h = so.inner_rect.height();
            heard_h = so.inner;
        }

        assert!(
            content_h <= viewport_h + 2.0,
            "tall desktop viewport ({viewport_h:.1} px) should not overflow outer Deep-SNR ScrollArea (content={content_h:.1} px)"
        );
        assert!(
            heard_h > 300.0,
            "Heard / Decodes table should expand into remaining tall desktop height (>300 px), got {heard_h:.1} px"
        );
    }

    #[test]
    fn deep_snr_tab_min_920x620_with_chrome_keeps_wide_payload_visible_and_scrolls_when_narrower() {
        let wide_marker = "WIDE_PAYLOAD_END_MARKER";
        let long_text = format!(
            "LONG_TELEMETRY_LINE_0123456789_ABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789_{wide_marker}"
        );
        let make_ctrl = || {
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
            let ctrl = Arc::new(AppController::with_profile(
                ohf_app::ClientConfig::default(),
                None,
                wake,
            ));
            seed_ohfd_records(&ctrl, 5);
            let wide_payload = ohf_app::serde_json::from_str(&format!(
                r#"{{"kind": "short_text", "text": "{long_text}"}}"#
            ))
            .unwrap();
            ctrl.state.lock().unwrap().ohfd_rx_log.push_back(OhfdRxRecord {
                ts_utc: "2026-12-27T23:59:59.000Z".to_owned(),
                tier: "OHFD120".to_owned(),
                full_callsign: "NT7S-WIDE".to_owned(),
                grid: Some("CN85kc".to_owned()),
                power_dbm: Some(30),
                seq: 7,
                schema: 4,
                payload: wide_payload,
                carrier_hz: 2600.0,
                rf_freq_hz: Some(14_087_600.0),
                snr_2500_db: -22.9,
                drift_hz_per_min: 0.05,
                decoder_stage: "OSD1".to_owned(),
                raw_hex: "00".to_owned(),
            });
            ctrl
        };

        // 1. Wide desktop (1440 x 820) with side-by-side Heard + Transmissions Sent panes:
        //    Hop Bands becomes visible on vertical scroll, and the wide payload wraps cleanly
        //    inside the left Heard pane with zero right-edge clipping.
        {
            let mut h = DeepSnrTestHarness::new(make_ctrl(), 1440.0, 820.0);
            let (_, _, tab_rect) = h.run_frame(vec![]);
            let _ = h.run_frame(vec![]);

            let mut hop_bands_visible = false;
            let mut shapes = Vec::new();
            for _ in 0..8 {
                let _ = h.run_frame(vec![
                    egui::Event::PointerMoved(tab_rect.center()),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, -90.0),
                        modifiers: egui::Modifiers::NONE,
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Trackpad,
                    },
                ]);
                for _ in 0..4 {
                    let (s, _, _) = h.run_frame(vec![]);
                    shapes = s;
                    if find_painted_text_rects(&shapes, "Hop Bands").iter().any(|(r, c)| {
                        r.intersects(*c)
                            && r.top() >= tab_rect.top() - 1.0
                            && r.bottom() <= tab_rect.bottom() + 1.0
                    }) {
                        hop_bands_visible = true;
                    }
                }
            }
            assert!(
                hop_bands_visible,
                "Hop Bands header must become visible inside 1440x820 tab_rect ({tab_rect:?})"
            );
            let (p_rect, p_clip) = find_painted_text_rects(&shapes, wide_marker)
                .into_iter()
                .find(|(r, c)| r.intersects(*c))
                .expect("wrapped wide payload must be visibly painted at 1440x820");
            assert!(
                p_rect.right() <= p_clip.right() + 2.0 && p_rect.right() <= tab_rect.right() + 2.0,
                "wrapped wide payload right edge ({:.1}) must fit completely inside Heard clip ({:.1})",
                p_rect.right(),
                p_clip.right()
            );
        }

        // 2. Minimum supported window (920 x 620) with side-by-side Heard + Transmissions Sent:
        //    Verify horizontal trackpad wheel over the left Heard table scrolls the overflowed
        //    payload right edge cleanly inside its clip rect without disturbing the right pane.
        {
            let mut h = DeepSnrTestHarness::new(make_ctrl(), 920.0, 620.0);
            let (_, _, tab_rect) = h.run_frame(vec![]);
            let _ = h.run_frame(vec![]);

            let _ = h.run_frame(vec![
                egui::Event::PointerMoved(tab_rect.center()),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -600.0),
                    modifiers: egui::Modifiers::NONE,
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Trackpad,
                },
            ]);
            let mut shapes = Vec::new();
            for _ in 0..15 {
                let (s, _, _) = h.run_frame(vec![]);
                shapes = s;
            }
            // Scroll horizontally over the visible NT7S-WIDE row inside the left Heard pane
            // and verify the wrapped wide payload becomes visibly painted inside its clip rect.
            let (call_r, call_c) = find_painted_text_rects(&shapes, "NT7S-WIDE")
                .into_iter()
                .find(|(r, c)| r.intersects(*c))
                .expect("NT7S-WIDE row must be visibly painted at 920x620");
            assert!(
                find_painted_text_rects(&shapes, wide_marker)
                    .into_iter()
                    .all(|(r, c)| r.right() > c.right() + 10.0),
                "expected 920 px side-by-side Heard pane to need horizontal scroll for wide payload"
            );

            let hover = egui::pos2(
                call_c.center().x,
                call_r
                    .center()
                    .y
                    .clamp(call_c.top() + 4.0, call_c.bottom() - 4.0),
            );
            let _ = h.run_frame(vec![
                egui::Event::PointerMoved(hover),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(-500.0, 0.0),
                    modifiers: egui::Modifiers::NONE,
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Trackpad,
                },
            ]);
            for _ in 0..15 {
                let (s, _, _) = h.run_frame(vec![]);
                shapes = s;
            }
            let (p_after, c_after) = find_painted_text_rects(&shapes, wide_marker)
                .into_iter()
                .find(|(r, c)| r.intersects(*c))
                .expect("wide payload must be visibly painted after horizontal scroll at 920x620");
            assert!(
                p_after.right() <= c_after.right() + 2.0,
                "horizontal scroll on compact 920x620 Heard pane must bring wide payload ({:.1}) inside clip ({:.1})",
                p_after.right(),
                c_after.right()
            );
        }
    }

    fn all_painted_texts(
        shapes: &[egui::epaint::ClippedShape],
    ) -> Vec<(String, egui::Rect, egui::Rect)> {
        fn walk(
            shape: &egui::Shape,
            clip: egui::Rect,
            out: &mut Vec<(String, egui::Rect, egui::Rect)>,
        ) {
            match shape {
                egui::Shape::Text(ts) => {
                    out.push((ts.galley.text().to_owned(), ts.visual_bounding_rect(), clip));
                }
                egui::Shape::Vec(v) => {
                    for s in v {
                        walk(s, clip, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for cs in shapes {
            walk(&cs.shape, cs.clip_rect, &mut out);
        }
        out
    }

    fn click_at(h: &mut DeepSnrTestHarness, pos: egui::Pos2) -> (
        Vec<egui::epaint::ClippedShape>,
        egui::scroll_area::ScrollAreaOutput<f32>,
        egui::Rect,
    ) {
        let _ = h.run_frame(vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        h.run_frame(vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ])
    }

    fn make_test_link_status(active_run: bool, cat_live: bool) -> ohf_proto::LinkStatus {
        let mut ls: ohf_proto::LinkStatus = ohf_app::serde_json::from_str(
            r#"{
                "callsign":"NT7S","state":"IDLE","peer":null,"session_id":0,
                "last_disconnect_reason":null,"tx_gear":"G2","tx_bps":1800,
                "narrow_only":false,"narrow_locked":false,"unattended":false,
                "regulatory_blocks":0,"channel_busy":false,"ignore_busy":false,
                "session_carrier_hz":1500.0,"narrow_slots_hz":[],"monitor_dgrams":false,
                "dial_freq_hz":14085000.0,"rx_snr_db":null,"rx_evm_db":null,
                "tx_check":{"state":"untested","reports":0,"strong_reports":0,"best_evm_db":null,"best_peer":null,"best_gear":null,"best_utc":null},
                "rx_cfo_hz":0.0,"hum_freq_hz":0.0,"delay_spread_ms":0.0,"doppler_coherence":1.0,
                "tx_queue_bytes":0,"pending_dgrams":0,"pending_beacons":0,"heard_count":0,
                "in_flight_seq":null,"in_flight_rv":null,"frames_tx":0,"frames_rx":0,
                "harq_repairs_tx":0,"harq_repairs_rx":0,"bytes_tx_app":0,"bytes_rx_app":0,
                "bytes_tx_wire":0
            }"#,
        )
        .unwrap();
        ls.ohfd_enabled = Some(true);
        ls.ohfd_center_hz = Some(2600.0);
        ls.ohfd_tx_active = active_run;
        ls.ohfd_last_error = Some(
            "Transient OHFD backend warning with a long descriptive message that should wrap cleanly inside narrow windows".to_owned(),
        );
        ls.ohfd_log_path = Some(
            r"C:\Users\JasonMilldrum\AppData\Roaming\open-hf-2800\profiles\NT7S\ohfd_rx_20261227_log.jsonl".to_owned(),
        );
        ls.igate_active = Some(true);
        ls.igate_aprs_sent = 12;
        ls.igate_sondehub_sent = 4;
        ls.igate_psk_forwarded = 31;
        ls.igate_last_error = Some(
            "SondeHub upload HTTP 503 Service Unavailable — retrying with exponential backoff".to_owned(),
        );
        ls.cat_live = Some(cat_live);
        ls
    }

    fn expand_hop_bands(h: &mut DeepSnrTestHarness, tab_rect: egui::Rect) {
        let mut hdr_pos = None;
        for _ in 0..10 {
            let (shapes, _, _) = h.run_frame(vec![]);
            if let Some((r, _)) = find_painted_text_rects(&shapes, "Hop Bands")
                .into_iter()
                .find(|(r, c)| {
                    r.intersects(*c)
                        && r.top() >= tab_rect.top() + 2.0
                        && r.bottom() <= tab_rect.bottom() - 4.0
                })
            {
                hdr_pos = Some(r.center());
                break;
            }
            let _ = h.run_frame(vec![
                egui::Event::PointerMoved(tab_rect.center()),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -90.0),
                    modifiers: egui::Modifiers::NONE,
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Trackpad,
                },
            ]);
            for _ in 0..3 {
                let _ = h.run_frame(vec![]);
            }
        }
        let hdr_pos = hdr_pos.expect("Hop Bands header must be clickable");
        let _ = click_at(h, hdr_pos);
    }

    #[test]
    fn deep_snr_tab_narrow_and_half_screen_never_overflows_horizontally() {
        // Test wide (1440), Windows half-screen (960), minimum (920), 125%-DPI half-screen (768),
        // and compact (560) viewports across CoordinatedUtc, MlSmart, RoundRobin, TX on/off,
        // active runs, error badges, and CAT-required / Confirm TX Hop states.
        struct Case {
            win_w: f32,
            win_h: f32,
            mode: OhfdHopMode,
            tx_enabled: bool,
            active_run: bool,
            cat_live: bool,
            arm_confirm: bool,
            inject_errors: bool,
        }
        let cases = [
            Case { win_w: 1440.0, win_h: 900.0, mode: OhfdHopMode::CoordinatedUtc, tx_enabled: true, active_run: false, cat_live: true, arm_confirm: false, inject_errors: false },
            Case { win_w: 960.0, win_h: 1000.0, mode: OhfdHopMode::CoordinatedUtc, tx_enabled: true, active_run: false, cat_live: true, arm_confirm: false, inject_errors: false },
            Case { win_w: 920.0, win_h: 620.0, mode: OhfdHopMode::CoordinatedUtc, tx_enabled: true, active_run: false, cat_live: true, arm_confirm: true, inject_errors: true },
            Case { win_w: 768.0, win_h: 800.0, mode: OhfdHopMode::CoordinatedUtc, tx_enabled: true, active_run: false, cat_live: true, arm_confirm: false, inject_errors: false },
            Case { win_w: 768.0, win_h: 800.0, mode: OhfdHopMode::MlSmart, tx_enabled: false, active_run: false, cat_live: false, arm_confirm: false, inject_errors: false },
            Case { win_w: 768.0, win_h: 800.0, mode: OhfdHopMode::RoundRobin, tx_enabled: true, active_run: true, cat_live: true, arm_confirm: false, inject_errors: false },
            Case { win_w: 560.0, win_h: 700.0, mode: OhfdHopMode::CoordinatedUtc, tx_enabled: true, active_run: false, cat_live: true, arm_confirm: false, inject_errors: true },
        ];

        for c in cases {
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
            let mut cfg = ohf_app::ClientConfig::default();
            cfg.ohfd_hop.mode = c.mode;
            cfg.ohfd_hop.tx_enabled = c.tx_enabled;
            for b in &mut cfg.ohfd_hop.bands {
                b.rx_enabled = true;
                b.tx_enabled = c.tx_enabled;
            }
            let ctrl = Arc::new(AppController::with_profile(cfg, None, wake));
            let ls = make_test_link_status(c.active_run, c.cat_live);
            {
                let mut st = ctrl.state.lock().unwrap();
                st.link_status = Some(ls);
                if c.active_run {
                    st.ohfd_repeat.active = true;
                    st.ohfd_repeat.phase = OhfdRepeatPhase::Waiting {
                        wait_until: Instant::now() + Duration::from_secs(45),
                        total_wait_sec: 120,
                        next_tier: "OHFD60".to_owned(),
                        deferred_busy: false,
                    };
                    st.ohfd_repeat.sent_count = 3;
                    st.ohfd_hop.active = true;
                    st.ohfd_hop.phase = OhfdHopPhase::Listening;
                    st.ohfd_hop.current_band = Some("20m".to_owned());
                    st.ohfd_hop.next_hop_at = Some(Instant::now() + Duration::from_secs(120));
                } else {
                    st.ohfd_repeat.last_stop_reason = Some(
                        "Stopped automatically due to incoming L2 CONNECT activity on 20m".to_owned(),
                    );
                    st.ohfd_hop.last_stop_reason = Some(
                        "Manual VFO tuning detected on rigctld (14.085 -> 14.074 MHz)".to_owned(),
                    );
                }
            }
            seed_ohfd_records(&ctrl, 3);
            {
                let mut st = ctrl.state.lock().unwrap();
                for (tx_id, state, tier, dial, reason, src) in [
                    (1u64, "sent", "OHFD30", 14_085_000.0, None, Some("Single")),
                    (2, "aborted", "OHFD60", 10_145_000.0, Some("Aborted by operator"), Some("Repeat")),
                    (3, "failed", "OHFD120", 7_044_000.0, Some("Channel busy"), Some("Hop")),
                ] {
                    st.ohfd_tx_log.push_back(OhfdTxRecord {
                        conn_epoch: 1,
                        tx_id,
                        state: state.to_owned(),
                        ts_utc: "2026-12-27T23:55:00Z".to_owned(),
                        completed_utc: Some("2026-12-27T23:55:28Z".to_owned()),
                        tier: tier.to_owned(),
                        full_callsign: "NT7S".to_owned(),
                        grid: Some("CN85kc".to_owned()),
                        power_dbm: Some(30),
                        tx_backoff_db: 10.0,
                        seq: tx_id as u8,
                        schema: 0,
                        payload: ohf_app::serde_json::from_str(
                            r#"{"kind":"beacon","caps":0,"tag":"POTA"}"#,
                        )
                        .unwrap(),
                        tone0_hz: 2584.2,
                        dial_freq_hz: Some(dial),
                        rf_freq_hz: Some(dial + 2584.2),
                        duration_sec: 27.5,
                        reason: reason.map(str::to_owned),
                        source: src.map(str::to_owned),
                    });
                }
            }
            let mut h = DeepSnrTestHarness::new(ctrl, c.win_w, c.win_h);
            if c.arm_confirm {
                h.tab.hop_tx_confirm_until = Some(Instant::now() + Duration::from_secs(4));
            }
            if c.inject_errors {
                h.center_err = Some("400..3200 Hz".to_owned());
                h.tab.tx_offset_input = "999".to_owned();
                h.tab.rep_offset = RepeatOffsetChoice::Fixed;
            }

            let (_, _, tab_rect) = h.run_frame(vec![]);
            let _ = h.run_frame(vec![]);
            expand_hop_bands(&mut h, tab_rect);

            // Frame 0 right after expanding Hop Bands must already fit without horizontal overflow,
            // and remain bounded after settling measured pill widths.
            let (_, so_frame0, _) = h.run_frame(vec![]);
            assert!(
                so_frame0.content_size.x <= so_frame0.inner_rect.width() + 2.0,
                "win={}x{} mode={:?} active={}: Frame-0 content_size.x ({:.1}) overflows viewport width ({:.1})",
                c.win_w,
                c.win_h,
                c.mode,
                c.active_run,
                so_frame0.content_size.x,
                so_frame0.inner_rect.width()
            );

            let mut so = so_frame0;
            for _ in 0..4 {
                let (_, out, _) = h.run_frame(vec![]);
                so = out;
            }
            assert!(
                so.content_size.x <= so.inner_rect.width() + 2.0,
                "win={}x{} mode={:?} active={}: settled content_size.x ({:.1}) overflows viewport width ({:.1})",
                c.win_w,
                c.win_h,
                c.mode,
                c.active_run,
                so.content_size.x,
                so.inner_rect.width()
            );

            let mut seen_bands = std::collections::BTreeSet::new();
            let mut seen_period_pills = std::collections::BTreeSet::new();
            let mut seen_clear_rect: Option<egui::Rect> = None;
            let mut seen_clear_tx = false;
            let mut seen_sent_hdr_rect: Option<egui::Rect> = None;
            let mut seen_heard_hdr_rect: Option<egui::Rect> = None;
            let mut seen_ohfd_link = false;
            let mut seen_hop_btn = false;
            let mut seen_tx_btn = false;
            let mut seen_rep_btn = false;
            let expected_hop_btn = if c.active_run {
                "Stop Hop"
            } else if c.arm_confirm {
                "Confirm TX Hop"
            } else {
                "Start Hop"
            };
            let expected_rep_btn = if c.active_run { "Stop Repeat" } else { "Start Repeat" };
            let expected_tx_btn = if c.active_run { "Stop TX" } else { "Transmit" };
            let all_bands = [
                "160m", "80m", "60m", "40m", "30m", "20m", "17m", "15m", "12m", "10m", "6m",
            ];

            // Scroll back to top first, then step down until the bottom is reached.
            let _ = h.run_frame(vec![
                egui::Event::PointerMoved(tab_rect.center()),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, 4000.0),
                    modifiers: egui::Modifiers::NONE,
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Trackpad,
                },
            ]);
            for _ in 0..5 {
                let _ = h.run_frame(vec![]);
            }
            let mut max_scroll = 0.0_f32;
            let mut scrolled_y = 0.0_f32;
            for step in 0..24 {
                if step > 0 {
                    let _ = h.run_frame(vec![
                        egui::Event::PointerMoved(tab_rect.center()),
                        egui::Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta: egui::vec2(0.0, -140.0),
                            modifiers: egui::Modifiers::NONE,
                            phase: egui::TouchPhase::Move,
                            source: egui::MouseWheelSource::Trackpad,
                        },
                    ]);
                    for _ in 0..3 {
                        let _ = h.run_frame(vec![]);
                    }
                }
                let (shapes, cur_so, _) = h.run_frame(vec![]);
                max_scroll = (cur_so.content_size.y - cur_so.inner_rect.height()).max(0.0);
                scrolled_y = cur_so.state.clamped_offset().y;

                // Pane-aware table-body cutoffs: in side-by-side mode, Heard's wrapped JSONL lines
                // can extend below Sent's "UTC" column header, so match each table body by BOTH
                // vertical AND horizontal pane bounds.
                let texts = all_painted_texts(&shapes);
                let sent_hdr_rect_step = texts
                    .iter()
                    .find(|(t, r, _)| {
                        t.starts_with("Transmissions Sent") && r.top() >= tab_rect.top() - 1.0
                    })
                    .map(|(_, r, _)| *r);
                let is_side_by_side_step = c.win_w >= 768.0;
                let split_x = sent_hdr_rect_step
                    .map(|r| r.left() - 2.0)
                    .unwrap_or(f32::INFINITY);
                let heard_table_top = texts
                    .iter()
                    .filter(|(t, r, _)| {
                        t == "UTC"
                            && r.top() >= tab_rect.top() - 1.0
                            && (!is_side_by_side_step || r.left() < split_x)
                    })
                    .map(|(_, r, _)| r.top() - 1.0)
                    .fold(f32::INFINITY, f32::min);
                let sent_hdr_top = sent_hdr_rect_step
                    .map(|r| r.top() - 1.0)
                    .unwrap_or(f32::INFINITY);
                let sent_table_top = texts
                    .iter()
                    .filter(|(t, r, _)| {
                        t == "UTC"
                            && r.top() >= tab_rect.top() - 1.0
                            && if is_side_by_side_step {
                                r.left() >= split_x
                            } else {
                                r.top() > sent_hdr_top
                            }
                    })
                    .map(|(_, r, _)| r.top() - 1.0)
                    .fold(f32::INFINITY, f32::min);

                for (text, r, clip) in &texts {
                    // Use vertical visibility (not full rect intersection) so any text pushed
                    // completely past tab_rect.right() is still caught by this assertion.
                    let vert_vis = r.bottom() > clip.top() && r.top() < clip.bottom();
                    if !vert_vis || r.top() < tab_rect.top() - 1.0 {
                        continue;
                    }
                    let in_heard_table = if is_side_by_side_step {
                        r.left() < split_x && r.top() >= heard_table_top
                    } else {
                        r.top() >= heard_table_top && r.top() < sent_hdr_top
                    };
                    let in_sent_table = if is_side_by_side_step {
                        r.left() >= split_x && r.top() >= sent_table_top
                    } else {
                        r.top() >= sent_table_top
                    };
                    if in_heard_table || in_sent_table {
                        continue;
                    }
                    assert!(
                        r.right() <= tab_rect.right() + 1.5 && r.right() <= clip.right() + 1.5,
                        "win={}x{} mode={:?} active={}: text {text:?} right edge ({:.1}) overflows tab_rect.right() ({:.1}) / clip ({:.1})",
                        c.win_w,
                        c.win_h,
                        c.mode,
                        c.active_run,
                        r.right(),
                        tab_rect.right(),
                        clip.right()
                    );
                    if all_bands.contains(&text.as_str()) {
                        seen_bands.insert(text.clone());
                    }
                    if matches!(text.as_str(), "Sr" | "Dy" | "Ss" | "Nt") {
                        seen_period_pills.insert(text.clone());
                    }
                    if text == "Clear List" {
                        seen_clear_rect = Some(*r);
                    }
                    if text == "Clear TX" {
                        seen_clear_tx = true;
                    }
                    if text.starts_with("Heard / Decodes") {
                        seen_heard_hdr_rect = Some(*r);
                    }
                    if text.starts_with("Transmissions Sent") {
                        seen_sent_hdr_rect = Some(*r);
                    }
                    if text.contains("ohfd.org") {
                        seen_ohfd_link = true;
                    }
                    if text == expected_hop_btn {
                        seen_hop_btn = true;
                    }
                    if text == expected_rep_btn {
                        seen_rep_btn = true;
                    }
                    if text == expected_tx_btn {
                        seen_tx_btn = true;
                    }
                }
                if step > 0 && scrolled_y >= max_scroll - 1.0 {
                    break;
                }
            }
            assert!(
                scrolled_y >= max_scroll - 1.0,
                "win={}x{}: scroll sweep did not reach bottom (scrolled_y={scrolled_y:.1}, max_scroll={max_scroll:.1})",
                c.win_w,
                c.win_h
            );
            assert_eq!(
                seen_bands.len(),
                all_bands.len(),
                "win={}x{} mode={:?} active={}: expected all 11 bands exact-matched inside tab_rect, saw {seen_bands:?}",
                c.win_w,
                c.win_h,
                c.mode,
                c.active_run
            );
            if c.mode == OhfdHopMode::CoordinatedUtc {
                assert_eq!(
                    seen_period_pills.len(),
                    4,
                    "expected Sr/Dy/Ss/Nt pills visible in CoordinatedUtc, saw {seen_period_pills:?}"
                );
            }
            let clear_list_r = seen_clear_rect.expect("Clear List must be visible");
            assert!(seen_clear_tx, "win={}x{}: Clear TX must be visible", c.win_w, c.win_h);
            let heard_r = seen_heard_hdr_rect.expect("Heard / Decodes header must be visible");
            let sent_r = seen_sent_hdr_rect.expect("Transmissions Sent header must be visible");
            if c.win_w >= 768.0 {
                assert!(
                    sent_r.left() > heard_r.right() && clear_list_r.right() < sent_r.left(),
                    "win={}x{}: Transmissions Sent ({sent_r:?}) should sit strictly right of Heard ({heard_r:?}) and Clear List ({clear_list_r:?})",
                    c.win_w,
                    c.win_h
                );
            } else {
                assert!(
                    sent_r.top() > heard_r.bottom(),
                    "win={}x{}: Transmissions Sent ({sent_r:?}) should stack cleanly below Heard / Decodes ({heard_r:?}) on sub-720 px width",
                    c.win_w,
                    c.win_h
                );
            }
            assert!(seen_ohfd_link, "win={}x{}: ohfd.org link must be visible", c.win_w, c.win_h);
            assert!(seen_hop_btn, "win={}x{}: {expected_hop_btn} must be visible", c.win_w, c.win_h);
            assert!(seen_rep_btn, "win={}x{}: {expected_rep_btn} must be visible", c.win_w, c.win_h);
            assert!(seen_tx_btn, "win={}x{}: {expected_tx_btn} must be visible", c.win_w, c.win_h);
        }
    }

    #[test]
    fn deep_snr_tab_hop_pill_toggle_resize_zoom_and_empty_state() {
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let mut cfg = ohf_app::ClientConfig::default();
        cfg.ohfd_hop.mode = OhfdHopMode::CoordinatedUtc;
        cfg.ohfd_hop.tx_enabled = true;
        // Start with mixed enabled/disabled bands (odd enabled, even disabled).
        for (i, b) in cfg.ohfd_hop.bands.iter_mut().enumerate() {
            b.rx_enabled = i % 2 == 1;
            b.tx_enabled = true;
        }
        let ctrl = Arc::new(AppController::with_profile(cfg, None, wake));
        {
            let mut st = ctrl.state.lock().unwrap();
            st.link_status = Some(make_test_link_status(false, true));
        }
        // Intentionally leave records empty to verify empty-state placeholder wraps at 500 px.
        let mut h = DeepSnrTestHarness::new(ctrl.clone(), 920.0, 620.0);
        let (_, _, tab_rect) = h.run_frame(vec![]);
        let _ = h.run_frame(vec![]);
        expand_hop_bands(&mut h, tab_rect);
        for _ in 0..4 {
            let _ = h.run_frame(vec![]);
        }

        // 1. Toggle a disabled band ("160m") ON and verify the click frame AND follow-up frames
        //    never overflow horizontally (regression test for mid-frame rx_enabled ballooning).
        let (shapes, _, _) = h.run_frame(vec![]);
        let pos_160m = all_painted_texts(&shapes)
            .into_iter()
            .find(|(t, r, c)| t == "160m" && r.intersects(*c))
            .map(|(_, r, _)| r.center())
            .expect("160m pill must be visible");
        let (_, so_click_on, _) = click_at(&mut h, pos_160m);
        assert!(
            so_click_on.content_size.x <= so_click_on.inner_rect.width() + 2.0,
            "click frame toggling 160m ON overflowed: content_size.x={:.1} > viewport={:.1}",
            so_click_on.content_size.x,
            so_click_on.inner_rect.width()
        );
        for frame in 0..4 {
            let (_, so, _) = h.run_frame(vec![]);
            assert!(
                so.content_size.x <= so.inner_rect.width() + 2.0,
                "post-toggle-ON frame {frame} overflowed: content_size.x={:.1} > viewport={:.1}",
                so.content_size.x,
                so.inner_rect.width()
            );
        }

        // Toggle "160m" back OFF and verify click frame + follow-ups stay bounded.
        let (shapes, _, _) = h.run_frame(vec![]);
        let pos_160m = all_painted_texts(&shapes)
            .into_iter()
            .find(|(t, r, c)| t == "160m" && r.intersects(*c))
            .map(|(_, r, _)| r.center())
            .expect("160m pill must remain visible");
        let (_, so_click_off, _) = click_at(&mut h, pos_160m);
        assert!(
            so_click_off.content_size.x <= so_click_off.inner_rect.width() + 2.0,
            "click frame toggling 160m OFF overflowed: content_size.x={:.1} > viewport={:.1}",
            so_click_off.content_size.x,
            so_click_off.inner_rect.width()
        );

        // 2. Dynamic resize + zoom_factor changes + mid-session band reorder on the same
        //    DeepSnrTabState: must stay bounded AND converge (no infinite immediate repaint loop).
        for (w, h_px, zoom, reverse_bands) in [
            (1440.0_f32, 900.0_f32, 1.0_f32, false),
            (960.0, 800.0, 1.0, false),
            (768.0, 800.0, 1.25, true),
            (768.0, 800.0, 0.75, false),
            (500.0, 620.0, 1.0, false),
            (1440.0, 900.0, 1.0, false),
        ] {
            if reverse_bands {
                let mut st = ctrl.state.lock().unwrap();
                st.config.ohfd_hop.bands.reverse();
            }
            h.ctx.set_zoom_factor(zoom);
            h.screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h_px));
            let mut converged = false;
            let mut last_so = None;
            for _ in 0..6 {
                let (_, so, _, repaint_delay) = h.run_frame_full(vec![]);
                assert!(
                    so.content_size.x <= so.inner_rect.width() + 2.0,
                    "resize/zoom ({w}x{h_px}, zoom={zoom}): content_size.x ({:.1}) > viewport ({:.1})",
                    so.content_size.x,
                    so.inner_rect.width()
                );
                if repaint_delay > Duration::from_millis(50) {
                    converged = true;
                }
                last_so = Some(so);
            }
            assert!(
                converged,
                "resize/zoom ({w}x{h_px}, zoom={zoom}) did not converge (possible infinite repaint loop; last content_size={:?})",
                last_so.map(|s| s.content_size)
            );
        }

        // 3. Empty-state placeholder at 500x620 must wrap strictly inside tab_rect.right().
        h.ctx.set_zoom_factor(1.0);
        h.screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(500.0, 620.0));
        let (_, _, tab_rect) = h.run_frame(vec![]);
        let _ = h.run_frame(vec![
            egui::Event::PointerMoved(tab_rect.center()),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -2000.0),
                modifiers: egui::Modifiers::NONE,
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Trackpad,
            },
        ]);
        let mut shapes = Vec::new();
        for _ in 0..8 {
            let (s, so, _) = h.run_frame(vec![]);
            assert!(
                so.content_size.x <= so.inner_rect.width() + 2.0,
                "500x620 empty-state content_size.x ({:.1}) > viewport ({:.1})",
                so.content_size.x,
                so.inner_rect.width()
            );
            shapes = s;
        }
        let (empty_r, empty_c) = all_painted_texts(&shapes)
            .into_iter()
            .find(|(t, r, c)| t.contains("No OHFD decodes yet") && r.bottom() > c.top() && r.top() < c.bottom())
            .map(|(_, r, c)| (r, c))
            .expect("empty-state placeholder must be visible at bottom of 500x620 viewport");
        assert!(
            empty_r.right() <= tab_rect.right() + 1.5 && empty_r.right() <= empty_c.right() + 1.5,
            "empty-state placeholder right edge ({:.1}) overflowed 500 px viewport ({:.1})",
            empty_r.right(),
            tab_rect.right()
        );
        let (empty_tx_r, empty_tx_c) = all_painted_texts(&shapes)
            .into_iter()
            .find(|(t, r, c)| t.contains("No OHFD transmissions sent yet") && r.bottom() > c.top() && r.top() < c.bottom())
            .map(|(_, r, c)| (r, c))
            .expect("empty-state TX placeholder must be visible at bottom of 500x620 viewport");
        assert!(
            empty_tx_r.right() <= tab_rect.right() + 1.5
                && empty_tx_r.right() <= empty_tx_c.right() + 1.5,
            "empty-state TX placeholder right edge ({:.1}) overflowed 500 px viewport ({:.1})",
            empty_tx_r.right(),
            tab_rect.right()
        );
    }

    #[test]
    fn deep_snr_tab_sent_pane_asymmetric_tall_intermediate_stacked_and_hscroll() {
        let seed_tx_rows = |ctrl: &AppController, n: usize, long_reason: Option<&str>| {
            let mut st = ctrl.state.lock().unwrap();
            for i in 0..n {
                st.ohfd_tx_log.push_back(OhfdTxRecord {
                    conn_epoch: 1,
                    tx_id: (i + 1) as u64,
                    state: if i % 5 == 0 && long_reason.is_some() {
                        "failed".to_owned()
                    } else {
                        "sent".to_owned()
                    },
                    ts_utc: format!("2026-12-28T01:{:02}:{:02}Z", (i / 60) % 60, i % 60),
                    completed_utc: Some("2026-12-28T01:59:59Z".to_owned()),
                    tier: "OHFD30".to_owned(),
                    full_callsign: "NT7S".to_owned(),
                    grid: Some("CN85kc".to_owned()),
                    power_dbm: Some(30),
                    tx_backoff_db: 10.0,
                    seq: (i % 8) as u8,
                    schema: 0,
                    payload: ohf_app::serde_json::from_str(
                        r#"{"kind":"beacon","caps":0,"tag":"POTA"}"#,
                    )
                    .unwrap(),
                    tone0_hz: 2584.2,
                    dial_freq_hz: Some(14_085_000.0),
                    rf_freq_hz: Some(14_087_584.2),
                    duration_sec: 27.5,
                    reason: if i % 5 == 0 {
                        long_reason.map(str::to_owned)
                    } else {
                        None
                    },
                    source: Some("Repeat".to_owned()),
                });
            }
        };

        // 1. Asymmetric tall desktop: 30 Sent rows, 0 Heard rows -> no outer vertical overflow.
        {
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
            let ctrl = Arc::new(AppController::with_profile(
                ohf_app::ClientConfig::default(),
                None,
                wake,
            ));
            seed_tx_rows(&ctrl, 30, None);
            let mut h = DeepSnrTestHarness::new(ctrl, 1440.0, 1260.0);
            let mut so = None;
            for _ in 0..3 {
                let (_, out, _) = h.run_frame(vec![]);
                so = Some(out);
            }
            let so = so.unwrap();
            assert!(
                so.content_size.y <= so.inner_rect.height() + 4.0,
                "tall desktop with 30 Sent / 0 Heard should not overflow outer scroll (content={:.1}, viewport={:.1})",
                so.content_size.y,
                so.inner_rect.height()
            );
        }

        // 2. Tall stacked viewport (560 x 1360, remaining_h >= 320 after wrapped narrow controls):
        //    both stacked panes fit inside the viewport without overflowing the outer ScrollArea.
        {
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
            let ctrl = Arc::new(AppController::with_profile(
                ohf_app::ClientConfig::default(),
                None,
                wake,
            ));
            seed_ohfd_records(&ctrl, 25);
            seed_tx_rows(&ctrl, 25, None);
            let mut h = DeepSnrTestHarness::new(ctrl, 560.0, 1360.0);
            let mut so = None;
            for _ in 0..3 {
                let (_, out, _) = h.run_frame(vec![]);
                so = Some(out);
            }
            let so = so.unwrap();
            assert!(
                so.content_size.y <= so.inner_rect.height() + 6.0,
                "tall stacked 560x1360 viewport must not overflow outer scroll (content={:.1}, viewport={:.1})",
                so.content_size.y,
                so.inner_rect.height()
            );
        }

        // 3. Independent horizontal scroll of Transmissions Sent at 920 x 620 reveals a long
        //    trailing failure marker cleanly inside the right pane's clip rect.
        {
            let marker = "SENT_REASON_END_MARKER";
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
            let ctrl = Arc::new(AppController::with_profile(
                ohf_app::ClientConfig::default(),
                None,
                wake,
            ));
            seed_ohfd_records(&ctrl, 3);
            seed_tx_rows(&ctrl, 4, Some(marker));
            let mut h = DeepSnrTestHarness::new(ctrl, 920.0, 620.0);
            let (_, _, tab_rect) = h.run_frame(vec![]);
            let _ = h.run_frame(vec![]);
            let _ = h.run_frame(vec![
                egui::Event::PointerMoved(tab_rect.center()),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -600.0),
                    modifiers: egui::Modifiers::NONE,
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Trackpad,
                },
            ]);
            let mut shapes = Vec::new();
            for _ in 0..12 {
                let (s, _, _) = h.run_frame(vec![]);
                shapes = s;
            }
            let (st_r, st_c) = all_painted_texts(&shapes)
                .into_iter()
                .find(|(t, r, c)| t == "FAILED" && r.intersects(*c))
                .map(|(_, r, c)| (r, c))
                .expect("FAILED row must be visibly painted inside Transmissions Sent pane");
            let hover = egui::pos2(
                st_c.center().x,
                st_r.center().y.clamp(st_c.top() + 4.0, st_c.bottom() - 4.0),
            );
            let _ = h.run_frame(vec![
                egui::Event::PointerMoved(hover),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(-500.0, 0.0),
                    modifiers: egui::Modifiers::NONE,
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Trackpad,
                },
            ]);
            for _ in 0..12 {
                let (s, _, _) = h.run_frame(vec![]);
                shapes = s;
            }
            let (m_r, m_c) = find_painted_text_rects(&shapes, marker)
                .into_iter()
                .find(|(r, c)| r.intersects(*c))
                .expect("horizontal scroll over Transmissions Sent must reveal failure reason marker");
            assert!(
                m_r.right() <= m_c.right() + 2.0 && m_r.right() <= tab_rect.right() + 2.0,
                "scrolled Sent reason right edge ({:.1}) must stay inside clip ({:.1})",
                m_r.right(),
                m_c.right()
            );
        }
    }
}

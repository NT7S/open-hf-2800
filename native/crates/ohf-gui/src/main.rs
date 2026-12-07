//! `ohf-gui` — High-refresh-rate (60-144+ Hz) native `egui`/`wgpu` operator client for `open-hf-2800`.

mod rf_deck;
mod ui;
mod waterfall_gpu;

use std::sync::Arc;

use eframe::egui;
use ohf_app::{AppController, ClientConfig};

use crate::ui::OhfGuiApp;
use crate::waterfall_gpu::WaterfallGpuResources;

fn parse_profile_arg() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--profile" || arg == "-p" {
            return args.next().filter(|s| !s.trim().is_empty());
        }
        if let Some(rest) = arg.strip_prefix("--profile=") {
            if !rest.trim().is_empty() {
                return Some(rest.trim().to_owned());
            }
        }
    }
    None
}

fn main() -> eframe::Result<()> {
    let profile = parse_profile_arg();
    let title = match &profile {
        Some(p) => format!("open-hf-2800 [{p}] — HF Digital Transceiver Client"),
        None => "open-hf-2800 — HF Digital Transceiver Client".to_owned(),
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size([1240.0, 820.0])
            .with_min_inner_size([920.0, 620.0]),
        renderer: eframe::Renderer::Wgpu,
        vsync: true,
        ..Default::default()
    };

    eframe::run_native(
        "open-hf-2800",
        options,
        Box::new(move |cc| {
            // Crisp dark SDR instrument theme
            let mut visuals = egui::Visuals::dark();
            visuals.panel_fill = egui::Color32::from_rgb(16, 21, 30);
            visuals.window_fill = egui::Color32::from_rgb(20, 26, 36);
            cc.egui_ctx.set_visuals(visuals);

            if let Some(wgpu_state) = &cc.wgpu_render_state {
                WaterfallGpuResources::init(wgpu_state);
            }

            let egui_ctx = cc.egui_ctx.clone();
            let wake_ui: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                egui_ctx.request_repaint();
            });
            let cfg = ClientConfig::load_profile(profile.as_deref());
            let ctrl = Arc::new(AppController::with_profile(cfg, profile, wake_ui));
            Ok(Box::new(OhfGuiApp::new(ctrl)))
        }),
    )
}

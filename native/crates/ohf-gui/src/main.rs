//! `ohf-gui` — High-refresh-rate (60-144+ Hz) native `egui`/`wgpu` operator client for `open-hf-2800`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod deep_snr_tab;
mod demo_seed;
mod rf_deck;
mod ui;
mod waterfall_gpu;

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;
use eframe::egui_wgpu::{wgpu, WgpuConfiguration, WgpuSetup, WgpuSetupCreateNew};
use ohf_app::{AppController, ClientConfig};

use crate::ui::OhfGuiApp;
use crate::waterfall_gpu::WaterfallGpuResources;

/// Resolve which wgpu backends to enable on startup.
///
/// On Windows, enable DirectX 12 and OpenGL (`DX12 | GL`) while excluding Vulkan
/// unless explicitly requested via `WGPU_BACKEND`. That keeps `vulkan-1.dll` and
/// legacy Intel Vulkan ICDs such as `igvk64.dll` from being loaded on startup (#47),
/// while still allowing older hardware GPUs that `wgpu` skips on DX12 (e.g. 5th-gen
/// Intel Iris 6100, #52) to run hardware-accelerated on OpenGL instead of falling
/// back to the CPU `Microsoft Basic Render Driver`.
fn resolve_instance_backends(
    is_windows: bool,
    env_override: Option<wgpu::Backends>,
    default_backends: wgpu::Backends,
) -> wgpu::Backends {
    if let Some(backends) = env_override {
        return backends;
    }
    if is_windows {
        wgpu::Backends::DX12 | wgpu::Backends::GL
    } else {
        default_backends
    }
}

/// Build requested `wgpu::Limits` for an adapter, clamping every field against `adapter_limits`
/// so constrained GPUs such as Raspberry Pi 5's Broadcom V3D 7.1 (`max_color_attachments = 4`
/// on Vulkan, `max_texture_dimension_2d = 4096` on OpenGL; issue #106) never fail
/// `request_device` with `LimitsExceeded`, while desktop GPUs still get full 8192+ textures.
fn clamped_device_limits(
    backend: wgpu::Backend,
    adapter_limits: &wgpu::Limits,
) -> wgpu::Limits {
    let base_limits = if backend == wgpu::Backend::Gl {
        wgpu::Limits::downlevel_webgl2_defaults()
    } else {
        wgpu::Limits::default()
    };
    let desired = wgpu::Limits {
        max_texture_dimension_2d: 8192,
        ..base_limits
    };
    desired.or_worse_values_from(adapter_limits)
}

/// Rank a graphics adapter by device tier and backend preference (lower is better).
fn adapter_rank(
    device_type: wgpu::DeviceType,
    backend: wgpu::Backend,
    prefer_dx12: bool,
) -> (u8, u8) {
    let dev_rank = match device_type {
        wgpu::DeviceType::DiscreteGpu => 0,
        wgpu::DeviceType::IntegratedGpu => 1,
        wgpu::DeviceType::VirtualGpu => 2,
        wgpu::DeviceType::Cpu => 3,
        wgpu::DeviceType::Other => 4,
    };
    let backend_rank = if prefer_dx12 {
        match backend {
            wgpu::Backend::Dx12 => 0,
            wgpu::Backend::Metal | wgpu::Backend::Vulkan => 1,
            wgpu::Backend::Gl => 2,
            _ => 3,
        }
    } else {
        match backend {
            wgpu::Backend::Dx12 | wgpu::Backend::Metal | wgpu::Backend::Vulkan => 0,
            wgpu::Backend::Gl => 1,
            _ => 2,
        }
    };
    (dev_rank, backend_rank)
}

/// Select the best surface-compatible GPU adapter, falling back cleanly to
/// software rasterizers (Windows WARP / Linux llvmpipe) on RDP, VMs, and older rigs.
fn select_wgpu_adapter(
    adapters: &[wgpu::Adapter],
    compatible_surface: Option<&wgpu::Surface<'_>>,
) -> Result<wgpu::Adapter, String> {
    let mut best: Option<((u8, u8), &wgpu::Adapter)> = None;
    for adapter in adapters {
        if let Some(surface) = compatible_surface {
            if !adapter.is_surface_supported(surface) {
                continue;
            }
        }
        let info = adapter.get_info();
        let key = adapter_rank(info.device_type, info.backend, cfg!(windows));
        if best.map(|(k, _)| key < k).unwrap_or(true) {
            best = Some((key, adapter));
        }
    }
    if let Some((_, adapter)) = best {
        return Ok(adapter.clone());
    }
    let found: Vec<String> = adapters
        .iter()
        .map(|a| {
            let i = a.get_info();
            format!("{} ({:?}/{:?})", i.name, i.device_type, i.backend)
        })
        .collect();
    Err(format!(
        "No compatible graphics adapter found (enumerated: [{}])",
        found.join(", ")
    ))
}

struct CliArgs {
    profile: Option<String>,
    portable: bool,
    capture_docs: Option<PathBuf>,
}

fn parse_cli_args() -> CliArgs {
    let mut profile = None;
    let mut portable = false;
    let mut capture_docs = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--profile" || arg == "-p" {
            profile = args.next().filter(|s| !s.trim().is_empty());
        } else if let Some(rest) = arg.strip_prefix("--profile=") {
            if !rest.trim().is_empty() {
                profile = Some(rest.trim().to_owned());
            }
        } else if arg == "--portable" {
            portable = true;
        } else if arg == "--capture-docs" {
            capture_docs = args.next().filter(|s| !s.trim().is_empty()).map(PathBuf::from);
        } else if let Some(rest) = arg.strip_prefix("--capture-docs=") {
            if !rest.trim().is_empty() {
                capture_docs = Some(PathBuf::from(rest.trim()));
            }
        }
    }
    CliArgs {
        profile,
        portable,
        capture_docs,
    }
}

const APP_ICON_PNG: &[u8] = include_bytes!("../assets/open-hf-2800-256.png");

/// Stable 64-bit FNV-1a hash of a portable directory path (lowercased on Windows) so each
/// folder-local portable installation gets its own Windows single-instance mutex and distinct
/// window title suffix even when two folders share the same leaf name (Issue #111).
fn portable_dir_hash(dir: &std::path::Path) -> u64 {
    let canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let raw = canon.to_string_lossy();
    let norm = if cfg!(windows) {
        raw.to_ascii_lowercase()
    } else {
        raw.into_owned()
    };
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in norm.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Build the window title for default, named-profile, or folder-local portable launches.
/// Portable titles include a short 4-hex directory hash so two folders with the same leaf name
/// (e.g. `C:\TRX1\open-hf-2800` vs `C:\TRX2\open-hf-2800`) never collide in Windows `FindWindowW`.
fn window_title_for_launch(
    profile: Option<&str>,
    portable_dir: Option<&std::path::Path>,
) -> String {
    match (profile, portable_dir) {
        (Some(p), _) => format!("open-hf-2800 [{p}] — HF Digital Transceiver Client"),
        (None, Some(dir)) => {
            let folder = dir
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("portable");
            let tag = (portable_dir_hash(dir) & 0xFFFF) as u16;
            format!("open-hf-2800 [portable: {folder} #{tag:04x}] — HF Digital Transceiver Client")
        }
        (None, None) => "open-hf-2800 — HF Digital Transceiver Client".to_owned(),
    }
}

/// Build the per-profile / per-portable-directory named mutex identifier for the single-instance guard.
#[cfg(any(windows, test))]
fn single_instance_mutex_name(
    profile: Option<&str>,
    portable_dir: Option<&std::path::Path>,
) -> String {
    let suffix = match ohf_app::normalize_profile_opt(profile) {
        Some(p) => format!("profile-{}", p.to_ascii_lowercase()),
        None => match portable_dir {
            Some(dir) => format!("portable-{:016x}", portable_dir_hash(dir)),
            None => "default".to_owned(),
        },
    };
    format!("Local\\open-hf-2800-gui-{suffix}")
}

#[cfg(windows)]
fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Process-lifetime single-instance guard (`CreateMutexW` on Windows, no-op stub elsewhere).
#[cfg(windows)]
struct SingleInstanceGuard {
    handle: *mut std::ffi::c_void,
}

#[cfg(windows)]
impl SingleInstanceGuard {
    fn acquire_named(mutex_name: &str) -> Option<Self> {
        use std::ffi::c_void;
        const ERROR_ALREADY_EXISTS: u32 = 183;

        extern "system" {
            fn CreateMutexW(
                attrs: *const c_void,
                initial_owner: i32,
                name: *const u16,
            ) -> *mut c_void;
            fn GetLastError() -> u32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }

        let wide = to_wide_nul(mutex_name);
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, wide.as_ptr());
            if handle.is_null() {
                // Unexpected OS error: do not block the user from launching.
                return Some(Self {
                    handle: std::ptr::null_mut(),
                });
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return None;
            }
            Some(Self { handle })
        }
    }

    fn acquire(profile: Option<&str>, portable_dir: Option<&std::path::Path>) -> Option<Self> {
        Self::acquire_named(&single_instance_mutex_name(profile, portable_dir))
    }
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        use std::ffi::c_void;
        extern "system" {
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(windows)]
fn focus_existing_window(title: &str) -> bool {
    use std::ffi::c_void;
    const SW_RESTORE: i32 = 9;

    #[link(name = "user32")]
    extern "system" {
        fn FindWindowW(class_name: *const u16, window_name: *const u16) -> *mut c_void;
        fn IsIconic(hwnd: *mut c_void) -> i32;
        fn ShowWindow(hwnd: *mut c_void, cmd_show: i32) -> i32;
        fn SetForegroundWindow(hwnd: *mut c_void) -> i32;
    }

    let wide = to_wide_nul(title);
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), wide.as_ptr());
        if hwnd.is_null() {
            return false;
        }
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd);
        true
    }
}

#[cfg(not(windows))]
struct SingleInstanceGuard;

#[cfg(not(windows))]
impl SingleInstanceGuard {
    fn acquire(_profile: Option<&str>, _portable_dir: Option<&std::path::Path>) -> Option<Self> {
        Some(Self)
    }
}

fn load_app_icon() -> Option<egui::IconData> {
    match eframe::icon_data::from_png_bytes(APP_ICON_PNG) {
        Ok(icon) => Some(icon),
        Err(err) => {
            eprintln!("[ohf-gui] warning: failed to decode embedded app icon: {err}");
            None
        }
    }
}

fn main() -> eframe::Result<()> {
    let mut cli = parse_cli_args();
    cli.profile = ohf_app::normalize_profile_opt(cli.profile.as_deref());
    let portable_dir = if cli.capture_docs.is_some() {
        None
    } else {
        ClientConfig::detect_portable_dir(cli.portable, cli.profile.as_deref(), None)
    };
    let title = window_title_for_launch(cli.profile.as_deref(), portable_dir.as_deref());

    let _single_instance = if cli.capture_docs.is_none() {
        match SingleInstanceGuard::acquire(cli.profile.as_deref(), portable_dir.as_deref()) {
            Some(guard) => Some(guard),
            None => {
                eprintln!("[ohf-gui] Another open-hf-2800 instance is already running for this profile.");
                #[cfg(windows)]
                {
                    let focused = focus_existing_window(&title);
                    if !focused && std::env::var_os("CI").is_none() {
                        rfd::MessageDialog::new()
                            .set_level(rfd::MessageLevel::Info)
                            .set_title("open-hf-2800 is already running")
                            .set_description(
                                "Another open-hf-2800 window is already open for this profile.\n\nSwitch to the existing window, launch with --profile <name>, or place a portable.txt file in each copied folder to run multiple transceivers side by side.",
                            )
                            .show();
                    }
                }
                return Ok(());
            }
        }
    } else {
        None
    };

    let mut wgpu_setup = WgpuSetupCreateNew {
        native_adapter_selector: Some(Arc::new(select_wgpu_adapter)),
        device_descriptor: Arc::new(|adapter| {
            let info = adapter.get_info();
            let adapter_limits = adapter.limits();
            wgpu::DeviceDescriptor {
                label: Some("ohf-gui wgpu device"),
                required_limits: clamped_device_limits(info.backend, &adapter_limits),
                ..Default::default()
            }
        }),
        ..WgpuSetupCreateNew::without_display_handle()
    };
    wgpu_setup.instance_descriptor.backends = resolve_instance_backends(
        cfg!(windows),
        wgpu::Backends::from_env(),
        wgpu_setup.instance_descriptor.backends,
    );
    let init_size = if cli.capture_docs.is_some() {
        [1250.0, 1520.0]
    } else {
        [1240.0, 820.0]
    };
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(title)
        .with_app_id("open-hf-2800")
        .with_inner_size(init_size)
        .with_min_inner_size([920.0, 620.0]);
    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }
    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: WgpuConfiguration {
            wgpu_setup: WgpuSetup::CreateNew(wgpu_setup),
            ..WgpuConfiguration::default()
        },
        ..Default::default()
    };

    #[cfg(windows)]
    let is_capture = cli.capture_docs.is_some();
    let res = eframe::run_native(
        "open-hf-2800",
        options,
        Box::new(move |cc| {
            // Lock crisp dark SDR instrument theme (even when Windows/macOS is in Light Mode)
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            let mut visuals = egui::Visuals::dark();
            visuals.panel_fill = egui::Color32::from_rgb(16, 21, 30);
            visuals.window_fill = egui::Color32::from_rgb(20, 26, 36);
            cc.egui_ctx.set_visuals_of(egui::Theme::Dark, visuals);

            let mut gpu_adapter_info = None;
            let mut gpu_is_software = false;
            if let Some(wgpu_state) = &cc.wgpu_render_state {
                WaterfallGpuResources::init(wgpu_state);
                let info = wgpu_state.adapter.get_info();
                gpu_is_software = matches!(info.device_type, wgpu::DeviceType::Cpu);
                let desc = if gpu_is_software {
                    format!("{} ({:?}, software CPU)", info.name, info.backend)
                } else {
                    format!("{} ({:?}, {:?})", info.name, info.backend, info.device_type)
                };
                eprintln!("[ohf-gui] graphics adapter: {desc}");
                gpu_adapter_info = Some(desc);
            }

            let egui_ctx = cc.egui_ctx.clone();
            let wake_ui: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                egui_ctx.request_repaint();
            });
            let mut cfg = if cli.capture_docs.is_some() {
                ClientConfig::default()
            } else {
                ClientConfig::load_from_location(cli.profile.as_deref(), portable_dir.as_deref())
            };
            if gpu_is_software
                && !cfg.first_run_complete
                && cfg.waterfall_fps > ohf_app::SOFTWARE_RENDERER_MAX_WAKE_FPS
            {
                cfg.waterfall_fps = ohf_app::SOFTWARE_RENDERER_MAX_WAKE_FPS;
            }
            let ctrl = Arc::new(AppController::with_config_location(
                cfg,
                cli.profile,
                portable_dir,
                wake_ui,
            ));
            {
                let mut st = ctrl.state.lock().unwrap();
                st.gpu_adapter_info = gpu_adapter_info;
                st.gpu_is_software = gpu_is_software;
                if cli.capture_docs.is_some() {
                    demo_seed::seed_demo_state(&mut st);
                }
            }
            Ok(Box::new(OhfGuiApp::new(ctrl, cli.capture_docs)))
        }),
    );
    #[cfg(windows)]
    if let Err(ref err) = res {
        if !is_capture && std::env::var_os("CI").is_none() {
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("open-hf-2800 failed to start")
                .set_description(format!(
                    "Could not initialize the graphics window:\n\n{err}\n\nCheck graphics drivers or try updating DirectX 12 / Vulkan."
                ))
                .show();
        }
    }
    res
}

#[cfg(test)]
mod icon_tests {
    use super::*;

    #[test]
    fn embedded_app_icon_decodes_to_256x256_rgba() {
        let icon = load_app_icon().expect("embedded open-hf-2800-256.png must decode");
        assert_eq!(icon.width, 256);
        assert_eq!(icon.height, 256);
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
        // Verify transparent corners and opaque center badge.
        assert_eq!(icon.rgba[3], 0, "top-left corner should be transparent");
        let center_alpha = icon.rgba[(128 * 256 + 128) * 4 + 3];
        assert_eq!(center_alpha, 255, "center of icon badge should be opaque");
    }

    #[test]
    fn windows_defaults_to_dx12_and_gl_excluding_vulkan() {
        let defaults = wgpu::Backends::PRIMARY | wgpu::Backends::GL;
        let win = resolve_instance_backends(true, None, defaults);
        assert_eq!(win, wgpu::Backends::DX12 | wgpu::Backends::GL);
        assert!(
            !win.contains(wgpu::Backends::VULKAN),
            "Windows default must exclude Vulkan to avoid legacy igvk64.dll crashes (#47)"
        );
        assert_eq!(
            resolve_instance_backends(false, None, defaults),
            defaults
        );
    }

    #[test]
    fn windows_honors_explicit_wgpu_backend_env_override() {
        let defaults = wgpu::Backends::PRIMARY | wgpu::Backends::GL;
        assert_eq!(
            resolve_instance_backends(true, Some(wgpu::Backends::VULKAN), defaults),
            wgpu::Backends::VULKAN
        );
        assert_eq!(
            resolve_instance_backends(true, Some(wgpu::Backends::all()), defaults),
            wgpu::Backends::all()
        );
    }

    #[test]
    fn windows_adapter_ranking_prefers_dx12_over_gl_and_hardware_gl_over_cpu_warp() {
        let igpu_dx12 = adapter_rank(wgpu::DeviceType::IntegratedGpu, wgpu::Backend::Dx12, true);
        let igpu_vk = adapter_rank(wgpu::DeviceType::IntegratedGpu, wgpu::Backend::Vulkan, true);
        let igpu_gl = adapter_rank(wgpu::DeviceType::IntegratedGpu, wgpu::Backend::Gl, true);
        let dgpu_dx12 = adapter_rank(wgpu::DeviceType::DiscreteGpu, wgpu::Backend::Dx12, true);
        let cpu_warp = adapter_rank(wgpu::DeviceType::Cpu, wgpu::Backend::Dx12, true);
        let cpu_gl = adapter_rank(wgpu::DeviceType::Cpu, wgpu::Backend::Gl, true);
        assert!(igpu_dx12 < igpu_vk, "Windows must prefer DX12 over Vulkan on same GPU");
        assert!(igpu_dx12 < igpu_gl, "Windows must prefer DX12 over GL when both support hardware GPU");
        assert!(dgpu_dx12 < igpu_dx12, "Discrete GPU should outrank integrated GPU");
        assert!(igpu_gl < cpu_warp, "Hardware OpenGL (e.g. Iris 6100, #52) must outrank CPU WARP");
        assert!(cpu_warp < cpu_gl, "Software fallback should prefer DX12 WARP over software GL");
    }

    #[test]
    fn clamped_device_limits_respects_pi5_v3d_caps_and_keeps_desktop_8192() {
        // Raspberry Pi 5 Broadcom V3D 7.1 on Vulkan: max_color_attachments = 4 (issue #106).
        let v3d_vk = wgpu::Limits {
            max_color_attachments: 4,
            max_texture_dimension_2d: 4096,
            ..wgpu::Limits::default()
        };
        let req_vk = clamped_device_limits(wgpu::Backend::Vulkan, &v3d_vk);
        assert!(
            req_vk.check_limits(&v3d_vk),
            "Vulkan limits must satisfy Pi 5 V3D caps"
        );
        assert_eq!(req_vk.max_color_attachments, 4);
        assert_eq!(req_vk.max_texture_dimension_2d, 4096);

        // Raspberry Pi 5 Broadcom V3D 7.1 on OpenGL: max_texture_dimension_2d = 4096 (issue #106).
        let v3d_gl = wgpu::Limits {
            max_texture_dimension_2d: 4096,
            ..wgpu::Limits::downlevel_webgl2_defaults()
        };
        let req_gl = clamped_device_limits(wgpu::Backend::Gl, &v3d_gl);
        assert!(
            req_gl.check_limits(&v3d_gl),
            "OpenGL limits must satisfy Pi 5 V3D caps"
        );
        assert_eq!(req_gl.max_texture_dimension_2d, 4096);

        // Desktop GPU with 16384 textures keeps egui_wgpu's 8192 request and 8 color attachments.
        let desktop = wgpu::Limits {
            max_texture_dimension_2d: 16384,
            max_color_attachments: 8,
            ..wgpu::Limits::default()
        };
        let req_desktop = clamped_device_limits(wgpu::Backend::Vulkan, &desktop);
        assert!(req_desktop.check_limits(&desktop));
        assert_eq!(req_desktop.max_texture_dimension_2d, 8192);
        assert_eq!(req_desktop.max_color_attachments, 8);

        // Full-struct clamp: an adapter whose *other* limits (beyond attachments & 2D texture
        // size) are worse than desktop defaults (lower max_*, higher min_* alignment) must also
        // pass `check_limits` without failing `request_device`.
        let constrained_other = wgpu::Limits {
            max_bind_groups: 3,
            max_uniform_buffer_binding_size: 16384,
            max_vertex_attributes: 8,
            min_uniform_buffer_offset_alignment: 512,
            ..wgpu::Limits::downlevel_webgl2_defaults()
        };
        let req_other = clamped_device_limits(wgpu::Backend::Vulkan, &constrained_other);
        assert!(
            req_other.check_limits(&constrained_other),
            "full-struct or_worse_values_from clamp must satisfy non-texture/non-attachment caps"
        );
        assert_eq!(req_other.max_bind_groups, 3);
        assert_eq!(req_other.max_uniform_buffer_binding_size, 16384);
        assert_eq!(req_other.min_uniform_buffer_offset_alignment, 512);
    }

    #[test]
    fn single_instance_mutex_name_isolates_profiles_and_portable_dirs() {
        assert_eq!(
            single_instance_mutex_name(None, None),
            "Local\\open-hf-2800-gui-default"
        );
        assert_eq!(
            single_instance_mutex_name(Some("  "), None),
            "Local\\open-hf-2800-gui-default"
        );
        assert_eq!(
            single_instance_mutex_name(Some("Flex-6400 / Slice B"), None),
            "Local\\open-hf-2800-gui-profile-flex-6400sliceb"
        );
        // Punctuation-only profile normalizes to None so mutex & config.rs always agree.
        assert_eq!(
            single_instance_mutex_name(Some("!!!"), None),
            "Local\\open-hf-2800-gui-default"
        );
        let dir_a = PathBuf::from("/tmp/trx1/open-hf-2800");
        let dir_b = PathBuf::from("/tmp/trx2/open-hf-2800");
        let m_a = single_instance_mutex_name(None, Some(&dir_a));
        let m_b = single_instance_mutex_name(None, Some(&dir_b));
        assert!(m_a.starts_with("Local\\open-hf-2800-gui-portable-"));
        assert!(m_b.starts_with("Local\\open-hf-2800-gui-portable-"));
        assert_ne!(m_a, m_b, "distinct portable folders must get distinct mutex names");
        // Same-leaf portable folders must also get distinct window titles for FindWindowW.
        let t_a = window_title_for_launch(None, Some(&dir_a));
        let t_b = window_title_for_launch(None, Some(&dir_b));
        assert_ne!(t_a, t_b, "same-leaf portable folders must have distinct titles");
        assert!(t_a.contains("[portable: open-hf-2800 #"));
        // Explicit profile takes precedence over portable dir.
        assert_eq!(
            single_instance_mutex_name(Some("trx1"), Some(&dir_a)),
            "Local\\open-hf-2800-gui-profile-trx1"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_single_instance_guard_blocks_duplicate_until_dropped() {
        let name = format!(
            "Local\\open-hf-2800-test-mutex-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let first = SingleInstanceGuard::acquire_named(&name).expect("first acquire succeeds");
        assert!(
            SingleInstanceGuard::acquire_named(&name).is_none(),
            "second concurrent acquire must detect ERROR_ALREADY_EXISTS"
        );
        drop(first);
        let third = SingleInstanceGuard::acquire_named(&name).expect("re-acquire after drop succeeds");
        drop(third);
    }
}

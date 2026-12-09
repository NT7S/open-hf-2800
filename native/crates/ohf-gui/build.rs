//! Embed `assets/open-hf-2800.ico` into `ohf-gui.exe` on Windows using the standard Windows SDK `rc.exe`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/open-hf-2800.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let ico_path = manifest_dir.join("assets").join("open-hf-2800.ico");
    assert!(
        ico_path.is_file(),
        "Missing Windows application icon: {}",
        ico_path.display()
    );

    let rc_path = out_dir.join("ohf-gui.rc");
    let res_path = out_dir.join("ohf-gui.res");
    let escaped_ico = ico_path.to_string_lossy().replace('\\', "\\\\");
    fs::write(&rc_path, format!("1 ICON \"{escaped_ico}\"\n"))
        .expect("failed to write ohf-gui.rc");

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env == "msvc" {
        let rc_exe = find_windows_rc().expect(
            "Windows SDK rc.exe not found on PATH or under Windows Kits/10/bin",
        );
        let status = Command::new(&rc_exe)
            .arg("/nologo")
            .arg("/fo")
            .arg(&res_path)
            .arg(&rc_path)
            .status()
            .unwrap_or_else(|e| panic!("failed to invoke {}: {e}", rc_exe.display()));
        assert!(status.success(), "rc.exe failed with status {status}");
        println!("cargo:rustc-link-arg-bin=ohf-gui={}", res_path.display());
    } else if let Some(windres) = find_on_path("windres").or_else(|| find_on_path("x86_64-w64-mingw32-windres")) {
        let obj_path = out_dir.join("ohf-gui-icon.o");
        let status = Command::new(&windres)
            .arg("-i")
            .arg(&rc_path)
            .arg("-o")
            .arg(&obj_path)
            .status()
            .unwrap_or_else(|e| panic!("failed to invoke {}: {e}", windres.display()));
        assert!(status.success(), "windres failed with status {status}");
        println!("cargo:rustc-link-arg-bin=ohf-gui={}", obj_path.display());
    }
}

fn find_on_path(bin: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if cand.is_file() {
            return Some(cand);
        }
        let cand_exe = dir.join(format!("{bin}.exe"));
        if cand_exe.is_file() {
            return Some(cand_exe);
        }
    }
    None
}

fn find_windows_rc() -> Option<PathBuf> {
    if let Some(p) = find_on_path("rc") {
        return Some(p);
    }
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86") => "x86",
        Ok("aarch64") => "arm64",
        _ => "x64",
    };
    let mut roots = Vec::new();
    for var in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Ok(base) = env::var(var) {
            roots.push(PathBuf::from(base).join("Windows Kits").join("10").join("bin"));
        }
    }
    let mut found: Vec<PathBuf> = Vec::new();
    for root in roots {
        collect_rc_candidates(&root, arch, &mut found);
    }
    // Prefer the highest SDK version (lexicographic descending works cleanly for 10.0.xxxxx.0).
    found.sort();
    found.pop()
}

fn collect_rc_candidates(bin_root: &Path, arch: &str, out: &mut Vec<PathBuf>) {
    let direct = bin_root.join(arch).join("rc.exe");
    if direct.is_file() {
        out.push(direct);
    }
    let Ok(entries) = fs::read_dir(bin_root) else {
        return;
    };
    for entry in entries.flatten() {
        let cand = entry.path().join(arch).join("rc.exe");
        if cand.is_file() {
            out.push(cand);
        }
    }
}

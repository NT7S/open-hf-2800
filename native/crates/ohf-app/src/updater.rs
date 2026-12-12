//! In-app release checker, SHA-256 verifier, and Windows installer updater.
//!
//! Uses the OS-provided `curl` (`%SystemRoot%\System32\curl.exe` on Windows 10/11,
//! `curl` on Linux/macOS) so TLS uses the native OS trust store with zero extra
//! Rust/TLS crates and full `+crt-static` compatibility.

use std::cmp::Ordering;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const GITHUB_REPO: &str = "NT7S/open-hf-2800";
pub const GITHUB_RELEASES_API: &str =
    "https://api.github.com/repos/NT7S/open-hf-2800/releases?per_page=15";
pub const GITHUB_RELEASES_PAGE: &str = "https://github.com/NT7S/open-hf-2800/releases";
const ALLOWED_DOWNLOAD_PREFIX: &str = "https://github.com/NT7S/open-hf-2800/releases/download/";
const ALLOWED_HTML_PREFIX: &str = "https://github.com/NT7S/open-hf-2800/releases/";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallKind {
    WindowsInstaller { install_dir: PathBuf },
    WindowsPortable { app_dir: PathBuf },
    NonWindows,
}

impl InstallKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::WindowsInstaller { .. } => "Windows Installer (in-app update supported)",
            Self::WindowsPortable { .. } => "Windows Portable ZIP",
            Self::NonWindows => "Desktop / Source build",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub version: String,
    pub html_url: String,
    pub body: String,
    pub prerelease: bool,
    pub published_at: String,
    pub setup_exe_name: Option<String>,
    pub setup_exe_url: Option<String>,
    pub portable_zip_name: Option<String>,
    pub portable_zip_url: Option<String>,
    pub checksums_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate {
        current: String,
        latest_tag: Option<String>,
    },
    UpdateAvailable(ReleaseInfo),
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate {
        latest_tag: Option<String>,
    },
    Available(ReleaseInfo),
    Downloading {
        version: String,
        stage: String,
    },
    DownloadedPortable {
        version: String,
        zip_path: PathBuf,
    },
    LaunchingInstaller {
        version: String,
    },
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreIdent {
    Num(u64),
    Alpha(String),
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Num(a), Self::Num(b)) => a.cmp(b),
            (Self::Num(_), Self::Alpha(_)) => Ordering::Less,
            (Self::Alpha(_), Self::Num(_)) => Ordering::Greater,
            (Self::Alpha(a), Self::Alpha(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// SemVer 2.0.0 version for comparing release tags (`0.4.0-beta.2 > 0.4.0-beta.1`, `0.4.0 > 0.4.0-beta.9`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pre: Vec<PreIdent>,
}

impl SemVer {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().strip_prefix('v').or_else(|| raw.trim().strip_prefix('V')).unwrap_or(raw.trim());
        let without_build = trimmed.split('+').next().unwrap_or(trimmed);
        let (core, pre_str) = match without_build.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next()?.parse::<u64>().ok()?;
        let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        let pre = match pre_str {
            Some(p) if !p.is_empty() => p
                .split('.')
                .filter(|s| !s.is_empty())
                .map(|tok| match tok.parse::<u64>() {
                    Ok(n) => PreIdent::Num(n),
                    Err(_) => PreIdent::Alpha(tok.to_ascii_lowercase()),
                })
                .collect(),
            _ => Vec::new(),
        };
        Some(Self {
            major,
            minor,
            patch,
            pre,
        })
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater, // Stable > prerelease
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub fn default_include_prereleases() -> bool {
    CURRENT_VERSION.contains('-')
}

pub fn detect_install_kind() -> InstallKind {
    let exe = std::env::current_exe().ok();
    detect_install_kind_for(exe.as_deref(), cfg!(windows))
}

pub fn detect_install_kind_for(current_exe: Option<&Path>, is_windows: bool) -> InstallKind {
    if !is_windows {
        return InstallKind::NonWindows;
    }
    if let Some(dir) = current_exe.and_then(|p| p.parent()) {
        if dir.join("unins000.exe").is_file() {
            return InstallKind::WindowsInstaller {
                install_dir: dir.to_path_buf(),
            };
        }
        return InstallKind::WindowsPortable {
            app_dir: dir.to_path_buf(),
        };
    }
    InstallKind::NonWindows
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

fn is_allowed_download_url(url: &str) -> bool {
    url.starts_with(ALLOWED_DOWNLOAD_PREFIX)
}

fn is_allowed_html_url(url: &str) -> bool {
    url.starts_with(ALLOWED_HTML_PREFIX)
}

/// Select the newest eligible GitHub release relative to `current_version`.
pub fn select_update_from_releases_json(
    json_bytes: &[u8],
    current_version: &str,
    include_prereleases: bool,
) -> Result<UpdateCheckOutcome, String> {
    let current = SemVer::parse(current_version)
        .ok_or_else(|| format!("invalid current version '{current_version}'"))?;
    let releases: Vec<GhRelease> = serde_json::from_slice(json_bytes)
        .map_err(|e| format!("failed to parse GitHub releases JSON: {e}"))?;

    let mut best: Option<(SemVer, ReleaseInfo)> = None;
    for rel in releases {
        if rel.draft {
            continue;
        }
        let Some(ver) = SemVer::parse(&rel.tag_name) else {
            continue;
        };
        let is_pre = rel.prerelease || ver.is_prerelease();
        if is_pre && !include_prereleases {
            continue;
        }

        let mut setup_exe_name = None;
        let mut setup_exe_url = None;
        let mut portable_zip_name = None;
        let mut portable_zip_url = None;
        let mut checksums_url = None;

        for a in rel.assets {
            if !is_allowed_download_url(&a.browser_download_url) {
                continue;
            }
            let lower = a.name.to_ascii_lowercase();
            if lower.ends_with("-windows-x64-setup.exe") {
                setup_exe_name = Some(a.name);
                setup_exe_url = Some(a.browser_download_url);
            } else if lower.ends_with("-windows-x64-portable.zip") {
                portable_zip_name = Some(a.name);
                portable_zip_url = Some(a.browser_download_url);
            } else if lower == "sha256sums-windows-x64.txt" {
                checksums_url = Some(a.browser_download_url);
            }
        }

        let html_url = if is_allowed_html_url(&rel.html_url) {
            rel.html_url
        } else {
            GITHUB_RELEASES_PAGE.to_owned()
        };
        let version = rel.tag_name.trim_start_matches(['v', 'V']).to_owned();
        let info = ReleaseInfo {
            tag_name: rel.tag_name,
            version,
            html_url,
            body: rel.body.unwrap_or_default(),
            prerelease: is_pre,
            published_at: rel.published_at.unwrap_or_default(),
            setup_exe_name,
            setup_exe_url,
            portable_zip_name,
            portable_zip_url,
            checksums_url,
        };

        let is_newer = best.as_ref().map(|(b, _)| ver > *b).unwrap_or(true);
        if is_newer {
            best = Some((ver, info));
        }
    }

    match best {
        Some((ver, info)) if ver > current => Ok(UpdateCheckOutcome::UpdateAvailable(info)),
        Some((_, info)) => Ok(UpdateCheckOutcome::UpToDate {
            current: current_version.to_owned(),
            latest_tag: Some(info.tag_name),
        }),
        None => Ok(UpdateCheckOutcome::UpToDate {
            current: current_version.to_owned(),
            latest_tag: None,
        }),
    }
}

/// Parse standard `SHA256SUMS` lines (`<64-hex>  <filename>`) and return the expected hex digest.
pub fn find_expected_sha256(checksums_text: &str, filename: &str) -> Option<String> {
    let target = filename.trim();
    for line in checksums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(name_raw) = parts.next() else {
            continue;
        };
        let name = name_raw.trim_start_matches('*');
        if name.eq_ignore_ascii_case(target)
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub fn compute_file_sha256(path: &Path) -> Result<String, String> {
    let mut f = fs::File::open(path).map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<(), String> {
    let actual = compute_file_sha256(path)?;
    let expected = expected_hex.trim().to_ascii_lowercase();
    if actual != expected {
        return Err(format!(
            "SHA-256 verification failed for {}: expected {expected}, got {actual}",
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string())
        ));
    }
    Ok(())
}

fn find_curl_binary() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(sys_root) = std::env::var_os("SystemRoot") {
            let sys_curl = PathBuf::from(sys_root).join("System32").join("curl.exe");
            if sys_curl.is_file() {
                return sys_curl;
            }
        }
        PathBuf::from("curl.exe")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("curl")
    }
}

#[cfg(windows)]
fn configure_hidden_command(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn configure_hidden_command(_cmd: &mut Command) {}

fn curl_get_bytes(url: &str, timeout_sec: u32) -> Result<Vec<u8>, String> {
    let curl = find_curl_binary();
    let mut cmd = Command::new(&curl);
    cmd.args([
        "-fsSL",
        "--proto",
        "=https",
        "--connect-timeout",
        "10",
        "--max-time",
        &timeout_sec.to_string(),
        "-H",
        "Accept: application/vnd.github+json",
        "-H",
        &format!("User-Agent: open-hf-2800/{CURRENT_VERSION}"),
        url,
    ]);
    configure_hidden_command(&mut cmd);
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run {}: {e}", curl.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("HTTP request failed (exit {})", out.status)
        } else {
            format!("HTTP request failed: {stderr}")
        });
    }
    Ok(out.stdout)
}

fn curl_download_to_file(url: &str, dest: &Path, timeout_sec: u32) -> Result<(), String> {
    if !is_allowed_download_url(url) {
        return Err(format!("refusing to download from untrusted URL: {url}"));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create update directory: {e}"))?;
    }
    let part = dest.with_extension("part");
    let _ = fs::remove_file(&part);

    let curl = find_curl_binary();
    let mut cmd = Command::new(&curl);
    cmd.args([
        "-fsSL",
        "--proto",
        "=https",
        "--connect-timeout",
        "15",
        "--max-time",
        &timeout_sec.to_string(),
        "-H",
        &format!("User-Agent: open-hf-2800/{CURRENT_VERSION}"),
        "-o",
    ]);
    cmd.arg(&part);
    cmd.arg(url);
    configure_hidden_command(&mut cmd);

    let out = cmd
        .output()
        .map_err(|e| format!("failed to run {}: {e}", curl.display()))?;
    if !out.status.success() {
        let _ = fs::remove_file(&part);
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("download failed (exit {})", out.status)
        } else {
            format!("download failed: {stderr}")
        });
    }
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(&part, dest).map_err(|e| {
        let _ = fs::remove_file(&part);
        format!("failed to finalize download: {e}")
    })
}

/// Query GitHub Releases for a newer version of `open-hf-2800`.
pub fn check_latest_release(include_prereleases: bool) -> Result<UpdateCheckOutcome, String> {
    let body = curl_get_bytes(GITHUB_RELEASES_API, 20)?;
    select_update_from_releases_json(&body, CURRENT_VERSION, include_prereleases)
}

fn sanitize_version_dir(version: &str) -> String {
    let s: String = version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    if s.is_empty() {
        "latest".into()
    } else {
        s
    }
}

/// Download a release asset (installer `.exe` or portable `.zip`) and verify its SHA-256
/// against the release's `SHA256SUMS-windows-x64.txt`.
pub fn download_and_verify_release_asset(
    release: &ReleaseInfo,
    asset_name: &str,
    asset_url: &str,
    dest_dir: &Path,
) -> Result<PathBuf, String> {
    let checksums_url = release
        .checksums_url
        .as_deref()
        .ok_or_else(|| "Release is missing SHA256SUMS-windows-x64.txt; refusing unverified download.".to_owned())?;
    if !is_allowed_download_url(checksums_url) {
        return Err("Refusing checksum download from untrusted URL.".into());
    }
    let checksums_bytes = curl_get_bytes(checksums_url, 30)?;
    let checksums_text = String::from_utf8_lossy(&checksums_bytes);
    let expected_sha = find_expected_sha256(&checksums_text, asset_name)
        .ok_or_else(|| format!("SHA256SUMS-windows-x64.txt does not list '{asset_name}'."))?;

    let target_dir = dest_dir.join(sanitize_version_dir(&release.version));
    let dest_path = target_dir.join(asset_name);

    // Reuse already-downloaded file only if its SHA-256 still matches
    let already_valid = dest_path.is_file() && verify_file_sha256(&dest_path, &expected_sha).is_ok();
    if !already_valid {
        curl_download_to_file(asset_url, &dest_path, 300)?;
        if let Err(e) = verify_file_sha256(&dest_path, &expected_sha) {
            let _ = fs::remove_file(&dest_path);
            return Err(e);
        }
    }
    Ok(dest_path)
}

/// Build the Inno Setup silent-upgrade arguments for an in-place Windows update.
pub fn build_inno_upgrade_args(install_dir: &Path) -> Vec<String> {
    vec![
        "/SP-".into(),
        "/SILENT".into(),
        "/CLOSEAPPLICATIONS".into(),
        "/FORCECLOSEAPPLICATIONS".into(),
        "/NORESTART".into(),
        format!("/DIR={}", install_dir.display()),
        "/relaunch=1".into(),
    ]
}

/// Launch the verified Inno Setup installer so it upgrades in place and relaunches `ohf-gui.exe`.
#[cfg(windows)]
pub fn launch_windows_installer(installer_path: &Path, install_dir: &Path) -> Result<(), String> {
    let args = build_inno_upgrade_args(install_dir);
    Command::new(installer_path)
        .args(&args)
        .spawn()
        .map_err(|e| format!("failed to launch installer {}: {e}", installer_path.display()))?;
    Ok(())
}

#[cfg(not(windows))]
pub fn launch_windows_installer(_installer_path: &Path, _install_dir: &Path) -> Result<(), String> {
    Err("In-place installer upgrade is only supported on Windows.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_handles_betas_rcs_and_stable() {
        let b1 = SemVer::parse("v0.4.0-beta.1").unwrap();
        let b2 = SemVer::parse("0.4.0-beta.2").unwrap();
        let b10 = SemVer::parse("0.4.0-beta.10").unwrap();
        let rc1 = SemVer::parse("0.4.0-rc.1").unwrap();
        let rel = SemVer::parse("0.4.0").unwrap();
        let patch = SemVer::parse("v0.4.1").unwrap();

        assert!(b2 > b1);
        assert!(b10 > b2);
        assert!(rc1 > b10);
        assert!(rel > rc1);
        assert!(patch > rel);
        assert!(b1.is_prerelease());
        assert!(!rel.is_prerelease());
    }

    #[test]
    fn selects_latest_eligible_release_and_respects_prerelease_flag() {
        let sample = br#"[
          {
            "tag_name": "v0.4.0-beta.2",
            "html_url": "https://github.com/NT7S/open-hf-2800/releases/tag/v0.4.0-beta.2",
            "body": "Bug fixes for 40m CQ calling",
            "draft": false,
            "prerelease": true,
            "published_at": "2026-12-09T00:00:00Z",
            "assets": [
              {
                "name": "open-hf-2800-0.4.0-beta.2-windows-x64-setup.exe",
                "browser_download_url": "https://github.com/NT7S/open-hf-2800/releases/download/v0.4.0-beta.2/open-hf-2800-0.4.0-beta.2-windows-x64-setup.exe"
              },
              {
                "name": "open-hf-2800-0.4.0-beta.2-windows-x64-portable.zip",
                "browser_download_url": "https://github.com/NT7S/open-hf-2800/releases/download/v0.4.0-beta.2/open-hf-2800-0.4.0-beta.2-windows-x64-portable.zip"
              },
              {
                "name": "SHA256SUMS-windows-x64.txt",
                "browser_download_url": "https://github.com/NT7S/open-hf-2800/releases/download/v0.4.0-beta.2/SHA256SUMS-windows-x64.txt"
              }
            ]
          },
          {
            "tag_name": "v0.3.2",
            "html_url": "https://github.com/NT7S/open-hf-2800/releases/tag/v0.3.2",
            "body": "Older release",
            "draft": false,
            "prerelease": false,
            "assets": []
          },
          {
            "tag_name": "preview-0.5.0-beta.1",
            "html_url": "https://github.com/NT7S/open-hf-2800/releases/tag/preview-0.5.0-beta.1",
            "body": "Manual preview build ignored by auto-updater",
            "draft": false,
            "prerelease": true,
            "assets": []
          },
          {
            "tag_name": "v9.9.9",
            "html_url": "https://github.com/NT7S/open-hf-2800/releases/tag/v9.9.9",
            "draft": true,
            "prerelease": false,
            "assets": []
          }
        ]"#;

        // Beta user with prereleases enabled sees v0.4.0-beta.2, ignoring non-SemVer preview-* tags
        assert!(SemVer::parse("preview-0.5.0-beta.1").is_none());
        let res = select_update_from_releases_json(sample, "0.4.0-beta.1", true).unwrap();
        match res {
            UpdateCheckOutcome::UpdateAvailable(info) => {
                assert_eq!(info.version, "0.4.0-beta.2");
                assert_eq!(
                    info.setup_exe_name.as_deref(),
                    Some("open-hf-2800-0.4.0-beta.2-windows-x64-setup.exe")
                );
                assert!(info.checksums_url.is_some());
            }
            other => panic!("expected UpdateAvailable, got {other:?}"),
        }

        // User with prereleases disabled ignores v0.4.0-beta.2 and draft v9.9.9
        let stable_only = select_update_from_releases_json(sample, "0.4.0-beta.1", false).unwrap();
        assert!(matches!(stable_only, UpdateCheckOutcome::UpToDate { .. }));
    }

    #[test]
    fn rejects_untrusted_download_urls() {
        let sample = br#"[{
            "tag_name": "v0.5.0",
            "html_url": "https://evil.example/release",
            "draft": false,
            "prerelease": false,
            "assets": [
              {
                "name": "open-hf-2800-0.5.0-windows-x64-setup.exe",
                "browser_download_url": "https://evil.example/malware.exe"
              }
            ]
        }]"#;
        let res = select_update_from_releases_json(sample, "0.4.0-beta.1", false).unwrap();
        match res {
            UpdateCheckOutcome::UpdateAvailable(info) => {
                assert!(info.setup_exe_url.is_none());
                assert_eq!(info.html_url, GITHUB_RELEASES_PAGE);
            }
            other => panic!("expected UpdateAvailable, got {other:?}"),
        }
    }

    #[test]
    fn parses_and_verifies_sha256sums() {
        let tmp = std::env::temp_dir().join("ohf_updater_sha_test.bin");
        fs::write(&tmp, b"open-hf-2800-test-payload").unwrap();
        let actual = compute_file_sha256(&tmp).unwrap();
        let sums = format!(
            "{actual}  open-hf-2800-0.4.0-beta.2-windows-x64-setup.exe\n\
             0000000000000000000000000000000000000000000000000000000000000000  other.zip\n"
        );
        let found =
            find_expected_sha256(&sums, "open-hf-2800-0.4.0-beta.2-windows-x64-setup.exe").unwrap();
        assert_eq!(found, actual);
        assert!(verify_file_sha256(&tmp, &found).is_ok());
        assert!(verify_file_sha256(
            &tmp,
            "1111111111111111111111111111111111111111111111111111111111111111"
        )
        .is_err());
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn detects_windows_installer_vs_portable_vs_non_windows() {
        let root = std::env::temp_dir().join("ohf_updater_kind_test");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let exe = root.join("ohf-gui.exe");
        fs::write(&exe, b"").unwrap();

        assert_eq!(
            detect_install_kind_for(Some(&exe), false),
            InstallKind::NonWindows
        );
        assert_eq!(
            detect_install_kind_for(Some(&exe), true),
            InstallKind::WindowsPortable {
                app_dir: root.clone()
            }
        );

        fs::write(root.join("unins000.exe"), b"").unwrap();
        assert_eq!(
            detect_install_kind_for(Some(&exe), true),
            InstallKind::WindowsInstaller {
                install_dir: root.clone()
            }
        );
        let _ = fs::remove_dir_all(&root);
    }
}

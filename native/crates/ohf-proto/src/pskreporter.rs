//! PSKReporter rules shared by `ohf-modemd` (the reporter) and `ohf-app` (Setup + supervisor),
//! so the daemon and its frontends can never disagree about them.

/// Live PSKReporter IPFIX/UDP collector.
pub const DEFAULT_HOST: &str = "report.pskreporter.info";
pub const DEFAULT_PORT: u16 = 4739;

/// Returns `true` when simulated `--backend udp` should skip live PSKReporter reporting.
///
/// Only blocks when `backend` is `"udp"` (case-insensitive, trimmed) and the effective target
/// is the live PSKReporter service (`report.pskreporter.info`, or an empty host which defaults
/// to it, ignoring case and any trailing DNS dot) on port `4739` (or `0`, which defaults to it).
/// Non-UDP backends, loopback or custom test hosts, and other ports (such as the diagnostic
/// test port `14739`) return `false`.
pub fn udp_backend_blocks_live_reporting(backend: &str, host: &str, port: u16) -> bool {
    if !backend.trim().eq_ignore_ascii_case("udp") {
        return false;
    }
    let effective_port = if port == 0 { DEFAULT_PORT } else { port };
    if effective_port != DEFAULT_PORT {
        return false;
    }
    let norm_host = host.trim().trim_end_matches('.');
    norm_host.is_empty() || norm_host.eq_ignore_ascii_case(DEFAULT_HOST)
}

/// Validate a Maidenhead locator and return the 4- or 6-character form PSKReporter uses
/// (`CN85` or `CN85ab`), or an empty string if it is not a valid locator.
///
/// 8- and 10-character locators (`CN85ab12`, `CN85ab12cd`) are valid and are truncated to
/// 6 characters rather than rejected.
pub fn normalize_grid(raw: &str) -> String {
    let b = raw.trim().as_bytes();
    if !matches!(b.len(), 4 | 6 | 8 | 10) {
        return String::new();
    }
    let field_ok = |c: u8| matches!(c.to_ascii_uppercase(), b'A'..=b'R');
    let sub_ok = |c: u8| matches!(c.to_ascii_uppercase(), b'A'..=b'X');
    let digit_ok = |c: u8| c.is_ascii_digit();
    if !(field_ok(b[0]) && field_ok(b[1]) && digit_ok(b[2]) && digit_ok(b[3])) {
        return String::new();
    }
    if b.len() >= 6 && !(sub_ok(b[4]) && sub_ok(b[5])) {
        return String::new();
    }
    if b.len() >= 8 && !(digit_ok(b[6]) && digit_ok(b[7])) {
        return String::new();
    }
    if b.len() == 10 && !(sub_ok(b[8]) && sub_ok(b[9])) {
        return String::new();
    }
    let mut out = String::with_capacity(6);
    out.push(b[0].to_ascii_uppercase() as char);
    out.push(b[1].to_ascii_uppercase() as char);
    out.push(b[2] as char);
    out.push(b[3] as char);
    if b.len() >= 6 {
        out.push(b[4].to_ascii_lowercase() as char);
        out.push(b[5].to_ascii_lowercase() as char);
    }
    out
}

/// Split an amateur callsign with optional `-SSID` (`0..=15`) into `(normalized_full, base_call)`.
/// Strips `-0` from `normalized_full`. Rejects `#TALKGROUP`, empty strings, and malformed SSIDs.
pub fn extract_base_call(raw: &str) -> Option<(String, String)> {
    let s = raw.trim().to_ascii_uppercase();
    if s.is_empty() || s.starts_with('#') {
        return None;
    }
    if let Some((base, ssid_s)) = s.rsplit_once('-') {
        if base.is_empty() || ssid_s.is_empty() || !ssid_s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let ssid: u8 = ssid_s.parse().ok()?;
        if ssid > 15 {
            return None;
        }
        let normalized = if ssid == 0 {
            base.to_owned()
        } else {
            format!("{base}-{ssid}")
        };
        return Some((normalized, base.to_owned()));
    }
    Some((s.clone(), s))
}

/// Check that a base callsign (without `-SSID`) looks like a real amateur station callsign:
/// Returns `true` iff `seg` matches strict ITU Article 19 amateur callsign syntax:
/// prefix (`[A-Z]{1,2}` | `[0-9][A-Z]{1,2}` | `[A-Z][0-9]`) + `1..=4` digits + `1..=5` letters.
/// Rejects random OSD/CRC false-decode garbage like `RGT9IW5P` (3-letter prefix or interleaved digits).
fn is_itu_core_callsign(seg: &str) -> bool {
    let b = seg.as_bytes();
    if b.len() < 3
        || b.len() > 11
        || !b
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        return false;
    }
    for plen in [1usize, 2, 3] {
        if plen >= b.len() {
            continue;
        }
        let prefix_ok = match plen {
            1 => b[0].is_ascii_uppercase(),
            2 => {
                (b[0].is_ascii_uppercase() && b[1].is_ascii_uppercase())
                    || (b[0].is_ascii_digit() && b[1].is_ascii_uppercase())
                    || (b[0].is_ascii_uppercase() && b[1].is_ascii_digit())
            }
            3 => b[0].is_ascii_digit() && b[1].is_ascii_uppercase() && b[2].is_ascii_uppercase(),
            _ => false,
        };
        if !prefix_ok {
            continue;
        }
        let mut i = plen;
        let d_start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let d_len = i - d_start;
        if !(1..=4).contains(&d_len) {
            continue;
        }
        let s_start = i;
        while i < b.len() && b[i].is_ascii_uppercase() {
            i += 1;
        }
        let s_len = i - s_start;
        if i == b.len() && (1..=5).contains(&s_len) {
            return true;
        }
    }
    false
}

/// Returns `true` iff `base_call` (uppercase, without `-SSID`) matches a valid ITU amateur
/// callsign (including optional `/prefix` or `/portable` modifiers, max 2 slashes) and is not a
/// placeholder (`N0CALL`).
pub fn is_valid_callsign(base_call: &str) -> bool {
    let len = base_call.len();
    if !(3..=11).contains(&len) {
        return false;
    }
    if base_call.eq_ignore_ascii_case("N0CALL") {
        return false;
    }
    if base_call.starts_with('/') || base_call.ends_with('/') || base_call.contains("//") {
        return false;
    }
    let parts: Vec<&str> = base_call.split('/').collect();
    if parts.is_empty() || parts.len() > 3 {
        return false;
    }
    let mut has_itu_core = false;
    for part in parts {
        if part.is_empty()
            || !part
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            return false;
        }
        if part.eq_ignore_ascii_case("N0CALL") {
            return false;
        }
        if is_itu_core_callsign(part) {
            has_itu_core = true;
        } else if part.len() > 5 {
            return false;
        }
    }
    has_itu_core
}

/// Return the normalized base callsign (without `-SSID`) if `raw` is a valid station callsign
/// for PSKReporter reporting (rejecting `N0CALL`, `N0CALL-7`, `CQ`, `TEST`, `#TALKGROUP`, etc.).
pub fn normalized_station_callsign(raw: &str) -> Option<String> {
    extract_base_call(raw)
        .filter(|(_, base)| is_valid_callsign(base))
        .map(|(_, base)| base)
}

/// Sanitize a free-form PSKReporter metadata field (antenna, rig, mode, host) for CLI args,
/// logs, and IPFIX strings: map CR/LF/TAB to spaces, drop remaining control characters
/// (including NUL), and trim surrounding whitespace.
pub fn sanitize_text_field(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter_map(|c| match c {
            '\r' | '\n' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect();
    cleaned.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_backend_blocks_live_reporting_truth_table() {
        assert!(udp_backend_blocks_live_reporting("udp", DEFAULT_HOST, DEFAULT_PORT));
        assert!(udp_backend_blocks_live_reporting(" UDP ", "REPORT.PSKREPORTER.INFO.", 4739));
        assert!(udp_backend_blocks_live_reporting("udp", "", 4739));
        assert!(udp_backend_blocks_live_reporting("udp", "   ", 0));
        assert!(!udp_backend_blocks_live_reporting("udp", "127.0.0.1", 4739));
        assert!(!udp_backend_blocks_live_reporting("udp", "::1", 4739));
        assert!(!udp_backend_blocks_live_reporting("udp", "localhost", 4739));
        assert!(!udp_backend_blocks_live_reporting("udp", DEFAULT_HOST, 14739));
        assert!(!udp_backend_blocks_live_reporting("sounddevice", DEFAULT_HOST, DEFAULT_PORT));
        assert!(!udp_backend_blocks_live_reporting("sounddevice", "", 4739));
    }

    #[test]
    fn normalize_grid_accepts_4_to_10_chars_and_truncates_to_6() {
        assert_eq!(normalize_grid("cn85"), "CN85");
        assert_eq!(normalize_grid(" cn85AB "), "CN85ab");
        assert_eq!(normalize_grid("CN85ab12"), "CN85ab");
        assert_eq!(normalize_grid("CN85ab12CD"), "CN85ab");
        for bad in ["", "CN8", "CN85a", "SN85", "CN85zz", "CN85ab1", "CN85abXY", "CN85ab12z", "CN85ab12ZZ"] {
            assert_eq!(normalize_grid(bad), "", "{bad} must be rejected");
        }
    }

    #[test]
    fn station_callsign_validation_strips_ssid_and_rejects_placeholders() {
        assert_eq!(normalized_station_callsign("nt7s-7").as_deref(), Some("NT7S"));
        assert_eq!(normalized_station_callsign("VE3/W1AW/P-1").as_deref(), Some("VE3/W1AW/P"));
        assert_eq!(normalized_station_callsign("W1AW/7-0").as_deref(), Some("W1AW/7"));
        for good in [
            "NT7S",
            "S53M",
            "D4C",
            "3DA0RU",
            "2E0ABC",
            "4U1UN",
            "9A1A",
            "VK100ANZAC",
            "OK1HRA",
            "GM0DYU",
            "HB9BRJ",
            "JN1OLJ",
            "ZL1BCK",
            "SM7RME",
            "M9IAN",
            "VE7/NT7S/P",
            "VP2E/W1AW",
        ] {
            assert!(is_valid_callsign(good), "{good} must be accepted");
        }
        for bad in [
            "",
            "N0CALL",
            "n0call-7",
            "N0CALL-0",
            "N0CALL/P",
            "VE7/N0CALL",
            "RGT9IW5P",
            "RGT9IW5P-15",
            "ABCD1234",
            "K7V6",
            "W7P422",
            "999999",
            "P/M",
            "CQ",
            "TEST",
            "ALL",
            "#PNWNET",
            "AB",
            "1234",
            "K5PO-99",
            "NT7S/P/",
            "/NT7S",
            "NT7S/P/M/Q",
        ] {
            assert_eq!(
                normalized_station_callsign(bad),
                None,
                "{bad} must be rejected"
            );
        }
    }

    #[test]
    fn sanitize_text_field_strips_control_chars_and_preserves_hyphens() {
        assert_eq!(
            sanitize_text_field("  -3 dB\r\nloop\t\0ant\x1b  "),
            "-3 dB  loop ant"
        );
    }
}

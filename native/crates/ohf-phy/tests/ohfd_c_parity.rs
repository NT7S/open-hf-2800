//! Verifies bit-for-bit symbol parity between the standalone MIT C99 reference encoder
//! (`c_ref/ohf_deep_encode.{h,c}`) and Rust `ohf_phy::deep_snr::encode_ohfd_symbols`
//! across all 8 payload schemas and all 3 duration tiers (`OHFD30` / `OHFD60` / `OHFD120`).

use std::path::PathBuf;
use std::process::Command;

use ohf_phy::{
    encode_ohfd_symbols, ohfd_freq_hz_to_idx, OhfdActivityRef, OhfdBalloonGpsTime,
    OhfdControlPayload, OhfdFrame, OhfdPayload, OhfdSpotMode, OhfdTier,
};

#[test]
fn c99_reference_encoder_matches_rust_all_8_schemas_and_3_tiers() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let c_dir = manifest_dir.join("c_ref");
    let src_lib = c_dir.join("ohf_deep_encode.c");
    let src_test = c_dir.join("ohf_deep_c_test.c");
    let out_bin = std::env::temp_dir().join(format!("ohfd_c_parity_{}", std::process::id()));

    let cc = if Command::new("gcc").arg("--version").output().is_ok() {
        "gcc"
    } else if Command::new("cc").arg("--version").output().is_ok() {
        "cc"
    } else {
        eprintln!("skipping C99 parity test: no gcc/cc available");
        return;
    };

    let build = Command::new(cc)
        .args([
            "-std=c99",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-O2",
            "-I",
        ])
        .arg(&c_dir)
        .arg(&src_lib)
        .arg(&src_test)
        .arg("-o")
        .arg(&out_bin)
        .output()
        .expect("invoke C compiler");
    assert!(
        build.status.success(),
        "C99 compile failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let run = Command::new(&out_bin).output().expect("run C99 parity binary");
    let _ = std::fs::remove_file(&out_bin);
    assert!(run.status.success(), "C99 binary failed");

    let c_lines: Vec<String> = String::from_utf8(run.stdout)
        .expect("utf8 stdout")
        .lines()
        .map(str::to_owned)
        .collect();

    let expected_cases: Vec<(OhfdFrame, OhfdTier)> = vec![
        (
            OhfdFrame {
                callsign: "NT7S".to_owned(),
                ssid: 0,
                grid: Some("CN85kc".to_owned()),
                power_dbm: Some(10),
                seq: 3,
                payload: OhfdPayload::Beacon {
                    caps: 0x2B,
                    tag: "POTA!".to_owned(),
                },
            },
            OhfdTier::Ohfd30,
        ),
        (
            OhfdFrame {
                callsign: "VK2FABC".to_owned(),
                ssid: 11,
                grid: Some("QF56od".to_owned()),
                power_dbm: Some(-10),
                seq: 7,
                payload: OhfdPayload::Balloon {
                    gps_time: OhfdBalloonGpsTime::LiveEvenSec(46),
                    grid8_suffix: Some(47),
                    altitude_m: Some(12_360),
                    temp_c: Some(-52),
                    voltage_mv: Some(3_420),
                    speed_kt: Some(84),
                },
            },
            OhfdTier::Ohfd60,
        ),
        (
            OhfdFrame {
                callsign: "4U1UN".to_owned(),
                ssid: 13,
                grid: None,
                power_dbm: None,
                seq: 0,
                payload: OhfdPayload::Weather {
                    voltage_dv: Some(128),
                    temp_tenths_c: Some(-125),
                    pressure_hpa: Some(1052),
                    humidity_pct: Some(68),
                    wind_kt: Some(14),
                    alarm_flags: 0x05,
                },
            },
            OhfdTier::Ohfd120,
        ),
        (
            OhfdFrame {
                callsign: "W0/AA0NT".to_owned(),
                ssid: 7,
                grid: Some("DM79lv".to_owned()),
                power_dbm: Some(-30),
                seq: 2,
                payload: OhfdPayload::AprsTelemetry {
                    ch: [12, 128, 255, 0],
                    digital_bits: 0x2A,
                },
            },
            OhfdTier::Ohfd30,
        ),
        (
            OhfdFrame {
                callsign: "DL0NGCAT".to_owned(),
                ssid: 15,
                grid: Some("JO62qm".to_owned()),
                power_dbm: Some(60),
                seq: 5,
                payload: OhfdPayload::ShortText {
                    category: 1,
                    text: "US3186".to_owned(),
                },
            },
            OhfdTier::Ohfd60,
        ),
        (
            OhfdFrame {
                callsign: "NT7S/P".to_owned(),
                ssid: 0,
                grid: Some("CN85kc".to_owned()),
                power_dbm: Some(37),
                seq: 1,
                payload: OhfdPayload::SelfSpot {
                    freq_idx: ohfd_freq_hz_to_idx(14_062_300),
                    mode: OhfdSpotMode::Cw,
                    activity: OhfdActivityRef::PotaUs(3186),
                },
            },
            OhfdTier::Ohfd30,
        ),
        (
            OhfdFrame {
                callsign: "GB100BBC".to_owned(),
                ssid: 9,
                grid: Some("IO91wm".to_owned()),
                power_dbm: Some(23),
                seq: 4,
                payload: OhfdPayload::PrecisionPos {
                    lat_sub7: 77,
                    lon_sub7: 31,
                    course_deg: Some(264),
                    speed_kt: Some(18),
                    voltage_dv: Some(125),
                    temp_c: Some(12),
                    check_in_status: 2,
                },
            },
            OhfdTier::Ohfd30,
        ),
        (
            OhfdFrame {
                callsign: "K7ACK".to_owned(),
                ssid: 0,
                grid: Some("CN85kb".to_owned()),
                power_dbm: Some(37),
                seq: 1,
                payload: OhfdPayload::Control(OhfdControlPayload::PageAck {
                    target_call: "NT7S".to_owned(),
                    reason: 4,
                }),
            },
            OhfdTier::Ohfd30,
        ),
        (
            OhfdFrame {
                callsign: "W7EM".to_owned(),
                ssid: 1,
                grid: Some("CN85kc".to_owned()),
                power_dbm: Some(30),
                seq: 2,
                payload: OhfdPayload::Control(OhfdControlPayload::EmcommSitrep {
                    severity: 2,
                    needs_mask: 0x05,
                    headcount_bucket: 4,
                    battery_dv: Some(120),
                    net_freq_idx: ohfd_freq_hz_to_idx(146_520_000),
                    net_mode: 0,
                }),
            },
            OhfdTier::Ohfd60,
        ),
        (
            OhfdFrame {
                callsign: "VP2E/W1A".to_owned(),
                ssid: 15,
                grid: Some("FK88lf".to_owned()),
                power_dbm: Some(37),
                seq: 1,
                payload: OhfdPayload::Control(OhfdControlPayload::ExtendedCall {
                    call_suffix: "B/P".to_owned(),
                    caps: 0x41,
                    aux11: 0x523,
                }),
            },
            OhfdTier::Ohfd120,
        ),
        (
            OhfdFrame {
                callsign: "K1ABC/P".to_owned(),
                ssid: 1,
                grid: Some("FN42gv".to_owned()),
                power_dbm: Some(0),
                seq: 6,
                payload: OhfdPayload::Control(OhfdControlPayload::Raw {
                    bits35: 0x5_55AA_1234,
                }),
            },
            OhfdTier::Ohfd60,
        ),
        (
            OhfdFrame {
                callsign: "JA1ABC".to_owned(),
                ssid: 0,
                grid: Some("PM95vq".to_owned()),
                power_dbm: Some(30),
                seq: 2,
                payload: OhfdPayload::SelfSpot {
                    freq_idx: ohfd_freq_hz_to_idx(14_062_300),
                    mode: OhfdSpotMode::Cw,
                    activity: OhfdActivityRef::parse_str("JP-0123").unwrap(),
                },
            },
            OhfdTier::Ohfd30,
        ),
    ];

    assert_eq!(c_lines.len(), expected_cases.len(), "line count mismatch");
    for (idx, ((frame, tier), c_sym_str)) in expected_cases.iter().zip(c_lines.iter()).enumerate() {
        let rust_syms = encode_ohfd_symbols(frame, *tier).expect("rust encode");
        let rust_sym_str: String = rust_syms.iter().map(|&s| (b'0' + s) as char).collect();
        assert_eq!(
            c_sym_str, &rust_sym_str,
            "mismatch on schema case {idx} ({:?})",
            tier
        );
    }
}

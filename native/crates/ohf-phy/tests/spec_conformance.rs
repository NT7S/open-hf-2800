//! Spec table & conformance vector generator + CI drift guard for:
//! - `spec/tables/ohf_phy_v2_tables.json` (OHF-001 L1 Wire v2 `0x42`)
//! - `spec/tables/ohfd_tables.json`       (OHF-002 OHFD30/60/120 Deep-SNR)
//! - `spec/vectors/l1_v2_vectors.json`    (OHF-001 / OHF-004 conformance vectors)
//! - `spec/vectors/ohfd_vectors.json`     (OHF-002 / OHF-004 conformance vectors)
//!
//! Run with `OHF_REGENERATE_SPEC=1` to write/update the JSON files under `<repo>/spec/`.
//! In normal `cargo test` and CI runs, verifies the committed JSON files match the live
//! compiled Rust implementation bit for bit.

use std::fs;
use std::path::{Path, PathBuf};

use ohf_phy::constellations::get_constellation;
use ohf_phy::cw_id::{
    cw_callsign_text, generate_cw_audio, CwAudioParams, CW_ID_DEFAULT_AMPLITUDE,
    CW_ID_DEFAULT_TONE_HZ, CW_ID_DEFAULT_WPM, CW_ID_MAX_WPM, CW_ID_MIN_WPM,
};
use ohf_phy::deep_snr::{
    append_ohfd_crc24, encode_ohfd_ldpc, encode_ohfd_symbols, ohfd_freq_hz_to_idx,
    ohfd_idx_to_freq_hz, ohfd_whitening_bits, pack_ohfd_frame, OhfdActivityRef,
    OhfdBalloonGpsTime, OhfdControlPayload, OhfdFrame, OhfdPayload, OhfdSpotMode, OhfdTier,
    GRAY8_DEC, GRAY8_ENC, OHFD_BASEBAND_FS_HZ, OHFD_CODE_BITS, OHFD_CODE_BYTES, OHFD_COSTAS,
    OHFD_DATA_SYMBOLS, OHFD_DEFAULT_CENTER_HZ, OHFD_FREQ_IDX_NA, OHFD_INFO_BITS, OHFD_INFO_BYTES,
    OHFD_LDPC_G_CIRC, OHFD_LDPC_H_BASE, OHFD_MSG_BITS, OHFD_MSG_BYTES, OHFD_PARITY_BITS,
    OHFD_POTA_TOP12_ENTITIES, OHFD_POWER_TABLE_DBM, OHFD_SPOT_FREQ_COUNT, OHFD_SPOT_FREQ_SEGMENTS,
    OHFD_SUBBAND_BW_HZ, OHFD_SYNC_POSITIONS, OHFD_TOTAL_SYMBOLS,
};
use ohf_phy::framing::{
    bits_to_bytes, bytes_to_bits, crc16_ccitt, crc24q, crc32_ieee, pack_beacon_48b,
    pack_hdr_callsign, pack_header, pack_maidenhead_grid, pack_payload_with_crc32, BeaconInfo,
    BurstHeader,
};
use ohf_phy::filters::{design_rrc_taps, kaiser_lpf};
use ohf_phy::harq::get_ir_harq_codec;
use ohf_phy::ldpc::get_ldpc_code;
use ohf_phy::modem::HarqPhyModem;
use ohf_phy::tables::{
    closed_form_interleaver, gear_spec, lfsr_filler_bits,
    lfsr_preamble_symbols, mode_geom, payload_geom, zadoff_chu_sequence, CodeRate, ConstellationId,
    FILLER_LFSR_INIT_BASE, FILLER_LFSR_RV_XOR, INTERLEAVER_MULTIPLIERS, INTERLEAVER_TAG_HEADER,
    IR_EXT_BITS, IR_EXT_MB, L1_HEADER_BYTES, L1_HEADER_MAGIC_VER, L1_WIRE_VERSION,
    NARROW_PREAMBLE_LEN, NARROW_PREAMBLE_LFSR_INIT, NARROW_PREAMBLE_LFSR_POLY, QC_LDPC_N,
    QC_LDPC_Z, RRC_SPAN_SYM, WIDE_PREAMBLE_LEN, WIDE_PREAMBLE_LFSR_INIT, WIDE_PREAMBLE_LFSR_POLY,
    ZC_ROOT,
};
use ohf_proto::{
    GearId, AUDIO_FS_HZ, BASEBAND_FS_HZ, DEFAULT_NARROW_SLOTS_HZ, USB_CARRIER_HZ,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn repo_root() -> PathBuf {
    // CARGO_MANIFEST_DIR = <repo>/native/crates/ohf-phy
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .expect("repo root")
        .to_path_buf()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn bits_to_hex(bits: &[u8]) -> String {
    hex_encode(&bits_to_bytes(bits))
}

fn round12(v: f64) -> f64 {
    let r = (v * 1e12).round() / 1e12;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

fn round9(v: f64) -> f64 {
    let r = (v * 1e9).round() / 1e9;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

fn sha256_f64_le(samples: &[f64]) -> String {
    let mut hasher = Sha256::new();
    for &s in samples {
        // Quantize to 1e-9 for platform-independent transcendental tolerance in digest check
        let q = (s * 1e9).round() as i64;
        hasher.update(q.to_le_bytes());
    }
    hex_encode(&hasher.finalize())
}

fn build_phy_v2_tables() -> Value {
    let gears: Vec<Value> = GearId::ALL
        .iter()
        .map(|&g| {
            let s = gear_spec(g);
            let geom = payload_geom(g);
            let m = s.modulation.bits_per_symbol();
            let k = s.code_rate.k_bits();
            let raw_bps = geom.baud * (m as f64) * s.code_rate.rate_f64()
                * (geom.n_data as f64 / geom.n_block() as f64);
            json!({
                "index": g as u8,
                "wire_index": g.wire_idx(),
                "id": g.as_str(),
                "label": s.label,
                "narrow_mode": s.narrow_mode,
                "baud": geom.baud,
                "payload_n_data_symbols": geom.n_data,
                "modulation": s.modulation.name(),
                "bits_per_symbol": m,
                "code_rate": s.code_rate.label(),
                "ldpc_k_bits": k,
                "ldpc_n_bits": QC_LDPC_N,
                "net_payload_bps_approx": (raw_bps * 10.0).round() / 10.0,
            })
        })
        .collect();

    let geometries = json!({
        "wide": {
            "narrow_mode": false,
            "baud": mode_geom(false).baud,
            "rrc_alpha": mode_geom(false).alpha,
            "rrc_span_symbols": RRC_SPAN_SYM,
            "sps_at_19200hz": mode_geom(false).sps,
            "n_data_symbols": mode_geom(false).n_data,
            "n_uw_symbols": mode_geom(false).n_uw,
            "n_block_symbols": mode_geom(false).n_block(),
            "header_blocks": mode_geom(false).hdr_blocks,
            "preamble_symbols": WIDE_PREAMBLE_LEN,
            "preamble_lfsr_poly_hex": format!("0x{WIDE_PREAMBLE_LFSR_POLY:03x}"),
            "preamble_lfsr_init_hex": format!("0x{WIDE_PREAMBLE_LFSR_INIT:02x}"),
            "default_carrier_hz": USB_CARRIER_HZ,
        },
        "narrow": {
            "narrow_mode": true,
            "baud": mode_geom(true).baud,
            "rrc_alpha": mode_geom(true).alpha,
            "rrc_span_symbols": RRC_SPAN_SYM,
            "sps_at_19200hz": mode_geom(true).sps,
            "n_data_symbols": mode_geom(true).n_data,
            "n_uw_symbols": mode_geom(true).n_uw,
            "n_block_symbols": mode_geom(true).n_block(),
            "header_blocks": mode_geom(true).hdr_blocks,
            "preamble_symbols": NARROW_PREAMBLE_LEN,
            "preamble_lfsr_poly_hex": format!("0x{NARROW_PREAMBLE_LFSR_POLY:03x}"),
            "preamble_lfsr_init_hex": format!("0x{NARROW_PREAMBLE_LFSR_INIT:02x}"),
            "default_slot_carriers_hz": DEFAULT_NARROW_SLOTS_HZ,
        }
    });

    let mut constellations = serde_json::Map::new();
    for id in ConstellationId::ALL {
        let c = get_constellation(id);
        let pts: Vec<Value> = c
            .points
            .iter()
            .enumerate()
            .map(|(sym, p)| {
                let bits: String = (0..c.bits_per_symbol)
                    .map(|b| if c.bit_labels[sym * c.bits_per_symbol + b] != 0 { '1' } else { '0' })
                    .collect();
                json!({
                    "index": sym,
                    "bits": bits,
                    "re": round12(p.re),
                    "im": round12(p.im),
                })
            })
            .collect();
        constellations.insert(
            id.name().to_owned(),
            json!({
                "bits_per_symbol": c.bits_per_symbol,
                "order": c.order(),
                "pi2_rotate_odd_symbols": c.pi2_rotate,
                "points": pts,
            }),
        );
    }

    let mut ldpc_codes = serde_json::Map::new();
    for rate in CodeRate::ALL {
        let code = get_ldpc_code(rate);
        let hd_rows: Vec<Vec<i8>> = (0..code.m_b)
            .map(|r| code.base_hd[r * code.k_b..(r + 1) * code.k_b].to_vec())
            .collect();
        let mut entry = json!({
            "rate": rate.label(),
            "z": code.z,
            "k_b": code.k_b,
            "m_b": code.m_b,
            "k_bits": code.k_bits,
            "m_bits": code.m_bits,
            "n_bits": code.n_bits,
            "r_mid": code.r_mid,
            "base_hd": hd_rows,
        });
        if let Some((ext1, ext2)) = rate.harq_ext_matrices() {
            let e1_rows: Vec<Vec<i8>> = (0..IR_EXT_MB)
                .map(|r| ext1[r * code.k_b..(r + 1) * code.k_b].to_vec())
                .collect();
            let e2_rows: Vec<Vec<i8>> = (0..IR_EXT_MB)
                .map(|r| ext2[r * code.k_b..(r + 1) * code.k_b].to_vec())
                .collect();
            entry["ir_ext_mb"] = json!(IR_EXT_MB);
            entry["ir_ext_bits"] = json!(IR_EXT_BITS);
            entry["harq_ext1"] = json!(e1_rows);
            entry["harq_ext2"] = json!(e2_rows);
        }
        ldpc_codes.insert(rate.label().to_owned(), entry);
    }

    let wide_pre: Vec<[f64; 2]> = lfsr_preamble_symbols(false)
        .iter()
        .map(|c| [round12(c.re), round12(c.im)])
        .collect();
    let narrow_pre: Vec<[f64; 2]> = lfsr_preamble_symbols(true)
        .iter()
        .map(|c| [round12(c.re), round12(c.im)])
        .collect();
    let uw_wide: Vec<[f64; 2]> = zadoff_chu_sequence(32, ZC_ROOT)
        .iter()
        .map(|c| [round12(c.re), round12(c.im)])
        .collect();
    let uw_narrow: Vec<[f64; 2]> = zadoff_chu_sequence(16, ZC_ROOT)
        .iter()
        .map(|c| [round12(c.re), round12(c.im)])
        .collect();

    json!({
        "spec": "OHF-001",
        "wire_version": L1_WIRE_VERSION,
        "header_magic_ver_hex": format!("0x{L1_HEADER_MAGIC_VER:02x}"),
        "header_bytes": L1_HEADER_BYTES,
        "audio_fs_hz": AUDIO_FS_HZ,
        "baseband_fs_hz": BASEBAND_FS_HZ,
        "qc_ldpc_z": QC_LDPC_Z,
        "qc_ldpc_n": QC_LDPC_N,
        "ir_ext_mb": IR_EXT_MB,
        "ir_ext_bits": IR_EXT_BITS,
        "zc_root": ZC_ROOT,
        "interleaver_tag_header": INTERLEAVER_TAG_HEADER,
        "interleaver_multipliers": INTERLEAVER_MULTIPLIERS,
        "filler_lfsr_init_base_hex": format!("0x{FILLER_LFSR_INIT_BASE:04x}"),
        "filler_lfsr_rv_xor_hex": format!("0x{FILLER_LFSR_RV_XOR:04x}"),
        "callsign_alphabet": " 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/",
        "cw_id": {
            "default_wpm": CW_ID_DEFAULT_WPM,
            "min_wpm": CW_ID_MIN_WPM,
            "max_wpm": CW_ID_MAX_WPM,
            "default_tone_hz": CW_ID_DEFAULT_TONE_HZ,
            "default_amplitude": CW_ID_DEFAULT_AMPLITUDE,
            "rise_ms": CwAudioParams::default().rise_ms,
            "lead_ms": CwAudioParams::default().lead_ms,
            "tail_ms": CwAudioParams::default().tail_ms,
        },
        "geometries": geometries,
        "gears": gears,
        "constellations": constellations,
        "ldpc_codes": ldpc_codes,
        "sequences": {
            "wide_preamble_256": wide_pre,
            "narrow_preamble_256": narrow_pre,
            "zc_uw_wide_32": uw_wide,
            "zc_uw_narrow_16": uw_narrow,
        }
    })
}

fn build_ohfd_tables() -> Value {
    let tiers: Vec<Value> = OhfdTier::ALL
        .iter()
        .map(|&t| {
            json!({
                "index": t.idx(),
                "mode": t.mode_name(),
                "samples_per_symbol_800hz": t.samples_per_symbol_800hz(),
                "symbol_sec": t.symbol_sec(),
                "tone_spacing_hz": t.tone_spacing_hz(),
                "bandwidth_hz": t.bandwidth_hz(),
                "frame_duration_sec": t.frame_duration_sec(),
                "frame_samples_800hz": t.frame_samples_800hz(),
                "costas": t.costas(),
            })
        })
        .collect();

    let h_base: Vec<Vec<[u8; 2]>> = OHFD_LDPC_H_BASE
        .iter()
        .map(|row| row.iter().map(|&(col, shift)| [col, shift]).collect())
        .collect();

    let g_circ_hex: Vec<String> = OHFD_LDPC_G_CIRC
        .iter()
        .map(|row| hex_encode(row))
        .collect();

    let whiten = ohfd_whitening_bits();
    let whiten_hex = bits_to_hex(&whiten);

    json!({
        "spec": "OHF-002",
        "baseband_fs_hz": OHFD_BASEBAND_FS_HZ,
        "default_center_hz": OHFD_DEFAULT_CENTER_HZ,
        "subband_bw_hz": OHFD_SUBBAND_BW_HZ,
        "info_bits": OHFD_INFO_BITS,
        "info_bytes": OHFD_INFO_BYTES,
        "crc_bits": 24,
        "msg_bits": OHFD_MSG_BITS,
        "msg_bytes": OHFD_MSG_BYTES,
        "code_bits": OHFD_CODE_BITS,
        "code_bytes": OHFD_CODE_BYTES,
        "parity_bits": OHFD_PARITY_BITS,
        "data_symbols": OHFD_DATA_SYMBOLS,
        "total_symbols": OHFD_TOTAL_SYMBOLS,
        "sync_positions": OHFD_SYNC_POSITIONS,
        "call_alphabet": " 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/",
        "text6_alphabet": " 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/-+.?!:#@*=_()[]<>,;^$%&'\"~",
        "power_table_dbm": OHFD_POWER_TABLE_DBM,
        "power_na_index": 31,
        "grid_no_fix_hex": "0x1ffffff",
        "gray8_enc": GRAY8_ENC,
        "gray8_dec": GRAY8_DEC,
        "costas": OHFD_COSTAS,
        "whitening_lfsr": {
            "polynomial": "x^16 + x^14 + x^13 + x^11 + 1",
            "init_hex": "0xace1",
            "taps_right_shift": [0, 2, 3, 5],
            "mask_432b_hex": whiten_hex,
        },
        "interleaver": {
            "formula": "(i * 137 + 19) % 432",
            "multiplier": 137,
            "offset": 19,
            "modulus": OHFD_CODE_BITS,
        },
        "tiers": tiers,
        "spot_freq_na_idx": OHFD_FREQ_IDX_NA,
        "spot_freq_count": OHFD_SPOT_FREQ_COUNT,
        "spot_freq_segments": OHFD_SPOT_FREQ_SEGMENTS
            .iter()
            .map(|s| json!({"band": s.band, "start_hz": s.start_hz, "step_hz": s.step_hz, "count": s.count}))
            .collect::<Vec<_>>(),
        "pota_top12_entities": OHFD_POTA_TOP12_ENTITIES,
        "ldpc_z": 8,
        "ldpc_h_base": h_base,
        "ldpc_g_circ_hex": g_circ_hex,
    })
}

fn build_l1_v2_vectors() -> Value {
    // 1. CRC vectors
    let crc_inputs: &[(&str, &[u8])] = &[
        ("standard_check", b"123456789"),
        ("empty", b""),
        ("ohf_callsign", b"OPEN-HF-2800 NT7S"),
    ];
    let crc_vecs: Vec<Value> = crc_inputs
        .iter()
        .map(|&(name, data)| {
            json!({
                "name": name,
                "input_hex": hex_encode(data),
                "crc16_ccitt_hex": format!("{:04x}", crc16_ccitt(data)),
                "crc24q_hex": format!("{:06x}", crc24q(data)),
                "crc32_ieee_hex": format!("{:08x}", crc32_ieee(data)),
            })
        })
        .collect();

    // 2. Callsign 8-byte L1 header packing
    let call_cases = [
        ("NT7S", 0u8),
        ("NT7S-7", 0u8),
        ("VP2E/W1AB/P-15", 3u8),
        ("W0/AA0NT", 2u8),
    ];
    let call_vecs: Vec<Value> = call_cases
        .iter()
        .map(|&(cs, spare)| {
            let packed = pack_hdr_callsign(cs, spare).unwrap();
            json!({
                "callsign": cs,
                "spare": spare,
                "packed_hex": hex_encode(&packed),
            })
        })
        .collect();

    // 3. Maidenhead grid 25-bit packing
    let grid_cases = ["CN85", "CN85kc", "QF56od", "AA00aa", "RR99xx", ""];
    let grid_vecs: Vec<Value> = grid_cases
        .iter()
        .map(|&g| {
            let (code, is_6) = pack_maidenhead_grid(g).unwrap();
            json!({
                "grid": g,
                "code": code,
                "code_hex": format!("{code:07x}"),
                "is_6char": is_6,
            })
        })
        .collect();

    // 4. L1 BurstHeader 18-byte + LDPC(576,144) + interleaved vectors
    let ldpc_hdr = get_ldpc_code(CodeRate::R1_4);
    let (perm_hdr, _) = closed_form_interleaver(QC_LDPC_N, INTERLEAVER_TAG_HEADER);
    let hdr_cases = [
        (
            "data_g4_rv0",
            BurstHeader {
                gear_id: GearId::G4,
                narrow_mode: false,
                n_payload_blocks: HarqPhyModem::expected_payload_blocks(GearId::G4, 128, 0) as u8,
                payload_len: 128,
                callsign: "NT7S-7".to_owned(),
                seq_num: 42,
                version: L1_WIRE_VERSION,
                rv: 0,
                is_beacon: false,
                beacon: None,
            },
        ),
        (
            "data_n1_rv1",
            BurstHeader {
                gear_id: GearId::N1,
                narrow_mode: true,
                n_payload_blocks: HarqPhyModem::expected_payload_blocks(GearId::N1, 32, 1) as u8,
                payload_len: 32,
                callsign: "VP2E/W1AB/P-15".to_owned(),
                seq_num: 1025,
                version: L1_WIRE_VERSION,
                rv: 1,
                is_beacon: false,
                beacon: None,
            },
        ),
        (
            "beacon_narrow",
            BurstHeader {
                gear_id: GearId::G0,
                narrow_mode: true,
                n_payload_blocks: 0,
                payload_len: 0,
                callsign: "NT7S".to_owned(),
                seq_num: 199,
                version: L1_WIRE_VERSION,
                rv: 0,
                is_beacon: true,
                beacon: Some(BeaconInfo {
                    grid: "CN85kc".to_owned(),
                    pwr_dbm: 37,
                    caps: 0x2B,
                    beacon_seq: 199,
                }),
            },
        ),
    ];
    let header_vecs: Vec<Value> = hdr_cases
        .iter()
        .map(|(name, hdr)| {
            let raw = pack_header(hdr).unwrap();
            let bits = bytes_to_bits(&raw);
            let coded = ldpc_hdr.encode_one(&bits);
            let interleaved: Vec<u8> = perm_hdr.iter().map(|&idx| coded[idx]).collect();
            let beacon_words = hdr.beacon.as_ref().map(|b| {
                let (hi, mid, lo) = pack_beacon_48b(b).unwrap();
                json!([format!("{hi:04x}"), format!("{mid:04x}"), format!("{lo:04x}")])
            });
            json!({
                "name": name,
                "gear": hdr.gear_id.as_str(),
                "narrow_mode": hdr.narrow_mode,
                "is_beacon": hdr.is_beacon,
                "callsign": hdr.callsign,
                "seq_num": hdr.seq_num,
                "rv": hdr.rv,
                "payload_len": hdr.payload_len,
                "n_payload_blocks": hdr.n_payload_blocks,
                "beacon_48b_words": beacon_words,
                "header_18b_hex": hex_encode(&raw),
                "ldpc_576b_hex": bits_to_hex(&coded),
                "interleaved_576b_hex": bits_to_hex(&interleaved),
            })
        })
        .collect();

    // 5. QC-LDPC base + IR-HARQ encoding vectors across all 6 rates
    let ldpc_vecs: Vec<Value> = CodeRate::ALL
        .iter()
        .map(|&rate| {
            let code = get_ldpc_code(rate);
            let info_bytes: Vec<u8> = (0..(code.k_bits / 8))
                .map(|i| ((i * 37 + 19) & 0xFF) as u8)
                .collect();
            let info_bits = bytes_to_bits(&info_bytes);
            let rv0 = code.encode_one(&info_bits);
            let mut v = json!({
                "rate": rate.label(),
                "info_hex": hex_encode(&info_bytes),
                "rv0_576b_hex": bits_to_hex(&rv0),
            });
            if rate != CodeRate::R1_4 {
                let harq = get_ir_harq_codec(rate);
                let rv1 = harq.encode_rv(&info_bits, 1);
                let rv2 = harq.encode_rv(&info_bits, 2);
                v["rv1_288b_hex"] = json!(bits_to_hex(&rv1));
                v["rv2_288b_hex"] = json!(bits_to_hex(&rv2));
            }
            v
        })
        .collect();

    // 6. Interleaver & LFSR filler bit vectors
    let interleaver_vecs: Vec<Value> = [(576usize, 0usize), (576, 1), (288, 2), (288, 3), (576, 4)]
        .iter()
        .map(|&(n, tag)| {
            let (perm, _) = closed_form_interleaver(n, tag);
            json!({
                "n_bits": n,
                "tag": tag,
                "first_16": &perm[..16],
                "last_8": &perm[n - 8..],
            })
        })
        .collect();

    let filler_vecs: Vec<Value> = (0u8..=3)
        .map(|rv| {
            let bits = lfsr_filler_bits(64, rv);
            json!({
                "rv": rv,
                "n_bits": 64,
                "bits_hex": bits_to_hex(&bits),
            })
        })
        .collect();

    // 7. Full burst encode vectors across all 11 gears + Micro-Beacon
    let modem = HarqPhyModem::default();
    let sample_payload = b"CQ DE NT7S CN85kc OPEN-HF-2800 SPEC VECTOR";
    let sample_payload_crc = pack_payload_with_crc32(sample_payload);
    let burst_vecs: Vec<Value> = GearId::ALL
        .iter()
        .map(|&gear| {
            let carrier = if gear.is_narrow() { 1150.0 } else { 1500.0 };
            let b = modem
                .encode_harq_burst(sample_payload, gear, "NT7S", 7, 0, carrier, -3.0)
                .unwrap();
            let raw_hdr = pack_header(&b.header).unwrap();
            json!({
                "gear": gear.as_str(),
                "narrow_mode": b.header.narrow_mode,
                "carrier_hz": carrier,
                "peak_dbfs": -3.0,
                "rv": 0,
                "n_payload_blocks": b.header.n_payload_blocks,
                "header_18b_hex": hex_encode(&raw_hdr),
                "baseband_samples_19200hz": b.baseband_iq.len(),
                "usb_audio_samples_48000hz": b.usb_audio.len(),
                "duration_sec": round12(b.duration_sec),
                "usb_audio_q1e9_sha256": sha256_f64_le(&b.usb_audio),
                // Tolerance reference for independent encoders (OHF-004 Section 1, item 2):
                // 64 samples from the middle of the burst, rounded to 1e-9 like the digest.
                "usb_audio_excerpt": {
                    "start": b.usb_audio.len() / 2,
                    "samples": b.usb_audio[b.usb_audio.len() / 2..b.usb_audio.len() / 2 + 64]
                        .iter()
                        .map(|&v| round9(v))
                        .collect::<Vec<f64>>(),
                },
            })
        })
        .collect();

    let cw_text = cw_callsign_text("NT7S-7", "DE").unwrap();
    let cw_audio = generate_cw_audio(&cw_text, CwAudioParams::default()).unwrap();

    json!({
        "spec": "OHF-001",
        "wire_version": L1_WIRE_VERSION,
        "crc": crc_vecs,
        "hdr_callsign_8b": call_vecs,
        "maidenhead_25b": grid_vecs,
        "headers": header_vecs,
        "ldpc_and_harq": ldpc_vecs,
        "interleaver": interleaver_vecs,
        "filler_lfsr": filler_vecs,
        "sample_payload_utf8": std::str::from_utf8(sample_payload).unwrap(),
        "sample_payload_with_crc32_hex": hex_encode(&sample_payload_crc),
        "bursts_all_11_gears": burst_vecs,
        // OHF-001 Section 7.4 pulse-shaping and 5/2 resampler taps, so independent encoders can
        // check their filter design against the reference before comparing waveforms.
        "filter_taps": {
            "rrc_wide_193": design_rrc_taps(8, 0.15, RRC_SPAN_SYM).iter().map(|&v| round12(v)).collect::<Vec<f64>>(),
            "rrc_narrow_1153": design_rrc_taps(48, 0.18, RRC_SPAN_SYM).iter().map(|&v| round12(v)).collect::<Vec<f64>>(),
            "kaiser_resample_5_2_121": kaiser_lpf(0.45 / 5.0, 121, 8.0).iter().map(|&v| round12(v)).collect::<Vec<f64>>(),
        },
        "cw_id_vector": {
            "callsign": "NT7S-7",
            "prefix": "DE",
            "formatted_text": cw_text,
            "sample_rate_hz": 48_000,
            "wpm": CW_ID_DEFAULT_WPM,
            "tone_hz": CW_ID_DEFAULT_TONE_HZ,
            "samples": cw_audio.len(),
        },
    })
}

fn build_ohfd_vectors() -> Value {
    let cases: [(&str, OhfdFrame, OhfdTier); 11] = [
        (
            "schema0_beacon_ohfd30",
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
            "schema1_balloon_ohfd60",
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
            "schema2_weather_nofix_ohfd120",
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
            "schema3_aprs_telem_ohfd30",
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
            "schema4_short_text_ohfd60",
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
            "schema5_self_spot_ohfd30",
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
            "schema6_precision_pos_checkin_ohfd30",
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
            "schema7_0_page_ack_ohfd30",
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
            "schema7_1_emcomm_sitrep_ohfd60",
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
            "schema7_2_extended_call_ohfd120",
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
            "schema7_7_raw_ohfd60",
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
    ];

    let whiten = ohfd_whitening_bits();
    let vecs: Vec<Value> = cases
        .iter()
        .map(|(name, frame, tier)| {
            let info = pack_ohfd_frame(frame).unwrap();
            let msg = append_ohfd_crc24(&info);
            let cw = encode_ohfd_ldpc(&msg);
            let mut inter = [0u8; OHFD_CODE_BITS];
            for i in 0..OHFD_CODE_BITS {
                let bit = ((cw[i / 8] >> (7 - (i % 8))) & 1) ^ whiten[i];
                inter[(i * 137 + 19) % OHFD_CODE_BITS] = bit;
            }
            let syms = encode_ohfd_symbols(frame, *tier).unwrap();
            let sym_str: String = syms.iter().map(|&t| (b'0' + t) as char).collect();
            let (schema_id, payload_json) = match &frame.payload {
                OhfdPayload::Beacon { caps, tag } => (
                    0u8,
                    json!({
                        "caps": caps,
                        "tag": tag,
                    }),
                ),
                OhfdPayload::Balloon {
                    gps_time,
                    grid8_suffix,
                    altitude_m,
                    temp_c,
                    voltage_mv,
                    speed_kt,
                } => (
                    1u8,
                    json!({
                        "gps_even_sec": gps_time.even_sec(),
                        "gps_live": gps_time.is_live(),
                        "gps_stale": matches!(gps_time, OhfdBalloonGpsTime::Stale),
                        "grid8_suffix": grid8_suffix,
                        "altitude_m": altitude_m,
                        "temp_c": temp_c,
                        "voltage_mv": voltage_mv,
                        "speed_kt": speed_kt,
                    }),
                ),
                OhfdPayload::Weather {
                    voltage_dv,
                    temp_tenths_c,
                    pressure_hpa,
                    humidity_pct,
                    wind_kt,
                    alarm_flags,
                } => (
                    2u8,
                    json!({
                        "voltage_dv": voltage_dv,
                        "temp_tenths_c": temp_tenths_c,
                        "pressure_hpa": pressure_hpa,
                        "humidity_pct": humidity_pct,
                        "wind_kt": wind_kt,
                        "alarm_flags": alarm_flags,
                    }),
                ),
                OhfdPayload::AprsTelemetry { ch, digital_bits } => (
                    3u8,
                    json!({
                        "ch": ch,
                        "digital_bits": digital_bits,
                    }),
                ),
                OhfdPayload::ShortText { category, text } => (
                    4u8,
                    json!({
                        "category": category,
                        "text": text,
                    }),
                ),
                OhfdPayload::SelfSpot {
                    freq_idx,
                    mode,
                    activity,
                } => (
                    5u8,
                    json!({
                        "freq_idx": freq_idx,
                        "freq_hz": freq_idx.and_then(ohfd_idx_to_freq_hz),
                        "mode": mode.as_u8(),
                        "activity_ref": activity.pack_19().unwrap(),
                    }),
                ),
                OhfdPayload::PrecisionPos {
                    lat_sub7,
                    lon_sub7,
                    course_deg,
                    speed_kt,
                    voltage_dv,
                    temp_c,
                    check_in_status,
                } => (
                    6u8,
                    json!({
                        "lat_sub7": lat_sub7,
                        "lon_sub7": lon_sub7,
                        "course_deg": course_deg,
                        "speed_kt": speed_kt,
                        "voltage_dv": voltage_dv,
                        "temp_c": temp_c,
                        "check_in_status": check_in_status,
                    }),
                ),
                OhfdPayload::Control(ctrl) => {
                    let cj = match ctrl {
                        OhfdControlPayload::PageAck {
                            target_call,
                            reason,
                        } => json!({
                            "sub_id": 0,
                            "target_call": target_call,
                            "reason": reason,
                        }),
                        OhfdControlPayload::EmcommSitrep {
                            severity,
                            needs_mask,
                            headcount_bucket,
                            battery_dv,
                            net_freq_idx,
                            net_mode,
                        } => json!({
                            "sub_id": 1,
                            "severity": severity,
                            "needs_mask": needs_mask,
                            "headcount_bucket": headcount_bucket,
                            "battery_dv": battery_dv,
                            "net_freq_idx": net_freq_idx,
                            "net_mode": net_mode,
                        }),
                        OhfdControlPayload::ExtendedCall {
                            call_suffix,
                            caps,
                            aux11,
                        } => json!({
                            "sub_id": 2,
                            "call_suffix": call_suffix,
                            "caps": caps,
                            "aux11": aux11,
                        }),
                        OhfdControlPayload::Reserved { sub_id, bits35 } => json!({
                            "sub_id": sub_id,
                            "bits35": bits35,
                        }),
                        OhfdControlPayload::Raw { bits35 } => json!({
                            "sub_id": 7,
                            "bits35": bits35,
                        }),
                    };
                    (7u8, cj)
                }
            };
            json!({
                "name": name,
                "tier": tier.mode_name(),
                "callsign": frame.callsign,
                "full_callsign": frame.full_callsign(),
                "ssid": frame.ssid,
                "grid": frame.grid,
                "power_dbm": frame.power_dbm,
                "seq": frame.seq,
                "schema": schema_id,
                "payload": payload_json,
                "info_15b_hex": hex_encode(&info),
                "crc24q_3b_hex": hex_encode(&msg[15..18]),
                "msg_18b_hex": hex_encode(&msg),
                "codeword_54b_hex": hex_encode(&cw),
                "whitened_interleaved_54b_hex": bits_to_hex(&inter),
                "symbols_172": sym_str,
            })
        })
        .collect();

    json!({
        "spec": "OHF-002",
        "vectors": vecs,
    })
}

fn check_or_write_json(rel_path: &str, expected: &Value) {
    let path = repo_root().join(rel_path);
    let rendered = format!("{}\n", serde_json::to_string_pretty(expected).unwrap());
    if std::env::var("OHF_REGENERATE_SPEC").ok().as_deref() == Some("1") {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, &rendered).unwrap();
        return;
    }
    let actual_str = fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "missing published spec artifact {}: {e} (run with OHF_REGENERATE_SPEC=1 to generate)",
            path.display()
        )
    });
    let actual: Value = serde_json::from_str(&actual_str)
        .unwrap_or_else(|e| panic!("invalid JSON in {}: {e}", path.display()));
    assert_eq!(
        &actual,
        expected,
        "published spec artifact {} drifted from live ohf-phy implementation; regenerate with OHF_REGENERATE_SPEC=1",
        path.display()
    );
}

#[test]
fn published_l1_and_ohfd_spec_tables_and_vectors_match_implementation() {
    check_or_write_json("spec/tables/ohf_phy_v2_tables.json", &build_phy_v2_tables());
    check_or_write_json("spec/tables/ohfd_tables.json", &build_ohfd_tables());
    check_or_write_json("spec/vectors/l1_v2_vectors.json", &build_l1_v2_vectors());
    check_or_write_json("spec/vectors/ohfd_vectors.json", &build_ohfd_vectors());
}

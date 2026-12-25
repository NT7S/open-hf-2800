//! Bit-exact L1 Wire v2 (`0x42`) golden vector & cross-language Python-TX -> Rust-RX parity tests.

use std::path::PathBuf;
use std::time::Instant;

use num_complex::Complex64;
use ohf_phy::cw_id::{cw_callsign_text, generate_cw_audio, CwAudioParams};
use ohf_phy::framing::{
    bits_to_bytes, pack_header, unpack_header, BeaconInfo, BurstHeader,
};
use ohf_phy::harq::get_ir_harq_codec;
use ohf_phy::ldpc::get_ldpc_code;
use ohf_phy::tables::{
    closed_form_interleaver, lfsr_filler_bits, lfsr_preamble_symbols, CodeRate, ConstellationId,
    L1_WIRE_VERSION,
};
use ohf_phy::{get_constellation, DecodeMode, GearId, HarqPhyModem};
use ohf_proto::{AUDIO_FS_HZ, USB_CARRIER_HZ};
use serde_json::Value;
use sha2::{Digest, Sha256};

fn test_vectors_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("test_vectors")
}

fn load_golden() -> Value {
    let path = test_vectors_dir().join("golden_l1_l2_v2.json");
    let text = std::fs::read_to_string(&path).expect("read golden_l1_l2_v2.json");
    serde_json::from_str(&text).expect("parse golden_l1_l2_v2.json")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn from_hex(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0);
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn sha256_complex_quantized(arr: &[Complex64]) -> String {
    let mut raw = Vec::with_capacity(arr.len() * 16);
    for v in arr {
        // Match NumPy np.round (ties-to-even) closely; quantized at 1e6
        let r = round_ties_even(v.re * 1e6) as i64;
        let i = round_ties_even(v.im * 1e6) as i64;
        raw.extend_from_slice(&r.to_le_bytes());
        raw.extend_from_slice(&i.to_le_bytes());
    }
    sha256_hex(&raw)
}

fn sha256_real_quantized(arr: &[f64]) -> String {
    let mut raw = Vec::with_capacity(arr.len() * 8);
    for &v in arr {
        let q = round_ties_even(v * 1e6) as i64;
        raw.extend_from_slice(&q.to_le_bytes());
    }
    sha256_hex(&raw)
}

fn round_ties_even(x: f64) -> f64 {
    x.round_ties_even()
}

fn read_cf32(rel_path: &str) -> Vec<Complex64> {
    let path = test_vectors_dir().join(rel_path);
    let bytes = std::fs::read(&path).expect("read .cf32 fixture");
    let (chunks, rem) = bytes.as_chunks::<8>();
    assert!(rem.is_empty());
    chunks
        .iter()
        .map(|c| {
            let re = f32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f64;
            let im = f32::from_le_bytes([c[4], c[5], c[6], c[7]]) as f64;
            Complex64::new(re, im)
        })
        .collect()
}

#[test]
fn golden_constellations_exact_match() {
    let g = load_golden();
    let consts = g["constellations"].as_object().unwrap();
    for cid in ConstellationId::ALL {
        let entry = &consts[cid.name()];
        let c = get_constellation(cid);
        assert_eq!(c.bits_per_symbol, entry["bits_per_symbol"].as_u64().unwrap() as usize);
        assert_eq!(c.pi2_rotate, entry["pi2_rotate"].as_bool().unwrap());
        let pts = entry["points"].as_array().unwrap();
        assert_eq!(c.points.len(), pts.len());
        for (idx, p) in pts.iter().enumerate() {
            let re = p[0].as_f64().unwrap();
            let im = p[1].as_f64().unwrap();
            let diff = (c.points[idx] - Complex64::new(re, im)).norm();
            assert!(
                diff < 1e-12,
                "constellation {} idx {} mismatch: rust={:?} py=({}, {}) diff={}",
                cid.name(),
                idx,
                c.points[idx],
                re,
                im,
                diff
            );
        }
    }
}

#[test]
fn golden_l1_headers_pack_and_unpack() {
    let g = load_golden();
    let hdrs = g["l1_headers"].as_object().unwrap();
    for (name, v) in hdrs {
        let expected_hex = v["hex"].as_str().unwrap();
        let beacon = if v["beacon"].is_null() {
            None
        } else {
            let b = &v["beacon"];
            Some(BeaconInfo {
                grid: b["grid"].as_str().unwrap().to_owned(),
                pwr_dbm: b["pwr_dbm"].as_u64().unwrap() as u8,
                caps: b["caps"].as_u64().unwrap() as u8,
                beacon_seq: b["beacon_seq"].as_u64().unwrap() as u8,
            })
        };
        let hdr = BurstHeader {
            gear_id: GearId::from_str_id(v["gear_id"].as_str().unwrap()).unwrap(),
            narrow_mode: v["narrow_mode"].as_bool().unwrap(),
            n_payload_blocks: v["n_payload_blocks"].as_u64().unwrap() as u8,
            payload_len: v["payload_len"].as_u64().unwrap() as u16,
            callsign: v["callsign"].as_str().unwrap().to_owned(),
            seq_num: v["seq_num"].as_u64().unwrap() as u16,
            version: L1_WIRE_VERSION,
            rv: v["rv"].as_u64().unwrap() as u8,
            is_beacon: v["is_beacon"].as_bool().unwrap(),
            beacon,
        };
        let packed = pack_header(&hdr).unwrap();
        assert_eq!(to_hex(&packed), expected_hex, "header mismatch on {name}");
        let unpacked = unpack_header(&packed).expect("unpack_header must succeed");
        assert_eq!(unpacked.callsign, hdr.callsign);
        assert_eq!(unpacked.gear_id, hdr.gear_id);
        assert_eq!(unpacked.narrow_mode, hdr.narrow_mode);
        assert_eq!(unpacked.is_beacon, hdr.is_beacon);
        assert_eq!(unpacked.beacon, hdr.beacon);
        if !hdr.is_beacon {
            assert_eq!(unpacked.n_payload_blocks, hdr.n_payload_blocks);
            assert_eq!(unpacked.payload_len, hdr.payload_len);
            assert_eq!(unpacked.seq_num, hdr.seq_num);
            assert_eq!(unpacked.rv, hdr.rv);
        }
    }
}

#[test]
fn golden_ldpc_and_harq_bit_exact() {
    let g = load_golden();
    let ldpc_map = g["ldpc"].as_object().unwrap();
    for rate in CodeRate::ALL {
        let entry = &ldpc_map[rate.label()];
        let code = get_ldpc_code(rate);
        assert_eq!(code.k_bits, entry["k_bits"].as_u64().unwrap() as usize);
        assert_eq!(code.n_bits, entry["n_bits"].as_u64().unwrap() as usize);
        let info: Vec<u8> = (0..code.k_bits).map(|i| (((i * 7 + 3) >> 2) & 1) as u8).collect();
        let coded = code.encode_one(&info);
        assert!(code.check_syndrome(&coded), "syndrome failed for {}", rate.label());
        let coded_bytes = bits_to_bytes(&coded);
        assert_eq!(to_hex(&coded_bytes), entry["coded_hex"].as_str().unwrap());
        assert_eq!(sha256_hex(&coded_bytes), entry["coded_sha256"].as_str().unwrap());

        // Verify noiseless NMS decode recovers exact info bits in 1 iteration
        let llrs: Vec<f64> = coded.iter().map(|&b| if b == 0 { 10.0 } else { -10.0 }).collect();
        let (dec_info, _, _, conv) = code.decode_one(&llrs, 15, 0.75, 25.0);
        assert!(conv);
        assert_eq!(dec_info, info);
    }

    let harq_map = g["harq"].as_object().unwrap();
    for rate in CodeRate::HARQ_RATES {
        let codec = get_ir_harq_codec(rate);
        let info: Vec<u8> = (0..codec.k_bits())
            .map(|i| (((i * 11 + 5) >> 1) & 1) as u8)
            .collect();
        for rv in 0u8..=3u8 {
            let entry = &harq_map[rate.label()][format!("rv{rv}")];
            let cb = codec.encode_rv(&info, rv);
            assert_eq!(cb.len(), entry["n_bits"].as_u64().unwrap() as usize);
            let raw = bits_to_bytes(&cb);
            assert_eq!(
                sha256_hex(&raw),
                entry["sha256"].as_str().unwrap(),
                "HARQ {} rv{} mismatch",
                rate.label(),
                rv
            );
            assert_eq!(to_hex(&raw[..16]), entry["prefix_hex"].as_str().unwrap());
        }
    }
}

#[test]
fn golden_interleavers_filler_and_preambles() {
    let g = load_golden();
    let il_map = g["interleavers"].as_object().unwrap();
    for &n_bits in &[288usize, 576, 1152] {
        for tag in 0usize..=4 {
            let key = format!("N{n_bits}_tag{tag}");
            let entry = &il_map[&key];
            let (perm, inv) = closed_form_interleaver(n_bits, tag);
            let mut raw = Vec::with_capacity(n_bits * 4);
            for (i, &p) in perm.iter().enumerate() {
                assert_eq!(inv[p], i);
                raw.extend_from_slice(&(p as i32).to_le_bytes());
            }
            assert_eq!(sha256_hex(&raw), entry["sha256"].as_str().unwrap(), "{key}");
        }
    }

    let filler_map = g["filler"].as_object().unwrap();
    for rv in 0u8..=3 {
        let bits = lfsr_filler_bits(128, rv);
        let hex = to_hex(&bits_to_bytes(&bits));
        assert_eq!(hex, filler_map[&format!("rv{rv}")].as_str().unwrap());
    }

    let pre_map = &g["preambles"];
    assert_eq!(
        sha256_complex_quantized(&lfsr_preamble_symbols(false)),
        pre_map["wide_sha256"].as_str().unwrap()
    );
    assert_eq!(
        sha256_complex_quantized(&lfsr_preamble_symbols(true)),
        pre_map["narrow_sha256"].as_str().unwrap()
    );
}

#[test]
fn golden_all_11_gears_bursts_and_beacons_bit_exact() {
    let g = load_golden();
    let phy = HarqPhyModem::default();
    let sample_msg = b"CQ CQ DE NT7S OPEN-HF-2800 L1 V2 GOLDEN VECTOR 73";
    let bursts = g["bursts"].as_object().unwrap();

    for gear in GearId::ALL {
        for rv in 0u8..=1u8 {
            let key = format!("{}_rv{rv}", gear.as_str());
            let entry = &bursts[&key];
            let tx = phy
                .encode_harq_burst(
                    sample_msg,
                    gear,
                    "NT7S-7",
                    1234,
                    rv,
                    USB_CARRIER_HZ as f64,
                    -1.5,
                )
                .unwrap();
            assert_eq!(
                to_hex(&pack_header(&tx.header).unwrap()),
                entry["header_hex"].as_str().unwrap(),
                "{key} header"
            );
            assert_eq!(
                tx.header.n_payload_blocks as u64,
                entry["n_payload_blocks"].as_u64().unwrap(),
                "{key} blocks"
            );
            assert_eq!(
                tx.baseband_iq.len() as u64,
                entry["n_bb_samples"].as_u64().unwrap(),
                "{key} n_bb"
            );
            assert_eq!(
                sha256_complex_quantized(&tx.baseband_iq),
                entry["bb_sha256"].as_str().unwrap(),
                "{key} baseband IQ sha256 mismatch"
            );
            if let Some(usb_sha) = entry.get("usb_sha256").and_then(|v| v.as_str()) {
                assert_eq!(
                    tx.usb_audio.len() as u64,
                    entry["n_usb_samples"].as_u64().unwrap(),
                    "{key} n_usb"
                );
                assert_eq!(
                    sha256_real_quantized(&tx.usb_audio),
                    usb_sha,
                    "{key} USB audio sha256 mismatch"
                );
            }
        }
    }

    // Full Micro-Beacons
    let beacons = g["beacons"].as_object().unwrap();
    let b_narrow = phy
        .encode_beacon(
            "NT7S",
            "CN85kc",
            40,
            ohf_proto::beacon_caps::POTA
                | ohf_proto::beacon_caps::WIDE
                | ohf_proto::beacon_caps::SPOTTER,
            173,
            true,
            USB_CARRIER_HZ as f64,
            -1.5,
        )
        .unwrap();
    assert_eq!(
        sha256_complex_quantized(&b_narrow.baseband_iq),
        beacons["narrow_6char"]["bb_sha256"].as_str().unwrap()
    );
    assert_eq!(
        sha256_real_quantized(&b_narrow.usb_audio),
        beacons["narrow_6char"]["usb_sha256"].as_str().unwrap()
    );

    let b_wide = phy
        .encode_beacon(
            "VP2E/W1AB/P",
            "FK88",
            37,
            ohf_proto::beacon_caps::QRP | ohf_proto::beacon_caps::SOTA,
            7,
            false,
            USB_CARRIER_HZ as f64,
            -1.5,
        )
        .unwrap();
    assert_eq!(
        sha256_complex_quantized(&b_wide.baseband_iq),
        beacons["wide_4char"]["bb_sha256"].as_str().unwrap()
    );
    assert_eq!(
        sha256_real_quantized(&b_wide.usb_audio),
        beacons["wide_4char"]["usb_sha256"].as_str().unwrap()
    );

    // Compact Narrow Short-SACKs (OHF500 Phase B: Fast QPSK + Robust pi/2-BPSK)
    let short_sacks = g["short_sacks"].as_object().unwrap();
    for (sname, ss) in [
        (
            "fast_qpsk",
            ohf_phy::ShortSack {
                session_id: 0x5150,
                ack_seq: 73,
                ok: true,
                next_rv: 0,
                sub_count: 5,
                ack_bitmap: 0,
                rec_gear: GearId::N2H,
                snr_db: Some(13.5),
                evm_db: Some(-16.5),
                robust_bpsk: false,
            },
        ),
        (
            "robust_bpsk",
            ohf_phy::ShortSack {
                session_id: 0xBEEF,
                ack_seq: 421,
                ok: false,
                next_rv: 1,
                sub_count: 6,
                ack_bitmap: 0x2D,
                rec_gear: GearId::N0,
                snr_db: Some(2.5),
                evm_db: Some(-4.0),
                robust_bpsk: true,
            },
        ),
    ] {
        let entry = &short_sacks[sname];
        let packed = ohf_phy::pack_short_sack(&ss);
        assert_eq!(
            to_hex(&packed),
            entry["packed_hex"].as_str().unwrap(),
            "{sname} packed hex mismatch"
        );
        let stx = phy.encode_narrow_short_sack(&ss, USB_CARRIER_HZ as f64, -1.5);
        assert_eq!(
            stx.baseband_iq.len() as u64,
            entry["n_bb_samples"].as_u64().unwrap(),
            "{sname} n_bb mismatch"
        );
        assert_eq!(
            sha256_complex_quantized(&stx.baseband_iq),
            entry["bb_sha256"].as_str().unwrap(),
            "{sname} baseband IQ sha256 mismatch"
        );
        assert_eq!(
            stx.usb_audio.len() as u64,
            entry["n_usb_samples"].as_u64().unwrap(),
            "{sname} n_usb mismatch"
        );
        assert_eq!(
            sha256_real_quantized(&stx.usb_audio),
            entry["usb_sha256"].as_str().unwrap(),
            "{sname} USB audio sha256 mismatch"
        );
    }
}

#[test]
fn golden_cw_id_bit_exact() {
    let g = load_golden();
    let cw = &g["cw_id"];
    for (call, exp) in cw["callsign_texts"].as_object().unwrap() {
        assert_eq!(
            cw_callsign_text(call, "DE").unwrap(),
            exp.as_str().unwrap()
        );
    }
    let def = &cw["de_nt7s_default"];
    let wav = generate_cw_audio(def["text"].as_str().unwrap(), CwAudioParams::default()).unwrap();
    assert_eq!(wav.len() as u64, def["n_samples"].as_u64().unwrap());
    assert_eq!(sha256_real_quantized(&wav), def["sha256"].as_str().unwrap());
}

#[test]
fn python_tx_to_rust_rx_hostile_hum_beacon_and_harq() {
    let g = load_golden();
    let rx_fix = &g["rx_fixtures"];

    // 1. G4 hostile (CFO +87.5 Hz, SRO +55 ppm, 2-tap multipath, AWGN +18 dB)
    {
        let meta = &rx_fix["g4_hostile"];
        let iq = read_cf32(meta["file"].as_str().unwrap());
        let mut modem = HarqPhyModem::default();
        let t0 = Instant::now();
        let res = modem.decode_harq_baseband(&iq, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        let dt_ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "[bench] g4_hostile decode: {:.2} ms (cfo={:.2} Hz, sro={:.1} ppm, snr={:.1} dB, evm={:.1} dB)",
            dt_ms, res.total_cfo_hz, res.sro_ppm, res.est_snr_db, res.evm_db
        );
        assert!(res.detected && res.header_ok && res.payload_ok, "g4_hostile decode failed");
        let hdr = res.header.unwrap();
        assert_eq!(hdr.gear_id, GearId::G4);
        assert_eq!(hdr.callsign, meta["expected_callsign"].as_str().unwrap());
        assert_eq!(hdr.seq_num, meta["expected_seq"].as_u64().unwrap() as u16);
        assert_eq!(res.payload, from_hex(meta["expected_payload_hex"].as_str().unwrap()));
        let py_cfo = meta["py_cfo_hz"].as_f64().unwrap();
        let py_sro = meta["py_sro_ppm"].as_f64().unwrap();
        let py_snr = meta["py_est_snr_db"].as_f64().unwrap();
        assert!(
            (res.total_cfo_hz - py_cfo).abs() < 0.25,
            "cfo parity mismatch: rust={} py={}",
            res.total_cfo_hz,
            py_cfo
        );
        assert!(
            (res.sro_ppm - py_sro).abs() < 1.0,
            "sro parity mismatch: rust={} py={}",
            res.sro_ppm,
            py_sro
        );
        assert!(
            (res.est_snr_db - py_snr).abs() < 0.5,
            "snr parity mismatch: rust={} py={}",
            res.est_snr_db,
            py_snr
        );
    }

    // 2. G7 128-APSK with 120 Hz PSU hum cancellation
    {
        let meta = &rx_fix["g7_hum120"];
        let iq = read_cf32(meta["file"].as_str().unwrap());
        let mut modem = HarqPhyModem::default();
        let res = modem.decode_harq_baseband(&iq, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(res.detected && res.header_ok && res.payload_ok, "g7_hum120 decode failed");
        assert_eq!(res.payload, from_hex(meta["expected_payload_hex"].as_str().unwrap()));
        let py_f0 = meta["py_hum_freq_hz"].as_f64().unwrap();
        let py_gain = meta["py_hum_gain_db"].as_f64().unwrap();
        assert!(
            (res.hum_freq_hz - py_f0).abs() < 0.1,
            "hum freq parity mismatch: rust={} py={}",
            res.hum_freq_hz,
            py_f0
        );
        assert!(
            (res.hum_gain_db - py_gain).abs() < 0.5,
            "hum gain parity mismatch: rust={} py={}",
            res.hum_gain_db,
            py_gain
        );
    }

    // 3. Wide Micro-Beacon
    {
        let meta = &rx_fix["beacon_wide"];
        let iq = read_cf32(meta["file"].as_str().unwrap());
        let mut modem = HarqPhyModem::default();
        let res = modem.decode_harq_baseband(&iq, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(res.detected && res.header_ok && res.payload_ok);
        let hdr = res.header.unwrap();
        assert!(hdr.is_beacon);
        assert_eq!(hdr.callsign, meta["expected_callsign"].as_str().unwrap());
        let b = hdr.beacon.unwrap();
        assert_eq!(b.grid, meta["expected_grid"].as_str().unwrap());
        assert_eq!(b.pwr_dbm, meta["expected_pwr_dbm"].as_u64().unwrap() as u8);
        assert_eq!(b.caps, meta["expected_caps"].as_u64().unwrap() as u8);
        assert_eq!(b.beacon_seq, meta["expected_beacon_seq"].as_u64().unwrap() as u8);
    }

    // 4. Type-II IR-HARQ RV0 fail (8.0 dB clear margin) -> RV0 + RV1 joint repair PASS
    {
        let meta = &rx_fix["g4_harq_pair"];
        let iq0 = read_cf32(meta["file_rv0"].as_str().unwrap());
        let iq1 = read_cf32(meta["file_rv1"].as_str().unwrap());
        let mut modem = HarqPhyModem::default();
        let r0 = modem.decode_harq_baseband(&iq0, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(r0.detected && r0.header_ok && !r0.payload_ok, "expected RV0 alone to fail CRC-32");
        assert_eq!(r0.next_rv_needed, 1);

        let r1 = modem.decode_harq_baseband(&iq1, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(
            r1.detected && r1.header_ok && r1.payload_ok && r1.harq_combined,
            "expected RV0+RV1 joint IR-HARQ repair to pass"
        );
        assert_eq!(r1.payload, from_hex(meta["expected_payload_hex"].as_str().unwrap()));
    }

    // 5. Narrow-mode N3 (400 baud 16-APSK R=3/4) decoded via DecodeMode::Auto
    {
        let meta = &rx_fix["n3_narrow"];
        let iq = read_cf32(meta["file"].as_str().unwrap());
        let mut modem = HarqPhyModem::default();
        let res = modem.decode_harq_baseband(&iq, DecodeMode::Auto, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(res.detected && res.header_ok && res.payload_ok, "n3_narrow Auto decode failed");
        let hdr = res.header.unwrap();
        assert_eq!(hdr.gear_id, GearId::N3);
        assert!(hdr.narrow_mode);
        assert_eq!(hdr.callsign, meta["expected_callsign"].as_str().unwrap());
        assert_eq!(hdr.seq_num, meta["expected_seq"].as_u64().unwrap() as u16);
        assert_eq!(res.payload, from_hex(meta["expected_payload_hex"].as_str().unwrap()));
        let py_cfo = meta["py_cfo_hz"].as_f64().unwrap();
        let py_snr = meta["py_est_snr_db"].as_f64().unwrap();
        assert!(
            (res.total_cfo_hz - py_cfo).abs() < 0.25,
            "n3 cfo parity mismatch: rust={} py={}",
            res.total_cfo_hz,
            py_cfo
        );
        assert!(
            (res.est_snr_db - py_snr).abs() < 0.5,
            "n3 snr parity mismatch: rust={} py={}",
            res.est_snr_db,
            py_snr
        );
    }

    // 6. Header Chase soft-combining across 2 low-SNR retries (each fails CRC-24Q alone)
    // Note: with Empirical-Bayes sparse CIR, the legacy Python-exported `chase_header_pair`
    // fixture `iq1` can now decode on its own; verify the fixture decodes cleanly AND also
    // verify true two-shot Chase soft-combining on a lower-SNR wide beacon pair where both
    // individual shots fail CRC-24Q alone.
    {
        let meta = &rx_fix["chase_header_pair"];
        let iq0 = read_cf32(meta["file_0"].as_str().unwrap());
        let iq1 = read_cf32(meta["file_1"].as_str().unwrap());

        let mut comb = HarqPhyModem::default();
        let r0 = comb.decode_harq_baseband(&iq0, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(r0.detected, "expected retry 0 preamble detection");
        let r1 = comb.decode_harq_baseband(&iq1, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(r1.detected && r1.header_ok, "expected Chase-combined header to pass CRC-24Q");
        let hdr = r1.header.unwrap();
        assert!(hdr.is_beacon);
        assert_eq!(hdr.callsign, meta["expected_callsign"].as_str().unwrap());
        let b = hdr.beacon.unwrap();
        assert_eq!(b.grid, meta["expected_grid"].as_str().unwrap());
        assert_eq!(b.pwr_dbm, meta["expected_pwr_dbm"].as_u64().unwrap() as u8);
        assert_eq!(b.caps, meta["expected_caps"].as_u64().unwrap() as u8);
        assert_eq!(b.beacon_seq, meta["expected_beacon_seq"].as_u64().unwrap() as u8);

        // Synthetic low-SNR wide beacon pair proving Chase soft-combining rescues two failed shots.
        let tx = comb
            .encode_beacon("NT7S", "CN85", 20, 0x05, 7, false, USB_CARRIER_HZ as f64, -1.5)
            .unwrap();
        let pad = 2400usize;
        let add_awgn = |snr_db: f64, seed: u64| -> Vec<num_complex::Complex64> {
            let sig_pwr: f64 = tx.baseband_iq.iter().map(|c| c.norm_sqr()).sum::<f64>()
                / (tx.baseband_iq.len() as f64);
            // Wide baseband 19.2 kHz vs 2.4 kHz symbol bandwidth: 8x oversampling
            let noise_var = (sig_pwr * 8.0) / 10.0_f64.powf(snr_db / 10.0);
            let sigma = (noise_var * 0.5).sqrt();
            let mut st = seed;
            let mut next_u = || -> f64 {
                st = st.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let bits = (st >> 11) as f64 / ((1u64 << 53) as f64);
                bits.clamp(1e-12, 1.0 - 1e-12)
            };
            let mut next_cn = || -> num_complex::Complex64 {
                let r = (-2.0 * next_u().ln()).sqrt();
                let th = 2.0 * std::f64::consts::PI * next_u();
                num_complex::Complex64::new(sigma * r * th.cos(), sigma * r * th.sin())
            };
            let mut out: Vec<num_complex::Complex64> = (0..tx.baseband_iq.len() + 2 * pad)
                .map(|_| next_cn())
                .collect();
            for (i, &s) in tx.baseband_iq.iter().enumerate() {
                out[pad + i] += s;
            }
            out
        };
        let mut found_pair = false;
        for snr_db in [-6.5, -7.0, -7.5, -8.0, -8.5, -9.0, -9.5, -10.0] {
            for k in 0..8u64 {
                let s0 = add_awgn(snr_db, 0xCAFE_0001 + k * 17);
                let s1 = add_awgn(snr_db, 0xBEEF_0002 + k * 31);
                let mut m0 = HarqPhyModem::default();
                let a0 = m0.decode_harq_baseband(&s0, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
                if !(a0.detected && !a0.header_ok) {
                    continue;
                }
                let mut m1 = HarqPhyModem::default();
                let a1 = m1.decode_harq_baseband(&s1, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
                if !(a1.detected && !a1.header_ok) {
                    continue;
                }
                let mut mc = HarqPhyModem::default();
                let c0 = mc.decode_harq_baseband(&s0, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
                assert!(c0.detected && !c0.header_ok);
                let c1 = mc.decode_harq_baseband(&s1, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
                if c1.detected && c1.header_ok {
                    let ch = c1.header.unwrap();
                    assert!(ch.is_beacon && ch.callsign == "NT7S");
                    assert_eq!(ch.beacon.unwrap().grid, "CN85");
                    found_pair = true;
                    break;
                }
            }
            if found_pair {
                break;
            }
        }
        assert!(found_pair, "expected Chase soft-combining to rescue a failed low-SNR wide beacon pair");
    }
}

#[test]
fn rust_usb_audio_roundtrip_wide_and_narrow() {
    let mut modem = HarqPhyModem::default();
    let msg = b"OPEN-HF-2800 NATIVE RUST PHY USB-AUDIO ROUNDTRIP 73 DE NT7S";
    for &(gear, carrier, mode) in &[
        (GearId::G0, 1500.0, DecodeMode::Narrow),
        (GearId::G2, 1500.0, DecodeMode::Wide),
        (GearId::G4, 1500.0, DecodeMode::Wide),
        (GearId::N2, 1150.0, DecodeMode::Narrow),
        (GearId::N3, 1700.0, DecodeMode::Narrow),
    ] {
        let tx = modem
            .encode_harq_burst(msg, gear, "NT7S-1", 99, 0, carrier, -1.5)
            .unwrap();
        let mut padded = vec![0.0f64; 4800];
        padded.extend_from_slice(&tx.usb_audio);
        padded.extend_from_slice(&vec![0.0f64; 4800]);
        let rx = modem.decode_harq_usb_audio(
            &padded,
            AUDIO_FS_HZ as f64,
            carrier,
            mode,
            250.0,
            None,
            3,
        );
        assert!(
            rx.detected && rx.header_ok && rx.payload_ok,
            "USB audio roundtrip failed for {}",
            gear.as_str()
        );
        assert_eq!(rx.payload, msg, "payload mismatch for {}", gear.as_str());
    }
}

#[test]
fn preamble_scan_and_release_latency_check() {
    // Benchmark idle 2.0 s baseband scan (typical StreamingBurstDetector buffer) in wide & narrow modes
    let n_wide = 19_200 * 2;
    let n_narrow = 19_200 * 3;
    let mut state: u64 = 0x1234_5678_9ABC_DEF0;
    let mut next_f64 = || -> f64 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let u = ((state >> 11) as f64) / ((1u64 << 53) as f64);
        (u - 0.5) * 0.02
    };
    let noise_w: Vec<Complex64> = (0..n_wide)
        .map(|_| Complex64::new(next_f64(), next_f64()))
        .collect();
    let noise_n: Vec<Complex64> = (0..n_narrow)
        .map(|_| Complex64::new(next_f64(), next_f64()))
        .collect();

    // Warm caches
    let _ = ohf_phy::acquire_preamble(&noise_w, 19_200.0, false, 250.0, 19.5);
    let _ = ohf_phy::acquire_preamble(&noise_n, 19_200.0, true, 250.0, 19.5);

    let t0 = Instant::now();
    let sw = ohf_phy::acquire_preamble(&noise_w, 19_200.0, false, 250.0, 19.5);
    let wide_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert!(!sw.detected, "false alarm on wide noise: z={}", sw.metric_z);

    let t1 = Instant::now();
    let sn = ohf_phy::acquire_preamble(&noise_n, 19_200.0, true, 250.0, 19.5);
    let narrow_ms = t1.elapsed().as_secs_f64() * 1000.0;
    assert!(!sn.detected, "false alarm on narrow noise: z={}", sn.metric_z);

    eprintln!(
        "[bench] idle scan: wide(2s)={:.2} ms (z={:.1}), narrow(3s)={:.2} ms (z={:.1})",
        wide_ms, sw.metric_z, narrow_ms, sn.metric_z
    );
}


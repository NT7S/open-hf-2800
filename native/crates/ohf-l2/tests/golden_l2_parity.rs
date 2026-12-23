//! Golden byte-exact L2 Wire v2 (`0x32`) parity tests against `native/test_vectors/golden_l1_l2_v2.json`.

use std::fs;
use std::path::PathBuf;

use ohf_l2::{
    compress_payload, decompress_payload, format_adif_record, format_aprs_tnc2, format_qso_human,
    freq_hz_to_band, gear_1cw_user_bytes, pack_callsign_8b, pack_file_bytes_payload,
    pack_l2_frame, pack_qso_cbor, peek_file_header, unpack_callsign_8b, unpack_file_stream_payload,
    unpack_l2_frame, unpack_partial_data_burst, unpack_qso_cbor, AdifRecordInput, AutoFileReceiver,
    CallsignAddress, FrameType, QsoMessage, TxQualityMonitor, COMP_NONE, COMP_ZLIB, COMP_ZSTD,
};
use ohf_proto::GearId;
use serde_json::Value;

fn golden_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../test_vectors/golden_l1_l2_v2.json")
}

fn hex_decode(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0);
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[test]
fn golden_callsign_8b_byte_exact_parity() {
    let raw = fs::read_to_string(golden_path()).expect("read golden_l1_l2_v2.json");
    let doc: Value = serde_json::from_str(&raw).expect("parse golden json");
    let cases = doc["callsigns"].as_array().expect("callsigns array");
    assert_eq!(cases.len(), 12);

    for c in cases {
        let text = c["text"].as_str().unwrap();
        let expected_hex = c["hex"].as_str().unwrap();
        let expected_norm = c["normalized"].as_str().unwrap();
        let expected_ssid = c["ssid"].as_u64().unwrap() as u8;
        let expected_bcast = c["broadcast"].as_bool().unwrap();

        let addr = CallsignAddress::parse(text).unwrap_or_else(|e| panic!("parse {text}: {e}"));
        assert_eq!(addr.format_call(), expected_norm);
        assert_eq!(addr.ssid, expected_ssid);
        assert_eq!(addr.broadcast, expected_bcast);

        let packed = pack_callsign_8b(&addr);
        assert_eq!(hex_encode(&packed), expected_hex, "pack mismatch for {text}");

        let unpacked = unpack_callsign_8b(&packed).expect("unpack 8b");
        assert_eq!(unpacked, addr, "roundtrip mismatch for {text}");
    }
}

#[test]
fn golden_l2_wire_v2_frames_byte_exact_parity() {
    let raw = fs::read_to_string(golden_path()).expect("read golden_l1_l2_v2.json");
    let doc: Value = serde_json::from_str(&raw).expect("parse golden json");
    let frames = doc["l2_frames"].as_object().expect("l2_frames object");
    assert_eq!(frames.len(), 9);

    for (name, entry) in frames {
        let wire_hex = entry["wire_hex"].as_str().unwrap();
        let wire_len = entry["wire_len"].as_u64().unwrap() as usize;
        let expected_ftype = entry["ftype"].as_u64().unwrap() as u8;

        let wire = hex_decode(wire_hex);
        assert_eq!(wire.len(), wire_len, "wire_len mismatch for {name}");

        let decoded = unpack_l2_frame(&wire)
            .unwrap_or_else(|e| panic!("unpack_l2_frame failed for {name}: {e}"));
        assert_eq!(decoded.ftype as u8, expected_ftype, "ftype mismatch for {name}");

        let repacked = pack_l2_frame(&decoded)
            .unwrap_or_else(|e| panic!("pack_l2_frame failed for {name}: {e}"));
        assert_eq!(
            hex_encode(&repacked),
            wire_hex,
            "byte-exact repack mismatch for {name}"
        );
    }
}

#[test]
fn partial_data_burst_salvages_intact_subframe() {
    let raw = fs::read_to_string(golden_path()).expect("read golden_l1_l2_v2.json");
    let doc: Value = serde_json::from_str(&raw).expect("parse golden json");
    let mut wire = hex_decode(doc["l2_frames"]["data_burst_2sub"]["wire_hex"].as_str().unwrap());

    // Corrupt a byte inside the second subframe payload (near the end, before trailing CRC-32)
    let len = wire.len();
    wire[len - 6] ^= 0xFF;

    // Strict unpack must reject the damaged burst
    assert!(unpack_l2_frame(&wire).is_err());

    // Partial salvage must recover subframe 0 cleanly with bitmap 0x0001
    let partial = unpack_partial_data_burst(&wire).expect("partial header should decode");
    assert_eq!(partial.header_frame.ftype, FrameType::DataBurst);
    assert_eq!(partial.sub_count, 2);
    assert_eq!(partial.ack_bitmap, 0x0001);
    assert_eq!(partial.valid_subframes.len(), 1);
    assert_eq!(partial.valid_subframes[0].0, 0);
    assert_eq!(partial.valid_subframes[0].1.payload, b"HEAD".repeat(16));
}

#[test]
fn compression_file_transfer_qso_and_tx_quality() {
    // 1. Compression (zstd + zlib + incompressible fallback)
    let repetitive = b"CQ CQ DE NT7S OPEN-HF-2800 FIELD TEST ".repeat(20);
    let (comp_zstd, alg_zstd) = compress_payload(&repetitive, true, 4);
    assert_eq!(alg_zstd, COMP_ZSTD);
    assert!(comp_zstd.len() < repetitive.len());
    assert_eq!(decompress_payload(&comp_zstd, alg_zstd).unwrap(), repetitive);

    let (comp_zlib, alg_zlib) = compress_payload(&repetitive, false, 4);
    assert_eq!(alg_zlib, COMP_ZLIB);
    assert_eq!(decompress_payload(&comp_zlib, alg_zlib).unwrap(), repetitive);

    let tiny = b"hi";
    let (comp_none, alg_none) = compress_payload(tiny, true, 4);
    assert_eq!(alg_none, COMP_NONE);
    assert_eq!(comp_none, tiny);

    // 2. File transfer framing + AutoFileReceiver
    let data = b"Open-HF-2800 v0.5.0 native Rust file payload!\n".repeat(40);
    let (framed, expected_sha) = pack_file_bytes_payload("field_report.txt", &data);
    let hdr = peek_file_header(&framed).expect("peek header");
    assert_eq!(hdr.name, "field_report.txt");
    assert_eq!(hdr.size, data.len());
    assert_eq!(hdr.sha256, expected_sha);
    assert_eq!(hdr.header_total_bytes + data.len(), framed.len());

    let (name, size, sha, body, sha_ok) = unpack_file_stream_payload(&framed).expect("unpack file");
    assert_eq!(name, "field_report.txt");
    assert_eq!(size, data.len());
    assert_eq!(sha, expected_sha);
    assert!(sha_ok);
    assert_eq!(body, data);

    let tmp_dir = std::env::temp_dir().join(format!("ohf_l2_test_rx_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    let mut rx_auto = AutoFileReceiver::new(&tmp_dir).unwrap();
    let mid = framed.len() / 2;
    let (ev1, done1) = rx_auto.feed_chunk(0, &framed[..mid], false, Some(15.2), Some("KH6/W1ABC"));
    assert!(done1.is_none());
    assert!(ev1.iter().any(|e| e.phase == "start" && e.name == "field_report.txt"));

    let (_ev2, done2) = rx_auto.feed_chunk(mid, &framed[mid..], true, Some(15.2), Some("KH6/W1ABC"));
    let done = done2.expect("FileRxEvent complete");
    assert_eq!(done.sha_ok, Some(true));
    assert_eq!(fs::read(done.path.as_deref().unwrap()).unwrap(), data);
    let _ = fs::remove_dir_all(&tmp_dir);

    // 3. QSO CBOR, ADIF & APRS formatting
    let msg = QsoMessage {
        stage: "CQ".to_owned(),
        exchange: "CN85".to_owned(),
        tu_call: String::new(),
        reference: "US-3173".to_owned(),
        snr_db: Some(4),
        rec_gear: "G4".to_owned(),
        note: "POTA".to_owned(),
    };
    let cbor = pack_qso_cbor(&msg).expect("pack qso");
    assert!(cbor.len() <= gear_1cw_user_bytes(GearId::G4) + 16);
    let msg2 = unpack_qso_cbor(&cbor).expect("unpack qso");
    assert_eq!(msg2, msg);
    let human = format_qso_human(&msg2, "CQ");
    assert!(human.contains("US-3173") && human.contains("+4dB"));
    assert_eq!(freq_hz_to_band(Some(14_105_000.0)), "20m");
    let adif = format_adif_record(&AdifRecordInput {
        call: "KH6/W1ABC",
        rst_sent: "+04",
        rst_rcvd: "+06",
        freq_hz: Some(14_105_000.0),
        submode: "OHF2800",
        my_call: "NT7S",
        my_grid: "CN85",
        comment: "73",
        ..Default::default()
    });
    assert!(adif.contains("<CALL:9>KH6/W1ABC"));
    assert!(adif.contains("<EOR>"));
    let aprs = format_aprs_tnc2("NT7S-7", b"!4506.90N/12312.30W>OHF", "APOHF1", "W7AW-10");
    assert_eq!(aprs, "NT7S-7>APOHF1,qAR,W7AW-10:!4506.90N/12312.30W>OHF");

    // 4. TxQualityMonitor
    let tq = TxQualityMonitor::new();
    assert_eq!(tq.status().state, "no_reports");
    assert!(!tq.record(Some(-28.0), GearId::G0, Some("K7POTA"), Some(30.0))); // narrow ignored
    assert_eq!(tq.status().reports, 0);
    assert!(!tq.record(Some(-22.0), GearId::G4, Some("K7POTA"), Some(24.0)));
    assert_eq!(tq.status().state, "not_confirmed");
    assert!(tq.record(Some(-27.5), GearId::G4, Some("K7POTA"), Some(30.0)));
    assert_eq!(tq.status().state, "confirmed");
    assert!(!tq.record(Some(-29.0), GearId::G4, Some("K7POTA"), Some(32.0))); // already confirmed
}

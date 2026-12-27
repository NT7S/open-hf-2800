//! Spec conformance vector generator + CI drift guard for:
//! - `spec/vectors/l2_v2_vectors.json` (OHF-003 / OHF-004 L2 Wire v2 `0x32`)
//!
//! Run with `OHF_REGENERATE_SPEC=1` to write/update `<repo>/spec/vectors/l2_v2_vectors.json`.
//! In normal `cargo test` and CI runs, verifies the committed JSON matches the live
//! compiled Rust implementation bit for bit.

use std::fs;
use std::path::{Path, PathBuf};

use ciborium::Value as CborValue;
use ohf_l2::bulletin::TxBulletin;
use ohf_l2::clock::MonoTime;
use ohf_l2::callsign::{pack_callsign_8b, CallsignAddress};
use ohf_l2::cbor::{
    cbor_dumps, cbor_kv, compress_payload, decompress_payload, COMP_NONE, COMP_ZLIB, COMP_ZSTD,
    MAX_DECOMPRESSED_PAYLOAD_BYTES,
};
use ohf_l2::file_transfer::pack_file_bytes_payload;
use ohf_l2::frames::{
    pack_l2_frame, unpack_l2_frame, FrameFlags, FrameType, L2Frame, SubFrame, DGRAM_HDR_BYTES,
    L2_HDR_BYTES, L2_MAGIC_VER, SACK_BIN_BYTES,
};
use ohf_l2::mac::{pack_relay_envelope, RelayEnvelope};
use ohf_l2::qso::QsoMessage;
use ohf_l2::qsy::{pack_qsy_ack_meta, pack_qsy_req_meta, QsyAckPayload, QsyAckStage, QsyReqPayload};
use ohf_proto::StreamId;
use serde_json::{json, Value};

fn repo_root() -> PathBuf {
    // CARGO_MANIFEST_DIR = <repo>/native/crates/ohf-l2
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .expect("repo root")
        .to_path_buf()
}

/// Frozen RFC 8878 zstd (level 3, no dictionary) and RFC 1950 zlib (level 6) streams of the
/// compression vector input, produced once by the reference encoder. Decode-only.
const FROZEN_ZSTD_HEX: &str =
    "28b52ffd2043450100e84351204445204e543753434e38356b63204f50454e2d48462d32383030030061da8082b7831b02";
const FROZEN_ZLIB_HEX: &str = "789c75c7310a00200840d1ab78014182c8dd8c262bea068ddd7f0f6a163e1f9e0c905756b095e69f18c7b3a17535ac050313f9b832f41036";

fn hex_decode(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn build_l2_v2_vectors() -> Value {
    let src = CallsignAddress::parse("NT7S-7").unwrap();
    let dst = CallsignAddress::parse("W1AW").unwrap();
    let cq = CallsignAddress::parse("CQ").unwrap();
    let group = CallsignAddress::parse("#POTA").unwrap();

    // 1. 8-byte L2 CallsignAddress vectors
    let addr_cases = ["NT7S", "NT7S-7", "VP2E/W1AB/P-15", "CQ", "APRS", "#POTA"];
    let addr_vecs: Vec<Value> = addr_cases
        .iter()
        .map(|&txt| {
            let a = CallsignAddress::parse(txt).unwrap();
            let raw = pack_callsign_8b(&a);
            json!({
                "input": txt,
                "formatted": a.format_call(),
                "callsign": a.callsign,
                "ssid": a.ssid,
                "broadcast": a.broadcast,
                "packed_8b_hex": hex_encode(&raw),
            })
        })
        .collect();

    // 2. Frame vectors across all L2 Wire v2 frame types
    let mut frame_vecs: Vec<Value> = Vec::new();
    let mut push_frame = |name: &str, f: L2Frame| {
        let raw = pack_l2_frame(&f).unwrap();
        let decoded = unpack_l2_frame(&raw).unwrap();
        assert_eq!(decoded.ftype, f.ftype, "roundtrip mismatch on {name}");
        frame_vecs.push(json!({
            "name": name,
            "ftype": f.ftype as u8,
            "ftype_hex": format!("0x{:02x}", f.ftype as u8),
            "flags_hex": format!("0x{:02x}", raw[2]),
            "stream_id": f.stream_id,
            "seq": f.seq,
            "session_id": f.session_id,
            "src": f.src.format_call(),
            "dst": f.dst.format_call(),
            "wire_len": raw.len(),
            "wire_hex": hex_encode(&raw),
        }));
    };

    // CONNECT
    {
        let mut f = L2Frame::new(FrameType::Connect, src.clone(), dst.clone());
        f.seq = 1;
        f.session_id = 0x4A21;
        f.flags = FrameFlags {
            eot_id: true,
            fin: true,    // FLAG_WIDE_N1_BRIDGE
            urgent: true, // FLAG_STREAM_ABORT_CAP
            ..Default::default()
        }
        .to_u8();
        f.meta = vec![
            cbor_kv("gear", CborValue::Text("G2".into())),
            cbor_kv("proto", CborValue::Text("ohf2800-l2-v3.2".into())),
            cbor_kv(
                "comp",
                CborValue::Array(vec![
                    CborValue::Text("zstd".into()),
                    CborValue::Text("zlib".into()),
                ]),
            ),
            cbor_kv(
                "caps",
                CborValue::Array(vec![
                    CborValue::Text("chat".into()),
                    CborValue::Text("file".into()),
                ]),
            ),
        ];
        push_frame("connect_wide", f);
    }

    // CONN_ACK
    {
        let mut f = L2Frame::new(FrameType::ConnAck, dst.clone(), src.clone());
        f.seq = 1;
        f.session_id = 0x4A21;
        f.flags = FrameFlags {
            eot_id: true,
            fin: true,
            urgent: true,
            ..Default::default()
        }
        .to_u8();
        f.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(1.into())),
            cbor_kv("snr", CborValue::Integer(8.into())),
            cbor_kv("evm", CborValue::Integer((-19).into())),
            cbor_kv("rec_gear", CborValue::Text("G4".into())),
            cbor_kv(
                "comp",
                CborValue::Array(vec![CborValue::Text("zstd".into())]),
            ),
            cbor_kv(
                "caps",
                CborValue::Array(vec![CborValue::Text("chat".into())]),
            ),
        ];
        push_frame("conn_ack_wide", f);
    }

    // CONN_BUSY
    {
        let mut f = L2Frame::new(FrameType::ConnBusy, dst.clone(), src.clone());
        f.seq = 2;
        f.session_id = 0x4A21;
        f.flags = FrameFlags {
            eot_id: true,
            ..Default::default()
        }
        .to_u8();
        f.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(1.into())),
            cbor_kv("reason", CborValue::Text("busy".into())),
            cbor_kv("peer", CborValue::Text("K7XYZ".into())),
        ];
        push_frame("conn_busy", f);
    }

    // DATA (urgent chat)
    {
        let mut f = L2Frame::new(FrameType::Data, src.clone(), dst.clone());
        f.seq = 2;
        f.session_id = 0x4A21;
        f.stream_id = StreamId::Chat as u8;
        f.stream_offset = 0;
        f.flags = FrameFlags {
            comp_alg: COMP_NONE,
            urgent: true,
            ..Default::default()
        }
        .to_u8();
        f.payload = b"73 DE NT7S".to_vec();
        push_frame("data_chat_urgent", f);
    }

    // DATA_BURST (2 subframes)
    {
        let mut f = L2Frame::new(FrameType::DataBurst, src.clone(), dst.clone());
        f.seq = 3;
        f.session_id = 0x4A21;
        f.stream_id = StreamId::File as u8;
        f.subframes = vec![
            SubFrame {
                stream_id: StreamId::File as u8,
                flags: FrameFlags {
                    comp_alg: COMP_NONE,
                    tx_epoch: 0,
                    ..Default::default()
                }
                .to_u8(),
                stream_offset: 0,
                payload: b"CHUNK_ZERO_PAYLOAD".to_vec(),
            },
            SubFrame {
                stream_id: StreamId::File as u8,
                flags: FrameFlags {
                    comp_alg: COMP_NONE,
                    fin: true,
                    tx_epoch: 0,
                    ..Default::default()
                }
                .to_u8(),
                stream_offset: 18,
                payload: b"CHUNK_ONE_FIN".to_vec(),
            },
        ];
        push_frame("data_burst_2_subframes", f);
    }

    // SACK (32-byte compact binary, wide + narrow)
    {
        let mut f = L2Frame::new(FrameType::Sack, dst.clone(), src.clone());
        f.seq = 4;
        f.session_id = 0x4A21;
        f.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(3.into())),
            cbor_kv("ok", CborValue::Bool(true)),
            cbor_kv("sub_count", CborValue::Integer(2.into())),
            cbor_kv("ack_bitmap", CborValue::Integer(0b11.into())),
            cbor_kv("next_rv", CborValue::Integer(0.into())),
            cbor_kv("rec_gear", CborValue::Text("G5".into())),
            cbor_kv("snr", CborValue::Float(11.5)),
            cbor_kv("evm", CborValue::Float(-22.5)),
        ];
        push_frame("sack_compact_wide", f);
    }
    {
        let mut f = L2Frame::new(FrameType::Sack, dst.clone(), src.clone());
        f.seq = 4;
        f.session_id = 0x4A21;
        f.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(3.into())),
            cbor_kv("ok", CborValue::Bool(true)),
            cbor_kv("sub_count", CborValue::Integer(3.into())),
            cbor_kv("ack_bitmap", CborValue::Integer(0b111.into())),
            cbor_kv("next_rv", CborValue::Integer(0.into())),
            cbor_kv("rec_gear", CborValue::Text("G1H".into())),
            cbor_kv("snr", CborValue::Float(3.0)),
            cbor_kv("evm", CborValue::Float(-11.5)),
        ];
        push_frame("sack_compact_wide_g1h", f);
    }
    {
        let mut f = L2Frame::new(FrameType::Sack, dst.clone(), src.clone());
        f.seq = 5;
        f.session_id = 0x4A21;
        f.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(3.into())),
            cbor_kv("ok", CborValue::Bool(false)),
            cbor_kv("sub_count", CborValue::Integer(2.into())),
            cbor_kv("ack_bitmap", CborValue::Integer(0b01.into())),
            cbor_kv("next_rv", CborValue::Integer(1.into())),
            cbor_kv("rec_gear", CborValue::Text("N2".into())),
            cbor_kv("snr", CborValue::Float(-1.5)),
            cbor_kv("evm", CborValue::Float(-12.0)),
        ];
        push_frame("sack_compact_narrow_partial", f);
    }

    // STREAM_RESUME (resume + file abort)
    {
        let mut f = L2Frame::new(FrameType::StreamResume, dst.clone(), src.clone());
        f.seq = 6;
        f.session_id = 0x4A21;
        f.stream_id = StreamId::File as u8;
        f.meta = vec![cbor_kv("rx_offset", CborValue::Integer(4096.into()))];
        push_frame("stream_resume_offset", f);
    }
    {
        let mut f = L2Frame::new(FrameType::StreamResume, dst.clone(), src.clone());
        f.seq = 7;
        f.session_id = 0x4A21;
        f.stream_id = StreamId::File as u8;
        f.meta = vec![
            cbor_kv("rx_offset", CborValue::Integer(0.into())),
            cbor_kv("abort", CborValue::Bool(true)),
            cbor_kv("side", CborValue::Text("rx".into())),
            cbor_kv("epoch", CborValue::Integer(1.into())),
        ];
        push_frame("stream_resume_abort", f);
    }

    // DGRAM (22-byte header: RAW_CQ, QSO, APRS, BULLETIN, RELAY)
    {
        let mut f = L2Frame::new(FrameType::Dgram, src.clone(), cq.clone());
        f.seq = 10;
        f.stream_id = StreamId::RawCq as u8;
        f.flags = FrameFlags {
            ack_req: false,
            ..Default::default()
        }
        .to_u8();
        f.payload = b"CQ DE NT7S CN85kc".to_vec();
        push_frame("dgram_raw_cq", f);
    }
    {
        let qso = QsoMessage {
            stage: "EXCH".to_owned(),
            exchange: "599 OR".to_owned(),
            tu_call: String::new(),
            reference: "US-3186".to_owned(),
            snr_db: Some(4),
            rec_gear: "N1".to_owned(),
            note: String::new(),
        };
        let mut f = L2Frame::new(FrameType::Dgram, src.clone(), dst.clone());
        f.seq = 11;
        f.stream_id = StreamId::Qso as u8;
        f.flags = FrameFlags {
            ack_req: true,
            ..Default::default()
        }
        .to_u8();
        f.payload = cbor_dumps(&CborValue::Map(qso.to_cbor_map())).unwrap();
        push_frame("dgram_qso_exch_ack_req", f);
    }
    {
        let mut f = L2Frame::new(
            FrameType::Dgram,
            src.clone(),
            CallsignAddress::parse("APRS").unwrap(),
        );
        f.seq = 12;
        f.stream_id = StreamId::Aprs as u8;
        f.payload = b"!4506.92N/12312.30W-POTA US-3186".to_vec();
        push_frame("dgram_aprs_tnc2", f);
    }
    {
        // Built through the real TX path so `bid` = max(1, crc16(orig || title || sha8)) and
        // `sha8` is the true SHA-256 prefix of the payload (OHF-003 Section 6, BULLETIN).
        let body: Vec<u8> = b"WX ALERT: HIGH WIND WARNING CN85 UNTIL 2200Z. "
            .iter()
            .copied()
            .cycle()
            .take(512)
            .collect();
        let tx = TxBulletin::prepare(
            "NT7S",
            "QST",
            "WX ALERT",
            &body,
            256,
            false,
            MonoTime::from_duration(std::time::Duration::ZERO),
        )
        .unwrap();
        let mut f = L2Frame::new(FrameType::Dgram, src.clone(), group.clone());
        f.seq = 13;
        f.stream_id = StreamId::Bulletin as u8;
        f.payload = tx.pack_header().unwrap();
        push_frame("dgram_bulletin_hdr", f);
    }
    {
        let env = RelayEnvelope {
            orig: "K7ABC".to_owned(),
            seq: 99,
            hop: 1,
            stream_id: StreamId::Chat as u8,
            payload: b"HELLO FROM SKIP ZONE".to_vec(),
        };
        let mut f = L2Frame::new(FrameType::Dgram, src.clone(), group.clone());
        f.seq = 14;
        f.stream_id = StreamId::Relay as u8;
        f.payload = pack_relay_envelope(&env).unwrap();
        push_frame("dgram_relay_1hop", f);
    }

    // ID_FRAME & DISCONNECT
    {
        let mut f = L2Frame::new(FrameType::IdFrame, src.clone(), dst.clone());
        f.seq = 15;
        f.session_id = 0x4A21;
        f.flags = FrameFlags {
            eot_id: true,
            ..Default::default()
        }
        .to_u8();
        f.meta = vec![cbor_kv("id", CborValue::Text("DE NT7S-7 73".into()))];
        push_frame("id_frame", f);
    }
    {
        let mut f = L2Frame::new(FrameType::Disconnect, src.clone(), dst.clone());
        f.seq = 16;
        f.session_id = 0x4A21;
        f.flags = FrameFlags {
            eot_id: true,
            ..Default::default()
        }
        .to_u8();
        f.meta = vec![cbor_kv("id", CborValue::Text("DE NT7S-7 SK".into()))];
        push_frame("disconnect", f);
    }

    // QSY_REQ & QSY_ACK
    {
        let mut f = L2Frame::new(FrameType::QsyReq, src.clone(), dst.clone());
        f.seq = 17;
        f.session_id = 0x4A21;
        f.meta = pack_qsy_req_meta(&QsyReqPayload {
            qid: 1,
            freq_hz: 14_150_000,
            fallback_sec: 30,
            narrow: false,
            reason: "clear channel".to_owned(),
        });
        push_frame("qsy_req", f);
    }
    {
        let mut f = L2Frame::new(FrameType::QsyAck, dst.clone(), src.clone());
        f.seq = 18;
        f.session_id = 0x4A21;
        f.meta = pack_qsy_ack_meta(&QsyAckPayload {
            qid: 1,
            ok: true,
            stage: QsyAckStage::Accept,
            freq_hz: 14_150_000,
            reason: String::new(),
        });
        push_frame("qsy_ack_accept", f);
    }

    // 3. Profile 1 FILE stream framing + raw RFC 8878 zstd / RFC 1950 zlib compression vectors
    let file_body = b"OPEN-HF-2800 FILE STREAM SPEC VECTOR\n";
    let (file_stream, file_sha256) = pack_file_bytes_payload("hello.txt", file_body);

    let comp_input = b"CQ CQ CQ DE NT7S NT7S CN85kc OPEN-HF-2800 OPEN-HF-2800 OPEN-HF-2800";
    // Decode-only vectors: the compressed bytes are frozen here, not regenerated, because
    // compressor output changes with the zstd / flate2 version while the format does not
    // (PR #101 review). The live encoder must still compress, and both frozen streams must
    // decompress to the input.
    let zstd_bytes = hex_decode(FROZEN_ZSTD_HEX);
    let zlib_bytes = hex_decode(FROZEN_ZLIB_HEX);
    assert_eq!(decompress_payload(&zstd_bytes, COMP_ZSTD).unwrap(), comp_input);
    assert_eq!(decompress_payload(&zlib_bytes, COMP_ZLIB).unwrap(), comp_input);
    let (live_zstd, live_zstd_alg) = compress_payload(comp_input, true, 4);
    assert_eq!(live_zstd_alg, COMP_ZSTD);
    assert_eq!(decompress_payload(&live_zstd, COMP_ZSTD).unwrap(), comp_input);
    let (live_zlib, live_zlib_alg) = compress_payload(comp_input, false, 4);
    assert_eq!(live_zlib_alg, COMP_ZLIB);
    assert_eq!(decompress_payload(&live_zlib, COMP_ZLIB).unwrap(), comp_input);

    json!({
        "spec": "OHF-003",
        "l2_magic_ver_hex": format!("0x{L2_MAGIC_VER:02x}"),
        "l2_hdr_bytes": L2_HDR_BYTES,
        "dgram_hdr_bytes": DGRAM_HDR_BYTES,
        "sack_bin_bytes": SACK_BIN_BYTES,
        "comp_tags": {
            "none": COMP_NONE,
            "zstd": COMP_ZSTD,
            "zlib": COMP_ZLIB,
        },
        "max_decompressed_subframe_bytes": MAX_DECOMPRESSED_PAYLOAD_BYTES,
        "callsign_8b": addr_vecs,
        "frames": frame_vecs,
        "file_stream_vector": {
            "name": "hello.txt",
            "raw_hex": hex_encode(file_body),
            "sha256": file_sha256,
            "framed_hex": hex_encode(&file_stream),
        },
        "compression_vectors": {
            "input_utf8": std::str::from_utf8(comp_input).unwrap(),
            "input_hex": hex_encode(comp_input),
            "decode_only": true,
            "zstd_alg_tag": COMP_ZSTD,
            "zstd_custom_dict": false,
            "zstd_level": 3,
            "zstd_hex": hex_encode(&zstd_bytes),
            "zlib_alg_tag": COMP_ZLIB,
            "zlib_level": 6,
            "zlib_hex": hex_encode(&zlib_bytes),
        },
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
        "published spec artifact {} drifted from live ohf-l2 implementation; regenerate with OHF_REGENERATE_SPEC=1",
        path.display()
    );
}

#[test]
fn published_l2_spec_vectors_match_implementation() {
    check_or_write_json("spec/vectors/l2_v2_vectors.json", &build_l2_v2_vectors());
}

#[test]
fn dgram_dedup_ttl_default_matches_ohf_003_spec() {
    let cfg = ohf_l2::EngineConfig::new("NT7S");
    assert_eq!(
        cfg.dgram_dedup_ttl_sec, 300.0,
        "EngineConfig default dgram_dedup_ttl_sec must match OHF-003 Section 4.4 (300 s)"
    );
    let spec_path = repo_root().join("spec/OHF-003-l2-link-protocol.md");
    let spec_md = fs::read_to_string(&spec_path).expect("read OHF-003-l2-link-protocol.md");
    assert!(
        spec_md.contains("(`300 s`, bounded to at most `256` entries"),
        "OHF-003 must document the 300 s / 256-entry DGRAM dedup window"
    );
    assert!(
        spec_md.contains("more than `256` distinct live `(src, seq)` tuples"),
        "OHF-003 must document oldest-first eviction under >256 live dedup entries"
    );
}

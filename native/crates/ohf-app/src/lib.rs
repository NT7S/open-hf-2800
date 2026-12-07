//! `ohf-app` — UI-agnostic client controller, daemon supervisor, ADIF logger & waterfall store.

pub mod adif;
pub mod client;
pub mod config;
pub mod state;
pub mod supervisor;
pub mod waterfall;

pub use adif::{freq_to_band, QsoLogEntry};
pub use config::{ClientConfig, ColormapKind, DaemonMode, PttKind};
pub use state::{
    pack_file_stream_payload, AppController, AppState, ChatMessage, ConnectionState,
    FileTransferItem, HeardEntry, QsoFeedItem, TransferDir,
};
pub use waterfall::{WaterfallStore, WATERFALL_BINS, WATERFALL_HISTORY_ROWS};

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_proto::{dbfs_to_u8, FftRow, AUDIO_FS_HZ};

    #[test]
    fn waterfall_ring_updates_spectrum_and_peak_hold() {
        let mut wf = WaterfallStore::new(308, 64);
        let mut bins = vec![dbfs_to_u8(-90.0); 308];
        bins[128] = dbfs_to_u8(-20.0);
        wf.push_fft_row(
            &FftRow {
                ts_us: 1_000_000,
                fs_hz: AUDIO_FS_HZ,
                fft_size: 4096,
                bin_start: 0,
                state_flags: 0,
                rx_rms_dbfs: -45.0,
                rx_peak_dbfs: -20.0,
                tx_rms_dbfs: -120.0,
                bins,
            },
            0.5,
        );
        assert_eq!(wf.total_rows, 1);
        assert_eq!(wf.write_row, 1);
        assert!(wf.peak_hold_db[128] > -21.0);
    }

    #[test]
    fn adif_record_formats_cleanly() {
        let rec = QsoLogEntry {
            call: "nt7s".into(),
            utc: chrono::DateTime::parse_from_rfc3339("2026-12-06T21:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
            freq_hz: Some(14_115_000.0),
            submode: "OHF2800".into(),
            rst_sent: "+18".into(),
            rst_rcvd: "+15".into(),
            gridsquare: "CN85kc".into(),
            comment: "POTA K-1234".into(),
        };
        let adif = rec.format_adif_record();
        assert!(adif.contains("<CALL:4>NT7S"));
        assert!(adif.contains("<BAND:3>20m"));
        assert!(adif.contains("<SUBMODE:7>OHF2800"));
        assert!(adif.ends_with("<EOR>\n"));
    }

    #[test]
    fn file_payload_packer_matches_stream2_wire_header() {
        let tmp = std::env::temp_dir().join("ohf_app_test_file.txt");
        std::fs::write(&tmp, b"Hello HF 73!").unwrap();
        let (packed, name, sha, size) = pack_file_stream_payload(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(name, "ohf_app_test_file.txt");
        assert_eq!(size, 12);
        assert_eq!(sha.len(), 64);
        let meta_len = u32::from_be_bytes(packed[0..4].try_into().unwrap()) as usize;
        assert_eq!(packed.len(), 4 + meta_len + 12);
        assert_eq!(&packed[4 + meta_len..], b"Hello HF 73!");
    }
}

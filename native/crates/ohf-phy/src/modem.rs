//! High-level IR-HARQ UW-SC-FDE physical-layer modem (`HarqPhyModem`).
//!
//! Direct port of `modem/open_hf_l2/phy_bridge.py` and `bench/open_hf_bench/modem.py`.

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use num_complex::Complex64;
use ohf_proto::{GearId, BASEBAND_FS_HZ, USB_CARRIER_HZ};
use thiserror::Error;

use crate::blanker::{
    apply_pre_acq_qrn_blanker, apply_qrn_blanker, apply_qrn_blanker_with_erasure,
    project_sample_erasures_to_excess_isr, BlankerConfig,
};
use crate::constellations::{get_constellation, map_bits};
use crate::equalizer::{
    doppler_hz_from_coherence, equalize_and_decode_blocks_with_cir_and_rel,
    equalize_blocks_to_llrs, equalize_blocks_to_llrs_with_cir_and_rel, estimate_preamble_wide_cir,
    estimate_uw_cirs, measure_uw_channel_metrics, summarize_h_profile_db, H_PROFILE_BINS,
};
use crate::filters::{
    baseband_to_usb_audio, fast_matched_filter_bb, resample_fractional_sro, rrc_upsample_filter,
    usb_audio_to_baseband,
};
use crate::framing::{
    bits_to_bytes, bytes_to_bits, pack_header, pack_payload_with_crc32, pack_short_sack,
    unpack_header, unpack_payload_with_crc32, unpack_short_sack, BeaconInfo, BurstHeader,
    FramingError, ShortSack, SHORT_SACK_FAST_BLOCKS, SHORT_SACK_ROBUST_BLOCKS,
};
use crate::harq::{get_ir_harq_codec, HarqRvObservation, HarqSoftEntry};
use crate::hum::{
    apply_narrowband_notches, cancel_uw_mains_hum, suppress_narrowband_qrm,
    suppress_narrowband_qrm_with_details,
};
use crate::ldpc::get_ldpc_code;
use crate::linalg::sample_symbols_fractional;
use crate::sync::{
    acquire_preamble, refine_earliest_path_from_uws, track_fine_cfo_and_sro_from_uws,
    SyncAcquisition, TrackingEstimate,
};
use crate::tables::{
    closed_form_interleaver, gear_spec, interleaver_tag_for_rv, lfsr_filler_bits,
    lfsr_preamble_symbols, mode_geom, payload_geom, zadoff_chu_sequence, CodeRate,
    ConstellationId, INTERLEAVER_TAG_HEADER, L1_WIRE_VERSION, RRC_SPAN_SYM, ZC_ROOT,
};

#[derive(Debug, Error)]
pub enum PhyError {
    #[error(transparent)]
    Framing(#[from] FramingError),
    #[error("payload ({payload_len} B) requires {n_blocks} blocks in {gear} (header max is 255)")]
    PayloadTooLarge {
        payload_len: usize,
        n_blocks: usize,
        gear: &'static str,
    },
    #[error("invalid HARQ RV {0} (must be 0..=3)")]
    InvalidRv(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeMode {
    Auto,
    Wide,
    Narrow,
}

/// Transmitted burst baseband (19.2 kHz) and USB-DATA audio (48 kHz).
#[derive(Debug, Clone)]
pub struct TxBurst {
    pub header: BurstHeader,
    pub baseband_iq: Vec<Complex64>,
    pub usb_audio: Vec<f64>,
    pub duration_sec: f64,
}

/// Blind receiver result with HARQ soft-combining telemetry.
#[derive(Debug, Clone)]
pub struct HarqRxResult {
    pub detected: bool,
    pub header_ok: bool,
    pub payload_ok: bool,
    pub header: Option<BurstHeader>,
    pub payload: Vec<u8>,
    pub rv: u8,
    pub harq_combined: bool,
    pub harq_rv_count: usize,
    pub next_rv_needed: u8,
    pub total_cfo_hz: f64,
    pub sro_ppm: f64,
    pub est_snr_db: f64,
    pub evm_db: f64,
    pub hum_freq_hz: f64,
    pub hum_gain_db: f64,
    pub delay_spread_ms: f64,
    pub doppler_coherence: f64,
    pub est_doppler_hz: f64,
    pub ch_h_profile_db: Vec<f32>,
    pub est_noise_var: f64,
    pub blanked_fraction: f64,
    /// Number of narrowband CW QRM FFT bins notched on the winning demodulation stream (`0` if un-notched).
    pub cw_notched_bins: usize,
    pub carrier_hz: f64,
    pub sync: Option<SyncAcquisition>,
    pub tracking: Option<TrackingEstimate>,
    pub raw_decoded_bytes: Vec<u8>,
    pub eq_symbols: Vec<Complex64>,
    /// Decoded Compact Narrow Short-SACK (`1.48 s` QPSK or `1.88 s` `pi/2-BPSK`), when present.
    pub short_sack: Option<ShortSack>,
}

impl HarqRxResult {
    /// Result when no preamble was detected.
    pub(crate) fn no_sync(sync: SyncAcquisition, carrier_hz: f64) -> Self {
        let cfo = sync.cfo_hz;
        Self {
            detected: false,
            header_ok: false,
            payload_ok: false,
            header: None,
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 0,
            next_rv_needed: 0,
            total_cfo_hz: cfo,
            sro_ppm: 0.0,
            est_snr_db: -30.0,
            evm_db: 0.0,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.0,
            doppler_coherence: 0.0,
            est_doppler_hz: 0.0,
            ch_h_profile_db: Vec::new(),
            est_noise_var: 0.0,
            blanked_fraction: 0.0,
            cw_notched_bins: 0,
            carrier_hz,
            sync: Some(sync),
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        }
    }

    /// Result when a preamble was detected but header decoding or consistency validation failed.
    pub(crate) fn header_failed(
        sync: SyncAcquisition,
        tracking: TrackingEstimate,
        total_cfo_hz: f64,
        est_snr_db: f64,
        evm_db: f64,
        carrier_hz: f64,
    ) -> Self {
        let sro_ppm = tracking.sro_ppm;
        Self {
            detected: true,
            header_ok: false,
            payload_ok: false,
            header: None,
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 0,
            next_rv_needed: 0,
            total_cfo_hz,
            sro_ppm,
            est_snr_db,
            evm_db,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.0,
            doppler_coherence: 0.0,
            est_doppler_hz: 0.0,
            ch_h_profile_db: Vec::new(),
            est_noise_var: 0.0,
            blanked_fraction: 0.0,
            cw_notched_bins: 0,
            carrier_hz,
            sync: Some(sync),
            tracking: Some(tracking),
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        }
    }
}

type SoftBufKey = (String, u16, GearId, u16);

/// Post-notch symbol stream with its hum cancellation, UW channel metrics, and optional
/// per-symbol normalized excess interference-to-signal ratio (`excess_isr`) from QRN blanking
/// and keyed CW subtraction.
struct PreparedStream {
    all_rx_syms: Vec<Complex64>,
    excess_isr: Option<Vec<f64>>,
    hum_f0: f64,
    hum_gain_db: f64,
    tau_rms_ms: f64,
    dop_coh: f64,
    est_dop_hz: f64,
}

fn combine_excess_isr(a: Option<&[f64]>, b: Option<&[f64]>) -> Option<Vec<f64>> {
    match (a, b) {
        (None, None) => None,
        (Some(va), None) => Some(va.to_vec()),
        (None, Some(vb)) => Some(vb.to_vec()),
        (Some(va), Some(vb)) => Some(
            va.iter()
                .zip(vb.iter())
                .map(|(&x, &y)| (x + y).min(4.0))
                .collect(),
        ),
    }
}

/// One candidate stream's soft-combining outcome (see the notch fallback in `decode_harq_baseband`).
struct SoftCandidate {
    prep_idx: usize,
    is_pre: bool,
    eq: crate::equalizer::EqualizeLlrsResult,
    entry: HarqSoftEntry,
    payload: Vec<u8>,
    pay_ok: bool,
    raw_dec_bytes: Vec<u8>,
}
type HdrSoftEntry = (f64, Vec<f64>);
type HdrSoftBuf = HashMap<(bool, i32), Vec<HdrSoftEntry>>;

/// IR-HARQ-capable UW-SC-FDE physical-layer modem (L1 Wire v2 `0x42`).
pub struct HarqPhyModem {
    fs_bb: f64,
    max_harq_entries: usize,
    ldpc_max_iter: usize,
    soft_buf: HashMap<SoftBufKey, HarqSoftEntry>,
    soft_order: VecDeque<SoftBufKey>,
    hdr_soft_buf: HdrSoftBuf,
    clock_origin: Instant,
    virtual_time_sec: Option<f64>,
}

impl Default for HarqPhyModem {
    fn default() -> Self {
        Self::new(16)
    }
}

impl HarqPhyModem {
    /// Header Chase-combining soft-LLR TTL (45 s covers 19.34 s narrow DATA_BURSTs + PTT + up to
    /// 15 s narrow/responder retry timeouts).
    pub const HEADER_COMBINE_TTL_SEC: f64 = 45.0;

    pub fn new(max_harq_entries: usize) -> Self {
        Self {
            fs_bb: BASEBAND_FS_HZ as f64,
            max_harq_entries: max_harq_entries.max(1),
            ldpc_max_iter: 40,
            soft_buf: HashMap::new(),
            soft_order: VecDeque::new(),
            hdr_soft_buf: HashMap::new(),
            clock_origin: Instant::now(),
            virtual_time_sec: None,
        }
    }

    /// Override internal monotonic clock (used for header Chase-combining TTL) with a virtual
    /// simulation timestamp in seconds (`None` restores real monotonic wall time).
    pub fn set_virtual_time_sec(&mut self, t_sec: Option<f64>) {
        self.virtual_time_sec = t_sec;
    }

    fn now_sec(&self) -> f64 {
        self.virtual_time_sec
            .unwrap_or_else(|| self.clock_origin.elapsed().as_secs_f64())
    }

    pub fn clear_harq_entry(&mut self, callsign: &str, seq_num: u16) {
        let cs = callsign.trim().to_ascii_uppercase();
        self.soft_buf
            .retain(|k, _| !(k.0.trim().to_ascii_uppercase() == cs && k.1 == seq_num));
        self.soft_order
            .retain(|k| !(k.0.trim().to_ascii_uppercase() == cs && k.1 == seq_num));
    }

    pub fn clear_peer_entries(&mut self, callsign: &str) {
        let cs = callsign.trim().to_ascii_uppercase();
        self.soft_buf
            .retain(|k, _| k.0.trim().to_ascii_uppercase() != cs);
        self.soft_order
            .retain(|k| k.0.trim().to_ascii_uppercase() != cs);
    }

    pub fn clear_header_soft_buffer(&mut self) {
        self.hdr_soft_buf.clear();
    }

    pub fn clear_all_harq(&mut self) {
        self.soft_buf.clear();
        self.soft_order.clear();
        self.hdr_soft_buf.clear();
    }

    /// Encode a Header-Only Micro-Beacon (`n_payload_blocks == 0`).
    #[allow(clippy::too_many_arguments)]
    pub fn encode_beacon(
        &self,
        callsign: &str,
        grid: &str,
        pwr_dbm: u8,
        caps: u8,
        seq_num: u16,
        narrow_mode: bool,
        carrier_hz: f64,
        peak_dbfs: f64,
    ) -> Result<TxBurst, PhyError> {
        let binfo = BeaconInfo {
            grid: grid.to_owned(),
            pwr_dbm,
            caps,
            beacon_seq: (seq_num & 0xFF) as u8,
        };
        let hdr = BurstHeader {
            gear_id: if narrow_mode { GearId::G0 } else { GearId::G1 },
            narrow_mode,
            n_payload_blocks: 0,
            payload_len: 0,
            callsign: callsign.to_owned(),
            seq_num: binfo.beacon_seq as u16,
            version: L1_WIRE_VERSION,
            rv: 0,
            is_beacon: true,
            beacon: Some(binfo),
        };

        self.assemble_burst(hdr, &[], carrier_hz, peak_dbfs)
    }

    /// Encode payload into a self-syncing UW-SC-FDE burst for `rv` in `0..=3`.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_harq_burst(
        &self,
        payload: &[u8],
        gear_id: GearId,
        callsign: &str,
        seq_num: u16,
        rv: u8,
        carrier_hz: f64,
        peak_dbfs: f64,
    ) -> Result<TxBurst, PhyError> {
        if rv > 3 {
            return Err(PhyError::InvalidRv(rv));
        }
        let spec = gear_spec(gear_id);
        let narrow = spec.narrow_mode;
        let pgeom = payload_geom(gear_id);
        let const_pay = get_constellation(spec.modulation);
        let harq_codec = get_ir_harq_codec(spec.code_rate);

        // 1. Pack payload + CRC-32 -> integer QC-LDPC codewords -> encode RV0..3
        let pay_crc = pack_payload_with_crc32(payload);
        let mut pay_info_bits = bytes_to_bits(&pay_crc);
        let k_bits = harq_codec.k_bits();
        let n_cw_pay = pay_info_bits.len().div_ceil(k_bits).max(1);
        pay_info_bits.resize(n_cw_pay * k_bits, 0);

        let rv_coded = harq_codec.encode_rv(&pay_info_bits, rv);
        let total_coded_bits = rv_coded.len();
        let m_pay = const_pay.bits_per_symbol;
        let syms_needed = total_coded_bits.div_ceil(m_pay);
        let n_pay_blocks = syms_needed.div_ceil(pgeom.n_data).max(1);
        if n_pay_blocks > 255 {
            return Err(PhyError::PayloadTooLarge {
                payload_len: payload.len(),
                n_blocks: n_pay_blocks,
                gear: gear_id.as_str(),
            });
        }
        let slot_bits = n_pay_blocks * pgeom.n_data * m_pay;

        let (perm_pay, _) = closed_form_interleaver(total_coded_bits, interleaver_tag_for_rv(rv));
        let mut pay_tx_bits = Vec::with_capacity(slot_bits);
        for &idx in &perm_pay {
            pay_tx_bits.push(rv_coded[idx]);
        }
        if slot_bits > total_coded_bits {
            let filler = lfsr_filler_bits(slot_bits - total_coded_bits, rv);
            pay_tx_bits.extend_from_slice(&filler);
        }
        let pay_syms = map_bits(&pay_tx_bits, const_pay, 0);

        // 2. Pack rugged 18-byte L1 v2 BurstHeader
        let hdr = BurstHeader {
            gear_id,
            narrow_mode: narrow,
            n_payload_blocks: n_pay_blocks as u8,
            payload_len: payload.len() as u16,
            callsign: callsign.to_owned(),
            seq_num,
            version: L1_WIRE_VERSION,
            rv,
            is_beacon: false,
            beacon: None,
        };
        self.assemble_burst(hdr, &pay_syms, carrier_hz, peak_dbfs)
    }

    /// Number of payload blocks the encoder emits for (`gear_id`, `payload_len`, `rv`).
    ///
    /// The receiver uses this to reject CRC-valid headers whose `n_payload_blocks` disagrees with
    /// `payload_len`, which would otherwise index past the equalized LLR buffer.
    pub fn expected_payload_blocks(gear_id: GearId, payload_len: usize, rv: u8) -> usize {
        let spec = gear_spec(gear_id);
        let pgeom = payload_geom(gear_id);
        let harq_codec = get_ir_harq_codec(spec.code_rate);
        let n_cw = ((payload_len + 4) * 8).div_ceil(harq_codec.k_bits()).max(1);
        let total_coded_bits = n_cw * harq_codec.rv_bit_length(rv);
        let m_pay = get_constellation(spec.modulation).bits_per_symbol;
        total_coded_bits
            .div_ceil(m_pay)
            .div_ceil(pgeom.n_data)
            .max(1)
    }

    /// Encode a Compact Narrow Short-SACK (`1.48 s` QPSK shortened `R1/2` or `1.88 s` `pi/2-BPSK`
    /// shortened `R2/3`) reusing the standard narrow 256-sym preamble and 16-sym Zadoff-Chu UWs.
    pub fn encode_narrow_short_sack(
        &self,
        ss: &ShortSack,
        carrier_hz: f64,
        peak_dbfs: f64,
    ) -> TxBurst {
        let geom = mode_geom(true);
        let raw = pack_short_sack(ss);
        let info96 = bytes_to_bits(&raw);
        let (rate, const_id, n_blocks) = if ss.robust_bpsk {
            (CodeRate::R2_3, ConstellationId::Pi2Bpsk, SHORT_SACK_ROBUST_BLOCKS)
        } else {
            (CodeRate::R1_2, ConstellationId::Qpsk, SHORT_SACK_FAST_BLOCKS)
        };
        let ldpc = get_ldpc_code(rate);
        let mut full_info = vec![0u8; ldpc.k_bits];
        full_info[..96].copy_from_slice(&info96);
        let cw = ldpc.encode_one(&full_info);
        let m_bits = ldpc.n_bits - ldpc.k_bits;
        let mut tx_bits = Vec::with_capacity(96 + m_bits);
        tx_bits.extend_from_slice(&cw[..96]);
        tx_bits.extend_from_slice(&cw[ldpc.k_bits..]);
        let (perm, _) = closed_form_interleaver(tx_bits.len(), INTERLEAVER_TAG_HEADER);
        let inter: Vec<u8> = perm.iter().map(|&idx| tx_bits[idx]).collect();
        let syms = map_bits(&inter, get_constellation(const_id), 0);
        debug_assert_eq!(syms.len(), n_blocks * geom.n_data);

        let pre = lfsr_preamble_symbols(true);
        let uw = zadoff_chu_sequence(geom.n_uw, ZC_ROOT);
        let mut stream = Vec::with_capacity(pre.len() + geom.n_uw + n_blocks * geom.n_block());
        stream.extend_from_slice(&pre);
        stream.extend_from_slice(&uw);
        for blk in 0..n_blocks {
            stream.extend_from_slice(&syms[blk * geom.n_data..(blk + 1) * geom.n_data]);
            stream.extend_from_slice(&uw);
        }
        let mut tx_bb = rrc_upsample_filter(&stream, geom.sps, geom.alpha, RRC_SPAN_SYM);
        let trim = RRC_SPAN_SYM * geom.sps;
        let steady = &tx_bb[trim..tx_bb.len() - trim];
        let rms = (steady.iter().map(|v| v.norm_sqr()).sum::<f64>() / (steady.len() as f64))
            .sqrt()
            .max(1e-12);
        for v in &mut tx_bb {
            *v /= rms;
        }
        let usb_audio = baseband_to_usb_audio(&tx_bb, carrier_hz, peak_dbfs);
        let duration_sec = (tx_bb.len() as f64) / self.fs_bb;
        let syn_hdr = BurstHeader {
            gear_id: if ss.robust_bpsk { GearId::G0 } else { GearId::N0 },
            narrow_mode: true,
            n_payload_blocks: n_blocks as u8,
            payload_len: raw.len() as u16,
            callsign: String::new(),
            seq_num: ss.ack_seq,
            version: L1_WIRE_VERSION,
            rv: 0,
            is_beacon: false,
            beacon: None,
        };
        TxBurst {
            header: syn_hdr,
            baseband_iq: tx_bb,
            usb_audio,
            duration_sec,
        }
    }

    /// Attempt to decode a Compact Narrow Short-SACK from `n_uw + n_blocks * 40` matched-filtered
    /// narrow symbols (`robust_bpsk = false` -> 8-block QPSK, `true` -> 12-block `pi/2-BPSK`).
    /// Shared by `HarqPhyModem::decode_harq_baseband` and `ohf_rig::detector`.
    pub fn try_decode_narrow_short_sack_syms(
        rx_syms: &[Complex64],
        robust_bpsk: bool,
        llr_clip: f64,
    ) -> Option<(ShortSack, f64, f64, f64)> {
        let geom = mode_geom(true);
        let (rate, const_id, n_blocks) = if robust_bpsk {
            (CodeRate::R2_3, ConstellationId::Pi2Bpsk, SHORT_SACK_ROBUST_BLOCKS)
        } else {
            (CodeRate::R1_2, ConstellationId::Qpsk, SHORT_SACK_FAST_BLOCKS)
        };
        let need_syms = geom.n_uw + n_blocks * geom.n_block();
        if rx_syms.len() < need_syms {
            return None;
        }
        let eq = equalize_blocks_to_llrs(
            &rx_syms[..need_syms],
            n_blocks,
            geom.n_data,
            geom.n_uw,
            geom.l_pre,
            geom.l_post,
            const_id,
            llr_clip,
        );
        let ldpc = get_ldpc_code(rate);
        let m_bits = ldpc.n_bits - ldpc.k_bits;
        let tx_len = 96 + m_bits;
        let (_, inv_perm) = closed_form_interleaver(tx_len, INTERLEAVER_TAG_HEADER);
        let mut full_llr = vec![30.0_f64; ldpc.n_bits];
        for i in 0..96 {
            full_llr[i] = eq.llrs[inv_perm[i]];
        }
        for i in 0..m_bits {
            full_llr[ldpc.k_bits + i] = eq.llrs[inv_perm[96 + i]];
        }
        let (dec_info, _, _, _) = ldpc.decode_one(&full_llr, 50, 0.75, llr_clip);
        let raw = bits_to_bytes(&dec_info[..96]);
        let ss = unpack_short_sack(&raw)?;
        if ss.robust_bpsk != robust_bpsk {
            return None;
        }
        Some((ss, eq.est_snr_db, eq.evm_db, eq.est_noise_var))
    }

    /// LDPC-encode + interleave the header, then assemble preamble, UWs, header and payload
    /// blocks into an RRC-shaped, unit-RMS baseband burst plus USB-DATA audio.
    fn assemble_burst(
        &self,
        hdr: BurstHeader,
        pay_syms: &[Complex64],
        carrier_hz: f64,
        peak_dbfs: f64,
    ) -> Result<TxBurst, PhyError> {
        let geom = mode_geom(hdr.narrow_mode);
        let pgeom = if hdr.is_beacon || pay_syms.is_empty() {
            geom
        } else {
            payload_geom(hdr.gear_id)
        };
        debug_assert_eq!(pay_syms.len() % pgeom.n_data, 0);
        let const_hdr = get_constellation(ConstellationId::Pi2Bpsk);
        let ldpc_hdr = get_ldpc_code(CodeRate::R1_4);

        let hdr_raw = pack_header(&hdr)?;
        let hdr_bits = bytes_to_bits(&hdr_raw);
        let hdr_coded = ldpc_hdr.encode_one(&hdr_bits);
        let (perm_hdr, _) = closed_form_interleaver(hdr_coded.len(), INTERLEAVER_TAG_HEADER);
        let hdr_interleaved: Vec<u8> = perm_hdr.iter().map(|&idx| hdr_coded[idx]).collect();
        let hdr_syms = map_bits(&hdr_interleaved, const_hdr, 0);

        let pre = lfsr_preamble_symbols(hdr.narrow_mode);
        let uw = zadoff_chu_sequence(geom.n_uw, ZC_ROOT);
        let n_pay_blocks = pay_syms.len() / pgeom.n_data;
        let mut stream = Vec::with_capacity(
            pre.len() + geom.n_uw + geom.hdr_blocks * geom.n_block() + n_pay_blocks * pgeom.n_block(),
        );
        stream.extend_from_slice(&pre);
        stream.extend_from_slice(&uw);
        for blk in 0..geom.hdr_blocks {
            stream.extend_from_slice(&hdr_syms[blk * geom.n_data..(blk + 1) * geom.n_data]);
            stream.extend_from_slice(&uw);
        }
        for blk in 0..n_pay_blocks {
            stream.extend_from_slice(&pay_syms[blk * pgeom.n_data..(blk + 1) * pgeom.n_data]);
            stream.extend_from_slice(&uw);
        }

        let mut tx_bb = rrc_upsample_filter(&stream, geom.sps, geom.alpha, RRC_SPAN_SYM);
        let trim = RRC_SPAN_SYM * geom.sps;
        let steady = &tx_bb[trim..tx_bb.len() - trim];
        let rms = (steady.iter().map(|v| v.norm_sqr()).sum::<f64>() / (steady.len() as f64))
            .sqrt()
            .max(1e-12);
        for v in &mut tx_bb {
            *v /= rms;
        }
        let usb_audio = baseband_to_usb_audio(&tx_bb, carrier_hz, peak_dbfs);
        let duration_sec = (tx_bb.len() as f64) / self.fs_bb;
        Ok(TxBurst {
            header: hdr,
            baseband_iq: tx_bb,
            usb_audio,
            duration_sec,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_header_with_combining(
        &mut self,
        hdr_rx_syms: &[Complex64],
        hdr_sym_rel: Option<&[f64]>,
        hdr_blk: usize,
        n_data: usize,
        n_uw: usize,
        l_pre: usize,
        l_post: usize,
        narrow: bool,
        carrier_hz: f64,
        llr_clip: f64,
    ) -> (Option<BurstHeader>, f64, f64) {
        let cir_hdr = estimate_uw_cirs(hdr_rx_syms, hdr_blk, n_data, n_uw, l_pre, l_post);
        let res = equalize_and_decode_blocks_with_cir_and_rel(
            hdr_rx_syms,
            hdr_blk,
            n_data,
            n_uw,
            l_pre,
            l_post,
            ConstellationId::Pi2Bpsk,
            CodeRate::R1_4,
            1,
            INTERLEAVER_TAG_HEADER,
            2,
            self.ldpc_max_iter,
            llr_clip,
            &cir_hdr,
            hdr_sym_rel,
        );
        let slot_key = (narrow, (carrier_hz / 50.0).round() as i32);
        if let Some(hdr) = unpack_header(&bits_to_bytes(&res.info_bits)) {
            self.hdr_soft_buf.remove(&slot_key);
            return (Some(hdr), res.est_snr_db, res.evm_db);
        }

        // Fresh single-burst header failed CRC-24Q: try Chase-combining with recent failed headers
        let eq = equalize_blocks_to_llrs_with_cir_and_rel(
            hdr_rx_syms,
            hdr_blk,
            n_data,
            n_uw,
            l_pre,
            l_post,
            ConstellationId::Pi2Bpsk,
            llr_clip,
            &cir_hdr,
            hdr_sym_rel,
        );
        let ldpc_hdr = get_ldpc_code(CodeRate::R1_4);
        let (_, inv_perm_hdr) = closed_form_interleaver(ldpc_hdr.n_bits, INTERLEAVER_TAG_HEADER);
        let llrs_cur: Vec<f64> = inv_perm_hdr.iter().map(|&idx| eq.llrs[idx]).collect();

        let now = self.now_sec();
        let mut hist: Vec<(f64, Vec<f64>)> = self
            .hdr_soft_buf
            .remove(&slot_key)
            .unwrap_or_default()
            .into_iter()
            .filter(|(ts, _)| (now - *ts).abs() <= Self::HEADER_COMBINE_TTL_SEC)
            .collect();

        let mut acc = llrs_cur.clone();
        let take_from = hist.len().saturating_sub(3);
        for (_, prev_llrs) in hist[take_from..].iter().rev() {
            for (a, &p) in acc.iter_mut().zip(prev_llrs.iter()) {
                *a += p;
            }
            let (info_c, _, _, _) = ldpc_hdr.decode_one(&acc, 35, 0.75, llr_clip);
            if let Some(hdr_c) = unpack_header(&bits_to_bytes(&info_c)) {
                return (Some(hdr_c), eq.est_snr_db, eq.evm_db);
            }
        }

        hist.push((now, llrs_cur));
        if hist.len() > 4 {
            let drain = hist.len() - 4;
            hist.drain(0..drain);
        }
        self.hdr_soft_buf.insert(slot_key, hist);
        (None, eq.est_snr_db, eq.evm_db)
    }

    fn derotate(sig: &[Complex64], freq_hz: f64, fs_hz: f64) -> Vec<Complex64> {
        crate::simd::c64_freq_shift(sig, freq_hz, fs_hz)
    }

    /// Blindly acquire, equalize, soft-combine across HARQ RVs, and decode a 19.2 kHz baseband capture.
    pub fn decode_harq_baseband(
        &mut self,
        rx_bb: &[Complex64],
        mode: DecodeMode,
        max_cfo_hz: f64,
        blanker: Option<BlankerConfig>,
        turbo_passes: usize,
        carrier_hz: f64,
    ) -> HarqRxResult {
        let blk_cfg = blanker.unwrap_or_default();

        // 1. Async LFSR preamble acquisition (with local-block-kurtosis pre-blanking rescue ONLY
        // when initial acquisition fails under severe impulsive QRN).
        let run_acq = |buf: &[Complex64]| -> SyncAcquisition {
            match mode {
                DecodeMode::Wide => acquire_preamble(buf, self.fs_bb, false, max_cfo_hz, 19.5),
                DecodeMode::Narrow => acquire_preamble(buf, self.fs_bb, true, max_cfo_hz, 19.5),
                DecodeMode::Auto => {
                    let sw = acquire_preamble(buf, self.fs_bb, false, max_cfo_hz, 19.5);
                    let sn = acquire_preamble(buf, self.fs_bb, true, max_cfo_hz, 19.5);
                    match (sw.detected, sn.detected) {
                        (true, true) => {
                            if sw.metric_z >= sn.metric_z {
                                sw
                            } else {
                                sn
                            }
                        }
                        (true, false) => sw,
                        (false, true) => sn,
                        (false, false) => {
                            if sw.metric_z >= sn.metric_z {
                                sw
                            } else {
                                sn
                            }
                        }
                    }
                }
            }
        };
        let mut sync = run_acq(rx_bb);
        if !sync.detected && blk_cfg.enabled {
            let (pre_clean, fired) = apply_pre_acq_qrn_blanker(rx_bb, &blk_cfg);
            if fired {
                let retry_sync = run_acq(&pre_clean);
                if retry_sync.detected {
                    sync = retry_sync;
                }
            }
        }

        if !sync.detected {
            return HarqRxResult::no_sync(sync, carrier_hz);
        }

        let narrow = sync.narrow_mode;
        let geom = mode_geom(narrow);
        let n_block = geom.n_block();
        let fs_bb = self.fs_bb;

        // Helper: try Compact Narrow Short-SACK (8-block QPSK 1.48 s or 12-block BPSK 1.88 s).
        let try_short_sack_decode = |sync_in: &SyncAcquisition| -> Option<HarqRxResult> {
            if !narrow {
                return None;
            }
            let avail_samples = rx_bb
                .len()
                .saturating_sub(sync_in.payload_start_sample_bb.max(0.0).floor() as usize);
            let avail_syms = avail_samples / geom.sps;
            for &robust_bpsk in &[false, true] {
                let n_blk = if robust_bpsk {
                    SHORT_SACK_ROBUST_BLOCKS
                } else {
                    SHORT_SACK_FAST_BLOCKS
                };
                let need_syms = geom.n_uw + n_blk * n_block;
                if avail_syms + 4 < need_syms {
                    continue;
                }
                let mut sig_ss = rx_bb.to_vec();
                let lo = (sync_in.payload_start_sample_bb.floor() as isize - (2 * geom.sps) as isize)
                    .max(0) as usize;
                let hi = ((sync_in.payload_start_sample_bb + ((need_syms + 4) * geom.sps) as f64)
                    .ceil() as usize)
                    .min(sig_ss.len());
                let mut bf = 0.0f64;
                if hi > lo + 64 {
                    let (cleaned, f) = apply_qrn_blanker(&rx_bb[lo..hi], &blk_cfg);
                    sig_ss[lo..hi].copy_from_slice(&cleaned);
                    bf = f;
                }
                let bb_1 = Self::derotate(&sig_ss, sync_in.cfo_hz, fs_bb);
                let mf_1 = fast_matched_filter_bb(&bb_1, geom.sps, geom.alpha, RRC_SPAN_SYM);
                let start_ss = refine_earliest_path_from_uws(
                    &mf_1,
                    sync_in.payload_start_sample_bb,
                    n_blk,
                    geom.n_data,
                    geom.n_uw,
                    geom.sps,
                    geom.l_pre,
                    geom.l_post,
                    ZC_ROOT,
                );
                let trk_ss = track_fine_cfo_and_sro_from_uws(
                    &bb_1,
                    start_ss,
                    n_blk,
                    geom.n_data,
                    geom.n_uw,
                    geom.baud,
                    geom.alpha,
                    fs_bb,
                    ZC_ROOT,
                );
                let fine_cfo = if trk_ss.uw_coherence >= 0.70 || trk_ss.fine_cfo_hz.abs() < 1.2 {
                    trk_ss.fine_cfo_hz
                } else {
                    0.0
                };
                let tot_cfo = sync_in.cfo_hz + fine_cfo;
                let bb_2 = Self::derotate(&sig_ss, tot_cfo, fs_bb);
                let mf_2 = fast_matched_filter_bb(&bb_2, geom.sps, geom.alpha, RRC_SPAN_SYM);
                let syms_raw = sample_symbols_fractional(&mf_2, start_ss, need_syms, geom.sps);
                let (syms_n, n_notches) = suppress_narrowband_qrm(&syms_raw, true);
                let decoded = Self::try_decode_narrow_short_sack_syms(&syms_n, robust_bpsk, blk_cfg.llr_clip)
                    .map(|r| (r, &syms_n, n_notches))
                    .or_else(|| {
                        if n_notches > 0 {
                            Self::try_decode_narrow_short_sack_syms(&syms_raw, robust_bpsk, blk_cfg.llr_clip)
                                .map(|r| (r, &syms_raw, 0))
                        } else {
                            None
                        }
                    });
                if let Some(((ss, est_snr, evm, nvar), used_syms, used_notches)) = decoded {
                    let (tau_ms, dop_coh) = measure_uw_channel_metrics(
                        used_syms,
                        n_blk,
                        geom.n_data,
                        geom.n_uw,
                        geom.l_pre,
                        geom.l_post,
                        geom.baud,
                    );
                    let est_dop_hz = doppler_hz_from_coherence(dop_coh, (n_block as f64) / geom.baud);
                    let sro = trk_ss.sro_ppm;
                    let syn_hdr = BurstHeader {
                        gear_id: if ss.robust_bpsk { GearId::G0 } else { GearId::N0 },
                        narrow_mode: true,
                        n_payload_blocks: n_blk as u8,
                        payload_len: 12,
                        callsign: String::new(),
                        seq_num: ss.ack_seq,
                        version: L1_WIRE_VERSION,
                        rv: 0,
                        is_beacon: false,
                        beacon: None,
                    };
                    return Some(HarqRxResult {
                        detected: true,
                        header_ok: true,
                        payload_ok: true,
                        header: Some(syn_hdr),
                        payload: Vec::new(),
                        rv: 0,
                        harq_combined: false,
                        harq_rv_count: 1,
                        next_rv_needed: 0,
                        total_cfo_hz: tot_cfo,
                        sro_ppm: sro,
                        est_snr_db: est_snr,
                        evm_db: evm,
                        hum_freq_hz: 0.0,
                        hum_gain_db: 0.0,
                        delay_spread_ms: tau_ms,
                        doppler_coherence: dop_coh,
                        est_doppler_hz: est_dop_hz,
                        ch_h_profile_db: Vec::new(),
                        est_noise_var: nvar,
                        blanked_fraction: bf,
                        cw_notched_bins: used_notches,
                        carrier_hz,
                        sync: Some(sync_in.clone()),
                        tracking: Some(trk_ss),
                        raw_decoded_bytes: Vec::new(),
                        eq_symbols: Vec::new(),
                        short_sack: Some(ss),
                    });
                }
            }
            None
        };

        // Fast path for short narrow captures (< 24 header blocks): decode Short-SACK directly.
        if narrow {
            let avail_samples = rx_bb
                .len()
                .saturating_sub(sync.payload_start_sample_bb.max(0.0).floor() as usize);
            let avail_syms = avail_samples / geom.sps;
            if avail_syms + 4 < geom.n_uw + geom.hdr_blocks * n_block {
                if let Some(res) = try_short_sack_decode(&sync) {
                    return res;
                }
            }
        }

        // 2. Header-window blanking + earliest-path re-centering + fine CFO + R=1/4 header decode
        let mut sig_clean = rx_bb.to_vec();
        let hdr_lo = (sync.payload_start_sample_bb.floor() as isize - (2 * geom.sps) as isize)
            .max(0) as usize;
        let hdr_hi = ((sync.payload_start_sample_bb
            + ((geom.n_uw + geom.hdr_blocks * n_block + 4) * geom.sps) as f64)
            .ceil() as usize)
            .min(sig_clean.len());
        let mut hdr_blanked_frac = 0.0f64;
        let mut hdr_erasure_mask: Option<Vec<f64>> = None;
        if hdr_hi > hdr_lo + 64 {
            let (cleaned, bf, mask) = apply_qrn_blanker_with_erasure(&rx_bb[hdr_lo..hdr_hi], &blk_cfg);
            sig_clean[hdr_lo..hdr_hi].copy_from_slice(&cleaned);
            hdr_blanked_frac = bf;
            hdr_erasure_mask = mask;
        }

        let bb_c1 = Self::derotate(&sig_clean, sync.cfo_hz, self.fs_bb);
        let mf_c1 = fast_matched_filter_bb(&bb_c1, geom.sps, geom.alpha, RRC_SPAN_SYM);
        let hdr_start_bb = refine_earliest_path_from_uws(
            &mf_c1,
            sync.payload_start_sample_bb,
            geom.hdr_blocks,
            geom.n_data,
            geom.n_uw,
            geom.sps,
            geom.l_pre,
            geom.l_post,
            ZC_ROOT,
        );
        let trk_hdr = track_fine_cfo_and_sro_from_uws(
            &bb_c1,
            hdr_start_bb,
            geom.hdr_blocks,
            geom.n_data,
            geom.n_uw,
            geom.baud,
            geom.alpha,
            self.fs_bb,
            ZC_ROOT,
        );
        let hdr_fine_cfo = if trk_hdr.uw_coherence >= 0.70 || trk_hdr.fine_cfo_hz.abs() < 1.2 {
            trk_hdr.fine_cfo_hz
        } else {
            0.0
        };
        let cfo_so_far = sync.cfo_hz + hdr_fine_cfo;
        let bb_c2 = Self::derotate(&sig_clean, cfo_so_far, self.fs_bb);
        let mf_hdr = fast_matched_filter_bb(&bb_c2, geom.sps, geom.alpha, RRC_SPAN_SYM);
        let hdr_n_syms = geom.n_uw + geom.hdr_blocks * n_block;
        let hdr_rx_syms_raw = sample_symbols_fractional(&mf_hdr, hdr_start_bb, hdr_n_syms, geom.sps);
        let (hdr_rx_syms, hdr_omegas, hdr_cw_isr) =
            suppress_narrowband_qrm_with_details(&hdr_rx_syms_raw, narrow);
        let hdr_notches = hdr_omegas.len();
        let hdr_qrn_isr = hdr_erasure_mask.as_deref().map(|mask| {
            project_sample_erasures_to_excess_isr(
                mask,
                hdr_lo,
                hdr_start_bb,
                hdr_n_syms,
                geom.sps,
                1.0,
                0,
            )
        });
        let hdr_excess_isr =
            combine_excess_isr(hdr_qrn_isr.as_deref(), hdr_cw_isr.as_deref());
        let hdr_slot_key = (narrow, (carrier_hz / 50.0).round() as i32);
        let prev_hdr_soft = if narrow {
            self.hdr_soft_buf.get(&hdr_slot_key).cloned()
        } else {
            None
        };
        let (hdr_opt, est_snr_hdr, evm_hdr) = self.decode_header_with_combining(
            &hdr_rx_syms,
            hdr_excess_isr.as_deref(),
            geom.hdr_blocks,
            geom.n_data,
            geom.n_uw,
            geom.l_pre,
            geom.l_post,
            narrow,
            carrier_hz,
            blk_cfg.llr_clip,
        );

        let hdr = match hdr_opt {
            Some(h) => h,
            None => {
                if let Some(res) = try_short_sack_decode(&sync) {
                    // Roll back the failed-header Chase entry so Short-SACK LLRs never pollute
                    // subsequent BurstHeader soft combining on this carrier.
                    if let Some(prev) = prev_hdr_soft {
                        self.hdr_soft_buf.insert(hdr_slot_key, prev);
                    } else {
                        self.hdr_soft_buf.remove(&hdr_slot_key);
                    }
                    return res;
                }
                return HarqRxResult::header_failed(
                    sync,
                    trk_hdr,
                    cfo_so_far,
                    est_snr_hdr,
                    0.0,
                    carrier_hz,
                );
            }
        };

        // Header-Only Micro-Beacon (n_payload_blocks == 0)
        if hdr.is_beacon || hdr.n_payload_blocks == 0 {
            let (tau_rms_ms, dop_coh) = measure_uw_channel_metrics(
                &hdr_rx_syms,
                geom.hdr_blocks,
                geom.n_data,
                geom.n_uw,
                geom.l_pre,
                geom.l_post,
                geom.baud,
            );
            let cir_hdr = estimate_uw_cirs(
                &hdr_rx_syms,
                geom.hdr_blocks,
                geom.n_data,
                geom.n_uw,
                geom.l_pre,
                geom.l_post,
            );
            let h_prof =
                summarize_h_profile_db(&cir_hdr.h_blocks, geom.hdr_blocks, n_block, H_PROFILE_BINS);
            let est_dop_hz = doppler_hz_from_coherence(dop_coh, (n_block as f64) / geom.baud);
            let sro = trk_hdr.sro_ppm;
            return HarqRxResult {
                detected: true,
                header_ok: true,
                payload_ok: true,
                header: Some(hdr),
                payload: Vec::new(),
                rv: 0,
                harq_combined: false,
                harq_rv_count: 1,
                next_rv_needed: 0,
                total_cfo_hz: cfo_so_far,
                sro_ppm: sro,
                est_snr_db: est_snr_hdr,
                evm_db: evm_hdr,
                hum_freq_hz: 0.0,
                hum_gain_db: 0.0,
                delay_spread_ms: tau_rms_ms,
                doppler_coherence: dop_coh,
                est_doppler_hz: est_dop_hz,
                ch_h_profile_db: h_prof,
                est_noise_var: cir_hdr.est_noise_var,
                blanked_fraction: hdr_blanked_frac,
                cw_notched_bins: hdr_notches,
                carrier_hz,
                sync: Some(sync),
                tracking: Some(trk_hdr),
                raw_decoded_bytes: Vec::new(),
                eq_symbols: Vec::new(),
                short_sack: None,
            };
        }

        // Reject CRC-valid but self-inconsistent headers (gear/mode mismatch, or n_payload_blocks
        // that disagrees with payload_len): decoding them would index past the LLR buffer.
        let spec = gear_spec(hdr.gear_id);
        let pgeom = payload_geom(hdr.gear_id);
        let pay_n_block = pgeom.n_block();
        let split_pay_geom = pgeom.n_data != geom.n_data;
        let expected_blocks =
            Self::expected_payload_blocks(hdr.gear_id, hdr.payload_len as usize, hdr.rv);
        if spec.narrow_mode != narrow
            || hdr.narrow_mode != narrow
            || hdr.n_payload_blocks as usize != expected_blocks
        {
            return HarqRxResult::header_failed(
                sync,
                trk_hdr,
                cfo_so_far,
                est_snr_hdr,
                evm_hdr,
                carrier_hz,
            );
        }

        // 3. Full active-burst blanking + earliest-path alignment + CFO/SRO tracking + UW hum cancellation
        let n_pay_blocks = hdr.n_payload_blocks as usize;
        // For uniform-geometry gears (`G0`..`N3`, `G1`..`G7`), track across header + payload together;
        // for `48/16` high-SNR narrow gears (`N4`, `N5`), track directly over the `n_pay_blocks`
        // payload blocks starting at the header's trailing UW (= payload's leading UW).
        let (trk_origin_guess, trk_blocks, trk_n_data, trk_n_block, pay_start) = if split_pay_geom {
            let pay_origin0 = hdr_start_bb + ((geom.hdr_blocks * n_block) as f64) * (geom.sps as f64);
            (pay_origin0, n_pay_blocks, pgeom.n_data, pay_n_block, 0usize)
        } else {
            (
                hdr_start_bb,
                geom.hdr_blocks + n_pay_blocks,
                geom.n_data,
                n_block,
                geom.hdr_blocks * n_block,
            )
        };
        let burst_lo = (trk_origin_guess.floor() as isize - (4 * geom.sps) as isize).max(0) as usize;
        let burst_hi = ((trk_origin_guess
            + ((pgeom.n_uw + trk_blocks * trk_n_block + 4) * geom.sps) as f64)
            .ceil() as usize)
            .min(rx_bb.len());
        let mut sig_clean = rx_bb.to_vec();
        let mut burst_blanked_frac = hdr_blanked_frac;
        let mut burst_erasure_mask: Option<Vec<f64>> = None;
        if burst_hi > burst_lo + 64 {
            let (cleaned, bf, mask) =
                apply_qrn_blanker_with_erasure(&rx_bb[burst_lo..burst_hi], &blk_cfg);
            sig_clean[burst_lo..burst_hi].copy_from_slice(&cleaned);
            burst_blanked_frac = bf;
            burst_erasure_mask = mask;
        }
        let bb_c2 = Self::derotate(&sig_clean, cfo_so_far, self.fs_bb);
        let mf_full_pre = fast_matched_filter_bb(&bb_c2, geom.sps, geom.alpha, RRC_SPAN_SYM);
        let pay_origin = refine_earliest_path_from_uws(
            &mf_full_pre,
            trk_origin_guess,
            trk_blocks,
            trk_n_data,
            pgeom.n_uw,
            geom.sps,
            pgeom.l_pre,
            pgeom.l_post,
            ZC_ROOT,
        );
        let trk_full = track_fine_cfo_and_sro_from_uws(
            &bb_c2,
            pay_origin,
            trk_blocks,
            trk_n_data,
            pgeom.n_uw,
            pgeom.baud,
            pgeom.alpha,
            self.fs_bb,
            ZC_ROOT,
        );
        let full_fine_cfo = if trk_full.uw_coherence >= 0.70 || trk_full.fine_cfo_hz.abs() < 1.0 {
            trk_full.fine_cfo_hz
        } else {
            0.0
        };
        let mut total_cfo = cfo_so_far + full_fine_cfo;
        let sro_ppm = trk_full.sro_ppm;
        let bb_final = Self::derotate(&sig_clean, total_cfo, self.fs_bb);

        let est_drift_syms = sro_ppm.abs() * 1e-6 * ((trk_blocks * trk_n_block) as f64);
        let (mf_final, start_final, sro_pre_params, sro_anchor) =
            if est_drift_syms > 0.04 && sro_ppm.abs() > 2.0 && trk_full.uw_coherence >= 0.65 {
                let origin_floor = pay_origin.floor().max(0.0) as usize;
                let pre_pad = origin_floor.min(256);
                let anchor = origin_floor - pre_pad;
                let rate_ratio = 1.0 + sro_ppm * 1e-6;
                let sub_corr = resample_fractional_sro(&bb_final[anchor..], rate_ratio);
                let local_start = (pay_origin - (anchor as f64)) / rate_ratio;
                let trk_post = track_fine_cfo_and_sro_from_uws(
                    &sub_corr,
                    local_start,
                    trk_blocks,
                    trk_n_data,
                    pgeom.n_uw,
                    pgeom.baud,
                    pgeom.alpha,
                    self.fs_bb,
                    ZC_ROOT,
                );
                total_cfo += trk_post.fine_cfo_hz;
                let sub_derot = Self::derotate(&sub_corr, trk_post.fine_cfo_hz, self.fs_bb);
                let mf = fast_matched_filter_bb(&sub_derot, geom.sps, geom.alpha, RRC_SPAN_SYM);
                (mf, local_start, Some((rate_ratio, trk_post.fine_cfo_hz)), anchor)
            } else {
                let mf = fast_matched_filter_bb(&bb_final, geom.sps, geom.alpha, RRC_SPAN_SYM);
                (mf, pay_origin, None, 0usize)
            };

        let total_trk_syms = pgeom.n_uw + trk_blocks * trk_n_block;
        let all_rx_syms_raw =
            sample_symbols_fractional(&mf_final, start_final, total_trk_syms, geom.sps);
        let (all_rx_syms_notched, notch_omegas, cw_excess_isr) =
            suppress_narrowband_qrm_with_details(&all_rx_syms_raw, narrow);
        let n_notches = notch_omegas.len();
        let qrn_excess_isr = burst_erasure_mask.as_deref().map(|mask| {
            let rr = sro_pre_params.map(|(r, _)| r).unwrap_or(1.0);
            project_sample_erasures_to_excess_isr(
                mask,
                burst_lo,
                start_final,
                total_trk_syms,
                geom.sps,
                rr,
                sro_anchor,
            )
        });
        let notched_excess_isr =
            combine_excess_isr(qrn_excess_isr.as_deref(), cw_excess_isr.as_deref());
        // The notcher can mistake a data-induced spectral line (long runs of identical payload
        // bytes; there is no TX scrambler) for CW QRM and notch the wanted signal. When it fired,
        // also keep the un-notched stream and fall back to it if the notched decode fails.
        let prep_stream = |syms: &[Complex64], excess_isr: Option<Vec<f64>>| -> PreparedStream {
            let (all_rx_syms, hum_f0, hum_gain_db) = cancel_uw_mains_hum(
                syms,
                trk_blocks,
                trk_n_data,
                pgeom.n_uw,
                pgeom.l_pre,
                pgeom.l_post,
                pgeom.baud,
            );
            let (tau_rms_ms, dop_coh) = measure_uw_channel_metrics(
                &all_rx_syms,
                trk_blocks,
                trk_n_data,
                pgeom.n_uw,
                pgeom.l_pre,
                pgeom.l_post,
                pgeom.baud,
            );
            let est_dop_hz = doppler_hz_from_coherence(dop_coh, (trk_n_block as f64) / pgeom.baud);
            PreparedStream {
                all_rx_syms,
                excess_isr,
                hum_f0,
                hum_gain_db,
                tau_rms_ms,
                dop_coh,
                est_dop_hz,
            }
        };
        let mut preps = vec![prep_stream(&all_rx_syms_notched, notched_excess_isr)];
        if n_notches > 0 {
            preps.push(prep_stream(&all_rx_syms_raw, qrn_excess_isr));
        }
        // Extract wide preamble symbols lazily on demand, applying SRO resampling + post-SRO fine
        // CFO derotation on a local window when SRO correction ran (so `sub_corr`/`mf_final` stays
        // bit-identical) and matching any CW notcher transfer function for `prep_idx == 0`.
        let mut pre_rx_syms_raw_cache: Option<Option<Vec<Complex64>>> = None;
        let mut pre_rx_syms_notched_cache: Option<Option<Vec<Complex64>>> = None;
        let mut get_pre_rx_syms = |prep_idx: usize, eff_coh: f64| -> Option<Vec<Complex64>> {
            if narrow || eff_coh < 0.96 {
                return None;
            }
            if pre_rx_syms_raw_cache.is_none() {
                let pre_len = lfsr_preamble_symbols(false).len();
                let pre_span_usize = pre_len * geom.sps;
                let pre_span = pre_span_usize as f64;
                let raw = if start_final >= pre_span {
                    Some(sample_symbols_fractional(
                        &mf_final,
                        start_final - pre_span,
                        pre_len,
                        geom.sps,
                    ))
                } else if pay_origin >= pre_span {
                    let origin_floor = pay_origin.floor().max(0.0) as usize;
                    let pad = 256usize;
                    let win_lo = origin_floor.saturating_sub(pre_span_usize + pad);
                    let win_hi = (origin_floor + pad + 1).min(bb_final.len());
                    if win_hi > win_lo {
                        let (pre_bb, local_pay) = if let Some((rate_ratio, post_cfo_hz)) =
                            sro_pre_params
                        {
                            let pre_corr =
                                resample_fractional_sro(&bb_final[win_lo..win_hi], rate_ratio);
                            let lp = (pay_origin - (win_lo as f64)) / rate_ratio;
                            let pre_derot = Self::derotate(&pre_corr, post_cfo_hz, self.fs_bb);
                            (pre_derot, lp)
                        } else {
                            (
                                bb_final[win_lo..win_hi].to_vec(),
                                pay_origin - (win_lo as f64),
                            )
                        };
                        if local_pay >= pre_span {
                            let mf_pre = fast_matched_filter_bb(
                                &pre_bb,
                                geom.sps,
                                geom.alpha,
                                RRC_SPAN_SYM,
                            );
                            Some(sample_symbols_fractional(
                                &mf_pre,
                                local_pay - pre_span,
                                pre_len,
                                geom.sps,
                            ))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                pre_rx_syms_raw_cache = Some(raw);
            }
            if prep_idx == 0 && !notch_omegas.is_empty() {
                if pre_rx_syms_notched_cache.is_none() {
                    let notched = pre_rx_syms_raw_cache
                        .as_ref()
                        .and_then(|o| o.as_ref())
                        .map(|raw| apply_narrowband_notches(raw, &notch_omegas));
                    pre_rx_syms_notched_cache = Some(notched);
                }
                pre_rx_syms_notched_cache.as_ref().and_then(|o| o.clone())
            } else {
                pre_rx_syms_raw_cache.as_ref().and_then(|o| o.clone())
            }
        };

        // 4. Payload equalization + Type-II IR-HARQ soft-LLR combining
        let harq_codec = get_ir_harq_codec(spec.code_rate);
        let n_cw = (((hdr.payload_len as usize) + 4) * 8)
            .div_ceil(harq_codec.k_bits())
            .max(1);
        let rv = hdr.rv;
        let bits_per_cw = harq_codec.rv_bit_length(rv);
        let total_coded_bits = n_cw * bits_per_cw;
        let rv_tag = interleaver_tag_for_rv(rv);
        let (_, inv_perm) = closed_form_interleaver(total_coded_bits, rv_tag);

        let key: SoftBufKey = (hdr.callsign.clone(), hdr.seq_num, hdr.gear_id, hdr.payload_len);
        let has_existing = self.soft_buf.contains_key(&key);

        // Fast path: fresh self-decodable RV0 or RV3 tries 3-pass Turbo TV-MMSE/FDE first.
        // Preserve the best 3-pass turbo `raw_decoded_bytes` on failure so partial-burst
        // `DATA_BURST` salvage gets 3-pass BICM-ID/DD-CIR quality even when overall CRC fails.
        let mut best_turbo_fail_raw: Option<(f64, Vec<u8>)> = None;
        if (rv == 0 || rv == 3) && !has_existing {
            for (prep_idx, prep) in preps.iter().enumerate() {
                let pay_syms = &prep.all_rx_syms[pay_start..];
                let pay_isr = prep.excess_isr.as_deref().map(|r| &r[pay_start..]);
                let cir_uw = estimate_uw_cirs(
                    pay_syms,
                    n_pay_blocks,
                    pgeom.n_data,
                    pgeom.n_uw,
                    pgeom.l_pre,
                    pgeom.l_post,
                );
                let mut fast = equalize_and_decode_blocks_with_cir_and_rel(
                    pay_syms,
                    n_pay_blocks,
                    pgeom.n_data,
                    pgeom.n_uw,
                    pgeom.l_pre,
                    pgeom.l_post,
                    spec.modulation,
                    spec.code_rate,
                    n_cw,
                    rv_tag,
                    turbo_passes,
                    self.ldpc_max_iter,
                    blk_cfg.llr_clip,
                    &cir_uw,
                    pay_isr,
                );
                let mut raw_bytes = bits_to_bytes(&fast.info_bits);
                let (mut payload, mut pay_ok) =
                    unpack_payload_with_crc32(&raw_bytes, hdr.payload_len as usize);
                let eff_coh = if prep_idx == 0 && !notch_omegas.is_empty() {
                    trk_full.uw_coherence.max(prep.dop_coh)
                } else {
                    trk_full.uw_coherence
                };
                let degraded_evm = (fast.evm_db + fast.est_snr_db) > 2.0;
                let try_joint_pre25 =
                    !pay_ok || degraded_evm || (eff_coh >= 0.985 && n_pay_blocks >= 8);
                if try_joint_pre25 {
                    if let Some(pre_syms) = get_pre_rx_syms(prep_idx, eff_coh) {
                        if let Some(cir_pre) = estimate_preamble_wide_cir(
                            &pre_syms,
                            pay_syms,
                            n_pay_blocks,
                            geom.n_data,
                            geom.n_uw,
                            geom.l_pre,
                            geom.l_post,
                        ) {
                            let alt = equalize_and_decode_blocks_with_cir_and_rel(
                                pay_syms,
                                n_pay_blocks,
                                geom.n_data,
                                geom.n_uw,
                                geom.l_pre,
                                geom.l_post,
                                spec.modulation,
                                spec.code_rate,
                                n_cw,
                                rv_tag,
                                turbo_passes,
                                self.ldpc_max_iter,
                                blk_cfg.llr_clip,
                                &cir_pre,
                                pay_isr,
                            );
                            let alt_raw = bits_to_bytes(&alt.info_bits);
                            let (alt_pay, alt_ok) =
                                unpack_payload_with_crc32(&alt_raw, hdr.payload_len as usize);
                            if (alt_ok && !pay_ok)
                                || (alt_ok
                                    && pay_ok
                                    && eff_coh >= 0.985
                                    && alt.evm_db < fast.evm_db - 0.25)
                            {
                                fast = alt;
                                raw_bytes = alt_raw;
                                payload = alt_pay;
                                pay_ok = true;
                            }
                        }
                    }
                }
                if pay_ok {
                    let eq_cap = fast.eq_data.len().min(512);
                    return HarqRxResult {
                        detected: true,
                        header_ok: true,
                        payload_ok: true,
                        header: Some(hdr),
                        payload,
                        rv,
                        harq_combined: false,
                        harq_rv_count: 1,
                        next_rv_needed: 0,
                        total_cfo_hz: total_cfo,
                        sro_ppm,
                        est_snr_db: fast.est_snr_db,
                        evm_db: fast.evm_db,
                        hum_freq_hz: prep.hum_f0,
                        hum_gain_db: prep.hum_gain_db,
                        delay_spread_ms: prep.tau_rms_ms,
                        doppler_coherence: prep.dop_coh,
                        est_doppler_hz: prep.est_dop_hz,
                        ch_h_profile_db: fast.ch_h_profile_db,
                        est_noise_var: fast.est_noise_var,
                        blanked_fraction: burst_blanked_frac,
                        cw_notched_bins: if prep_idx == 0 { n_notches } else { 0 },
                        carrier_hz,
                        sync: Some(sync),
                        tracking: Some(trk_full),
                        raw_decoded_bytes: Vec::new(),
                        eq_symbols: fast.eq_data[..eq_cap].to_vec(),
                        short_sack: None,
                    };
                }
                let plen = hdr.payload_len as usize;
                let cand_raw = raw_bytes[..plen.min(raw_bytes.len())].to_vec();
                if best_turbo_fail_raw
                    .as_ref()
                    .is_none_or(|(best_evm, _)| fast.evm_db < *best_evm)
                {
                    best_turbo_fail_raw = Some((fast.evm_db, cand_raw));
                }
            }
        }

        // Soft-buffer HARQ combining path (RV0 fail, or RV1/RV2/RV3 repair). Each candidate stream
        // is combined into a copy of the soft entry; when RV0+RV1/RV2/RV3 fails Pass 0 linear EQ,
        // `decode_combined_with_turbo` runs up to `turbo_passes` iterations of Joint Multi-RV Turbo
        // Soft-IC + BICM-ID across all stored RV observations. The first candidate that passes CRC
        // wins; otherwise the candidate with the best post-EQ EVM is kept in the HARQ buffer.
        let base_entry = self.soft_buf.get(&key).cloned().unwrap_or_else(|| {
            HarqSoftEntry::new(hdr.seq_num, hdr.gear_id, hdr.payload_len, spec.code_rate, n_cw)
        });
        let plen = hdr.payload_len as usize;
        let mut chosen: Option<SoftCandidate> = None;
        for (idx, prep) in preps.iter().enumerate() {
            let pay_syms = &prep.all_rx_syms[pay_start..];
            let pay_isr = prep.excess_isr.as_deref().map(|r| &r[pay_start..]);
            let cir_uw = estimate_uw_cirs(
                pay_syms,
                n_pay_blocks,
                pgeom.n_data,
                pgeom.n_uw,
                pgeom.l_pre,
                pgeom.l_post,
            );
            let eq_uw = equalize_blocks_to_llrs_with_cir_and_rel(
                pay_syms,
                n_pay_blocks,
                pgeom.n_data,
                pgeom.n_uw,
                pgeom.l_pre,
                pgeom.l_post,
                spec.modulation,
                blk_cfg.llr_clip,
                &cir_uw,
                pay_isr,
            );
            let eff_coh = if idx == 0 && !notch_omegas.is_empty() {
                trk_full.uw_coherence.max(prep.dop_coh)
            } else {
                trk_full.uw_coherence
            };
            let mut eval_candidate = |eq: crate::equalizer::EqualizeLlrsResult,
                                      cir_used: crate::equalizer::UwCirEstimate,
                                      obs_n_data: usize,
                                      obs_n_uw: usize,
                                      obs_l_pre: usize,
                                      obs_l_post: usize,
                                      is_pre: bool|
             -> bool {
                let llrs_cw: Vec<f64> = inv_perm.iter().map(|&i| eq.llrs[i]).collect();
                let mut entry = base_entry.clone();
                entry.add_llrs(rv, &llrs_cw);
                entry.add_observation(HarqRvObservation {
                    rv,
                    rx_syms: pay_syms.to_vec(),
                    n_blocks: n_pay_blocks,
                    n_data: obs_n_data,
                    n_uw: obs_n_uw,
                    l_pre: obs_l_pre,
                    l_post: obs_l_post,
                    modulation: spec.modulation,
                    cir: cir_used,
                    excess_isr: pay_isr.map(|r| r.to_vec()),
                    init_llrs: llrs_cw,
                });
                let (info_hat, _, pay_opt) = entry.decode_combined_with_turbo(
                    self.ldpc_max_iter.max(40),
                    blk_cfg.llr_clip,
                    turbo_passes,
                    plen,
                );
                let all_dec_bytes = bits_to_bytes(&info_hat);
                let (payload, pay_ok) = match pay_opt {
                    Some(p) => (p, true),
                    None => (Vec::new(), false),
                };
                let better = match &chosen {
                    None => true,
                    Some(c) => {
                        if pay_ok {
                            !c.pay_ok
                        } else if c.pay_ok {
                            false
                        } else if is_pre && !c.is_pre {
                            eff_coh >= 0.985 && eq.evm_db < c.eq.evm_db - 0.5
                        } else {
                            eq.evm_db < c.eq.evm_db
                        }
                    }
                };
                if better {
                    chosen = Some(SoftCandidate {
                        prep_idx: idx,
                        is_pre,
                        eq,
                        entry,
                        payload,
                        pay_ok,
                        raw_dec_bytes: all_dec_bytes[..plen.min(all_dec_bytes.len())].to_vec(),
                    });
                }
                pay_ok
            };

            if eval_candidate(
                eq_uw,
                cir_uw,
                pgeom.n_data,
                pgeom.n_uw,
                pgeom.l_pre,
                pgeom.l_post,
                false,
            ) {
                break;
            }
            if let Some(pre_syms) = get_pre_rx_syms(idx, eff_coh) {
                if let Some(cir_pre) = estimate_preamble_wide_cir(
                    &pre_syms,
                    pay_syms,
                    n_pay_blocks,
                    geom.n_data,
                    geom.n_uw,
                    geom.l_pre,
                    geom.l_post,
                ) {
                    let eq_pre = equalize_blocks_to_llrs_with_cir_and_rel(
                        pay_syms,
                        n_pay_blocks,
                        geom.n_data,
                        geom.n_uw,
                        geom.l_pre,
                        geom.l_post,
                        spec.modulation,
                        blk_cfg.llr_clip,
                        &cir_pre,
                        pay_isr,
                    );
                    if eval_candidate(
                        eq_pre,
                        cir_pre,
                        geom.n_data,
                        geom.n_uw,
                        geom.l_pre,
                        geom.l_post,
                        true,
                    ) {
                        break;
                    }
                }
            }
        }
        let SoftCandidate {
            prep_idx,
            is_pre: _,
            eq,
            entry,
            payload,
            pay_ok,
            raw_dec_bytes,
        } = chosen.expect("at least one candidate stream");
        let prep = &preps[prep_idx];
        let rv_count = entry.rv_count;
        let next_rv = entry.next_requested_rv();

        if pay_ok {
            self.soft_buf.remove(&key);
            self.soft_order.retain(|k| k != &key);
        } else {
            if !self.soft_buf.contains_key(&key) {
                while self.soft_buf.len() >= self.max_harq_entries {
                    if let Some(old_k) = self.soft_order.pop_front() {
                        self.soft_buf.remove(&old_k);
                    } else {
                        break;
                    }
                }
                self.soft_order.push_back(key.clone());
            }
            self.soft_buf.insert(key, entry);
        }

        let final_raw_dec_bytes = if pay_ok {
            Vec::new()
        } else if rv_count == 1 {
            best_turbo_fail_raw
                .map(|(_, bytes)| bytes)
                .unwrap_or(raw_dec_bytes)
        } else {
            raw_dec_bytes
        };

        let eq_cap = eq.eq_data.len().min(512);
        HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: pay_ok,
            header: Some(hdr),
            payload: if pay_ok { payload } else { Vec::new() },
            rv,
            harq_combined: rv_count > 1,
            harq_rv_count: rv_count,
            next_rv_needed: if pay_ok { 0 } else { next_rv },
            total_cfo_hz: total_cfo,
            sro_ppm,
            est_snr_db: eq.est_snr_db,
            evm_db: eq.evm_db,
            hum_freq_hz: prep.hum_f0,
            hum_gain_db: prep.hum_gain_db,
            delay_spread_ms: prep.tau_rms_ms,
            doppler_coherence: prep.dop_coh,
            est_doppler_hz: prep.est_dop_hz,
            ch_h_profile_db: eq.ch_h_profile_db,
            est_noise_var: eq.est_noise_var,
            blanked_fraction: burst_blanked_frac,
            cw_notched_bins: if prep_idx == 0 { n_notches } else { 0 },
            carrier_hz,
            sync: Some(sync),
            tracking: Some(trk_full),
            raw_decoded_bytes: final_raw_dec_bytes,
            eq_symbols: eq.eq_data[..eq_cap].to_vec(),
            short_sack: None,
        }
    }

    /// Downconvert real USB-DATA audio (e.g. 48 kHz mono) -> 19.2 kHz baseband and decode.
    #[allow(clippy::too_many_arguments)]
    pub fn decode_harq_usb_audio(
        &mut self,
        audio: &[f64],
        fs_audio: f64,
        carrier_hz: f64,
        mode: DecodeMode,
        max_cfo_hz: f64,
        blanker: Option<BlankerConfig>,
        turbo_passes: usize,
    ) -> HarqRxResult {
        let bb = usb_audio_to_baseband(audio, fs_audio, carrier_hz);
        let mut res = self.decode_harq_baseband(&bb, mode, max_cfo_hz, blanker, turbo_passes, carrier_hz);
        res.carrier_hz = carrier_hz;
        res
    }

    /// Convenience default carrier (`1500 Hz`) burst encode.
    pub fn encode_harq_burst_default(
        &self,
        payload: &[u8],
        gear_id: GearId,
        callsign: &str,
        seq_num: u16,
        rv: u8,
    ) -> Result<TxBurst, PhyError> {
        self.encode_harq_burst(
            payload,
            gear_id,
            callsign,
            seq_num,
            rv,
            USB_CARRIER_HZ as f64,
            -1.5,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    #[test]
    fn expected_payload_blocks_matches_encoder_for_all_gears_and_rvs() {
        let modem = HarqPhyModem::default();
        for &len in &[0usize, 1, 49, 300, 1500] {
            let payload = vec![0xA5u8; len];
            for gear in GearId::ALL {
                for rv in 0u8..=3 {
                    let tx = match modem.encode_harq_burst_default(&payload, gear, "NT7S-1", 1, rv) {
                        Ok(tx) => tx,
                        Err(PhyError::PayloadTooLarge { .. }) => continue,
                        Err(e) => panic!("{e}"),
                    };
                    assert_eq!(
                        tx.header.n_payload_blocks as usize,
                        HarqPhyModem::expected_payload_blocks(gear, len, rv),
                        "{} rv{rv} len={len}",
                        gear.as_str()
                    );
                }
            }
        }
    }

    /// A CRC-valid header whose `payload_len` needs far more blocks than `n_payload_blocks`
    /// must be rejected, not index past the LLR buffer and panic.
    #[test]
    fn inconsistent_header_is_rejected_without_panic() {
        let modem = HarqPhyModem::default();
        let gear = GearId::G4;
        let spec = gear_spec(gear);
        let geom = mode_geom(spec.narrow_mode);
        let n_pay_blocks = 2usize;
        let pts = &get_constellation(spec.modulation).points;
        // Pseudo-random (non-periodic) payload symbols so the payload doesn't look like sync.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let pay_syms: Vec<Complex64> = (0..n_pay_blocks * geom.n_data)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                pts[((state >> 33) as usize) % pts.len()]
            })
            .collect();

        for rv in [0u8, 1] {
            let hdr = BurstHeader {
                gear_id: gear,
                narrow_mode: spec.narrow_mode,
                n_payload_blocks: n_pay_blocks as u8,
                payload_len: 2000,
                callsign: "NT7S-7".to_owned(),
                seq_num: 42,
                version: L1_WIRE_VERSION,
                rv,
                is_beacon: false,
                beacon: None,
            };
            assert!(HarqPhyModem::expected_payload_blocks(gear, 2000, rv) > n_pay_blocks);
            let tx = modem
                .assemble_burst(hdr, &pay_syms, USB_CARRIER_HZ as f64, -1.5)
                .unwrap();
            let mut rx = vec![Complex64::new(0.0, 0.0); 2400];
            rx.extend_from_slice(&tx.baseband_iq);
            rx.extend(std::iter::repeat_n(Complex64::new(0.0, 0.0), 2400));

            let mut dec = HarqPhyModem::default();
            let res =
                dec.decode_harq_baseband(&rx, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
            assert!(res.detected, "rv{rv}: burst not detected");
            assert!(!res.header_ok && !res.payload_ok && res.header.is_none(), "rv{rv}");
            assert!(dec.soft_buf.is_empty(), "rv{rv}: malformed header must not touch HARQ buffer");
        }
    }

    /// Deterministic xorshift-based payload / Gaussian noise helpers for the notch tests.
    struct TestRng(u64);
    impl TestRng {
        fn next_u64(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn uniform(&mut self) -> f64 {
            ((self.next_u64() >> 11) as f64 + 0.5) / (1u64 << 53) as f64
        }
        fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| (self.next_u64() & 0xFF) as u8).collect()
        }
        fn gauss(&mut self) -> f64 {
            let (u1, u2) = (self.uniform(), self.uniform());
            (-2.0 * u1.ln()).sqrt() * (TAU * u2).cos()
        }
    }

    /// Pad a burst with silence and add AWGN at `snr_db` in the 2400 Hz signal bandwidth
    /// (`None` = noiseless) plus an optional CW tone `(offset_hz, amplitude re. RMS signal)`.
    fn channel(iq: &[Complex64], snr_db: Option<f64>, tone: Option<(f64, f64)>, rng: &mut TestRng) -> Vec<Complex64> {
        let mut rx = vec![Complex64::new(0.0, 0.0); 2400];
        rx.extend_from_slice(iq);
        rx.extend(std::iter::repeat_n(Complex64::new(0.0, 0.0), 2400));
        let p_sig = iq.iter().map(|z| z.norm_sqr()).sum::<f64>() / iq.len() as f64;
        if let Some(snr) = snr_db {
            let var = p_sig * (BASEBAND_FS_HZ as f64 / 2400.0) / 10f64.powf(snr / 10.0);
            let sd = (var / 2.0).sqrt();
            for z in rx.iter_mut() {
                *z += Complex64::new(rng.gauss() * sd, rng.gauss() * sd);
            }
        }
        if let Some((f, amp)) = tone {
            let a = amp * p_sig.sqrt();
            for (i, z) in rx.iter_mut().enumerate() {
                let ph = TAU * f * i as f64 / BASEBAND_FS_HZ as f64;
                *z += Complex64::new(ph.cos(), ph.sin()) * a;
            }
        }
        rx
    }

    /// Low-entropy payloads (long runs of identical bytes; no TX scrambler) put a spectral line
    /// in the symbol stream that the CW notcher mistakes for QRM. Decoding must fall back to the
    /// un-notched stream instead of failing every RV at G3+.
    #[test]
    fn low_entropy_payloads_decode_despite_cw_notcher_false_trigger() {
        let modem = HarqPhyModem::default();
        let mut rng = TestRng(0x1234_5678_9ABC_DEF1);
        let mut half_zero = vec![0u8; 300];
        half_zero.extend(rng.bytes(300));
        for gear in [GearId::G3, GearId::G4, GearId::G7] {
            for (name, payload) in [("zeros", vec![0u8; 600]), ("ff", vec![0xFFu8; 600]), ("half-zero", half_zero.clone())] {
                let tx = modem.encode_harq_burst_default(&payload, gear, "NT7S", 7, 0).unwrap();
                let rx = channel(&tx.baseband_iq, Some(32.0), None, &mut rng);
                let mut dec = HarqPhyModem::default();
                let res = dec.decode_harq_baseband(&rx, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
                assert!(res.header_ok, "{} {name}: header", gear.as_str());
                assert!(res.payload_ok, "{} {name}: low-entropy payload must decode", gear.as_str());
                assert_eq!(res.payload, payload);
            }
        }

        // Soft-combining path: an RV0 of an all-zero payload below G7 threshold fails, then RV1
        // must combine and decode even though the notcher fires on both.
        let payload = vec![0u8; 600];
        let rv0 = modem.encode_harq_burst_default(&payload, GearId::G7, "NT7S", 9, 0).unwrap();
        let rv1 = modem.encode_harq_burst_default(&payload, GearId::G7, "NT7S", 9, 1).unwrap();
        let mut dec = HarqPhyModem::default();
        let r0 = dec.decode_harq_baseband(&channel(&rv0.baseband_iq, Some(20.0), None, &mut rng), DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(r0.header_ok && !r0.payload_ok, "RV0 at 20 dB should fail G7");
        let r1 = dec.decode_harq_baseband(&channel(&rv1.baseband_iq, Some(22.0), None, &mut rng), DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(r1.payload_ok && r1.harq_combined, "RV0+RV1 soft combine must decode");
        assert_eq!(r1.payload, payload);
        assert!(dec.soft_buf.is_empty());
    }

    /// The fallback must not cost the notcher its real job: a strong in-band CW carrier.
    #[test]
    fn cw_notcher_still_rescues_random_payload_under_strong_carrier() {
        let modem = HarqPhyModem::default();
        let mut rng = TestRng(0x0BAD_F00D_DEAD_BEEF);
        let payload = rng.bytes(400);
        let tx = modem.encode_harq_burst_default(&payload, GearId::G4, "NT7S", 3, 0).unwrap();
        let rx = channel(&tx.baseband_iq, Some(28.0), Some((500.0, 2.0)), &mut rng);
        let mut dec = HarqPhyModem::default();
        let res = dec.decode_harq_baseband(&rx, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(res.payload_ok, "G4 under a +6 dB CW carrier must still decode via the notcher");
        assert_eq!(res.payload, payload);
    }

    #[test]
    fn clear_harq_entry_normalizes_callsign_consistently() {
        let mut modem = HarqPhyModem::default();
        let k1: SoftBufKey = ("NT7S-7".to_owned(), 10, GearId::G4, 49);
        let k2: SoftBufKey = ("NT7S-7".to_owned(), 11, GearId::G4, 49);
        modem.soft_buf.insert(
            k1.clone(),
            HarqSoftEntry::new(10, GearId::G4, 49, CodeRate::R3_4, 1),
        );
        modem.soft_order.push_back(k1.clone());
        modem.soft_buf.insert(
            k2.clone(),
            HarqSoftEntry::new(11, GearId::G4, 49, CodeRate::R3_4, 1),
        );
        modem.soft_order.push_back(k2.clone());

        modem.clear_harq_entry("  nt7s-7 ", 10);
        assert!(!modem.soft_buf.contains_key(&k1));
        assert!(modem.soft_buf.contains_key(&k2));
        assert_eq!(modem.soft_order.len(), 1);

        modem.clear_peer_entries(" nt7s-7");
        assert!(modem.soft_buf.is_empty());
        assert!(modem.soft_order.is_empty());
    }

    /// Issue #113 (`10_N3` on-air failure): a mid-burst frequency step (-1.83 Hz at t=1.85 s after
    /// preamble) leaves a steady ~-35 deg/block phase rotation across the N3 payload. Using complex
    /// magnitude for UW coherence misclassified that rotation as static (`coh = 0.999`) and averaged
    /// 6 rotating blocks together, wrecking EVM to -3 dB. Using `Re(sum)` fixes it cleanly.
    #[test]
    fn mid_burst_cfo_step_narrow_n3_decodes_cleanly() {
        let modem = HarqPhyModem::default();
        let mut rng = TestRng(0x1130_0001_CAFE_BABE);
        let payload = rng.bytes(73);
        let tx = modem
            .encode_harq_burst_default(&payload, GearId::N3, "HB9AK-13", 58415, 0)
            .unwrap();
        let fs = modem.fs_bb;
        let pre_len = lfsr_preamble_symbols(true).len();
        let geom = mode_geom(true);
        // Step -1.83 Hz at 1.85 s after payload_start (halfway through the 2.4 s narrow header,
        // matching the exact HB9BRJ 10_N3 on-air recording).
        let step_idx = pre_len * geom.sps + (1.85 * fs).round() as usize;
        let mut stepped = tx.baseband_iq.clone();
        for (i, s) in stepped.iter_mut().enumerate() {
            if i >= step_idx {
                let dt = ((i - step_idx) as f64) / fs;
                let ang = 2.0 * std::f64::consts::PI * (-1.83) * dt;
                *s *= Complex64::new(ang.cos(), ang.sin());
            }
        }
        // Add 22.0 dB AWGN in the 400 Hz narrowband signal bandwidth (matching Python test).
        let mut rx = vec![Complex64::new(0.0, 0.0); 2400];
        rx.extend_from_slice(&stepped);
        rx.extend(std::iter::repeat_n(Complex64::new(0.0, 0.0), 2400));
        let p_sig = stepped.iter().map(|z| z.norm_sqr()).sum::<f64>() / stepped.len() as f64;
        let var = p_sig * (fs / geom.baud) / 10f64.powf(22.0 / 10.0);
        let sd = (var / 2.0).sqrt();
        for z in rx.iter_mut() {
            *z += Complex64::new(rng.gauss() * sd, rng.gauss() * sd);
        }
        let mut dec = HarqPhyModem::default();
        let res = dec.decode_harq_baseband(
            &rx,
            DecodeMode::Narrow,
            250.0,
            None,
            3,
            USB_CARRIER_HZ as f64,
        );
        assert!(
            res.header_ok && res.payload_ok,
            "N3 with -1.83 Hz mid-burst CFO step must decode (evm={:.2} dB)",
            res.evm_db
        );
        assert_eq!(res.payload, payload);
        assert!(
            res.evm_db < -14.0,
            "expected clean TV-MMSE EVM < -14 dB, got {:.2} dB",
            res.evm_db
        );
    }

    /// Issue #113 (`06_G4`..`09_G4` on-air failures): a sharp ~2.4 kHz SSB transceiver filter rings
    /// causally past the 15-tap UW horizon (`l_post = 11`, +4.58 ms), hitting a -9.4 dB EVM wall
    /// even noiseless under 15-tap UW FDE. The 25-tap preamble-aided CIR fallback (`PRE25+g_k`)
    /// equalizes the ringing tail cleanly for both RV0 fast-path and HARQ soft-combining.
    #[test]
    fn sharp_2400hz_ssb_filter_g4_decodes_via_preamble_cir() {
        // Measured CIR taps (lags -3..+15 at 2400 Bd) from HB9AK-13's ~2.4 kHz SSB filter.
        const TAPS: &[(isize, f64, f64)] = &[
            (-3, 0.00026, -9.6),
            (-2, 0.00073, -69.9),
            (-1, 0.00318, -69.3),
            (0, 0.00673, -81.6),
            (1, 0.00089, -67.0),
            (2, 0.00334, 91.1),
            (3, 0.00284, -85.2),
            (4, 0.00138, 95.5),
            (5, 0.00025, -103.2),
            (6, 0.00039, -125.2),
            (7, 0.00086, 72.1),
            (8, 0.00104, -86.1),
            (9, 0.00077, 93.4),
            (10, 0.00091, -99.0),
            (11, 0.00090, 87.1),
            (12, 0.00061, -84.3),
            (13, 0.00054, 106.3),
            (14, 0.00061, -58.3),
            (15, 0.00078, 113.6),
        ];
        let sps = mode_geom(false).sps as isize;
        let inv_norm = 1.0
            / TAPS
                .iter()
                .map(|t| t.1 * t.1)
                .sum::<f64>()
                .sqrt();
        let apply_filter = |x: &[Complex64]| -> Vec<Complex64> {
            let mut y = vec![Complex64::new(0.0, 0.0); x.len() + (16 * sps as usize)];
            for (n, out) in y.iter_mut().enumerate() {
                let mut acc = Complex64::new(0.0, 0.0);
                for &(lag, mag, deg) in TAPS {
                    let src = (n as isize) - lag * sps;
                    if src >= 0 && (src as usize) < x.len() {
                        acc += Complex64::from_polar(mag * inv_norm, deg.to_radians())
                            * x[src as usize];
                    }
                }
                *out = acc;
            }
            y
        };

        let modem = HarqPhyModem::default();
        let mut rng = TestRng(0x1130_0002_DEAD_C0DE);
        let payload = rng.bytes(1200);
        let tx = modem
            .encode_harq_burst_default(&payload, GearId::G4, "HB9AK-13", 58409, 0)
            .unwrap();
        let filtered = apply_filter(&tx.baseband_iq);

        // 1. Noiseless: previously failed at -9.4 dB wall; must decode with < -25 dB EVM.
        let rx_clean = channel(&filtered, None, None, &mut rng);
        let mut dec = HarqPhyModem::default();
        let r_clean = dec.decode_harq_baseband(
            &rx_clean,
            DecodeMode::Wide,
            250.0,
            None,
            3,
            USB_CARRIER_HZ as f64,
        );
        assert!(
            r_clean.payload_ok,
            "noiseless G4 through sharp 2.4 kHz SSB filter must decode (evm={:.2} dB)",
            r_clean.evm_db
        );
        assert_eq!(r_clean.payload, payload);
        assert!(
            r_clean.evm_db < -25.0,
            "expected noiseless PRE25 EVM < -25 dB, got {:.2} dB",
            r_clean.evm_db
        );

        // 2. +16 dB SNR: previously failed at -9.4 dB wall; must decode cleanly on RV0.
        let rx_16 = channel(&filtered, Some(16.0), None, &mut rng);
        let mut dec2 = HarqPhyModem::default();
        let r_16 = dec2.decode_harq_baseband(
            &rx_16,
            DecodeMode::Wide,
            250.0,
            None,
            3,
            USB_CARRIER_HZ as f64,
        );
        assert!(
            r_16.payload_ok,
            "+16 dB G4 through sharp 2.4 kHz SSB filter must decode (evm={:.2} dB)",
            r_16.evm_db
        );
        assert_eq!(r_16.payload, payload);

        // 3. Post-preamble AGC drop (0.15x = -16.5 dB on payload) at +16 dB SNR:
        //    must decode and preserve realistic est_snr_db (not collapse via unscaled nv_pre).
        let pre_samples = lfsr_preamble_symbols(false).len() * (sps as usize);
        let mut agc_sig = filtered.clone();
        for s in agc_sig.iter_mut().skip(pre_samples) {
            *s *= 0.15;
        }
        let p_pre = filtered[..pre_samples]
            .iter()
            .map(|z| z.norm_sqr())
            .sum::<f64>()
            / (pre_samples as f64);
        let sd_pre = (p_pre * (modem.fs_bb / 2400.0) / 10f64.powf(16.0 / 10.0) / 2.0).sqrt();
        let mut rx_agc = vec![Complex64::new(0.0, 0.0); 2400];
        rx_agc.extend_from_slice(&agc_sig);
        rx_agc.extend(std::iter::repeat_n(Complex64::new(0.0, 0.0), 2400));
        for (i, z) in rx_agc.iter_mut().enumerate() {
            let sd = if i >= 2400 + pre_samples {
                sd_pre * 0.15
            } else {
                sd_pre
            };
            *z += Complex64::new(rng.gauss() * sd, rng.gauss() * sd);
        }
        let mut dec_agc = HarqPhyModem::default();
        let r_agc = dec_agc.decode_harq_baseband(
            &rx_agc,
            DecodeMode::Wide,
            250.0,
            None,
            3,
            USB_CARRIER_HZ as f64,
        );
        assert!(
            r_agc.payload_ok,
            "AGC-drop +16 dB G4 through sharp 2.4 kHz filter must decode (evm={:.2} dB)",
            r_agc.evm_db
        );
        assert_eq!(r_agc.payload, payload);
        assert!(
            r_agc.est_snr_db > 11.5,
            "AGC-drop est_snr_db must not collapse, got {:.2} dB",
            r_agc.est_snr_db
        );

        // 4. Sharp 2.4 kHz SSB filter + strong +6 dB CW carrier at +500 Hz:
        //    notch transfer function must be applied to pre_rx_syms so PRE25 rescues cleanly.
        let rx_cw = channel(&filtered, None, Some((500.0, 2.0)), &mut rng);
        let mut dec_cw = HarqPhyModem::default();
        let r_cw = dec_cw.decode_harq_baseband(
            &rx_cw,
            DecodeMode::Wide,
            250.0,
            None,
            3,
            USB_CARRIER_HZ as f64,
        );
        assert!(
            r_cw.payload_ok && r_cw.cw_notched_bins >= 1,
            "HB9AK G4 + CW QRM must decode via notched PRE25 (ok={}, notches={}, evm={:.2} dB)",
            r_cw.payload_ok,
            r_cw.cw_notched_bins,
            r_cw.evm_db
        );
        assert_eq!(r_cw.payload, payload);

        // 5. Sharp 2.4 kHz SSB filter + +150 ppm SRO: local SRO+CFO-aligned preamble extraction
        //    keeps noiseless EVM < -28 dB (previously degraded to ~-25 dB).
        let sro_sig = resample_fractional_sro(&filtered, 1.0 + 150e-6);
        let rx_sro = channel(&sro_sig, None, None, &mut rng);
        let mut dec_sro = HarqPhyModem::default();
        let r_sro = dec_sro.decode_harq_baseband(
            &rx_sro,
            DecodeMode::Wide,
            250.0,
            None,
            3,
            USB_CARRIER_HZ as f64,
        );
        assert!(
            r_sro.payload_ok && r_sro.evm_db < -28.0,
            "HB9AK G4 + 150 ppm SRO must decode with EVM < -28 dB (ok={}, evm={:.2} dB)",
            r_sro.payload_ok,
            r_sro.evm_db
        );
        assert_eq!(r_sro.payload, payload);

        // 6. HARQ RV0-fail -> RV1 soft-combining through sharp 2.4 kHz SSB filter at +9.5 dB SNR.
        let tx_rv0 = modem
            .encode_harq_burst_default(&payload, GearId::G4, "HB9AK-13", 58411, 0)
            .unwrap();
        let tx_rv1 = modem
            .encode_harq_burst_default(&payload, GearId::G4, "HB9AK-13", 58411, 1)
            .unwrap();
        let filt_rv0 = apply_filter(&tx_rv0.baseband_iq);
        let filt_rv1 = apply_filter(&tx_rv1.baseband_iq);
        let rx_rv0 = channel(&filt_rv0, Some(9.5), None, &mut rng);
        let rx_rv1 = channel(&filt_rv1, Some(9.5), None, &mut rng);
        let mut dec_harq = HarqPhyModem::default();
        let r0 = dec_harq.decode_harq_baseband(
            &rx_rv0,
            DecodeMode::Wide,
            250.0,
            None,
            3,
            USB_CARRIER_HZ as f64,
        );
        assert!(
            r0.header_ok && !r0.payload_ok,
            "expected RV0 at +9.5 dB on HB9AK G4 to fail CRC and seed HARQ buffer"
        );
        let r1 = dec_harq.decode_harq_baseband(
            &rx_rv1,
            DecodeMode::Wide,
            250.0,
            None,
            3,
            USB_CARRIER_HZ as f64,
        );
        assert!(
            r1.payload_ok && r1.harq_combined,
            "RV0 + RV1 HARQ soft-combining through sharp 2.4 kHz filter must decode via PRE25 (ok={}, combined={}, evm={:.2} dB)",
            r1.payload_ok,
            r1.harq_combined,
            r1.evm_db
        );
        assert_eq!(r1.payload, payload);
    }

    #[test]
    fn short_sack_pack_unpack_and_waveform_round_trip() {
        let modem = HarqPhyModem::default();
        let mut dec = HarqPhyModem::default();
        let mut rng = TestRng(0x55AA_1234_9876_CAFE);

        // 1. Pack / unpack round-trip across all 16 4-bit ShortSack GearIds + CRC-24Q corruption rejection.
        //    (Wide-only v0.7 `G1H` is never valid in a 500 Hz narrow Short-SACK and maps defensively to `G1`.)
        for (i, g) in GearId::ALL.iter().copied().filter(|&g| g != GearId::G1H).enumerate() {
            let ss = ShortSack {
                session_id: 0x1234 ^ (i as u16 * 37),
                ack_seq: 0x0555 + i as u16,
                ok: i % 2 == 0,
                next_rv: (i as u8) & 3,
                sub_count: (i as u8) % 9,
                ack_bitmap: (i as u8).wrapping_mul(17),
                rec_gear: g,
                snr_db: Some(-10.0 + (i as f64) * 2.5),
                evm_db: Some(-25.5 + (i as f64) * 1.5),
                robust_bpsk: i % 3 == 0,
            };
            let packed = pack_short_sack(&ss);
            let unpacked = unpack_short_sack(&packed)
                .expect("valid ShortSack must unpack");
            assert_eq!(unpacked.session_id, ss.session_id);
            assert_eq!(unpacked.ack_seq, ss.ack_seq);
            assert_eq!(unpacked.ok, ss.ok);
            assert_eq!(unpacked.next_rv, ss.next_rv);
            assert_eq!(unpacked.sub_count, ss.sub_count);
            assert_eq!(unpacked.ack_bitmap, ss.ack_bitmap);
            assert_eq!(unpacked.rec_gear, ss.rec_gear);
            assert_eq!(unpacked.robust_bpsk, ss.robust_bpsk);
            assert!((unpacked.snr_db.unwrap() - ss.snr_db.unwrap()).abs() <= 0.51);
            assert!((unpacked.evm_db.unwrap() - ss.evm_db.unwrap()).abs() <= 0.51);

            // Flipping any byte must fail CRC-24Q.
            let mut bad = packed;
            bad[i % crate::SHORT_SACK_BYTES] ^= 0x04;
            assert!(
                unpack_short_sack(&bad).is_none(),
                "corrupted ShortSack must be rejected by CRC-24Q"
            );
        }

        // 2. Over-the-air baseband round-trip for both Fast QPSK (1.48 s) & Robust pi/2-BPSK (1.88 s)
        //    under AWGN + CFO.
        for (robust, snr_2500_db, max_dur_sec) in [(false, -3.0, 1.55), (true, -6.0, 1.95)] {
            let ss = ShortSack {
                session_id: 0xBEEF,
                ack_seq: 421,
                ok: !robust,
                next_rv: if robust { 1 } else { 0 },
                sub_count: 6,
                ack_bitmap: if robust { 0b0010_1101 } else { 0 },
                rec_gear: if robust { GearId::N0 } else { GearId::N2H },
                snr_db: Some(if robust { 2.5 } else { 14.0 }),
                evm_db: Some(if robust { -4.0 } else { -16.5 }),
                robust_bpsk: robust,
            };
            let tx = modem.encode_narrow_short_sack(&ss, USB_CARRIER_HZ as f64, -1.5);
            assert!(
                tx.duration_sec <= max_dur_sec,
                "ShortSack robust={robust} duration {:.3}s > {max_dur_sec:.2}s",
                tx.duration_sec
            );
            // Apply +18.5 Hz CFO + AWGN (scaled to 2400 Hz BW).
            let mut noisy = channel(&tx.baseband_iq, Some(snr_2500_db), None, &mut rng);
            for (k, z) in noisy.iter_mut().enumerate() {
                let ph = TAU * 18.5 * (k as f64) / (BASEBAND_FS_HZ as f64);
                *z *= Complex64::new(ph.cos(), ph.sin());
            }
            let rx = dec.decode_harq_baseband(
                &noisy,
                DecodeMode::Narrow,
                250.0,
                None,
                3,
                USB_CARRIER_HZ as f64,
            );
            assert!(rx.detected && rx.header_ok && rx.payload_ok, "robust={robust}");
            let got = rx.short_sack.expect("must decode ShortSack");
            assert_eq!(got.session_id, ss.session_id);
            assert_eq!(got.ack_seq, ss.ack_seq);
            assert_eq!(got.ok, ss.ok);
            assert_eq!(got.next_rv, ss.next_rv);
            assert_eq!(got.sub_count, ss.sub_count);
            assert_eq!(got.ack_bitmap, ss.ack_bitmap);
            assert_eq!(got.rec_gear, ss.rec_gear);
            assert_eq!(got.robust_bpsk, robust);
        }

        // 3. Long (>= 3.1 s) capture containing a Short-SACK falls through Step 2 and MUST NOT
        //    pollute the Chase header-combining buffer (`hdr_soft_buf`).
        let ss_long = ShortSack {
            session_id: 0x3344,
            ack_seq: 99,
            ok: true,
            next_rv: 0,
            sub_count: 2,
            ack_bitmap: 0,
            rec_gear: GearId::N1H,
            snr_db: Some(12.0),
            evm_db: Some(-14.0),
            robust_bpsk: false,
        };
        let tx_ss = modem.encode_narrow_short_sack(&ss_long, USB_CARRIER_HZ as f64, -1.5);
        let mut padded = vec![Complex64::new(0.0, 0.0); 2400];
        padded.extend_from_slice(&tx_ss.baseband_iq);
        // Extend beyond 24 header blocks (~3.1 s = ~60,000 baseband samples) to force Step-2 fallback.
        padded.extend(std::iter::repeat_n(Complex64::new(0.0, 0.0), 48_000));
        let mut dec_clean = HarqPhyModem::default();
        assert!(dec_clean.hdr_soft_buf.is_empty());
        let rx_fb = dec_clean.decode_harq_baseband(
            &padded,
            DecodeMode::Narrow,
            250.0,
            None,
            3,
            USB_CARRIER_HZ as f64,
        );
        assert_eq!(
            rx_fb.short_sack.expect("Step-2 fallback must decode ShortSack").session_id,
            0x3344
        );
        assert!(
            dec_clean.hdr_soft_buf.is_empty(),
            "Step-2 Short-SACK fallback must roll back hdr_soft_buf to avoid Chase contamination"
        );
    }

    #[test]
    fn narrow_v2_gears_encode_decode_and_harq_combine_within_500hz_mask() {
        let modem = HarqPhyModem::default();
        let mut rng = TestRng(0xCAFE_BABE_1357_2468);
        for (gear, pay_len, snr_2500_db) in [
            (GearId::N0, 140usize, 0.0f64),
            (GearId::N1H, 220, 6.0),
            (GearId::N2H, 300, 10.0),
            (GearId::N4, 380, 14.0),
            (GearId::N5, 480, 19.0),
        ] {
            let payload = rng.bytes(pay_len);
            let tx0 = modem
                .encode_harq_burst_default(&payload, gear, "NT7S", 77, 0)
                .unwrap();
            assert!(tx0.header.narrow_mode, "{gear:?} must be narrow_mode");
            let rx_iq = channel(&tx0.baseband_iq, Some(snr_2500_db), None, &mut rng);
            let mut dec = HarqPhyModem::default();
            let res = dec.decode_harq_baseband(
                &rx_iq,
                DecodeMode::Narrow,
                250.0,
                None,
                3,
                USB_CARRIER_HZ as f64,
            );
            assert!(
                res.detected && res.header_ok && res.payload_ok,
                "{:?} failed RV0 decode at {snr_2500_db:+.1} dB",
                gear
            );
            assert_eq!(res.payload, payload);
        }

        // Verify IR-HARQ RV0+RV1 soft combining on split-geometry Phase B gear (N2H, 40/16).
        let payload = rng.bytes(300);
        let tx0 = modem
            .encode_harq_burst_default(&payload, GearId::N2H, "K5PO", 91, 0)
            .unwrap();
        let tx1 = modem
            .encode_harq_burst_default(&payload, GearId::N2H, "K5PO", 91, 1)
            .unwrap();
        // Low SNR (+0.5 dB in 2400 Hz BW = +8.3 dB narrow) where N2H RV0 alone fails CRC,
        // then RV1 soft-combines cleanly.
        let mut dec = HarqPhyModem::default();
        let iq0 = channel(&tx0.baseband_iq, Some(0.5), None, &mut rng);
        let r0 = dec.decode_harq_baseband(&iq0, DecodeMode::Narrow, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(r0.header_ok && !r0.payload_ok, "expected N2H RV0 at +0.5 dB to seed HARQ");
        let iq1 = channel(&tx1.baseband_iq, Some(0.5), None, &mut rng);
        let r1 = dec.decode_harq_baseband(&iq1, DecodeMode::Narrow, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(
            r1.payload_ok && r1.harq_combined && r1.payload == payload,
            "N2H RV0+RV1 must soft-combine cleanly"
        );
    }

    #[test]
    fn long_wide_burst_tracks_120ppm_sro_and_preserves_unshrunk_h_profile() {
        let modem = HarqPhyModem::default();
        let mut rng = TestRng(0x2026_0602_CAFE_0001);
        // 10-subframe G7 payload (~10.9 KiB, ~8.6 s burst) at +120 ppm SRO (~2.5 symbols cumulative
        // drift across the burst, which previously walked out of the fixed +/-1.5 symbol UW window).
        let payload = rng.bytes(10_800);
        let tx = modem
            .encode_harq_burst_default(&payload, GearId::G7, "HB9AUR", 12, 0)
            .unwrap();
        assert!(tx.duration_sec > 8.0, "expected >8 s G7 burst, got {:.2}s", tx.duration_sec);

        // Apply +120 ppm SRO via linear interpolation + pad + 26 dB AWGN
        let ratio = 1.0 + 120e-6;
        let out_len = ((tx.baseband_iq.len() as f64) / ratio).floor() as usize;
        let mut resampled = Vec::with_capacity(out_len);
        for i in 0..out_len {
            let pos = (i as f64) * ratio;
            let idx = pos.floor() as usize;
            let frac = pos - (idx as f64);
            let s0 = tx.baseband_iq[idx.min(tx.baseband_iq.len() - 1)];
            let s1 = tx.baseband_iq[(idx + 1).min(tx.baseband_iq.len() - 1)];
            resampled.push(s0 * (1.0 - frac) + s1 * frac);
        }
        let rx_iq = channel(&resampled, Some(26.0), None, &mut rng);
        let mut dec = HarqPhyModem::default();
        let res = dec.decode_harq_baseband(
            &rx_iq,
            DecodeMode::Wide,
            250.0,
            None,
            3,
            USB_CARRIER_HZ as f64,
        );
        assert!(
            res.detected && res.header_ok && res.payload_ok,
            "10-subframe G7 burst at +120 ppm SRO must decode cleanly (snr={:.1}, evm={:.1}, sro={:.1})",
            res.est_snr_db,
            res.evm_db,
            res.sro_ppm
        );
        assert_eq!(res.payload, payload);
        // Sampling tx at step (1 + 120e-6) compresses duration -> -120 ppm received SRO.
        assert!(
            (res.sro_ppm + 120.0).abs() < 15.0,
            "expected ~-120 ppm SRO tracking, got {:.1} ppm",
            res.sro_ppm
        );
        assert_eq!(res.ch_h_profile_db.len(), 16);
        let center_lo = res.ch_h_profile_db[4..12].iter().copied().fold(f32::INFINITY, f32::min);
        let center_hi = res.ch_h_profile_db[4..12].iter().copied().fold(f32::NEG_INFINITY, f32::max);
        assert!(
            (center_hi - center_lo) < 2.0,
            "flat AWGN un-shrunk center h_profile_db span should be <2 dB, got {:?}",
            res.ch_h_profile_db
        );
    }

    #[test]
    fn harq_multi_rv_turbo_soft_ic_rescues_marginal_16apsk_multipath() {
        // Construct a harsh 2-path equal-power multipath channel (0 ms + 2.5 ms = 48 bb samples)
        // where G4 (16-APSK R3/4) RV0+RV1 sits right in the marginal waterfall region: 1-pass
        // linear HARQ combining (`turbo_passes = 1`) fails on several seeds while 3-pass Joint
        // Multi-RV Turbo Soft-IC + BICM-ID (`turbo_passes = 3`) rescues them.
        let modem = HarqPhyModem::default();
        let mut rng = TestRng(0x2026_0701_16A5_0001);
        let payload = rng.bytes(420);
        let tx0 = modem
            .encode_harq_burst_default(&payload, GearId::G4, "NT7S", 55, 0)
            .unwrap();
        let tx1 = modem
            .encode_harq_burst_default(&payload, GearId::G4, "NT7S", 55, 1)
            .unwrap();

        let apply_2path = |sig: &[Complex64], delay_samp: usize, phase_rad: f64| -> Vec<Complex64> {
            let amp = std::f64::consts::FRAC_1_SQRT_2;
            let g0 = Complex64::new(amp, 0.0);
            let g1 = Complex64::new(amp * phase_rad.cos(), amp * phase_rad.sin());
            let mut out = vec![Complex64::new(0.0, 0.0); sig.len() + delay_samp];
            for (i, &s) in sig.iter().enumerate() {
                out[i] += s * g0;
                out[i + delay_samp] += s * g1;
            }
            out
        };

        let mut ok_linear = 0usize;
        let mut ok_turbo = 0usize;
        let mut rv0_failed_both = 0usize;
        for seed in 0..16u64 {
            let ph0 = 0.6 + 0.37 * (seed as f64);
            let ph1 = 1.9 + 0.51 * (seed as f64);
            let mp0 = apply_2path(&tx0.baseband_iq, 48, ph0);
            let mp1 = apply_2path(&tx1.baseband_iq, 48, ph1);
            let mut r_ch = TestRng(0xA5A5_0000_0001 + seed * 9973);
            let iq0 = channel(&mp0, Some(13.0), None, &mut r_ch);
            let iq1 = channel(&mp1, Some(13.0), None, &mut r_ch);

            // Baseline: 1-pass linear HARQ (`turbo_passes = 1`)
            let mut dec1 = HarqPhyModem::default();
            let a0 = dec1.decode_harq_baseband(&iq0, DecodeMode::Wide, 250.0, None, 1, USB_CARRIER_HZ as f64);
            if a0.payload_ok {
                continue;
            }
            let a1 = dec1.decode_harq_baseband(&iq1, DecodeMode::Wide, 250.0, None, 1, USB_CARRIER_HZ as f64);

            // PR 1: 3-pass Joint Multi-RV Turbo Soft-IC + BICM-ID (`turbo_passes = 3`)
            let mut dec3 = HarqPhyModem::default();
            let b0 = dec3.decode_harq_baseband(&iq0, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
            if b0.payload_ok {
                continue;
            }
            let b1 = dec3.decode_harq_baseband(&iq1, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);

            rv0_failed_both += 1;
            if a1.payload_ok && a1.payload == payload {
                ok_linear += 1;
            }
            if b1.payload_ok && b1.payload == payload {
                ok_turbo += 1;
            }
        }
        assert!(
            rv0_failed_both >= 6,
            "test setup should exercise HARQ combining (only {rv0_failed_both} RV0 failures)"
        );
        assert!(
            ok_turbo > ok_linear,
            "Joint Multi-RV Turbo Soft-IC must rescue more G4 multipath RV0+RV1 bursts than 1-pass linear HARQ (turbo={ok_turbo}/{rv0_failed_both}, linear={ok_linear}/{rv0_failed_both})"
        );
    }

    #[test]
    fn qrn_erasure_aware_llrs_rescue_32apsk_under_zero_blanked_lightning_crashes() {
        // Inject repeated 24-sample (1.25 ms = 3 symbol) impulsive lightning crashes into a G5
        // (32-APSK R3/4) burst at 18 dB SNR so InterpBlank zero-blanks ~7% of payload symbols.
        // Without erasure weighting, zero-blanked symbols (`0+0j`) inject high-confidence bogus
        // inner-ring LLRs into the 32-APSK demapper; with exact `excess_isr` variance inflation,
        // they become soft erasures and LDPC recovers the frame.
        let modem = HarqPhyModem::default();
        let mut rng = TestRng(0x2026_0701_57A7_0002);
        let payload = rng.bytes(520);
        let tx = modem
            .encode_harq_burst_default(&payload, GearId::G5, "W7AW", 71, 0)
            .unwrap();

        let mut rx_iq = channel(&tx.baseband_iq, Some(18.0), None, &mut rng);
        // Inject 32 zero-blank-triggering 24-sample lightning crashes across the payload region
        // (keeping the preamble & header clean so we isolate payload equalization/demapping).
        let pay_bb_start = 1500 + (256 + 32 + 6 * 128) * 8;
        let pay_bb_end = rx_iq.len().saturating_sub(1600);
        let n_crashes = 32usize;
        let stride = ((pay_bb_end - pay_bb_start) / n_crashes).max(48);
        for c_idx in 0..n_crashes {
            let pos = pay_bb_start + 24 + c_idx * stride;
            for k in 0..24 {
                if pos + k < rx_iq.len() {
                    let sign = if (k + c_idx) % 2 == 0 { 1.0 } else { -1.0 };
                    rx_iq[pos + k] += Complex64::new(35.0 * sign, -35.0 * sign);
                }
            }
        }

        // Verify full modem decode succeeds with erasure-aware LLRs.
        let mut dec = HarqPhyModem::default();
        let res = dec.decode_harq_baseband(
            &rx_iq,
            DecodeMode::Wide,
            250.0,
            None,
            3,
            USB_CARRIER_HZ as f64,
        );
        assert!(
            res.detected && res.header_ok && res.payload_ok && res.payload == payload,
            "G5 32-APSK burst with {n_crashes} lightning crashes must decode via erasure-aware LLRs (blanked={:.3}, snr={:.1}, evm={:.1})",
            res.blanked_fraction,
            res.est_snr_db,
            res.evm_db
        );
        assert!(res.blanked_fraction > 0.02);

        // Directly verify on the exact same blanked payload symbols that `excess_isr = Some(...)`
        // yields strictly more converged codewords than `excess_isr = None` (proving the gain
        // comes from erasure-aware LLRs rather than blanking alone).
        let (cleaned, _, mask_opt) = apply_qrn_blanker_with_erasure(&rx_iq, &BlankerConfig::default());
        let mask = mask_opt.expect("lightning crashes must produce erasure mask");
        let geom = mode_geom(false);
        let mf = fast_matched_filter_bb(&cleaned, geom.sps, geom.alpha, RRC_SPAN_SYM);
        let n_pay_blocks = tx.header.n_payload_blocks as usize;
        let sync = res.sync.as_ref().expect("sync present");
        let start_bb =
            sync.payload_start_sample_bb + ((geom.hdr_blocks * geom.n_block()) * geom.sps) as f64;
        let n_syms = geom.n_uw + n_pay_blocks * geom.n_block();
        let pay_syms = sample_symbols_fractional(&mf, start_bb, n_syms, geom.sps);
        let pay_isr = project_sample_erasures_to_excess_isr(&mask, 0, start_bb, n_syms, geom.sps, 1.0, 0);
        let cir = estimate_uw_cirs(&pay_syms, n_pay_blocks, geom.n_data, geom.n_uw, geom.l_pre, geom.l_post);
        let spec = gear_spec(GearId::G5);
        let harq_codec = get_ir_harq_codec(spec.code_rate);
        let n_cw = ((payload.len() + 4) * 8).div_ceil(harq_codec.k_bits());
        let without = equalize_and_decode_blocks_with_cir_and_rel(
            &pay_syms,
            n_pay_blocks,
            geom.n_data,
            geom.n_uw,
            geom.l_pre,
            geom.l_post,
            spec.modulation,
            spec.code_rate,
            n_cw,
            1,
            3,
            40,
            20.0,
            &cir,
            None,
        );
        let with = equalize_and_decode_blocks_with_cir_and_rel(
            &pay_syms,
            n_pay_blocks,
            geom.n_data,
            geom.n_uw,
            geom.l_pre,
            geom.l_post,
            spec.modulation,
            spec.code_rate,
            n_cw,
            1,
            3,
            40,
            20.0,
            &cir,
            Some(&pay_isr),
        );
        let conv_without = without.converged.iter().filter(|&&b| b).count();
        let conv_with = with.converged.iter().filter(|&&b| b).count();
        assert!(
            conv_with > conv_without && conv_with == n_cw,
            "erasure-aware LLRs must rescue zero-blanked 32-APSK codewords (with={conv_with}/{n_cw}, without={conv_without}/{n_cw})"
        );
    }

    #[test]
    fn keyed_cw_erasure_aware_llrs_rescue_32apsk_under_strong_ook_qrm() {
        // Inject a strong 20 WPM OOK-keyed CW interferer (+420 Hz, amplitude 1.0x signal RMS =
        // 0 dB SIR) across a G5 (32-APSK R3/4) payload at 18 dB SNR. The Hann-window CW canceller
        // removes steady key-down energy cleanly, leaving residual keying-edge transients that
        // `cw_excess_isr` down-weights so LDPC converges cleanly.
        let modem = HarqPhyModem::default();
        let mut rng = TestRng(0x2026_0701_C0DE_0003);
        let payload = rng.bytes(520);
        let tx = modem
            .encode_harq_burst_default(&payload, GearId::G5, "K7CW", 83, 0)
            .unwrap();

        let mut rx_iq = channel(&tx.baseband_iq, Some(18.0), None, &mut rng);
        let pay_bb_start = 1500 + (256 + 32 + 6 * 128) * 8;
        let dot_samp = (0.060 * 19_200.0) as usize; // 20 WPM dit = 60 ms
        for (i, slot) in rx_iq.iter_mut().enumerate().skip(pay_bb_start) {
            let elem = (i - pay_bb_start) / dot_samp;
            if elem.is_multiple_of(2) {
                let ph = 2.0 * std::f64::consts::PI * 420.0 * (i as f64) / 19_200.0;
                *slot += Complex64::new(ph.cos(), ph.sin()) * 1.0;
            }
        }

        let mut dec = HarqPhyModem::default();
        let res = dec.decode_harq_baseband(
            &rx_iq,
            DecodeMode::Wide,
            250.0,
            None,
            3,
            USB_CARRIER_HZ as f64,
        );
        assert!(
            res.detected && res.header_ok && res.cw_notched_bins >= 1,
            "expected keyed CW notcher to fire (hdr_ok={}, notches={})",
            res.header_ok,
            res.cw_notched_bins
        );

        let geom = mode_geom(false);
        let mf = fast_matched_filter_bb(&rx_iq, geom.sps, geom.alpha, RRC_SPAN_SYM);
        let n_pay_blocks = tx.header.n_payload_blocks as usize;
        let sync = res.sync.as_ref().expect("sync present");
        let start_bb =
            sync.payload_start_sample_bb + ((geom.hdr_blocks * geom.n_block()) * geom.sps) as f64;
        let n_syms = geom.n_uw + n_pay_blocks * geom.n_block();
        let pay_syms_raw = sample_symbols_fractional(&mf, start_bb, n_syms, geom.sps);
        let (pay_syms, omegas, cw_isr_opt) =
            suppress_narrowband_qrm_with_details(&pay_syms_raw, false);
        assert!(!omegas.is_empty());
        let cw_isr = cw_isr_opt.expect("keyed OOK CW must emit excess_isr");
        let cir = estimate_uw_cirs(&pay_syms, n_pay_blocks, geom.n_data, geom.n_uw, geom.l_pre, geom.l_post);
        let spec = gear_spec(GearId::G5);
        let harq_codec = get_ir_harq_codec(spec.code_rate);
        let n_cw = ((payload.len() + 4) * 8).div_ceil(harq_codec.k_bits());
        let without = equalize_and_decode_blocks_with_cir_and_rel(
            &pay_syms,
            n_pay_blocks,
            geom.n_data,
            geom.n_uw,
            geom.l_pre,
            geom.l_post,
            spec.modulation,
            spec.code_rate,
            n_cw,
            1,
            3,
            40,
            20.0,
            &cir,
            None,
        );
        let with = equalize_and_decode_blocks_with_cir_and_rel(
            &pay_syms,
            n_pay_blocks,
            geom.n_data,
            geom.n_uw,
            geom.l_pre,
            geom.l_post,
            spec.modulation,
            spec.code_rate,
            n_cw,
            1,
            3,
            40,
            20.0,
            &cir,
            Some(&cw_isr),
        );
        let conv_without = without.converged.iter().filter(|&&b| b).count();
        let conv_with = with.converged.iter().filter(|&&b| b).count();
        assert!(
            conv_with > conv_without && res.payload_ok && res.payload == payload,
            "keyed CW erasure-aware LLRs must rescue OOK-corrupted 32-APSK codewords (with={conv_with}/{n_cw}, without={conv_without}/{n_cw}, ok={})",
            res.payload_ok
        );
    }

    #[test]
    fn fading_tv_mmse_dd_cir_and_joint2_harq_turbo_handle_erased_crashes_cleanly() {
        // Exercise the TV-MMSE + DD-CIR + heteroscedastic `apply_tv_obs_weights` path AND
        // 3-RV `joint2` (`RV0+RV1+RV2`) Multi-RV Turbo Soft-IC on a fast-fading 2-path channel
        // (`coh < 0.92`, forcing `use_tv == true` and `allow_dd_cir == true`) plus lightning crashes.
        let modem = HarqPhyModem::default();
        let mut rng = TestRng(0x2026_0701_FAD3_0004);
        let payload = rng.bytes(360);
        let tx0 = modem
            .encode_harq_burst_default(&payload, GearId::G3, "NT7S", 62, 0)
            .unwrap();
        let tx1 = modem
            .encode_harq_burst_default(&payload, GearId::G3, "NT7S", 62, 1)
            .unwrap();
        let tx2 = modem
            .encode_harq_burst_default(&payload, GearId::G3, "NT7S", 62, 2)
            .unwrap();

        let apply_fading_2path = |sig: &[Complex64], f_dop_hz: f64, ph0: f64| -> Vec<Complex64> {
            let delay = 32usize; // 1.67 ms = 4 symbols
            let amp = std::f64::consts::FRAC_1_SQRT_2;
            let mut out = vec![Complex64::new(0.0, 0.0); sig.len() + delay];
            for (i, &s) in sig.iter().enumerate() {
                let t = (i as f64) / 19_200.0;
                let a0 = 2.0 * std::f64::consts::PI * f_dop_hz * t + ph0;
                let a1 = -2.0 * std::f64::consts::PI * (f_dop_hz * 1.15) * t - 0.7 * ph0;
                let g0 = Complex64::new(amp * a0.cos(), amp * a0.sin());
                let g1 = Complex64::new(amp * a1.cos(), amp * a1.sin());
                out[i] += s * g0;
                out[i + delay] += s * g1;
            }
            out
        };

        let mut iq0 = channel(&apply_fading_2path(&tx0.baseband_iq, 2.2, 0.3), Some(6.5), None, &mut rng);
        let iq1 = channel(&apply_fading_2path(&tx1.baseband_iq, 2.2, 1.4), Some(6.5), None, &mut rng);
        let iq2 = channel(&apply_fading_2path(&tx2.baseband_iq, 2.2, 2.5), Some(6.5), None, &mut rng);
        // Inject 6 zero-blanked 16-sample lightning crashes inside RV0 payload to trigger TV-MMSE
        // observation weighting + DD-CIR per-observation weighting.
        let pay_lo = 1500 + (256 + 32 + 6 * 128) * 8;
        for c in 0..6 {
            let p = pay_lo + 400 + c * 1800;
            for k in 0..16 {
                if p + k < iq0.len() {
                    iq0[p + k] += Complex64::new(30.0, -30.0);
                }
            }
        }

        let mut dec = HarqPhyModem::default();
        let r0 = dec.decode_harq_baseband(&iq0, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(r0.header_ok, "RV0 fading header should decode");
        assert!(
            !r0.payload_ok,
            "expected RV0 to fail at 5 dB fading so joint2 RV0+RV1+RV2 is exercised"
        );
        assert!(
            r0.doppler_coherence < 0.95,
            "expected fading coherence < 0.95, got {:.3}",
            r0.doppler_coherence
        );
        assert!(r0.blanked_fraction > 0.0, "expected lightning crashes to trigger blanker");

        let r1 = dec.decode_harq_baseband(&iq1, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(r1.header_ok, "RV1 fading header should decode");
        assert!(
            !r1.payload_ok,
            "expected RV0+RV1 to fail at 5 dB fading so joint2 RV0+RV1+RV2 is exercised"
        );

        let r2 = dec.decode_harq_baseband(&iq2, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(
            r2.header_ok
                && r2.payload_ok
                && r2.harq_combined
                && r2.harq_rv_count == 3
                && r2.payload == payload,
            "fading TV-MMSE + joint2 (RV0+RV1+RV2) must decode cleanly (ok={}, combined={}, rv_cnt={}, snr={:.1})",
            r2.payload_ok,
            r2.harq_combined,
            r2.harq_rv_count,
            r2.est_snr_db
        );
    }

    #[test]
    fn g1h_wide_qpsk_r13_encodes_decodes_harq_and_header_wire_code() {
        let modem = HarqPhyModem::default();
        let payload = b"v0.7 wire-freeze intermediate wide gear G1H (2400Bd QPSK R1/3 1200bps) payload test!";

        // 1. L1 Wire v2 header code disambiguation: (narrow=0, wire_idx=8) = G1H vs (narrow=1, wire_idx=8) = N1.
        let tx0 = modem
            .encode_harq_burst(payload, GearId::G1H, "NT7S", 701, 0, USB_CARRIER_HZ as f64, -1.5)
            .expect("G1H RV0 encode");
        assert!(!tx0.header.narrow_mode);
        assert_eq!(tx0.header.gear_id, GearId::G1H);
        let raw_hdr = pack_header(&tx0.header).expect("pack G1H header");
        assert_eq!(raw_hdr[0], 0x42);
        assert_eq!(raw_hdr[1] & 0x40, 0x00, "G1H must keep HDR_FLAG_NARROW=0");
        assert_eq!(raw_hdr[1] & 0x0F, 8, "G1H must occupy unused wide wire_idx=8");
        let unpacked = unpack_header(&raw_hdr).expect("unpack G1H header");
        assert_eq!(unpacked.gear_id, GearId::G1H);
        assert!(!unpacked.narrow_mode);
        assert_eq!(GearId::from_wire(8, true), Some(GearId::N1));
        assert_eq!(GearId::from_wire(8, false), Some(GearId::G1H));
        assert_eq!(GearId::from_wire(9, false), None);
        assert_eq!(GearId::from_wire(1, true), None);
        assert_eq!(GearId::from_wire(16, false), None);
        assert_eq!(GearId::from_wire(16, true), None);

        // 2. Clean +1.5 dB AWGN RV0 decode (well below G2's +2.7 dB cliff!).
        let mut rng = TestRng(0x6148_2026_0001);
        let iq0 = channel(&tx0.baseband_iq, Some(1.5), None, &mut rng);
        let mut dec = HarqPhyModem::default();
        let r0 = dec.decode_harq_baseband(&iq0, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(
            r0.header_ok && r0.payload_ok && r0.payload == payload && r0.header.as_ref().unwrap().gear_id == GearId::G1H,
            "G1H must decode cleanly at +1.5 dB AWGN (hdr={}, ok={}, snr={:.1})",
            r0.header_ok,
            r0.payload_ok,
            r0.est_snr_db
        );

        // 3. IR-HARQ RV0+RV1 soft combining at -1.0 dB AWGN (right below G1H RV0 cliff).
        let tx1 = modem
            .encode_harq_burst(payload, GearId::G1H, "NT7S", 702, 1, USB_CARRIER_HZ as f64, -1.5)
            .expect("G1H RV1 encode");
        let tx0b = modem
            .encode_harq_burst(payload, GearId::G1H, "NT7S", 702, 0, USB_CARRIER_HZ as f64, -1.5)
            .expect("G1H RV0b encode");
        let mut dec_h = HarqPhyModem::default();
        let iq_a = channel(&tx0b.baseband_iq, Some(-1.0), None, &mut rng);
        let iq_b = channel(&tx1.baseband_iq, Some(-1.0), None, &mut rng);
        let ra = dec_h.decode_harq_baseband(&iq_a, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(ra.header_ok, "G1H RV0 header must decode at -1.0 dB AWGN");
        let rb = dec_h.decode_harq_baseband(&iq_b, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(
            rb.header_ok && rb.payload_ok && rb.payload == payload,
            "G1H RV0+RV1 must decode at -1.0 dB AWGN (hdr={}, ok={})",
            rb.header_ok,
            rb.payload_ok
        );

        // 4. Short-SACK defensive mapping: wide G1H falls back to G1 (never wraps 16 & 0xF -> G0).
        let ss = ShortSack {
            session_id: 0x1234,
            ack_seq: 10,
            ok: true,
            next_rv: 0,
            sub_count: 1,
            ack_bitmap: 1,
            rec_gear: GearId::G1H,
            snr_db: Some(2.0),
            evm_db: Some(-10.0),
            robust_bpsk: false,
        };
        let packed = pack_short_sack(&ss);
        assert_eq!(
            packed[5] & 0x0F,
            1,
            "ShortSack must encode G1H as G1 nibble 1 (never wrap 16 & 0x0F -> 0)"
        );
        let up = unpack_short_sack(&packed).expect("ShortSack unpack");
        assert_eq!(up.rec_gear, GearId::G1);
    }
}

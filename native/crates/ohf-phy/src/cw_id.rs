//! Raised-cosine audio Morse (CW) Station ID generator (47 CFR § 97.119(b)(1)).
//!
//! Direct bit-exact port of `modem/open_hf_l2/cw_id.py`.

use std::f64::consts::PI;
use thiserror::Error;

pub const CW_ID_DEFAULT_WPM: f64 = 18.0;
pub const CW_ID_MIN_WPM: f64 = 5.0;
pub const CW_ID_MAX_WPM: f64 = 20.0; // 47 CFR § 97.119(b)(1) max CW ID speed
pub const CW_ID_DEFAULT_TONE_HZ: f64 = 750.0;
pub const CW_ID_DEFAULT_AMPLITUDE: f64 = 0.35;

#[derive(Debug, Error)]
pub enum CwIdError {
    #[error("cannot build CW ID from callsign '{0}'")]
    InvalidCallsign(String),
    #[error("fs_hz must be positive")]
    InvalidSampleRate,
    #[error("CW text '{0}' contains no valid Morse characters")]
    EmptyMorse(String),
}

#[derive(Debug, Clone, Copy)]
pub struct CwAudioParams {
    pub fs_hz: f64,
    pub tone_hz: f64,
    pub wpm: f64,
    pub amplitude: f64,
    pub rise_ms: f64,
    pub lead_ms: f64,
    pub tail_ms: f64,
}

impl Default for CwAudioParams {
    fn default() -> Self {
        Self {
            fs_hz: 48_000.0,
            tone_hz: CW_ID_DEFAULT_TONE_HZ,
            wpm: CW_ID_DEFAULT_WPM,
            amplitude: CW_ID_DEFAULT_AMPLITUDE,
            rise_ms: 6.0,
            lead_ms: 40.0,
            tail_ms: 40.0,
        }
    }
}

fn morse_code(ch: char) -> Option<&'static str> {
    match ch {
        'A' => Some(".-"),
        'B' => Some("-..."),
        'C' => Some("-.-."),
        'D' => Some("-.."),
        'E' => Some("."),
        'F' => Some("..-."),
        'G' => Some("--."),
        'H' => Some("...."),
        'I' => Some(".."),
        'J' => Some(".---"),
        'K' => Some("-.-"),
        'L' => Some(".-.."),
        'M' => Some("--"),
        'N' => Some("-."),
        'O' => Some("---"),
        'P' => Some(".--."),
        'Q' => Some("--.-"),
        'R' => Some(".-."),
        'S' => Some("..."),
        'T' => Some("-"),
        'U' => Some("..-"),
        'V' => Some("...-"),
        'W' => Some(".--"),
        'X' => Some("-..-"),
        'Y' => Some("-.--"),
        'Z' => Some("--.."),
        '0' => Some("-----"),
        '1' => Some(".----"),
        '2' => Some("..---"),
        '3' => Some("...--"),
        '4' => Some("....-"),
        '5' => Some("....."),
        '6' => Some("-...."),
        '7' => Some("--..."),
        '8' => Some("---.."),
        '9' => Some("----."),
        '/' => Some("-..-."),
        '-' => Some("-....-"),
        _ => None,
    }
}

/// Format a legal CW station ID string, stripping any numeric `-SSID` suffix.
pub fn cw_callsign_text(callsign: &str, prefix: &str) -> Result<String, CwIdError> {
    let mut raw = callsign.trim().to_ascii_uppercase();
    if let Some((base, suffix)) = raw.rsplit_once('-') {
        if !base.is_empty() && !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
            raw = base.to_owned();
        }
    }
    let cleaned: String = raw.chars().filter(|&ch| morse_code(ch).is_some()).collect();
    if cleaned.is_empty() {
        return Err(CwIdError::InvalidCallsign(callsign.to_owned()));
    }
    let pfx: String = prefix
        .trim()
        .to_ascii_uppercase()
        .chars()
        .filter(|&ch| ch == ' ' || morse_code(ch).is_some())
        .collect();
    let pfx = pfx.trim();
    if pfx.is_empty() {
        Ok(cleaned)
    } else {
        Ok(format!("{pfx} {cleaned}"))
    }
}

/// Synthesize key-click-free raised-cosine CW audio (`f64` mono) at `<= 20 WPM`.
pub fn generate_cw_audio(text: &str, params: CwAudioParams) -> Result<Vec<f64>, CwIdError> {
    let fs = params.fs_hz;
    if fs <= 0.0 || !fs.is_finite() {
        return Err(CwIdError::InvalidSampleRate);
    }
    let tone = params.tone_hz.clamp(300.0, 2400.0);
    let speed = params.wpm.clamp(CW_ID_MIN_WPM, CW_ID_MAX_WPM);
    let amp = params.amplitude.clamp(0.05, 0.90);

    let dot_sec = 1.2 / speed;
    let dot_n = (dot_sec * fs).round().max(1.0) as usize;
    let dash_n = 3 * dot_n;
    let intra_gap_n = dot_n;
    let char_gap_n = 3 * dot_n;
    let word_gap_n = 7 * dot_n;
    let rise_n = ((params.rise_ms.max(1.0) / 1000.0) * fs)
        .round()
        .max(1.0) as usize;
    let rise_n = rise_n.min(dot_n / 2).max(1);
    let lead_n = ((params.lead_ms.max(0.0) / 1000.0) * fs).round().max(0.0) as usize;
    let tail_n = ((params.tail_ms.max(0.0) / 1000.0) * fs).round().max(0.0) as usize;

    let ramp_up: Vec<f64> = (0..rise_n)
        .map(|i| 0.5 * (1.0 - (PI * (i as f64) / (rise_n as f64)).cos()))
        .collect();

    let make_env = |len_n: usize| -> Vec<f64> {
        let mut env = vec![1.0f64; len_n];
        let r = rise_n.min(len_n / 2);
        for i in 0..r {
            env[i] = ramp_up[i];
            env[len_n - 1 - i] = ramp_up[i];
        }
        env
    };

    let dot_env = make_env(dot_n);
    let dash_env = make_env(dash_n);

    let mut envelope = Vec::new();
    envelope.resize(lead_n, 0.0);

    let mut emitted_any_word = false;
    for word in text.trim().to_ascii_uppercase().split_whitespace() {
        let chars: Vec<&'static str> = word.chars().filter_map(morse_code).collect();
        if chars.is_empty() {
            continue;
        }
        if emitted_any_word {
            envelope.resize(envelope.len() + word_gap_n, 0.0);
        }
        emitted_any_word = true;
        for (ci, code) in chars.iter().enumerate() {
            if ci > 0 {
                envelope.resize(envelope.len() + char_gap_n, 0.0);
            }
            for (ei, sym) in code.bytes().enumerate() {
                if ei > 0 {
                    envelope.resize(envelope.len() + intra_gap_n, 0.0);
                }
                if sym == b'.' {
                    envelope.extend_from_slice(&dot_env);
                } else {
                    envelope.extend_from_slice(&dash_env);
                }
            }
        }
    }

    if !emitted_any_word {
        return Err(CwIdError::EmptyMorse(text.to_owned()));
    }

    envelope.resize(envelope.len() + tail_n, 0.0);

    let w = 2.0 * PI * tone / fs;
    for (i, sample) in envelope.iter_mut().enumerate() {
        *sample = amp * (*sample) * (w * (i as f64)).sin();
    }
    Ok(envelope)
}

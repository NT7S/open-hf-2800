/**
 * ohfd-audio.js — Pure ES module wrapping ohfd_encode.wasm + continuous-phase 8-FSK
 * modulator, 16-bit PCM WAV writer, and Arduino JTEncode v1.6.0 snippet generator.
 *
 * Works both in browsers (Cloudflare Pages / static hosting) and in Node.js tests.
 * Copyright (c) 2026 Jason Milldrum (NT7S) / open-hf-2800 contributors — MIT License
 */

export const OHFD_TIERS = [
  { id: 0, name: "OHFD30",  symSec: 0.16, dfHz: 6.25,   bwHz: 50.0, durationSec: 27.52,  costas: [0, 1, 5, 3, 6, 2, 4] },
  { id: 1, name: "OHFD60",  symSec: 0.32, dfHz: 3.125,  bwHz: 25.0, durationSec: 55.04,  costas: [0, 1, 6, 4, 3, 5, 2] },
  { id: 2, name: "OHFD120", symSec: 0.64, dfHz: 1.5625, bwHz: 12.5, durationSec: 110.08, costas: [1, 3, 2, 5, 6, 0, 4] },
];

export const OHFD_POWER_NA = 127;
export const OHFD_FREQ_IDX_NA = 0x7fff;
export const OHFD_POTA_TOP12 = ["CA", "GB", "DE", "AU", "JP", "FR", "IT", "ES", "PL", "NL", "SE", "NZ"];

export function parseActivityRef19(str) {
  const up = String(str ?? "").trim().toUpperCase();
  if (!up || up === "NONE") return 0x7ffff;
  if (up === "CQ") return 0x7f000;
  if (up === "OHF2800") return 0x7f005;
  if (up === "SEE_TEXT") return 0x7f006;
  const mSlot = up.match(/^OHF500-S([1-4])$/);
  if (mSlot) return 0x7f000 + Number(mSlot[1]);
  const mSota = up.match(/^SOTA#(\d+)$/);
  if (mSota) {
    const id = Number(mSota[1]);
    if (id <= 180223) return 0x50000 + id;
  }
  const mWwff = up.match(/^WWFF-(\d+)$/);
  if (mWwff) {
    const n = Number(mWwff[1]);
    if (n <= 12287) return 0x7c000 + n;
  }
  const mPotaG = up.match(/^POTA-(\d+)$/);
  if (mPotaG) {
    const n = Number(mPotaG[1]);
    if (n <= 65535) return 0x40000 + n;
  }
  const mPota = up.match(/^([A-Z]{1,2})-(\d+)$/);
  if (mPota) {
    const pref = mPota[1];
    const n = Number(mPota[2]);
    if ((pref === "US" || pref === "K") && n <= 65535) return n;
    const idx = OHFD_POTA_TOP12.indexOf(pref);
    if (idx >= 0) return n <= 16383 ? (0x10000 + (idx << 14) + n) : (0x40000 + (n & 0xffff));
  }
  throw new Error(`Unsupported activity reference "${str}" (try US-3186, CA-0123, SOTA#1234, CQ, OHF500-S1)`);
}

/**
 * Pure form-to-payload mapper for Schema 7 sub-typed control frames (shared by index.html & tests).
 */
export function buildSchema7ControlPayload(fields) {
  const subId = reqInt(fields.subId ?? 7, "subId", 0, 7);
  if (subId === 0) {
    return {
      subId: 0,
      targetCall: String(fields.targetCall ?? "").trim(),
      reason: reqInt(fields.reason ?? 0, "reason", 0, 7),
    };
  }
  if (subId === 1) {
    const khzRaw = fields.netFreqKhz;
    const netFreqHz = (khzRaw === null || khzRaw === undefined || String(khzRaw).trim() === "")
      ? null
      : Math.round(Number(khzRaw) * 1000);
    return {
      subId: 1,
      severity: reqInt(fields.severity ?? 0, "severity", 0, 15),
      needsMask: reqInt(fields.needsMask ?? 0, "needsMask", 0, 15),
      headcountBucket: reqInt(fields.headcountBucket ?? 0, "headcountBucket", 0, 15),
      batteryDv: (fields.batteryDv === null || fields.batteryDv === undefined || String(fields.batteryDv).trim() === "")
        ? null
        : reqInt(fields.batteryDv, "batteryDv", 0, 150),
      netFreqHz,
      netMode: reqInt(fields.netMode ?? 0, "netMode", 0, 7),
    };
  }
  if (subId === 2) {
    return {
      subId: 2,
      suffix3: String(fields.suffix3 ?? "").trim(),
      caps: reqInt(fields.caps ?? 0, "caps", 0, 255),
      aux11: reqInt(fields.aux11 ?? 0, "aux11", 0, 2047),
    };
  }
  if (subId === 7) {
    return {
      subId: 7,
      rawHex: String(fields.rawHex ?? "").trim(),
    };
  }
  throw new Error(`Schema 7.${subId} is reserved`);
}

const ERR_NAMES = {
  [-1]: "Invalid argument (check SSID 0..15, schema 0..7, tier 0..2)",
  [-2]: "Invalid callsign (use 2..8 characters from [0-9A-Z/])",
  [-3]: "Invalid Maidenhead grid (use 4 or 6 chars like CN85kc, or leave empty for NO_FIX)",
  [-4]: "Invalid payload field (check string length and allowed characters)",
};

const textEncoder = new TextEncoder();

function writeCString(mem, ptr, maxLen, str) {
  const bytes = textEncoder.encode(str || "");
  const n = Math.min(bytes.length, maxLen - 1);
  const view = new Uint8Array(mem.buffer, ptr, maxLen);
  view.fill(0);
  view.set(bytes.subarray(0, n), 0);
}

function bytesToHex(arr) {
  return Array.from(arr, (b) => b.toString(16).padStart(2, "0")).join("");
}

function reqInt(val, name, min, max) {
  if (val === null || val === undefined || val === "") {
    throw new Error(`${name} is required (${min}..${max})`);
  }
  const n = Number(val);
  if (!Number.isInteger(n) || n < min || n > max) {
    throw new Error(`${name} must be an integer in ${min}..${max}`);
  }
  return n;
}

function optInt(val, name, min, max, naVal) {
  if (val === null || val === undefined || val === "") return naVal;
  return reqInt(val, name, min, max);
}

/**
 * Load ohfd_encode.wasm from either a URL/Response (browser) or ArrayBuffer/Uint8Array (Node/browser).
 */
export async function loadOhfdWasm(source = "./ohfd_encode.wasm") {
  let instance;
  if (source instanceof ArrayBuffer || ArrayBuffer.isView(source)) {
    ({ instance } = await WebAssembly.instantiate(source, {}));
  } else if (typeof WebAssembly.instantiateStreaming === "function") {
    const resp = typeof source === "string" ? await fetch(source) : source;
    if (!resp.ok) throw new Error(`Failed to fetch ${source}: HTTP ${resp.status}`);
    try {
      ({ instance } = await WebAssembly.instantiateStreaming(resp.clone(), {}));
    } catch {
      const buf = await resp.arrayBuffer();
      ({ instance } = await WebAssembly.instantiate(buf, {}));
    }
  } else {
    const resp = typeof source === "string" ? await fetch(source) : source;
    const buf = await resp.arrayBuffer();
    ({ instance } = await WebAssembly.instantiate(buf, {}));
  }

  const ex = instance.exports;
  const mem = ex.memory;

  function encodeFrame(params) {
    const tier = reqInt(params.tier ?? 0, "tier", 0, 2);
    const schema = reqInt(params.schema ?? 0, "schema", 0, 7);
    const ssid = reqInt(params.ssid ?? 0, "ssid", 0, 15);
    const seq = reqInt(params.seq ?? 0, "seq", 0, 7);
    const powerDbm = params.powerDbm === null || params.powerDbm === undefined || params.powerDbm === "" || params.powerDbm === OHFD_POWER_NA
      ? OHFD_POWER_NA
      : reqInt(params.powerDbm, "powerDbm", -30, 60);

    writeCString(mem, ex.ohfd_wasm_callsign_ptr(), 24, (params.callsign || "").trim());
    writeCString(mem, ex.ohfd_wasm_grid_ptr(), 16, (params.grid || "").trim());

    let rc = 0;
    const p = params.payload || {};
    switch (schema) {
      case 0: // Beacon
        writeCString(mem, ex.ohfd_wasm_str_ptr(), 32, p.tag || "");
        rc = ex.ohfd_wasm_payload_beacon(reqInt(p.caps ?? 0, "caps", 0, 255));
        break;
      case 1: { // Balloon (SondeHub gps_even_sec + 20m/120m piecewise alt)
        const hasSec = p.gpsEvenSec !== null && p.gpsEvenSec !== undefined && p.gpsEvenSec !== "";
        let gpsEvenSec = -1;
        if (hasSec) {
          if (p.gpsStale) throw new Error("gpsStale conflicts with gpsEvenSec");
          if (p.gpsLive === false) throw new Error("gpsLive=false conflicts with gpsEvenSec");
          gpsEvenSec = reqInt(p.gpsEvenSec, "gpsEvenSec", 0, 58);
          if ((gpsEvenSec & 1) !== 0) {
            throw new Error("gpsEvenSec must be an even integer in 0..58");
          }
        } else if (p.gpsLive) {
          throw new Error("gpsEvenSec (even 0..58) is required when gpsLive is true");
        } else if (p.gpsStale) {
          gpsEvenSec = -2;
        }
        rc = ex.ohfd_wasm_payload_balloon(
          gpsEvenSec,
          optInt(p.grid8Suffix, "grid8Suffix", 0, 99, -1),
          optInt(p.altitudeM, "altitudeM", 0, 42640, -1),
          optInt(p.tempC, "tempC", -70, 54, -128),
          optInt(p.voltageMv, "voltageMv", 1800, 5520, -1),
          optInt(p.speedKt, "speedKt", 0, 168, -1)
        );
        break;
      }
      case 2: { // Weather (0.5 C temp, 930..1056 hPa, 5-bit alarms)
        let tempTenthsC = -32768;
        if (p.tempTenthsC !== null && p.tempTenthsC !== undefined && p.tempTenthsC !== "") {
          tempTenthsC = reqInt(p.tempTenthsC, "tempTenthsC", -450, 820);
        } else if (p.tempC !== null && p.tempC !== undefined && p.tempC !== "") {
          const ft = Number(p.tempC);
          if (!Number.isFinite(ft) || ft < -45.0 || ft > 82.0) {
            throw new Error("tempC must be in -45.0..82.0");
          }
          tempTenthsC = Math.round(ft * 10);
        }
        rc = ex.ohfd_wasm_payload_weather(
          optInt(p.voltageDv, "voltageDv", 0, 252, -1),
          tempTenthsC,
          optInt(p.pressureHpa, "pressureHpa", 930, 1056, -1),
          optInt(p.humidityPct, "humidityPct", 0, 100, -1),
          optInt(p.windKt, "windKt", 0, 60, -1),
          reqInt(p.alarmFlags ?? 0, "alarmFlags", 0, 31)
        );
        break;
      }
      case 3: { // APRS Telemetry
        const ch = p.ch || [0, 0, 0, 0];
        rc = ex.ohfd_wasm_payload_aprs_telem(
          reqInt(ch[0] ?? 0, "ch[0]", 0, 255),
          reqInt(ch[1] ?? 0, "ch[1]", 0, 255),
          reqInt(ch[2] ?? 0, "ch[2]", 0, 255),
          reqInt(ch[3] ?? 0, "ch[3]", 0, 255),
          reqInt(p.digitalBits ?? 0, "digitalBits", 0, 63)
        );
        break;
      }
      case 4: // Short Text
        writeCString(mem, ex.ohfd_wasm_str_ptr(), 32, p.text || "");
        rc = ex.ohfd_wasm_payload_short_text(reqInt(p.category ?? 0, "category", 0, 3));
        break;
      case 5: { // Self-Spot & Rendezvous
        let freqIdx = OHFD_FREQ_IDX_NA;
        if (p.freqIdx !== null && p.freqIdx !== undefined && p.freqIdx !== "") {
          freqIdx = reqInt(p.freqIdx, "freqIdx", 0, 32321);
        } else if (p.freqHz !== null && p.freqHz !== undefined && p.freqHz !== "") {
          const hz = reqInt(Math.round(Number(p.freqHz)), "freqHz", 1800000, 450000000);
          freqIdx = ex.ohfd_wasm_freq_hz_to_idx(hz) >>> 0;
          if (freqIdx === OHFD_FREQ_IDX_NA) {
            throw new Error(`Frequency ${hz} Hz is outside the OHFD cross-band table`);
          }
        }
        const mode = reqInt(p.mode ?? 0, "mode", 0, 15);
        const actRef = (p.activityRef !== null && p.activityRef !== undefined && p.activityRef !== "")
          ? reqInt(p.activityRef, "activityRef", 0, 0x7ffff)
          : parseActivityRef19(p.activity ?? "CQ");
        rc = ex.ohfd_wasm_payload_self_spot(freqIdx, mode, actRef);
        break;
      }
      case 6: // Precision Pos + HF Check-In
        rc = ex.ohfd_wasm_payload_precision_pos(
          reqInt(p.latSub7 ?? 0, "latSub7", 0, 127),
          reqInt(p.lonSub7 ?? 0, "lonSub7", 0, 127),
          optInt(p.courseDeg, "courseDeg", 0, 359, -1),
          optInt(p.speedKt, "speedKt", 0, 60, -1),
          optInt(p.voltageDv, "voltageDv", 0, 150, -1),
          optInt(p.tempC, "tempC", -40, 80, -128),
          reqInt(p.checkInStatus ?? 0, "checkInStatus", 0, 8)
        );
        break;
      case 7: { // Sub-Typed Control Plane (7.0 Page/ACK, 7.1 EmComm, 7.2 ExtendedCall, 7.7 Raw35)
        const subId = reqInt(p.subId ?? 7, "subId", 0, 7);
        if (subId === 0) {
          writeCString(mem, ex.ohfd_wasm_str_ptr(), 32, p.targetCall || "");
          rc = ex.ohfd_wasm_payload_page_ack(reqInt(p.reason ?? 0, "reason", 0, 7));
        } else if (subId === 1) {
          let netFreqIdx = OHFD_FREQ_IDX_NA;
          if (p.netFreqIdx !== null && p.netFreqIdx !== undefined && p.netFreqIdx !== "") {
            netFreqIdx = reqInt(p.netFreqIdx, "netFreqIdx", 0, 32321);
          } else if (p.netFreqHz !== null && p.netFreqHz !== undefined && p.netFreqHz !== "") {
            const hz = reqInt(Math.round(Number(p.netFreqHz)), "netFreqHz", 1800000, 450000000);
            netFreqIdx = ex.ohfd_wasm_freq_hz_to_idx(hz) >>> 0;
            if (netFreqIdx === OHFD_FREQ_IDX_NA) {
              throw new Error(`Net frequency ${hz} Hz is outside the OHFD cross-band table`);
            }
          }
          rc = ex.ohfd_wasm_payload_emcomm_sitrep(
            reqInt(p.severity ?? 0, "severity", 0, 15),
            reqInt(p.needsMask ?? 0, "needsMask", 0, 15),
            reqInt(p.headcountBucket ?? 0, "headcountBucket", 0, 15),
            optInt(p.batteryDv, "batteryDv", 0, 150, -1),
            netFreqIdx,
            reqInt(p.netMode ?? 0, "netMode", 0, 7)
          );
        } else if (subId === 2) {
          writeCString(mem, ex.ohfd_wasm_str_ptr(), 32, p.suffix3 || "");
          rc = ex.ohfd_wasm_payload_extended_call(
            reqInt(p.caps ?? 0, "caps", 0, 255),
            reqInt(p.aux11 ?? 0, "aux11", 0, 2047)
          );
        } else if (subId === 7) {
          const hexClean = String(p.rawHex ?? "").trim().replace(/^0x/i, "");
          if (!/^[0-9a-fA-F]{1,9}$/.test(hexClean)) {
            throw new Error("Raw 35-bit payload must be 1..9 hex digits (<= 0x7FFFFFFFF)");
          }
          const big = BigInt("0x" + hexClean);
          if (big > 0x7FFFFFFFFn) {
            throw new Error("Raw payload exceeds 35 bits (max 0x7FFFFFFFF)");
          }
          const lo32 = Number(big & 0xFFFFFFFFn);
          const hi3 = Number((big >> 32n) & 0x07n);
          rc = ex.ohfd_wasm_payload_raw35(lo32, hi3);
        } else {
          throw new Error(`Schema 7.${subId} is reserved`);
        }
        break;
      }
      default:
        throw new Error(`Unsupported schema ${schema}`);
    }

    if (rc !== 0) {
      throw new Error(ERR_NAMES[rc] || `Payload error (${rc})`);
    }

    rc = ex.ohfd_wasm_encode(tier, ssid, powerDbm, seq, schema);
    if (rc !== 0) {
      throw new Error(ERR_NAMES[rc] || `Encode error (${rc})`);
    }

    const info = new Uint8Array(mem.buffer, ex.ohfd_wasm_info_ptr(), 15).slice();
    const symbols = new Uint8Array(mem.buffer, ex.ohfd_wasm_syms_ptr(), 172).slice();
    const crc24 = (ex.ohfd_wasm_crc24() >>> 0).toString(16).padStart(6, "0");

    return {
      symbols,
      infoBytes: info,
      rawHex: bytesToHex(info),
      crc24Hex: crc24,
      tierInfo: OHFD_TIERS[tier],
    };
  }

  return { encodeFrame };
}

/**
 * Deterministic Box-Muller Gaussian PRNG (xorshift32) for optional test AWGN injection.
 */
function makeGaussianRng(seed = 0x51A7F321) {
  let s = (seed >>> 0) || 0x51A7F321;
  function nextU32() {
    s ^= s << 13;
    s ^= s >>> 17;
    s ^= s << 5;
    return s >>> 0;
  }
  return function gauss() {
    const u1 = Math.max(1e-12, (nextU32() + 0.5) / 4294967296);
    const u2 = (nextU32() + 0.5) / 4294967296;
    return Math.sqrt(-2.0 * Math.log(u1)) * Math.cos(2.0 * Math.PI * u2);
  };
}

/**
 * Modulate 172 OHFD symbols into continuous-phase 8-FSK real USB audio (Float32Array).
 * Matches ohf-phy's modulate_ohfd_audio() with 10 ms raised-cosine edge tapers.
 */
export function modulateOhfdAudio(symbols, tierId, opts = {}) {
  const tier = OHFD_TIERS[tierId];
  const fs = Number(opts.sampleRate ?? 48000);
  const tone0Hz = Number(opts.tone0Hz ?? 2600.0);
  const amplitude = Number(opts.amplitude ?? 0.65);
  const driftHzPerMin = Number(opts.driftHzPerMin ?? 0.0);
  const leadSec = Number(opts.leadSec ?? 0.5);
  const trailSec = Number(opts.trailSec ?? 0.5);
  const snr2500Db = opts.snr2500Db != null && opts.snr2500Db !== "" ? Number(opts.snr2500Db) : null;

  const sps = Math.round(tier.symSec * fs);
  const burstSamples = symbols.length * sps;
  const leadSamples = Math.round(leadSec * fs);
  const trailSamples = Math.round(trailSec * fs);
  const totalSamples = leadSamples + burstSamples + trailSamples;

  const out = new Float32Array(totalSamples);
  const rampSamples = Math.min(Math.round(0.01 * fs), Math.floor(sps / 2));
  const twoPi = 2.0 * Math.PI;
  const driftHzPerSec = driftHzPerMin / 60.0;

  let phase = 0.0;
  let burstIdx = 0;

  for (let s = 0; s < symbols.length; s++) {
    const toneFreq = tone0Hz + symbols[s] * tier.dfHz;
    for (let k = 0; k < sps; k++) {
      const tSec = burstIdx / fs;
      const instFreq = toneFreq + driftHzPerSec * tSec;
      phase += (twoPi * instFreq) / fs;
      if (phase > twoPi) phase -= twoPi;

      let env = 1.0;
      if (burstIdx < rampSamples) {
        env = 0.5 * (1.0 - Math.cos((Math.PI * burstIdx) / rampSamples));
      } else if (burstIdx >= burstSamples - rampSamples) {
        const rem = burstSamples - 1 - burstIdx;
        env = 0.5 * (1.0 - Math.cos((Math.PI * rem) / rampSamples));
      }

      out[leadSamples + burstIdx] = amplitude * env * Math.cos(phase);
      burstIdx++;
    }
  }

  // Optional calibrated AWGN in 2500 Hz reference bandwidth:
  // P_sig = amplitude^2 / 2; N0 = P_sig / (2500 * 10^(SNR_2500 / 10)); sigma_real = sqrt(N0 * fs / 2).
  if (snr2500Db !== null && Number.isFinite(snr2500Db)) {
    const snrLin = Math.pow(10.0, snr2500Db / 10.0);
    const pSig = 0.5 * amplitude * amplitude;
    const sigma = Math.sqrt((pSig * fs) / (2.0 * 2500.0 * snrLin));
    const rng = makeGaussianRng(opts.noiseSeed ?? 0x51A7F321);
    let peak = 0.0;
    for (let i = 0; i < totalSamples; i++) {
      const v = out[i] + sigma * rng();
      out[i] = v;
      const a = Math.abs(v);
      if (a > peak) peak = a;
    }
    if (peak > 0.95) {
      const scale = 0.95 / peak;
      for (let i = 0; i < totalSamples; i++) out[i] *= scale;
    }
  }

  return out;
}

/**
 * Encode mono Float32Array [-1, 1] into a standard 16-bit PCM RIFF/WAVE ArrayBuffer.
 */
export function encodeWav16(samples, sampleRate) {
  const dataBytes = samples.length * 2;
  const buf = new ArrayBuffer(44 + dataBytes);
  const view = new DataView(buf);
  const writeStr = (off, s) => {
    for (let i = 0; i < s.length; i++) view.setUint8(off + i, s.charCodeAt(i));
  };

  writeStr(0, "RIFF");
  view.setUint32(4, 36 + dataBytes, true);
  writeStr(8, "WAVE");
  writeStr(12, "fmt ");
  view.setUint32(16, 16, true);
  view.setUint16(20, 1, true); // PCM
  view.setUint16(22, 1, true); // mono
  view.setUint32(24, sampleRate, true);
  view.setUint32(28, sampleRate * 2, true);
  view.setUint16(32, 2, true);
  view.setUint16(34, 16, true);
  writeStr(36, "data");
  view.setUint32(40, dataBytes, true);

  let off = 44;
  for (let i = 0; i < samples.length; i++) {
    const s = Math.max(-1.0, Math.min(1.0, samples[i]));
    view.setInt16(off, Math.round(s * 32767), true);
    off += 2;
  }
  return buf;
}

/**
 * Generate a ready-to-paste Arduino JTEncode v1.6.0 snippet matching the current frame config.
 */
export function generateArduinoSnippet(params) {
  const tier = Number(params.tier ?? 0);
  const fn = tier === 0 ? "ohfd30_encode" : tier === 1 ? "ohfd60_encode" : "ohfd120_encode";
  const call = JSON.stringify((params.callsign || "N0CALL").trim().toUpperCase());
  const grid = (params.grid || "").trim() ? JSON.stringify(params.grid.trim()) : "NULL";
  const pwr = params.powerDbm === null || params.powerDbm === undefined || params.powerDbm === ""
    ? "OHFD_POWER_NA"
    : String(Number(params.powerDbm));
  const ssid = Number(params.ssid ?? 0);
  const seq = Number(params.seq ?? 0) & 7;
  const schema = Number(params.schema ?? 0);
  const p = params.payload || {};

  if (schema === 0) {
    const rawTag = String(p.tag || "").trimEnd();
    const tag = rawTag.length > 0 ? JSON.stringify(rawTag) : "NULL";
    return `#include <JTEncode.h>

JTEncode jtencode;
uint8_t syms[OHFD_SYMBOL_COUNT];

int rc = jtencode.${fn}(${call}, ${grid}, ${pwr}, syms, ${ssid}, ${seq}, 0x${Number(p.caps ?? 0).toString(16).padStart(2, "0")}u, ${tag});`;
  }

  let buildLine = "";
  const schemaConst = [
    "OHFD_SCHEMA_BEACON", "OHFD_SCHEMA_BALLOON", "OHFD_SCHEMA_WEATHER", "OHFD_SCHEMA_APRS_TELEM",
    "OHFD_SCHEMA_SHORT_TEXT", "OHFD_SCHEMA_SELF_SPOT", "OHFD_SCHEMA_PRECISION_POS", "OHFD_SCHEMA_CONTROL",
  ][schema];

  if (schema === 1) {
    const gpsSec = p.gpsEvenSec == null || p.gpsEvenSec === "" ? (p.gpsStale ? -2 : -1) : Number(p.gpsEvenSec);
    const g8 = p.grid8Suffix == null || p.grid8Suffix === "" ? -1 : Number(p.grid8Suffix);
    const alt = p.altitudeM == null || p.altitudeM === "" ? -1 : Number(p.altitudeM);
    const tmp = p.tempC == null || p.tempC === "" ? -128 : Number(p.tempC);
    const mv = p.voltageMv == null || p.voltageMv === "" ? -1 : Number(p.voltageMv);
    const spd = p.speedKt == null || p.speedKt === "" ? -1 : Number(p.speedKt);
    buildLine = `ohfd_payload_balloon(${gpsSec}, ${g8}, ${alt}, ${tmp}, ${mv}, ${spd}, &p38);`;
  } else if (schema === 2) {
    const dv = p.voltageDv == null || p.voltageDv === "" ? -1 : Number(p.voltageDv);
    const tmp10 = p.tempC == null || p.tempC === "" ? -32768 : Math.round(Number(p.tempC) * 10);
    const hpa = p.pressureHpa == null || p.pressureHpa === "" ? -1 : Number(p.pressureHpa);
    const hum = p.humidityPct == null || p.humidityPct === "" ? -1 : Number(p.humidityPct);
    const wnd = p.windKt == null || p.windKt === "" ? -1 : Number(p.windKt);
    buildLine = `ohfd_payload_weather(${dv}, ${tmp10}, ${hpa}, ${hum}, ${wnd}, 0x${Number(p.alarmFlags ?? 0).toString(16).padStart(2, "0")}u, &p38);`;
  } else if (schema === 3) {
    const ch = p.ch || [0, 0, 0, 0];
    buildLine = `uint8_t ch[4] = { ${Number(ch[0] ?? 0)}, ${Number(ch[1] ?? 0)}, ${Number(ch[2] ?? 0)}, ${Number(ch[3] ?? 0)} };\nohfd_payload_aprs_telem(ch, 0x${Number(p.digitalBits ?? 0).toString(16).padStart(2, "0")}u, &p38);`;
  } else if (schema === 4) {
    buildLine = `ohfd_payload_short_text(${Number(p.category ?? 0)}u, ${JSON.stringify(p.text || "")}, &p38);`;
  } else if (schema === 5) {
    const hz = p.freqHz ? `${Math.round(Number(p.freqHz))}u` : "0u";
    let actExpr = "OHFD_ACT_CQ";
    try { actExpr = `0x${parseActivityRef19(p.activity ?? "CQ").toString(16).toUpperCase()}u`; } catch {}
    buildLine = `ohfd_payload_self_spot(ohfd_freq_hz_to_idx(${hz}), ${Number(p.mode ?? 0)}u, ${actExpr}, &p38);`;
  } else if (schema === 6) {
    const crs = p.courseDeg == null || p.courseDeg === "" ? -1 : Number(p.courseDeg);
    const spd = p.speedKt == null || p.speedKt === "" ? -1 : Number(p.speedKt);
    const dv = p.voltageDv == null || p.voltageDv === "" ? -1 : Number(p.voltageDv);
    const tmp = p.tempC == null || p.tempC === "" ? -128 : Number(p.tempC);
    buildLine = `ohfd_payload_precision_pos(${Number(p.latSub7 ?? 0)}u, ${Number(p.lonSub7 ?? 0)}u, ${crs}, ${spd}, ${dv}, ${tmp}, ${Number(p.checkInStatus ?? 0)}u, &p38);`;
  } else {
    const subId = Number(p.subId ?? 7);
    if (subId === 0) {
      buildLine = `ohfd_payload_page_ack(${JSON.stringify(p.targetCall || "N0CALL")}, ${Number(p.reason ?? 0)}u, &p38);`;
    } else if (subId === 1) {
      const hz = p.netFreqHz ? `ohfd_freq_hz_to_idx(${Math.round(Number(p.netFreqHz))}u)` : "OHFD_FREQ_IDX_NA";
      const batt = p.batteryDv == null || p.batteryDv === "" ? -1 : Number(p.batteryDv);
      buildLine = `ohfd_payload_emcomm_sitrep(${Number(p.severity ?? 0)}u, ${Number(p.needsMask ?? 0)}u, ${Number(p.headcountBucket ?? 0)}u, ${batt}, ${hz}, ${Number(p.netMode ?? 0)}u, &p38);`;
    } else if (subId === 2) {
      buildLine = `ohfd_payload_extended_call(${JSON.stringify(p.suffix3 || "")}, 0x${Number(p.caps ?? 0).toString(16).padStart(2, "0")}u, 0x${Number(p.aux11 ?? 0).toString(16)}u, &p38);`;
    } else {
      const cleanHex = String(p.rawHex || "0").trim().replace(/^0x/i, "") || "0";
      buildLine = `ohfd_payload_raw35(0x${cleanHex.toUpperCase()}ULL, &p38);`;
    }
  }

  return `#include <JTEncode.h>

JTEncode jtencode;
uint8_t syms[OHFD_SYMBOL_COUNT];
uint64_t p38 = 0;
${buildLine}

ohfd_frame_t frame = { ${call}, ${ssid}, ${grid}, ${pwr}, ${seq}, ${schemaConst}, p38 };
int rc = jtencode.${fn}(&frame, syms);`;
}

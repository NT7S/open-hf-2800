#!/usr/bin/env node
/**
 * Verifies ohfd_encode.wasm produces bit-exact 172-symbol parity against open-hf-2800's
 * Rust ohf-phy golden vectors across all 8 payload schemas and all 3 tiers.
 *
 * Optional: pass `--write-wav <path>` to emit a 12 kHz OHFD30 weather WAV for end-to-end
 * decode verification with `ohfd-decode --wav <path>`.
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  loadOhfdWasm, modulateOhfdAudio, encodeWav16, OHFD_POWER_NA,
  OHFD_POTA_TOP12, parseActivityRef19, buildSchema7ControlPayload,
} from "./ohfd-audio.js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const wasmFlagIdx = process.argv.indexOf("--wasm");
const wasmPath = wasmFlagIdx >= 0 && process.argv[wasmFlagIdx + 1]
  ? process.argv[wasmFlagIdx + 1]
  : path.join(__dirname, "ohfd_encode.wasm");
const wasmBytes = fs.readFileSync(wasmPath);
const ohfd = await loadOhfdWasm(wasmBytes);

const GOLDEN = [
  {
    name: "schema0-beacon-ohfd30",
    params: { callsign: "NT7S", ssid: 0, grid: "CN85kc", powerDbm: 10, seq: 3, tier: 0, schema: 0, payload: { caps: 0x2b, tag: "POTA!" } },
    expected: "0153624115454637611267535327226441456315730353577271011015362457303747754612277026411020171556317344714207661101536246202135572020577214537147272362731103223223175060153624",
  },
  {
    name: "schema1-balloon-ohfd60",
    params: { callsign: "VK2FABC", ssid: 11, grid: "QF56od", powerDbm: -10, seq: 7, tier: 1, schema: 1, payload: { gpsEvenSec: 46, grid8Suffix: 47, altitudeM: 12360, tempC: -52, voltageMv: 3420, speedKt: 84 } },
    expected: "0164352651316056350066525562654112440046625174624223532016435262206741565362604226327164574676514407041310403201643525314643237426254511705433320320014024526214410720164352",
  },
  {
    name: "schema2-weather-ohfd120",
    params: { callsign: "4U1UN", ssid: 13, grid: "", powerDbm: OHFD_POWER_NA, seq: 0, tier: 2, schema: 2, payload: { voltageDv: 128, tempC: -12.5, pressureHpa: 1052, humidityPct: 68, windKt: 14, alarmFlags: 0x05 } },
    expected: "1325604222162565557136516066015274346502747547207750255132560452160405213761644600043051315313203277265051434513256044453160442217326066522460524224036407544667413661325604",
  },
  {
    name: "schema3-aprs-ohfd30",
    params: { callsign: "W0/AA0NT", ssid: 7, grid: "DM79lv", powerDbm: -30, seq: 2, tier: 0, schema: 3, payload: { ch: [12, 128, 255, 0], digitalBits: 0x2a } },
    expected: "0153624222133025624474020364364145120462546404455521557015362410465647500731054716241253106543663560104105476701536247650315467625352745154741047046516557072253712040153624",
  },
  {
    name: "schema4-short-text-ohfd60",
    params: { callsign: "DL0NGCAT", ssid: 15, grid: "JO62qm", powerDbm: 60, seq: 5, tier: 1, schema: 4, payload: { category: 1, text: "US3186" } },
    expected: "0164352455550303653113477742736547011372340613526543353016435215017415724530546454236277155656170635057575616001643523441652533022721562177060226764766263160501726010164352",
  },
  {
    name: "schema5-self-spot-ohfd30",
    params: { callsign: "NT7S/P", ssid: 0, grid: "CN85kc", powerDbm: 37, seq: 1, tier: 0, schema: 5, payload: { freqHz: 14062300, mode: 0, activity: "US-3186" } },
    expected: "0153624045512011162432244210366455047211701033313045174015362464152573754071763106310445661610773646013007132401536246703233551650405261575531614327707021306404215660153624",
  },
  {
    name: "schema6-precpos-checkin-ohfd30",
    params: { callsign: "GB100BBC", ssid: 9, grid: "IO91wm", powerDbm: 23, seq: 4, tier: 0, schema: 6, payload: { latSub7: 77, lonSub7: 31, courseDeg: 264, speedKt: 18, voltageDv: 125, tempC: 12, checkInStatus: 2 } },
    expected: "0153624650063470736642766125552362016673570702363554305015362431216056444411232264603135543610121032555776745101536247236472343001431705260154070407012216772603063150153624",
  },
  {
    name: "schema7-0-page-ack-ohfd30",
    params: { callsign: "K7ACK", ssid: 0, grid: "CN85kb", powerDbm: 37, seq: 1, tier: 0, schema: 7, payload: { subId: 0, targetCall: "NT7S", reason: 4 } },
    expected: "0153624107222632710710754156125242245277004772725064607015362466363243631174642661743615307552115661274235562301536245630462551400702452002132047106352704050236667160153624",
  },
  {
    name: "schema7-1-emcomm-sitrep-ohfd60",
    params: { callsign: "W7EM", ssid: 1, grid: "CN85kc", powerDbm: 30, seq: 2, tier: 1, schema: 7, payload: { subId: 1, severity: 2, needsMask: 5, headcountBucket: 4, batteryDv: 120, netFreqHz: 146520000, netMode: 0 } },
    expected: "0164352075477617507533545010214235403717702162674116466016435236435026542735673441640751060532271370272504074101643527303557730113720117033024620427161467401273677230164352",
  },
  {
    name: "schema7-2-extcall-ohfd120",
    params: { callsign: "VP2E/W1A", ssid: 15, grid: "FK88lf", powerDbm: 37, seq: 1, tier: 2, schema: 7, payload: { subId: 2, suffix3: "B/P", caps: 0x41, aux11: 0x523 } },
    expected: "1325604051524722000351071157356702155315725440002727501132560475317272256106413237350435340417247223561646503413256046552133366734460515423537563200100674045455744241325604",
  },
  {
    name: "schema7-7-raw-ohfd60",
    params: { callsign: "K1ABC/P", ssid: 1, grid: "FN42gv", powerDbm: 0, seq: 6, tier: 1, schema: 7, payload: { subId: 7, rawHex: "555aa1234" } },
    expected: "0164352663544072732172536207636660336261556156714207417016435275042735371174705413512256577613356020037565111601643525517313241740323723557701577315053305716445536760164352",
  },
];

for (const tc of GOLDEN) {
  const res = ohfd.encodeFrame(tc.params);
  const got = Array.from(res.symbols).join("");
  if (got !== tc.expected) {
    console.error(`FAIL ${tc.name}:\n  got: ${got}\n  exp: ${tc.expected}`);
    process.exit(1);
  }
  console.log(`PASS ${tc.name} (raw_hex=${res.rawHex} crc24=${res.crc24Hex})`);
}

// Regression checks: out-of-range integer wrap / >35-bit raw hex / out-of-band freq / NaN must throw
const BAD_CASES = [
  { name: "tier-wrap-256", params: { callsign: "NT7S", tier: 256, schema: 0, payload: {} } },
  { name: "ssid-wrap-256", params: { callsign: "NT7S", ssid: 256, tier: 0, schema: 0, payload: {} } },
  { name: "power-wrap-128", params: { callsign: "NT7S", powerDbm: 128, tier: 0, schema: 0, payload: {} } },
  { name: "balloon-grid8-wrap-256", params: { callsign: "NT7S", tier: 0, schema: 1, payload: { grid8Suffix: 256 } } },
  { name: "selfspot-oob-freq", params: { callsign: "NT7S", tier: 0, schema: 5, payload: { freqHz: 100000000, mode: 0, activity: "CQ" } } },
  { name: "raw-over-35-bits", params: { callsign: "NT7S", tier: 0, schema: 7, payload: { subId: 7, rawHex: "FFFFFFFFF" } } },
  { name: "nan-ssid", params: { callsign: "NT7S", ssid: "abc", tier: 0, schema: 0, payload: {} } },
  { name: "balloon-live-missing-sec", params: { callsign: "NT7S", tier: 0, schema: 1, payload: { gpsLive: true } } },
  { name: "balloon-odd-sec", params: { callsign: "NT7S", tier: 0, schema: 1, payload: { gpsEvenSec: 47 } } },
  { name: "balloon-stale-with-sec", params: { callsign: "NT7S", tier: 0, schema: 1, payload: { gpsEvenSec: 46, gpsStale: true } } },
  { name: "precpos-reserved-checkin-9", params: { callsign: "NT7S", tier: 0, schema: 6, payload: { checkInStatus: 9 } } },
  { name: "schema7-reserved-subid-3", params: { callsign: "NT7S", tier: 0, schema: 7, payload: { subId: 3, rawHex: "1" } } },
];
for (const bc of BAD_CASES) {
  let threw = false;
  try {
    ohfd.encodeFrame(bc.params);
  } catch {
    threw = true;
  }
  if (!threw) {
    console.error(`FAIL ${bc.name}: expected error, but encodeFrame succeeded`);
    process.exit(1);
  }
  console.log(`PASS reject-${bc.name}`);
}

// PR #174 regression: all 12 Top-12 POTA entities pack distinctly (JP-0123 === 0x2007B, never CA-0123).
const seenPota = new Set();
for (let idx = 0; idx < OHFD_POTA_TOP12.length; idx++) {
  const code = `${OHFD_POTA_TOP12[idx]}-0123`;
  const ref = parseActivityRef19(code);
  const exp = 0x10000 + (idx << 14) + 123;
  if (ref !== exp || seenPota.has(ref)) {
    console.error(`FAIL pota-top12 ${code}: got 0x${ref.toString(16)} expected 0x${exp.toString(16)}`);
    process.exit(1);
  }
  seenPota.add(ref);
}
const jpSpot = ohfd.encodeFrame({ callsign: "JA1ABC", ssid: 0, grid: "PM95vq", powerDbm: 30, seq: 2, tier: 0, schema: 5, payload: { freqHz: 14062300, mode: 0, activity: "JP-0123" } });
const caSpot = ohfd.encodeFrame({ callsign: "JA1ABC", ssid: 0, grid: "PM95vq", powerDbm: 30, seq: 2, tier: 0, schema: 5, payload: { freqHz: 14062300, mode: 0, activity: "CA-0123" } });
if (jpSpot.rawHex === caSpot.rawHex) {
  console.error("FAIL pota-top12-collision: JP-0123 encoded identically to CA-0123");
  process.exit(1);
}
console.log(`PASS pota-top12-all-12-distinct (JP-0123 raw_hex=${jpSpot.rawHex})`);

// PR #174 regression: Schema 7.1 form mapper honors every UI control (no hardcoded needs/headcount/battery/freq/mode).
const s71a = ohfd.encodeFrame({
  callsign: "W7EM", ssid: 1, grid: "CN85kc", powerDbm: 30, seq: 2, tier: 1, schema: 7,
  payload: buildSchema7ControlPayload({
    subId: 1, severity: 2, needsMask: 5, headcountBucket: 4, batteryDv: 120, netFreqKhz: "146520.0", netMode: 0,
  }),
});
const s71Golden = GOLDEN.find((g) => g.name === "schema7-1-emcomm-sitrep-ohfd60");
if (Array.from(s71a.symbols).join("") !== s71Golden.expected) {
  console.error("FAIL schema7-1-form-mapper golden mismatch");
  process.exit(1);
}
const s71b = ohfd.encodeFrame({
  callsign: "W7EM", ssid: 1, grid: "CN85kc", powerDbm: 30, seq: 2, tier: 1, schema: 7,
  payload: buildSchema7ControlPayload({
    subId: 1, severity: 2, needsMask: 10, headcountBucket: 9, batteryDv: 95, netFreqKhz: "7185.0", netMode: 1,
  }),
});
if (s71a.rawHex === s71b.rawHex) {
  console.error("FAIL schema7-1-form-mapper: changing needs/headcount/battery/freq/mode had no effect");
  process.exit(1);
}
console.log(`PASS schema7-1-form-controls (custom raw_hex=${s71b.rawHex})`);

const wavFlagIdx = process.argv.indexOf("--write-wav");
if (wavFlagIdx >= 0 && process.argv[wavFlagIdx + 1]) {
  const outPath = process.argv[wavFlagIdx + 1];
  const res = ohfd.encodeFrame({
    callsign: "NT7S",
    ssid: 2,
    grid: "CN85kc",
    powerDbm: -10,
    seq: 4,
    tier: 0,
    schema: 2,
    payload: { voltageDv: 48, tempC: 12, pressureHpa: 1018, humidityPct: 64, windKt: 6, alarmFlags: 0x02 },
  });
  const pcm = modulateOhfdAudio(res.symbols, 0, {
    sampleRate: 12000,
    tone0Hz: 2585.0,
    driftHzPerMin: 1.5,
    snr2500Db: -18.0,
    leadSec: 0.6,
    trailSec: 0.6,
  });
  const wav = encodeWav16(pcm, 12000);
  fs.writeFileSync(outPath, Buffer.from(wav));
  console.log(`WROTE ${outPath} (${wav.byteLength} bytes, 12 kHz, -18 dB SNR, +1.5 Hz/min drift)`);
}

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
import { loadOhfdWasm, modulateOhfdAudio, encodeWav16, OHFD_POWER_NA } from "./ohfd-audio.js";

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
    params: { callsign: "VK2FABC", ssid: 11, grid: "QF56od", powerDbm: -10, seq: 7, tier: 1, schema: 1, payload: { grid8Suffix: 47, altitudeM: 12360, tempC: -52, voltageMv: 3420, speedKt: 85, gpsLive: true, statusBits: 1 } },
    expected: "0164352455305024256236614631666026172352444164371073575016435262477107576313612723774752207515521403124373025601643521027644277456764525146326020330714216465402604540164352",
  },
  {
    name: "schema2-weather-ohfd120",
    params: { callsign: "4U1UN", ssid: 13, grid: "", powerDbm: OHFD_POWER_NA, seq: 0, tier: 2, schema: 2, payload: { voltageDv: 128, tempC: -12, pressureHpa: 1013, humidityPct: 68, windKt: 14, alarmFlags: 0x05 } },
    expected: "1325604070042345254205756345000341577607425707561532260132560452330375316703543462772027163305205461304551324513256042455764042011261021346365545374156753550644701261325604",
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
    name: "schema5-extcall-ohfd120",
    params: { callsign: "VP2E/W1A", ssid: 15, grid: "FK88lf", powerDbm: 37, seq: 1, tier: 2, schema: 5, payload: { suffix3: "B/P", caps: 0x41, aux14: 0x1234 } },
    expected: "1325604133534103006333121062010733740706276450211462534132560476477534024022124252601135416506242130564616175713256043556353437644624420466135663210370273146442450141325604",
  },
  {
    name: "schema6-precpos-ohfd30",
    params: { callsign: "GB100BBC", ssid: 9, grid: "IO91wm", powerDbm: 23, seq: 4, tier: 0, schema: 6, payload: { latSub7: 77, lonSub7: 31, courseDeg6: 45, speedKt: 18, voltageMv: 4140, tempC: 14 } },
    expected: "0153624450032241725521566120606330325474673672516672320015362402176605705454732405652315146676137322356416615201536244732576702267564633447154212467654373631623473750153624",
  },
  {
    name: "schema7-raw-ohfd60",
    params: { callsign: "K1ABC/P", ssid: 1, grid: "FN42gv", powerDbm: 0, seq: 6, tier: 1, schema: 7, payload: { rawHex: "2a55aa1234" } },
    expected: "0164352033507663437610376062716672020364236056327257522016435274463043353756712411343756402762573627637437747401643520302611200100204711353405714775445150757462637100164352",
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

// Regression checks: out-of-range integer wrap / >38-bit raw hex / NaN must throw (never silently wrap)
const BAD_CASES = [
  { name: "tier-wrap-256", params: { callsign: "NT7S", tier: 256, schema: 0, payload: {} } },
  { name: "ssid-wrap-256", params: { callsign: "NT7S", ssid: 256, tier: 0, schema: 0, payload: {} } },
  { name: "power-wrap-128", params: { callsign: "NT7S", powerDbm: 128, tier: 0, schema: 0, payload: {} } },
  { name: "balloon-grid8-wrap-256", params: { callsign: "NT7S", tier: 0, schema: 1, payload: { grid8Suffix: 256 } } },
  { name: "raw-over-38-bits", params: { callsign: "NT7S", tier: 0, schema: 7, payload: { rawHex: "FFFFFFFFFF" } } },
  { name: "nan-ssid", params: { callsign: "NT7S", ssid: "abc", tier: 0, schema: 0, payload: {} } },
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

import assert from "node:assert/strict";
import test from "node:test";
import { handleRequest } from "../src/index.js";

function makeMockEnv(overrides = {}) {
  const stored = new Map();
  return {
    stored,
    env: {
      SUPPORTED_SCHEMA: "1",
      MAX_JSONL_BYTES: "524288",
      MAX_AUDIO_BYTES: "3145728",
      TELEMETRY_BUCKET: {
        async put(key, value, opts) {
          stored.set(key, { value: new Uint8Array(value), opts });
        },
      },
      ...overrides,
    },
  };
}

function writeU16(arr, off, val) {
  arr[off] = val & 0xff;
  arr[off + 1] = (val >>> 8) & 0xff;
}

function writeU32(arr, off, val) {
  arr[off] = val & 0xff;
  arr[off + 1] = (val >>> 8) & 0xff;
  arr[off + 2] = (val >>> 16) & 0xff;
  arr[off + 3] = (val >>> 24) & 0xff;
}

/**
 * Build a real uncompressed (STORE) ZIP archive in memory so tests exercise full Central
 * Directory parsing, entry-name validation, and uncompressed-size limits.
 * Each entry is `{ name, data, declaredUncompSize? }`.
 */
function buildZip(entries) {
  const enc = new TextEncoder();
  const localParts = [];
  const cdParts = [];
  let offset = 0;

  for (const entry of entries) {
    const nameBytes = enc.encode(entry.name);
    const dataBytes =
      typeof entry.data === "string" ? enc.encode(entry.data) : new Uint8Array(entry.data);
    const uncompSize = entry.declaredUncompSize ?? dataBytes.length;

    const lh = new Uint8Array(30 + nameBytes.length);
    lh.set([0x50, 0x4b, 0x03, 0x04], 0);
    writeU16(lh, 4, 20);
    writeU32(lh, 18, dataBytes.length);
    writeU32(lh, 22, uncompSize);
    writeU16(lh, 26, nameBytes.length);
    lh.set(nameBytes, 30);

    localParts.push(lh, dataBytes);

    const cd = new Uint8Array(46 + nameBytes.length);
    cd.set([0x50, 0x4b, 0x01, 0x02], 0);
    writeU16(cd, 4, 20);
    writeU16(cd, 6, 20);
    writeU32(cd, 20, dataBytes.length);
    writeU32(cd, 24, uncompSize);
    writeU16(cd, 28, nameBytes.length);
    writeU32(cd, 42, offset);
    cd.set(nameBytes, 46);
    cdParts.push(cd);

    offset += lh.length + dataBytes.length;
  }

  const cdOffset = offset;
  const cdSize = cdParts.reduce((a, p) => a + p.length, 0);
  const eocd = new Uint8Array(22);
  eocd.set([0x50, 0x4b, 0x05, 0x06], 0);
  writeU16(eocd, 8, entries.length);
  writeU16(eocd, 10, entries.length);
  writeU32(eocd, 12, cdSize);
  writeU32(eocd, 16, cdOffset);

  const total = cdOffset + cdSize + eocd.length;
  const out = new Uint8Array(total);
  let p = 0;
  for (const part of [...localParts, ...cdParts, eocd]) {
    out.set(part, p);
    p += part.length;
  }
  return out;
}

function validZipBytes(extraTelemetryBytes = 16) {
  return buildZip([
    { name: "manifest.json", data: '{"schema_version":1}' },
    { name: "telemetry.jsonl", data: "x".repeat(extraTelemetryBytes) + "\n" },
  ]);
}

const VALID_HEADERS = {
  "content-type": "application/zip",
  "x-ohf-schema": "1",
  "x-ohf-version": "0.6.1",
  "x-ohf-install-id": "123e4567-e89b-42d3-a456-426614174000",
  "x-ohf-has-audio": "0",
};

test("GET /health returns 200 ok with configured schema", async () => {
  const { env } = makeMockEnv({ SUPPORTED_SCHEMA: "2" });
  const res = await handleRequest(new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/health"), env);
  assert.equal(res.status, 200);
  const body = await res.json();
  assert.equal(body.ok, true);
  assert.equal(body.schema, 2);
});

test("POST /v1/telemetry accepts valid ZIP bundle and stores under dated R2 key", async () => {
  const { env, stored } = makeMockEnv();
  const payload = validZipBytes(120);
  const req = new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry", {
    method: "POST",
    headers: VALID_HEADERS,
    body: payload,
  });
  const res = await handleRequest(req, env);
  assert.equal(res.status, 202);
  const json = await res.json();
  assert.equal(json.ok, true);
  assert.equal(json.bytes, payload.length);
  assert.equal(stored.size, 1);

  const [key, item] = [...stored.entries()][0];
  assert.match(key, /^v1\/\d{4}\/\d{2}\/\d{2}\/\d{8}T\d{6}Z_123e4567_[0-9a-f]{8}\.zip$/);
  assert.equal(item.opts.customMetadata.schema, "1");
  assert.equal(item.opts.customMetadata.version, "0.6.1");
  assert.equal(item.opts.customMetadata.has_audio, "0");
  assert.equal(item.value.length, payload.length);
});

test("rejects non-ZIP magic bytes and truncated ZIP without EOCD", async () => {
  const { env, stored } = makeMockEnv();
  const r1 = await handleRequest(
    new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry", {
      method: "POST",
      headers: VALID_HEADERS,
      body: new TextEncoder().encode("not a zip file"),
    }),
    env,
  );
  assert.equal(r1.status, 400);
  assert.equal((await r1.json()).error, "invalid_zip_archive");

  const truncated = new Uint8Array([0x50, 0x4b, 0x03, 0x04, 1, 2, 3, 4, 5, 6]);
  const r2 = await handleRequest(
    new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry", {
      method: "POST",
      headers: VALID_HEADERS,
      body: truncated,
    }),
    env,
  );
  assert.equal(r2.status, 400);
  assert.equal((await r2.json()).error, "invalid_zip_archive");
  assert.equal(stored.size, 0);
});

test("streams bounded body and aborts chunked upload over cap without Content-Length", async () => {
  const { env, stored } = makeMockEnv({ MAX_JSONL_BYTES: "64", MAX_AUDIO_BYTES: "2048" });
  let pulled = 0;
  const stream = new ReadableStream({
    pull(controller) {
      pulled += 1;
      if (pulled <= 10) {
        controller.enqueue(new Uint8Array(32).fill(0x50));
      } else {
        controller.close();
      }
    },
  });
  const req = new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry", {
    method: "POST",
    headers: { ...VALID_HEADERS, "x-ohf-has-audio": "0" },
    body: stream,
    duplex: "half",
  });
  const res = await handleRequest(req, env);
  assert.equal(res.status, 413);
  assert.ok(pulled <= 4, `expected early stream abort, pulled ${pulled} chunks`);
  assert.equal(stored.size, 0);

  // Audio cap allows valid audio ZIP larger than MAX_JSONL_BYTES
  const payload = buildZip([
    { name: "manifest.json", data: '{"schema_version":1}' },
    { name: "telemetry.jsonl", data: '{"kind":"busy_clip"}\n' },
    { name: "audio/busy_assert_20261220_120000Z.wav", data: "RIFF" + "0".repeat(80) },
  ]);
  const r2 = await handleRequest(
    new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry", {
      method: "POST",
      headers: { ...VALID_HEADERS, "x-ohf-has-audio": "1" },
      body: payload,
    }),
    env,
  );
  assert.equal(r2.status, 202);
  assert.equal(stored.size, 1);
});

test("rejects malformed Content-Length, invalid install ID, wrong schema, and R2 write errors cleanly", async () => {
  const { env } = makeMockEnv();

  const rLen = await handleRequest(
    new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry", {
      method: "POST",
      headers: { ...VALID_HEADERS, "content-length": "100abc" },
      body: validZipBytes(),
    }),
    env,
  );
  assert.equal(rLen.status, 400);
  assert.equal((await rLen.json()).error, "invalid_content_length");

  const rMethod = await handleRequest(
    new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry", { method: "GET" }),
    env,
  );
  assert.equal(rMethod.status, 405);

  const rInstall = await handleRequest(
    new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry", {
      method: "POST",
      headers: { ...VALID_HEADERS, "x-ohf-install-id": "NT7S" },
      body: validZipBytes(),
    }),
    env,
  );
  assert.equal(rInstall.status, 400);
  assert.equal((await rInstall.json()).error, "invalid_install_id");

  const rSchema = await handleRequest(
    new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry", {
      method: "POST",
      headers: { ...VALID_HEADERS, "x-ohf-schema": "99" },
      body: validZipBytes(),
    }),
    env,
  );
  assert.equal(rSchema.status, 400);
  assert.equal((await rSchema.json()).error, "unsupported_schema");

  const failEnv = makeMockEnv({
    TELEMETRY_BUCKET: {
      async put() {
        throw new Error("R2 transient error");
      },
    },
  }).env;
  const rFail = await handleRequest(
    new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry", {
      method: "POST",
      headers: VALID_HEADERS,
      body: validZipBytes(),
    }),
    failEnv,
  );
  assert.equal(rFail.status, 502);
  assert.equal((await rFail.json()).error, "storage_write_failed");
});

test("validates ZIP central directory: path traversal, audio flag consistency, and zip bombs", async () => {
  const { env, stored } = makeMockEnv({ MAX_JSONL_BYTES: "400", MAX_AUDIO_BYTES: "4096" });

  // 1) Valid audio bundle accepted when X-OHF-Has-Audio: 1.
  const audioZip = buildZip([
    { name: "manifest.json", data: '{"schema_version":1}' },
    { name: "telemetry.jsonl", data: '{"kind":"busy_clip"}\n' },
    { name: "audio/busy_assert_20261220_120000Z.wav", data: "RIFF" + "0".repeat(300) },
  ]);
  const rOk = await handleRequest(
    new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry", {
      method: "POST",
      headers: { ...VALID_HEADERS, "x-ohf-has-audio": "1" },
      body: audioZip,
    }),
    env,
  );
  assert.equal(rOk.status, 202);
  assert.equal(stored.size, 1);

  // 2) Path traversal entry rejected.
  const travZip = buildZip([
    { name: "manifest.json", data: "{}" },
    { name: "telemetry.jsonl", data: "{}\n" },
    { name: "../evil.txt", data: "pwn" },
  ]);
  const rTrav = await handleRequest(
    new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry", {
      method: "POST",
      headers: VALID_HEADERS,
      body: travZip,
    }),
    env,
  );
  assert.equal(rTrav.status, 400);
  assert.equal((await rTrav.json()).error, "unsafe_zip_entry_name");

  // 3) Audio entry present when X-OHF-Has-Audio is 0 -> rejected.
  const rUndeclared = await handleRequest(
    new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry", {
      method: "POST",
      headers: { ...VALID_HEADERS, "x-ohf-has-audio": "0" },
      body: buildZip([
        { name: "manifest.json", data: "{}" },
        { name: "telemetry.jsonl", data: "{}\n" },
        { name: "audio/busy_assert_20261220_120000Z.wav", data: "RIFF" },
      ]),
    }),
    env,
  );
  assert.equal(rUndeclared.status, 400);
  assert.equal((await rUndeclared.json()).error, "undeclared_audio_entry");

  // 4) Client sets X-OHF-Has-Audio: 1 to exceed JSONL cap without any audio/*.wav entry -> rejected.
  const rFakeAudio = await handleRequest(
    new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry", {
      method: "POST",
      headers: { ...VALID_HEADERS, "x-ohf-has-audio": "1" },
      body: validZipBytes(400),
    }),
    env,
  );
  assert.equal(rFakeAudio.status, 400);
  assert.equal((await rFakeAudio.json()).error, "has_audio_flag_without_audio_entries");

  // 5) Zip bomb (declared uncompressed size > 8 MiB for JSONL-only) -> rejected.
  const bombZip = buildZip([
    { name: "manifest.json", data: "{}" },
    { name: "telemetry.jsonl", data: "{}\n", declaredUncompSize: 12 * 1024 * 1024 },
  ]);
  const rBomb = await handleRequest(
    new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry", {
      method: "POST",
      headers: VALID_HEADERS,
      body: bombZip,
    }),
    env,
  );
  assert.equal(rBomb.status, 400);
  assert.equal((await rBomb.json()).error, "zip_uncompressed_too_large");

  // 6) Non-ZIP buffer that merely fakes PK\x03\x04 and PK\x05\x06 bytes -> rejected.
  const fake = new Uint8Array(64);
  fake.set([0x50, 0x4b, 0x03, 0x04], 0);
  fake.set([0x50, 0x4b, 0x05, 0x06], 42);
  const rFake = await handleRequest(
    new Request("https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry", {
      method: "POST",
      headers: VALID_HEADERS,
      body: fake,
    }),
    env,
  );
  assert.equal(rFake.status, 400);
  assert.equal((await rFake.json()).error, "invalid_zip_structure");
});

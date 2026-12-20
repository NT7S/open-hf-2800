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

/** Construct a minimal buffer with ZIP local header (PK\x03\x04) and EOCD (PK\x05\x06). */
function validZipBytes(extraLen = 16) {
  const buf = new Uint8Array(4 + extraLen + 22);
  buf[0] = 0x50;
  buf[1] = 0x4b;
  buf[2] = 0x03;
  buf[3] = 0x04;
  const eocd = 4 + extraLen;
  buf[eocd] = 0x50;
  buf[eocd + 1] = 0x4b;
  buf[eocd + 2] = 0x05;
  buf[eocd + 3] = 0x06;
  return buf;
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
  const { env, stored } = makeMockEnv({ MAX_JSONL_BYTES: "64", MAX_AUDIO_BYTES: "256" });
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

  // Audio cap allows 126-byte valid ZIP
  const payload = validZipBytes(100);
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

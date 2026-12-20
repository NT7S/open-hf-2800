/**
 * Write-only Cloudflare Worker + R2 ingest receiver for open-hf-2800 opt-in ML training telemetry.
 *
 * Security & privacy invariants:
 * - Strictly write-only: never lists, reads, or exposes any object in TELEMETRY_BUCKET.
 * - Zero secrets required in the open-source client binary.
 * - Streams request body with incremental hard byte caps (OOM-proof even on chunked POSTs).
 * - Enforces schema version, UUID install ID format, ZIP local-header (PK\x03\x04) + EOCD
 *   (PK\x05\x06) signatures, and strict numeric Content-Length before writing to R2.
 * - Does not persist client IP addresses in R2 object metadata.
 */

const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const VERSION_RE = /^[0-9A-Za-z._+-]{1,40}$/;
const DIGITS_RE = /^\d+$/;

function jsonResponse(body, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      "content-type": "application/json; charset=utf-8",
      "cache-control": "no-store",
    },
  });
}

function parsePositiveInt(val, fallback) {
  const s = String(val ?? "").trim();
  if (!DIGITS_RE.test(s)) {
    return fallback;
  }
  const n = Number.parseInt(s, 10);
  return Number.isSafeInteger(n) && n > 0 ? n : fallback;
}

function hasZipLocalHeader(bytes) {
  return (
    bytes.length >= 4 &&
    bytes[0] === 0x50 &&
    bytes[1] === 0x4b &&
    bytes[2] === 0x03 &&
    bytes[3] === 0x04
  );
}

/** Check for ZIP End-of-Central-Directory (PK\x05\x06) within the last 65,557 bytes. */
function hasZipEocd(bytes) {
  if (bytes.length < 22) {
    return false;
  }
  const minPos = Math.max(0, bytes.length - 65557);
  for (let i = bytes.length - 22; i >= minPos; i--) {
    if (
      bytes[i] === 0x50 &&
      bytes[i + 1] === 0x4b &&
      bytes[i + 2] === 0x05 &&
      bytes[i + 3] === 0x06
    ) {
      return true;
    }
  }
  return false;
}

function randomHex(nBytes) {
  const buf = new Uint8Array(nBytes);
  crypto.getRandomValues(buf);
  let out = "";
  for (const b of buf) {
    out += b.toString(16).padStart(2, "0");
  }
  return out;
}

/** Read request body incrementally, aborting immediately if size exceeds maxBytes. */
async function readBoundedBody(request, maxBytes) {
  if (!request.body) {
    return { ok: false, status: 400, error: "empty_body" };
  }
  const reader = request.body.getReader();
  const chunks = [];
  let total = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) {
        break;
      }
      if (!value || value.byteLength === 0) {
        continue;
      }
      total += value.byteLength;
      if (total > maxBytes) {
        await reader.cancel().catch(() => {});
        return { ok: false, status: 413, error: "payload_too_large" };
      }
      chunks.push(value);
    }
  } catch {
    return { ok: false, status: 400, error: "body_read_failed" };
  }
  if (total === 0) {
    return { ok: false, status: 400, error: "empty_body" };
  }
  const out = new Uint8Array(total);
  let offset = 0;
  for (const c of chunks) {
    out.set(c, offset);
    offset += c.byteLength;
  }
  return { ok: true, bytes: out };
}

export async function handleRequest(request, env) {
  const url = new URL(request.url);
  const supportedSchema = String(env?.SUPPORTED_SCHEMA ?? "1").trim() || "1";

  if (url.pathname === "/health" && request.method === "GET") {
    return jsonResponse(
      {
        ok: true,
        service: "ohf-telemetry-ingest",
        schema: parsePositiveInt(supportedSchema, 1),
      },
      200,
    );
  }

  if (url.pathname !== "/v1/telemetry") {
    return jsonResponse({ ok: false, error: "not_found" }, 404);
  }

  if (request.method !== "POST") {
    return jsonResponse({ ok: false, error: "method_not_allowed" }, 405);
  }

  if (!env || !env.TELEMETRY_BUCKET) {
    return jsonResponse({ ok: false, error: "storage_not_configured" }, 500);
  }

  const schema = (request.headers.get("x-ohf-schema") ?? "").trim();
  if (schema !== supportedSchema) {
    return jsonResponse(
      { ok: false, error: "unsupported_schema", expected: supportedSchema },
      400,
    );
  }

  const installId = (request.headers.get("x-ohf-install-id") ?? "").trim().toLowerCase();
  if (!UUID_RE.test(installId)) {
    return jsonResponse({ ok: false, error: "invalid_install_id" }, 400);
  }

  const appVersion = (request.headers.get("x-ohf-version") ?? "unknown").trim();
  if (!VERSION_RE.test(appVersion)) {
    return jsonResponse({ ok: false, error: "invalid_version" }, 400);
  }

  const hasAudio = (request.headers.get("x-ohf-has-audio") ?? "0").trim() === "1";
  const maxBytes = hasAudio
    ? parsePositiveInt(env.MAX_AUDIO_BYTES, 3 * 1024 * 1024)
    : parsePositiveInt(env.MAX_JSONL_BYTES, 512 * 1024);

  const declaredLen = request.headers.get("content-length");
  if (declaredLen !== null) {
    const trimmedLen = declaredLen.trim();
    if (!DIGITS_RE.test(trimmedLen)) {
      return jsonResponse({ ok: false, error: "invalid_content_length" }, 400);
    }
    const parsed = Number.parseInt(trimmedLen, 10);
    if (!Number.isSafeInteger(parsed) || parsed <= 0) {
      return jsonResponse({ ok: false, error: "invalid_content_length" }, 400);
    }
    if (parsed > maxBytes) {
      return jsonResponse({ ok: false, error: "payload_too_large", max_bytes: maxBytes }, 413);
    }
  }

  const contentType = (request.headers.get("content-type") ?? "").toLowerCase();
  if (
    !contentType.startsWith("application/zip") &&
    !contentType.startsWith("application/octet-stream")
  ) {
    return jsonResponse({ ok: false, error: "invalid_content_type" }, 415);
  }

  const readRes = await readBoundedBody(request, maxBytes);
  if (!readRes.ok) {
    const extra = readRes.status === 413 ? { max_bytes: maxBytes } : {};
    return jsonResponse({ ok: false, error: readRes.error, ...extra }, readRes.status);
  }

  const bytes = readRes.bytes;
  if (!hasZipLocalHeader(bytes) || !hasZipEocd(bytes)) {
    return jsonResponse({ ok: false, error: "invalid_zip_archive" }, 400);
  }

  const now = new Date();
  const yyyy = now.getUTCFullYear();
  const mm = String(now.getUTCMonth() + 1).padStart(2, "0");
  const dd = String(now.getUTCDate()).padStart(2, "0");
  const stamp = now.toISOString().replace(/[-:]/g, "").replace(/\.\d+Z$/, "Z");
  const bundleId = `${stamp}_${installId.slice(0, 8)}_${randomHex(4)}`;
  const key = `v${supportedSchema}/${yyyy}/${mm}/${dd}/${bundleId}.zip`;

  try {
    await env.TELEMETRY_BUCKET.put(key, bytes, {
      httpMetadata: {
        contentType: "application/zip",
      },
      customMetadata: {
        schema: supportedSchema,
        version: appVersion,
        install_id: installId,
        has_audio: hasAudio ? "1" : "0",
        bytes: String(bytes.length),
        received_utc: now.toISOString(),
      },
    });
  } catch {
    return jsonResponse({ ok: false, error: "storage_write_failed" }, 502);
  }

  return jsonResponse({ ok: true, id: bundleId, bytes: bytes.length }, 202);
}

export default {
  async fetch(request, env) {
    return handleRequest(request, env);
  },
};

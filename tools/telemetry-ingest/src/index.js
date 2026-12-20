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
const AUDIO_ENTRY_RE = /^audio\/[A-Za-z0-9_.-]{12,80}\.wav$/;
const MAX_ZIP_ENTRIES = 64;
const MAX_UNCOMPRESSED_JSONL_BYTES = 8 * 1024 * 1024;
const MAX_UNCOMPRESSED_AUDIO_BYTES = 16 * 1024 * 1024;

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

function readU16LE(bytes, off) {
  return bytes[off] | (bytes[off + 1] << 8);
}

function readU32LE(bytes, off) {
  return (
    (bytes[off] |
      (bytes[off + 1] << 8) |
      (bytes[off + 2] << 16) |
      (bytes[off + 3] << 24)) >>>
    0
  );
}

/**
 * Parse the ZIP End-of-Central-Directory (PK\x05\x06) and every Central Directory entry
 * (PK\x01\x02) to validate archive structure before storing in R2:
 * - Rejects fake magic-byte blobs, Zip64 overflow sentinels, path traversal (`..`, `/`, `\`),
 *   unknown filenames, excessive entry counts, and zip-bomb uncompressed sizes.
 * - Requires both `manifest.json` and `telemetry.jsonl`.
 * - Enforces consistency between `X-OHF-Has-Audio` and `audio/*.wav` entries.
 */
function validateTelemetryZip(bytes, hasAudio, maxJsonlBytes) {
  if (!hasZipLocalHeader(bytes) || bytes.length < 22) {
    return { ok: false, error: "invalid_zip_archive" };
  }
  const minPos = Math.max(0, bytes.length - 65557);
  let eocdPos = -1;
  for (let i = bytes.length - 22; i >= minPos; i--) {
    if (
      bytes[i] === 0x50 &&
      bytes[i + 1] === 0x4b &&
      bytes[i + 2] === 0x05 &&
      bytes[i + 3] === 0x06
    ) {
      const commentLen = readU16LE(bytes, i + 20);
      if (i + 22 + commentLen === bytes.length) {
        eocdPos = i;
        break;
      }
    }
  }
  if (eocdPos < 0) {
    return { ok: false, error: "invalid_zip_archive" };
  }

  const diskNum = readU16LE(bytes, eocdPos + 4);
  const cdDisk = readU16LE(bytes, eocdPos + 6);
  const diskEntries = readU16LE(bytes, eocdPos + 8);
  const totalEntries = readU16LE(bytes, eocdPos + 10);
  const cdSize = readU32LE(bytes, eocdPos + 12);
  const cdOffset = readU32LE(bytes, eocdPos + 16);

  if (
    diskNum !== 0 ||
    cdDisk !== 0 ||
    diskEntries !== totalEntries ||
    totalEntries < 2 ||
    totalEntries > MAX_ZIP_ENTRIES ||
    cdOffset + cdSize > eocdPos
  ) {
    return { ok: false, error: "invalid_zip_structure" };
  }

  const decoder = new TextDecoder("utf-8", { fatal: true });
  const maxUncompressed = hasAudio
    ? MAX_UNCOMPRESSED_AUDIO_BYTES
    : MAX_UNCOMPRESSED_JSONL_BYTES;

  let pos = cdOffset;
  const cdEnd = cdOffset + cdSize;
  let seenManifest = false;
  let seenTelemetry = false;
  let audioCount = 0;
  let totalUncompressed = 0;

  for (let idx = 0; idx < totalEntries; idx++) {
    if (pos + 46 > cdEnd) {
      return { ok: false, error: "invalid_zip_structure" };
    }
    if (
      bytes[pos] !== 0x50 ||
      bytes[pos + 1] !== 0x4b ||
      bytes[pos + 2] !== 0x01 ||
      bytes[pos + 3] !== 0x02
    ) {
      return { ok: false, error: "invalid_zip_structure" };
    }
    const compSize = readU32LE(bytes, pos + 20);
    const uncompSize = readU32LE(bytes, pos + 24);
    const nameLen = readU16LE(bytes, pos + 28);
    const extraLen = readU16LE(bytes, pos + 30);
    const commentLen = readU16LE(bytes, pos + 32);
    const localHeaderOff = readU32LE(bytes, pos + 42);

    if (
      compSize === 0xffffffff ||
      uncompSize === 0xffffffff ||
      localHeaderOff === 0xffffffff ||
      localHeaderOff + 30 > cdOffset ||
      pos + 46 + nameLen + extraLen + commentLen > cdEnd
    ) {
      return { ok: false, error: "invalid_zip_structure" };
    }

    let name;
    try {
      name = decoder.decode(bytes.subarray(pos + 46, pos + 46 + nameLen));
    } catch {
      return { ok: false, error: "invalid_zip_entry_name" };
    }

    if (
      name.includes("..") ||
      name.includes("\\") ||
      name.startsWith("/") ||
      /[\x00-\x1f\x7f]/.test(name)
    ) {
      return { ok: false, error: "unsafe_zip_entry_name" };
    }

    if (name === "manifest.json") {
      seenManifest = true;
    } else if (name === "telemetry.jsonl") {
      seenTelemetry = true;
    } else if (AUDIO_ENTRY_RE.test(name)) {
      if (!hasAudio) {
        return { ok: false, error: "undeclared_audio_entry" };
      }
      audioCount += 1;
    } else {
      return { ok: false, error: "disallowed_zip_entry_name" };
    }

    totalUncompressed += uncompSize;
    if (totalUncompressed > maxUncompressed) {
      return { ok: false, error: "zip_uncompressed_too_large" };
    }

    pos += 46 + nameLen + extraLen + commentLen;
  }

  if (pos !== cdEnd || !seenManifest || !seenTelemetry) {
    return { ok: false, error: "missing_required_zip_entries" };
  }
  if (hasAudio && bytes.length > maxJsonlBytes && audioCount === 0) {
    return { ok: false, error: "has_audio_flag_without_audio_entries" };
  }
  return { ok: true, entryCount: totalEntries, audioCount };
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
  const maxJsonlBytes = parsePositiveInt(env.MAX_JSONL_BYTES, 512 * 1024);
  const maxBytes = hasAudio
    ? parsePositiveInt(env.MAX_AUDIO_BYTES, 3 * 1024 * 1024)
    : maxJsonlBytes;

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
  const zipCheck = validateTelemetryZip(bytes, hasAudio, maxJsonlBytes);
  if (!zipCheck.ok) {
    return jsonResponse({ ok: false, error: zipCheck.error }, 400);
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

# `open-hf-2800` Cloudflare Worker + R2 Telemetry Ingest

Write-only HTTPS ingest receiver for opt-in, anonymized `open-hf-2800` ML training telemetry bundles (`POST /v1/telemetry`).

- **Zero secrets in client binaries** — the endpoint is strictly write-only (never lists or reads R2).
- **Free-tier friendly** — Cloudflare R2 includes 10 GB/month storage and zero egress fees; Workers free tier includes 100k requests/day.
- **Hard validation** — enforces `X-OHF-Schema: 1`, UUID `X-OHF-Install-Id`, full ZIP Central Directory entry allowlisting (`manifest.json`, `telemetry.jsonl`, `audio/<safe>.wav` — blocking path traversal, zip bombs, and mismatched `X-OHF-Has-Audio` flags), and strict size caps (`512 KiB` JSONL-only, `3 MiB` with optional RX audio clips).
- **No IP logging** — client IP addresses are never written to R2 metadata.

## 1. Local Unit Tests

```bash
node --test tools/telemetry-ingest/test/worker.test.mjs
```

## 2. Deploy to Cloudflare Workers + R2

```bash
cd tools/telemetry-ingest

# Sign in to Cloudflare (one-time)
npx wrangler login

# Create the private write-only R2 bucket (one-time)
npx wrangler r2 bucket create ohf-ml-telemetry

# Deploy the Worker
npx wrangler deploy
```

### Verify the Deployed Endpoint
By default, Wrangler deploys the Worker to your `*.workers.dev` HTTPS URL (e.g. `https://ohf-telemetry-ingest.nt7s.workers.dev`):

```bash
curl -sS https://ohf-telemetry-ingest.nt7s.workers.dev/health
# {"ok":true,"service":"ohf-telemetry-ingest","schema":1}
```

### Optional: Custom Domain & WAF Rate-Limit Rule
If you manage your own domain's DNS on Cloudflare, you can also attach a Custom Domain in **Workers & Pages** → `ohf-telemetry-ingest` → **Settings → Domains & Routes**, and add a Cloudflare WAF rate-limiting rule on `/v1/telemetry` (e.g., max **20 requests / 10 minutes per IP**) to guard against accidental client loops or spam.

## 3. Sync Collected Data onto `random` for ML Training

Create a read-only R2 API token in Cloudflare Dashboard → **R2 → Manage R2 API Tokens**, configure an `rclone` remote named `ohf-r2`, and sync down whenever you want to retrain:

```bash
rclone sync ohf-r2:ohf-ml-telemetry ~/datasets/open-hf-2800/raw/
```

Each uploaded `.zip` contains:
- `manifest.json` — schema version, `open-hf-2800` version, OS/arch, CAT rig model, coarse 4-char `rx_grid4`, `install_id`, event counts, and audio clip inventory.
- `telemetry.jsonl` — strict allowlist of scrubbed PHY/L2/ACM/BUSY/propagation JSONL events (callsigns salted-SHA256 hashed, grids truncated to 4 chars, zero chat/files/filenames/passcodes/paths).
- `audio/*.wav` *(only when the operator explicitly opts into audio clips)* — short 12 kHz mono 16-bit WAV clips of `BUSY` assert events, clear-channel background noise references, and failed bursts (when local failed-burst WAV saving is also enabled). **Privacy note:** unlike JSONL, raw RX audio waveforms are not hashed and can identify stations via decodable OHF headers, voice, CW, or other digital modes.

## 4. Check Collection Progress & `v2` Retraining Readiness

`inspect_r2.py` (Python 3.11+ stdlib only, zero pip dependencies) prints a live summary of uploaded bundles, unique stations, event kinds, ML-vs-Classic disagreements, audio clips, privacy audit flags, and `v2` retraining readiness gauges:

```bash
# Fast metadata-only summary straight from R2 (uses CLOUDFLARE_API_TOKEN or Wrangler login)
python3 tools/telemetry-ingest/inspect_r2.py --fast

# Deep-inspect 40 diverse bundles (caching zips locally for instant reruns)
python3 tools/telemetry-ingest/inspect_r2.py --cache-dir /tmp/ohf-r2-cache

# Deep-inspect EVERY bundle in R2 (incremental local cache)
python3 tools/telemetry-ingest/inspect_r2.py --all --cache-dir ~/datasets/open-hf-2800/raw

# Offline inspection of an rclone-synced directory
python3 tools/telemetry-ingest/inspect_r2.py --local-dir ~/datasets/open-hf-2800/raw
```

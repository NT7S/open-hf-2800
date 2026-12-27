#!/usr/bin/env python3
"""Inspect open-hf-2800 ML training telemetry bundles in Cloudflare R2 or a local directory.

Zero external dependencies (Python 3.11+ stdlib only).

Examples:
  # Fast metadata summary straight from Cloudflare R2 (uses CLOUDFLARE_API_TOKEN or Wrangler login)
  python3 tools/telemetry-ingest/inspect_r2.py --fast

  # Metadata summary + deep inspection of 40 diverse bundles (with local cache for instant reruns)
  python3 tools/telemetry-ingest/inspect_r2.py --cache-dir /tmp/ohf-r2-cache

  # Deep-inspect ALL bundles in R2 (caching locally so future runs only fetch new bundles)
  python3 tools/telemetry-ingest/inspect_r2.py --all --cache-dir ~/datasets/open-hf-2800/raw

  # Offline inspection of an rclone-synced directory (zero API calls)
  python3 tools/telemetry-ingest/inspect_r2.py --local-dir ~/datasets/open-hf-2800/raw
"""

from __future__ import annotations

import argparse
import io
import json
import os
import shutil
import subprocess
import sys
import tomllib
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from collections import Counter, defaultdict
from pathlib import Path
from typing import Any

CF_API_BASE = "https://api.cloudflare.com/client/v4"
DEFAULT_BUCKET = "ohf-ml-telemetry"

# Retraining readiness targets (minimum viable hybrid v2 targets)
TARGET_BUSY_CLIPS = 200
TARGET_BUSY_STATIONS = 10
TARGET_ACM_STEPS = 3000
TARGET_ACM_STATIONS = 10
TARGET_PROP_SPOTS = 5000
TARGET_PROP_STATIONS = 25

PRIVACY_FORBIDDEN_KEYS = (
    "text",
    "msg",
    "message",
    "filename",
    "path",
    "passcode",
    "callsign",
    "peer_callsign",
    "src",
    "dst",
)


def fmt_bytes(n: int) -> str:
    val = float(n)
    for unit in ("B", "KiB", "MiB", "GiB"):
        if val < 1024.0 or unit == "GiB":
            return f"{val:.2f} {unit}" if unit != "B" else f"{int(val)} B"
        val /= 1024.0
    return f"{n} B"


def progress_bar(cur: int, target: int, width: int = 18) -> str:
    frac = min(1.0, max(0.0, cur / max(target, 1)))
    filled = int(round(frac * width))
    pct = min(100, int(round(frac * 100)))
    return f"[{'#' * filled}{'-' * (width - filled)}] {pct:3d}% ({cur:,}/{target:,})"


def find_cloudflare_token() -> tuple[str | None, str]:
    """Locate a Cloudflare bearer token without ever printing it."""
    env_tok = os.environ.get("CLOUDFLARE_API_TOKEN", "").strip()
    if env_tok:
        return env_tok, "CLOUDFLARE_API_TOKEN"

    candidates = [
        Path.home() / ".config" / ".wrangler" / "config" / "default.toml",
        Path.home() / ".wrangler" / "config" / "default.toml",
        Path.home() / "Library" / "Preferences" / ".wrangler" / "config" / "default.toml",
    ]
    xdg = os.environ.get("XDG_CONFIG_HOME", "").strip()
    if xdg:
        candidates.insert(0, Path(xdg) / ".wrangler" / "config" / "default.toml")

    for p in candidates:
        if p.is_file():
            try:
                data = tomllib.loads(p.read_text(encoding="utf-8"))
                tok = str(data.get("oauth_token", "")).strip()
                if tok:
                    return tok, f"wrangler ({p.name})"
            except Exception:
                continue
    return None, "none"


def refresh_wrangler_oauth() -> bool:
    """Ask wrangler to refresh its short-lived OAuth access token using its saved refresh_token."""
    wrangler = shutil.which("wrangler")
    npx = shutil.which("npx")
    cmd: list[str] | None = None
    if wrangler:
        cmd = [wrangler, "whoami"]
    elif npx:
        cmd = [npx, "--yes", "wrangler", "whoami"]
    if not cmd:
        return False
    try:
        res = subprocess.run(
            cmd,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=25,
            check=False,
        )
        return res.returncode == 0
    except Exception:
        return False


def cf_request(
    token: str,
    path: str,
    query: dict[str, Any] | None = None,
    *,
    raw_bytes: bool = False,
) -> Any:
    url = f"{CF_API_BASE}{path}"
    if query:
        qs = urllib.parse.urlencode({k: v for k, v in query.items() if v is not None})
        if qs:
            url = f"{url}?{qs}"
    req = urllib.request.Request(
        url,
        headers={
            "Authorization": f"Bearer {token}",
            "User-Agent": "ohf-inspect-r2/1.0",
        },
        method="GET",
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            data = resp.read()
    except urllib.error.HTTPError as e:
        body = ""
        try:
            body = e.read().decode("utf-8", errors="replace")[:300]
        except Exception:
            pass
        hint = ""
        if e.code in (401, 403):
            hint = (
                "\nHint: run `npx wrangler login` (or refresh with `npx wrangler whoami`) "
                "or export a Cloudflare API token with R2 Read permissions as CLOUDFLARE_API_TOKEN."
            )
        raise SystemExit(f"Cloudflare API error HTTP {e.code} on {path}: {body}{hint}") from None
    except urllib.error.URLError as e:
        raise SystemExit(f"Network error contacting Cloudflare API: {e}") from None

    if raw_bytes:
        return data
    parsed = json.loads(data.decode("utf-8"))
    if isinstance(parsed, dict) and parsed.get("success") is False:
        raise SystemExit(f"Cloudflare API reported failure on {path}: {parsed.get('errors')}")
    return parsed


def resolve_account_id(token: str, explicit_id: str | None) -> tuple[str, str]:
    if explicit_id:
        return explicit_id, explicit_id
    env_id = os.environ.get("CLOUDFLARE_ACCOUNT_ID", "").strip()
    if env_id:
        return env_id, env_id
    res = cf_request(token, "/accounts")
    accts = res.get("result") or []
    if not accts:
        raise SystemExit("No Cloudflare accounts found for the authenticated token.")
    return str(accts[0]["id"]), str(accts[0].get("name", accts[0]["id"]))


def list_r2_objects(token: str, account_id: str, bucket: str, prefix: str = "") -> list[dict[str, Any]]:
    objs: list[dict[str, Any]] = []
    cursor: str | None = None
    while True:
        q: dict[str, Any] = {"per_page": 1000}
        if prefix:
            q["prefix"] = prefix
        if cursor:
            q["cursor"] = cursor
        res = cf_request(token, f"/accounts/{account_id}/r2/buckets/{bucket}/objects", q)
        batch = res.get("result")
        if isinstance(batch, dict):
            batch = batch.get("objects", [])
        if isinstance(batch, list):
            objs.extend(batch)
        rinfo = res.get("result_info") or {}
        if not rinfo.get("is_truncated") or not rinfo.get("cursor"):
            break
        cursor = str(rinfo["cursor"])
    return objs


def inspect_zip_bytes(
    raw: bytes,
    *,
    install_hint: str,
    agg: dict[str, Any],
) -> None:
    try:
        zf = zipfile.ZipFile(io.BytesIO(raw))
    except zipfile.BadZipFile:
        agg["bad_zips"] += 1
        return

    with zf:
        st_id = install_hint
        manifest: dict[str, Any] | None = None
        if "manifest.json" in zf.namelist():
            try:
                manifest = json.loads(zf.read("manifest.json").decode("utf-8"))
                if manifest.get("install_id"):
                    st_id = str(manifest["install_id"])[:8]
            except Exception:
                manifest = None

        prof = agg["station_profiles"][st_id]
        if manifest:
            if manifest.get("os"):
                prof["os"].add(str(manifest["os"]))
            if manifest.get("rx_grid4"):
                prof["grid4"].add(str(manifest["rx_grid4"]))
            if manifest.get("cat_rig_name"):
                prof["rig"].add(str(manifest["cat_rig_name"]))

        for name in zf.namelist():
            if name.endswith(".wav"):
                agg["audio_clips"]["total"] += 1
                prof["clips"] += 1
                if "busy_assert" in name:
                    agg["audio_clips"]["busy_assert"] += 1
                elif "clear_bg" in name:
                    agg["audio_clips"]["clear_bg"] += 1
                elif "hdrfail" in name or "fail" in name:
                    agg["audio_clips"]["hdr_or_crc_fail"] += 1
                else:
                    agg["audio_clips"]["other"] += 1
            elif name.endswith(".jsonl"):
                text = zf.read(name).decode("utf-8", errors="replace")
                for line in text.splitlines():
                    s = line.strip()
                    if not s:
                        continue
                    try:
                        ev = json.loads(s)
                    except Exception:
                        continue
                    if not isinstance(ev, dict):
                        continue
                    kind = str(ev.get("kind") or ev.get("event") or "unknown")
                    agg["event_kinds"][kind] += 1
                    prof["event_kinds"][kind] += 1

                    band = ev.get("band")
                    if isinstance(band, str) and band:
                        agg["bands"][band] += 1

                    bmode = ev.get("busy_ml_mode")
                    if isinstance(bmode, str) and bmode:
                        agg["busy_modes"][bmode] += 1
                    if (
                        isinstance(ev.get("ml_busy_pred"), bool)
                        and isinstance(ev.get("channel_busy"), bool)
                        and ev["ml_busy_pred"] != ev["channel_busy"]
                    ):
                        agg["busy_disagreements"] += 1

                    amode = ev.get("acm_mode")
                    if isinstance(amode, str) and amode:
                        agg["acm_modes"][amode] += 1
                    if kind == "acm_step":
                        agg["acm_steps"] += 1
                        if amode == "shadow" or ev.get("ml_gear"):
                            agg["acm_shadow_or_ml"] += 1
                    if kind in ("spot_rx", "ohfd_rx", "rx"):
                        if ev.get("rx_grid4") or ev.get("tx_grid4") or kind in ("spot_rx", "ohfd_rx"):
                            agg["prop_spots"] += 1

                    for bad_k in PRIVACY_FORBIDDEN_KEYS:
                        val = ev.get(bad_k)
                        if isinstance(val, str) and val and not val.startswith("h:") and len(val) < 24:
                            agg["privacy_flags"].append((kind, bad_k))


def make_empty_deep_agg() -> dict[str, Any]:
    return {
        "inspected_bundles": 0,
        "bad_zips": 0,
        "event_kinds": Counter(),
        "bands": Counter(),
        "busy_modes": Counter(),
        "busy_disagreements": 0,
        "acm_modes": Counter(),
        "acm_steps": 0,
        "acm_shadow_or_ml": 0,
        "prop_spots": 0,
        "audio_clips": Counter(),
        "privacy_flags": [],
        "station_profiles": defaultdict(
            lambda: {"os": set(), "grid4": set(), "rig": set(), "clips": 0, "event_kinds": Counter()}
        ),
    }


def select_diverse_sample(objects: list[dict[str, Any]], limit: int) -> list[dict[str, Any]]:
    if limit <= 0 or len(objects) <= limit:
        return list(objects)
    by_st: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for o in objects:
        iid = str((o.get("custom_metadata") or {}).get("install_id", "unknown"))[:8]
        by_st[iid].append(o)

    per_st = max(4, limit // max(len(by_st), 1))
    picked: list[dict[str, Any]] = []
    seen: set[str] = set()
    for _, items in sorted(by_st.items(), key=lambda kv: len(kv[1]), reverse=True):
        jsonl_big = sorted(
            (o for o in items if (o.get("custom_metadata") or {}).get("has_audio") != "1"),
            key=lambda o: int(o.get("size") or 0),
            reverse=True,
        )
        newest = sorted(items, key=lambda o: str(o.get("last_modified") or ""), reverse=True)
        audios = sorted(
            (o for o in items if (o.get("custom_metadata") or {}).get("has_audio") == "1"),
            key=lambda o: str(o.get("last_modified") or ""),
            reverse=True,
        )
        st_count = 0
        for o in jsonl_big[: max(2, per_st // 2)] + newest[: max(2, per_st // 3)] + audios[: max(2, per_st // 3)]:
            k = str(o.get("key") or "")
            if k and k not in seen and st_count < per_st and len(picked) < limit:
                seen.add(k)
                picked.append(o)
                st_count += 1
    return picked


def main() -> None:
    ap = argparse.ArgumentParser(
        description="Inspect open-hf-2800 ML training telemetry in Cloudflare R2 or a local directory."
    )
    ap.add_argument("--bucket", default=DEFAULT_BUCKET, help=f"R2 bucket name (default: {DEFAULT_BUCKET})")
    ap.add_argument("--account-id", default=None, help="Cloudflare Account ID (auto-detected if omitted)")
    ap.add_argument("--prefix", default="", help="Optional R2 key prefix (e.g. v1/2026/12/)")
    ap.add_argument("--fast", action="store_true", help="Metadata-only summary (do not download/unzip bundles)")
    ap.add_argument("--sample", type=int, default=40, help="Number of diverse bundles to deep-inspect (default: 40)")
    ap.add_argument("--all", action="store_true", help="Deep-inspect every bundle in R2 (pair with --cache-dir)")
    ap.add_argument("--cache-dir", type=Path, default=None, help="Cache downloaded R2 zips locally to skip re-downloads")
    ap.add_argument("--local-dir", type=Path, default=None, help="Inspect a local rclone-synced directory offline")
    ap.add_argument("--json", action="store_true", help="Emit machine-readable JSON summary")
    args = ap.parse_args()

    meta_by_day: dict[str, list[int]] = defaultdict(lambda: [0, 0])
    meta_by_ver: Counter[str] = Counter()
    meta_by_st: dict[str, dict[str, Any]] = defaultdict(
        lambda: {"bundles": 0, "audio_bundles": 0, "bytes": 0, "versions": set(), "first_utc": "", "last_utc": ""}
    )
    total_bundles = 0
    total_bytes = 0
    with_audio_cnt = 0
    with_audio_bytes = 0
    jsonl_only_cnt = 0
    jsonl_only_bytes = 0
    oldest_utc = ""
    newest_utc = ""

    deep = make_empty_deep_agg()
    source_label = ""

    if args.local_dir is not None:
        if not args.local_dir.is_dir():
            raise SystemExit(f"Local directory not found: {args.local_dir}")
        source_label = f"local:{args.local_dir}"
        zips = sorted(args.local_dir.rglob("*.zip"))
        for zp in zips:
            raw = zp.read_bytes()
            sz = len(raw)
            total_bundles += 1
            total_bytes += sz
            # Extract basic metadata from manifest.json
            iid = zp.stem.split("_")[1][:8] if "_" in zp.stem else "unknown"
            ver = "unknown"
            ts = ""
            has_aud = False
            try:
                with zipfile.ZipFile(io.BytesIO(raw)) as zf:
                    if "manifest.json" in zf.namelist():
                        m = json.loads(zf.read("manifest.json").decode("utf-8"))
                        iid = str(m.get("install_id") or iid)[:8]
                        ver = str(m.get("software_version") or "unknown")
                        ts = str(m.get("created_utc") or "")
                        has_aud = bool(m.get("has_audio"))
            except Exception:
                pass
            day = ts[:10] if len(ts) >= 10 else "unknown"
            meta_by_day[day][0] += 1
            meta_by_day[day][1] += sz
            meta_by_ver[ver] += 1
            if has_aud:
                with_audio_cnt += 1
                with_audio_bytes += sz
            else:
                jsonl_only_cnt += 1
                jsonl_only_bytes += sz
            st = meta_by_st[iid]
            st["bundles"] += 1
            if has_aud:
                st["audio_bundles"] += 1
            st["bytes"] += sz
            st["versions"].add(ver)
            if ts:
                if not st["first_utc"] or ts < st["first_utc"]:
                    st["first_utc"] = ts
                if not st["last_utc"] or ts > st["last_utc"]:
                    st["last_utc"] = ts
                if not oldest_utc or ts < oldest_utc:
                    oldest_utc = ts
                if not newest_utc or ts > newest_utc:
                    newest_utc = ts
            if not args.fast:
                deep["inspected_bundles"] += 1
                inspect_zip_bytes(raw, install_hint=iid, agg=deep)
    else:
        token, tok_src = find_cloudflare_token()
        if not token:
            raise SystemExit(
                "No Cloudflare credentials found.\n"
                "Either run `npx wrangler login` once, set CLOUDFLARE_API_TOKEN, "
                "or pass `--local-dir <path>` to inspect an rclone-synced folder offline."
            )
        try:
            acct_id, acct_name = resolve_account_id(token, args.account_id)
        except SystemExit as first_err:
            if tok_src.startswith("wrangler") and "HTTP 40" in str(first_err) and refresh_wrangler_oauth():
                new_tok, tok_src = find_cloudflare_token()
                if new_tok:
                    token = new_tok
                    acct_id, acct_name = resolve_account_id(token, args.account_id)
                else:
                    raise
            else:
                raise
        source_label = f"r2://{args.bucket} ({acct_name}, auth={tok_src})"
        objects = list_r2_objects(token, acct_id, args.bucket, prefix=args.prefix)
        for o in objects:
            sz = int(o.get("size") or 0)
            cm = o.get("custom_metadata") or {}
            ts = str(o.get("last_modified") or cm.get("received_utc") or "")
            iid = str(cm.get("install_id") or "unknown")[:8]
            ver = str(cm.get("version") or "unknown")
            has_aud = cm.get("has_audio") == "1"

            total_bundles += 1
            total_bytes += sz
            day = ts[:10] if len(ts) >= 10 else "unknown"
            meta_by_day[day][0] += 1
            meta_by_day[day][1] += sz
            meta_by_ver[ver] += 1
            if has_aud:
                with_audio_cnt += 1
                with_audio_bytes += sz
            else:
                jsonl_only_cnt += 1
                jsonl_only_bytes += sz
            st = meta_by_st[iid]
            st["bundles"] += 1
            if has_aud:
                st["audio_bundles"] += 1
            st["bytes"] += sz
            st["versions"].add(ver)
            if ts:
                if not st["first_utc"] or ts < st["first_utc"]:
                    st["first_utc"] = ts
                if not st["last_utc"] or ts > st["last_utc"]:
                    st["last_utc"] = ts
                if not oldest_utc or ts < oldest_utc:
                    oldest_utc = ts
                if not newest_utc or ts > newest_utc:
                    newest_utc = ts

        if not args.fast and objects:
            targets = objects if args.all else select_diverse_sample(objects, args.sample)
            for o in targets:
                key = str(o["key"])
                iid = str((o.get("custom_metadata") or {}).get("install_id") or "unknown")[:8]
                raw: bytes | None = None
                cache_path: Path | None = None
                if args.cache_dir is not None:
                    cache_path = args.cache_dir / key
                    if cache_path.is_file():
                        raw = cache_path.read_bytes()
                if raw is None:
                    enc_key = urllib.parse.quote(key, safe="")
                    raw = cf_request(
                        token,
                        f"/accounts/{acct_id}/r2/buckets/{args.bucket}/objects/{enc_key}",
                        raw_bytes=True,
                    )
                    if cache_path is not None:
                        cache_path.parent.mkdir(parents=True, exist_ok=True)
                        cache_path.write_bytes(raw)
                deep["inspected_bundles"] += 1
                inspect_zip_bytes(raw, install_hint=iid, agg=deep)

    summary = {
        "source": source_label,
        "total_bundles": total_bundles,
        "total_bytes": total_bytes,
        "unique_stations": len(meta_by_st),
        "jsonl_only": {"bundles": jsonl_only_cnt, "bytes": jsonl_only_bytes},
        "with_audio": {"bundles": with_audio_cnt, "bytes": with_audio_bytes},
        "oldest_utc": oldest_utc,
        "newest_utc": newest_utc,
        "by_day_utc": {d: {"bundles": c, "bytes": b} for d, (c, b) in sorted(meta_by_day.items())},
        "by_version": dict(sorted(meta_by_ver.items())),
        "stations": {
            iid: {
                "bundles": s["bundles"],
                "audio_bundles": s["audio_bundles"],
                "bytes": s["bytes"],
                "versions": sorted(s["versions"]),
                "first_utc": s["first_utc"],
                "last_utc": s["last_utc"],
                "os": sorted(deep["station_profiles"][iid]["os"]),
                "grid4": sorted(deep["station_profiles"][iid]["grid4"]),
                "rig": sorted(deep["station_profiles"][iid]["rig"]),
                "clips_in_inspected": deep["station_profiles"][iid]["clips"],
            }
            for iid, s in sorted(meta_by_st.items(), key=lambda kv: kv[1]["bundles"], reverse=True)
        },
        "deep_inspection": None
        if args.fast
        else {
            "inspected_bundles": deep["inspected_bundles"],
            "bad_zips": deep["bad_zips"],
            "event_kinds": dict(deep["event_kinds"].most_common()),
            "bands": dict(deep["bands"].most_common()),
            "busy_modes": dict(deep["busy_modes"].most_common()),
            "busy_ml_vs_classic_disagreements": deep["busy_disagreements"],
            "acm_modes": dict(deep["acm_modes"].most_common()),
            "acm_steps": deep["acm_steps"],
            "acm_shadow_or_ml": deep["acm_shadow_or_ml"],
            "prop_spots": deep["prop_spots"],
            "audio_clips": dict(deep["audio_clips"]),
            "privacy_flags_count": len(deep["privacy_flags"]),
        },
    }

    if args.json:
        print(json.dumps(summary, indent=2))
        return

    print(f"=== open-hf-2800 ML Telemetry Dashboard ({source_label}) ===")
    print(
        f"Bundles: {total_bundles:,} ({fmt_bytes(total_bytes)}) | "
        f"Stations: {len(meta_by_st)} | "
        f"JSONL-only: {jsonl_only_cnt:,} ({fmt_bytes(jsonl_only_bytes)}) | "
        f"+Audio: {with_audio_cnt:,} ({fmt_bytes(with_audio_bytes)})"
    )
    if oldest_utc or newest_utc:
        print(f"Window (UTC): {oldest_utc or '?'}  ->  {newest_utc or '?'}")
    if meta_by_ver:
        vers = ", ".join(f"{v}: {c}" for v, c in sorted(meta_by_ver.items()))
        print(f"Versions: {vers}")

    print("\n-- Daily Uploads (UTC) --")
    for day, (cnt, b) in sorted(meta_by_day.items()):
        print(f"  {day}   {cnt:5d} bundles   {fmt_bytes(b):>10s}")

    print("\n-- Stations (anonymized install_id prefix) --")
    for iid, s in sorted(meta_by_st.items(), key=lambda kv: kv[1]["bundles"], reverse=True):
        prof = deep["station_profiles"][iid]
        grid = ",".join(sorted(prof["grid4"])) or "-"
        rig = ",".join(sorted(prof["rig"])) or "-"
        os_s = ",".join(sorted(prof["os"])) or "-"
        last_s = s["last_utc"][:16].replace("T", " ") + "Z" if s["last_utc"] else "-"
        print(
            f"  {iid}  bundles={s['bundles']:4d} (aud={s['audio_bundles']:3d})  "
            f"{fmt_bytes(s['bytes']):>9s}  grid={grid:<6s}  os={os_s:<14s}  last={last_s}  rig={rig}"
        )

    if not args.fast:
        scope = "ALL" if (args.all or args.local_dir or deep["inspected_bundles"] == total_bundles) else "SAMPLE"
        print(f"\n-- Deep Inspection ({scope}: {deep['inspected_bundles']:,}/{total_bundles:,} bundles) --")
        kinds_s = ", ".join(f"{k}={v:,}" for k, v in deep["event_kinds"].most_common(12))
        print(f"  Event kinds: {kinds_s or '(none)'}")
        if deep["bands"]:
            print("  Bands:       " + ", ".join(f"{b}={c:,}" for b, c in deep["bands"].most_common(10)))
        if deep["busy_modes"]:
            print(
                "  BUSY modes:  "
                + ", ".join(f"{m}={c:,}" for m, c in deep["busy_modes"].most_common())
                + f"  (ML vs Classic disagreements: {deep['busy_disagreements']:,})"
            )
        if deep["acm_modes"] or deep["acm_steps"]:
            print(
                f"  ACM:         acm_step={deep['acm_steps']:,} (shadow/ml={deep['acm_shadow_or_ml']:,})  "
                + ", ".join(f"{m}={c:,}" for m, c in deep["acm_modes"].most_common())
            )
        else:
            print("  ACM:         acm_step=0 (no connected QSO ACM steps in inspected bundles yet)")
        if deep["audio_clips"]["total"]:
            ac = deep["audio_clips"]
            print(
                f"  Audio clips: total={ac['total']:,} "
                f"(busy_assert={ac['busy_assert']}, clear_bg={ac['clear_bg']}, "
                f"hdr/crc_fail={ac['hdr_or_crc_fail']}, other={ac['other']})"
            )
        print(f"  Privacy audit: {len(deep['privacy_flags'])} flags (0 = clean)")

        # Readiness gauges (based on inspected set — use --all or --local-dir for exact totals)
        audio_stations = sum(1 for s in meta_by_st.values() if s["audio_bundles"] > 0)
        print(f"\n-- v2 Retraining Readiness ({scope} count) --")
        print(
            f"  busy-gbdt-v2  clips   {progress_bar(deep['audio_clips']['total'], TARGET_BUSY_CLIPS)}  "
            f"| audio stations {audio_stations}/{TARGET_BUSY_STATIONS}"
        )
        print(
            f"  gbdt-v2 (ACM) steps   {progress_bar(deep['acm_steps'], TARGET_ACM_STEPS)}  "
            f"| stations {len(meta_by_st)}/{TARGET_ACM_STATIONS}"
        )
        print(
            f"  prop-gbdt-v2  spots   {progress_bar(deep['prop_spots'], TARGET_PROP_SPOTS)}  "
            f"| stations {len(meta_by_st)}/{TARGET_PROP_STATIONS}"
        )


if __name__ == "__main__":
    main()

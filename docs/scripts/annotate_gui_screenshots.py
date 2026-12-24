#!/usr/bin/env python3
"""Generate publication-grade annotated PNG screenshots for docs/16-gui-operator-guide.md.

Reads raw captured PNGs from /tmp/ohf_doc_shots/ (produced by `ohf-gui --capture-docs`)
and writes crisp numbered-callout annotated PNGs into docs/images/.
"""

from __future__ import annotations

from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

REPO_ROOT = Path(__file__).resolve().parents[2]
SRC_DIR = Path("/tmp/ohf_doc_shots")
OUT_DIR = REPO_ROOT / "docs" / "images"

# Dark SDR theme palette matching ohf-gui
BG_LEGEND = (14, 19, 28)
BORDER_COL = (48, 66, 90)
BADGE_FILL = (245, 166, 35)      # High-contrast warm amber badge
BADGE_RING = (16, 21, 30)
BADGE_TEXT = (14, 18, 26)
BOX_OUTLINE = (245, 178, 55, 220)
BOX_FILL = (245, 178, 55, 22)
TEXT_TITLE = (232, 240, 248)
TEXT_BODY = (176, 194, 214)


def load_font(size: int, bold: bool = False) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    candidates = (
        [
            "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/noto/NotoSans-Bold.ttf",
            "/usr/share/fonts/liberation/LiberationSans-Bold.ttf",
        ]
        if bold
        else [
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
        ]
    )
    for p in candidates:
        if Path(p).is_file():
            return ImageFont.truetype(p, size)
    return ImageFont.load_default()


def draw_badge(draw: ImageDraw.ImageDraw, cx: int, cy: int, num: int, r: int = 15) -> None:
    font = load_font(17 if r >= 14 else 14, bold=True)
    draw.ellipse((cx - r - 3, cy - r - 3, cx + r + 3, cy + r + 3), fill=BADGE_RING)
    draw.ellipse((cx - r, cy - r, cx + r, cy + r), fill=BADGE_FILL, outline=(255, 232, 165), width=2)
    label = str(num)
    bbox = draw.textbbox((0, 0), label, font=font)
    tw, th = bbox[2] - bbox[0], bbox[3] - bbox[1]
    draw.text((cx - tw / 2 - bbox[0], cy - th / 2 - bbox[1] - 1), label, font=font, fill=BADGE_TEXT)


def annotate_image(
    src_name: str,
    out_name: str,
    crop_h: int,
    title: str,
    callouts: list[dict],
    splice_out: tuple[int, int] | None = None,
) -> None:
    """Annotate one screenshot with translucent region highlights, numbered badges, and a legend panel."""
    raw = Image.open(SRC_DIR / src_name).convert("RGBA")
    w, h = raw.size
    if splice_out is not None:
        y0, y1 = splice_out
        top = raw.crop((0, 0, w, y0))
        bot = raw.crop((0, y1, w, h))
        base = Image.new("RGBA", (w, y0 + (h - y1)))
        base.paste(top, (0, 0))
        base.paste(bot, (0, y0))
        crop_h = min(base.size[1], crop_h)
        base = base.crop((0, 0, w, crop_h))
    else:
        crop_h = min(h, crop_h)
        base = raw.crop((0, 0, w, crop_h))

    overlay = Image.new("RGBA", base.size, (0, 0, 0, 0))
    odraw = ImageDraw.Draw(overlay)
    for c in callouts:
        if "box" in c:
            x0, y0, x1, y1 = c["box"]
            odraw.rounded_rectangle((x0, y0, x1, y1), radius=6, fill=BOX_FILL, outline=BOX_OUTLINE, width=3)
    composed = Image.alpha_composite(base, overlay).convert("RGB")
    cdraw = ImageDraw.Draw(composed)

    for idx, c in enumerate(callouts, 1):
        bx, by = c["badge"]
        if "target" in c:
            tx, ty = c["target"]
            cdraw.line((bx, by, tx, ty), fill=(16, 21, 30), width=6)
            cdraw.line((bx, by, tx, ty), fill=BADGE_FILL, width=3)
            cdraw.ellipse((tx - 4, ty - 4, tx + 4, ty + 4), fill=BADGE_FILL, outline=(16, 21, 30), width=1)
        draw_badge(cdraw, bx, by, idx, r=15)

    f_title = load_font(18, bold=True)
    f_lbl = load_font(14, bold=True)
    f_desc = load_font(14, bold=False)

    row_h = 34
    pad_top = 44
    pad_bot = 14
    legend_h = pad_top + len(callouts) * row_h + pad_bot

    final = Image.new("RGB", (w, crop_h + legend_h), BG_LEGEND)
    final.paste(composed, (0, 0))
    fdraw = ImageDraw.Draw(final)

    fdraw.line((0, crop_h, w, crop_h), fill=BORDER_COL, width=2)
    fdraw.text((22, crop_h + 12), title, font=f_title, fill=(105, 220, 245))

    for idx, c in enumerate(callouts, 1):
        x = 24
        y = crop_h + pad_top + (idx - 1) * row_h
        draw_badge(fdraw, x + 13, y + 13, idx, r=11)
        head_txt = c["heading"] + " — "
        fdraw.text((x + 34, y + 4), head_txt, font=f_lbl, fill=TEXT_TITLE)
        hb = fdraw.textbbox((0, 0), head_txt, font=f_lbl)
        hw = hb[2] - hb[0]
        fdraw.text((x + 34 + hw, y + 4), c["desc"], font=f_desc, fill=TEXT_BODY)

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    out_path = OUT_DIR / out_name
    final.save(out_path, optimize=True)
    print(f"Wrote {out_path} ({final.size[0]}x{final.size[1]}, {out_path.stat().st_size // 1024} KB)")


def main() -> None:
    # 1. Overview + Chat & Files (collapse dead vertical empty padding inside chat scroll area)
    annotate_image(
        "01_chat_files.png",
        "gui_01_overview_chat_files.png",
        crop_h=850,
        splice_out=(765, 1435),
        title="open-hf-2800 v0.6.1 Main Window — Top HUD, GPU RF Deck, Coord QSY, QSL Studio & Chat/Files",
        callouts=[
            {
                "box": (6, 4, 1244, 96),
                "badge": (1060, 44),
                "heading": "Top RF & Link HUD + Session Banner",
                "desc": "Callsign, daemon status, live CAT MHz, profile-aware QSY picker, TX Hold, Abort, TX CLEAN & Report.",
            },
            {
                "box": (6, 102, 946, 396),
                "badge": (890, 140),
                "heading": "Spectrum Scope, GPU Waterfall & Channel Health",
                "desc": "0-3.6 kHz passband, S1-S4 + OHFD (D) sub-band, floating tags, 120 Hz FPS & Doppler/Delay/QRN coaching.",
            },
            {
                "box": (950, 102, 1244, 360),
                "badge": (1216, 132),
                "heading": "Constellation, H(f) Sparkline & Audio Meters",
                "desc": "Post-EQ 16-APSK symbol cloud (SNR/EVM), 16-bin passband H(f) sparkline & live RX/TX RMS/peak bars.",
            },
            {
                "box": (6, 434, 892, 488),
                "badge": (940, 461),
                "target": (892, 461),
                "heading": "Session, Auto-CQ & Fail-Safe Coordinated CAT QSY",
                "desc": "Peer/Gear/Disconnect/Abort, timed Auto-CQ, and Coord QSY (-5/+5/target/500 Hz) with atomic rollback.",
            },
            {
                "box": (6, 492, 853, 816),
                "badge": (822, 526),
                "heading": "Preemptive UTF-8 Chat (URGENT Stream #1)",
                "desc": "Interactive messages jump ahead of active file transfers; press Enter to send.",
            },
            {
                "box": (858, 492, 1244, 720),
                "badge": (1214, 750),
                "target": (1214, 720),
                "heading": "Resumable Files, QSL Studio & Inbox",
                "desc": "Choose & Send File, Send QSL... card studio, SHA-256 check & one-click Open Inbox.",
            },
        ],
    )

    # 2. Rapid QSO (4-Slot)
    annotate_image(
        "02_rapid_qso.png",
        "gui_02_rapid_qso.png",
        crop_h=696,
        title="Rapid QSO (4-Slot) — Simultaneous 500 Hz POTA / SOTA / Contest & Micro-Beacons",
        callouts=[
            {
                "box": (6, 436, 722, 466),
                "badge": (770, 451),
                "target": (722, 451),
                "heading": "Active Slot & Micro-Beacon Controls",
                "desc": "Pick S1-S4 (500 Hz) or Wide (1500 Hz), or send a 0.45 s Wide / 3.14 s Narrow micro-beacon.",
            },
            {
                "box": (6, 470, 845, 524),
                "badge": (894, 497),
                "target": (845, 497),
                "heading": "QSO Exchange Macros & ADIF 3.1.4 Logger",
                "desc": "Work callsign, Grid, S/R reports, CQ / Reply / RRR 73 macros, custom burst & Log ADIF.",
            },
            {
                "box": (6, 530, 398, 676),
                "badge": (368, 646),
                "heading": "Heard Stations (Double-Click to Work)",
                "desc": "Double-click any row to fill Work, Grid, SNR, active slot & Peer in Chat/Files.",
            },
            {
                "box": (402, 530, 1242, 676),
                "badge": (1210, 646),
                "heading": "Live 4-Slot Activity Feed",
                "desc": "Real-time overheard CQs, QSOs & beacons across all slots; double-click callsigns here too.",
            },
        ],
    )

    # 3. Winlink / Pat & KISS TNC Bridges
    annotate_image(
        "03_winlink.png",
        "gui_03_winlink.png",
        crop_h=826,
        title="TNC Bridges — VARA-HF Compatible Winlink / Pat (:8300/:8301) & KISS-over-TCP (:8100)",
        callouts=[
            {
                "box": (6, 472, 1228, 595),
                "badge": (1196, 504),
                "heading": "VARA-HF Compatible TCP TNC (:8300/:8301)",
                "desc": "Enable TNC shim and monitor live Pat/Winlink client state, portable/multi-TRX isolation & B2F bytes.",
            },
            {
                "box": (14, 599, 386, 722),
                "badge": (438, 660),
                "target": (386, 660),
                "heading": "Ready-to-Copy Pat Configuration",
                "desc": "Add this varahf block in `pat configure` (2750 Wide or 500 Narrow; keep ptt_ctrl: false).",
            },
            {
                "box": (6, 730, 1228, 804),
                "badge": (1196, 754),
                "heading": "Optional KISS-over-TCP TNC (:8100)",
                "desc": "Bridge APRSISCE/32, PinPoint, YAAC, or BPQ32 KISS frames onto FEC-only Stream #12.",
            },
        ],
    )

    # 4. Setup & Calibration
    annotate_image(
        "04_setup.png",
        "gui_04_setup.png",
        crop_h=1454,
        title="Setup & Calibration — Identity, PSKReporter, OHFD / iGate, ML Opt-In, Bandplan & Audio",
        callouts=[
            {
                "box": (10, 444, 1220, 642),
                "badge": (1186, 480),
                "heading": "1a. Station Identity, Daemon Mode & Mode Options",
                "desc": "Callsign (+SSID), Grid, Rig Power, Managed Local vs. Remote (LAN/Pi), 4-Slot RX & CW ID.",
            },
            {
                "box": (10, 646, 1220, 920),
                "badge": (1186, 780),
                "heading": "1b. PSKReporter, Deep-SNR (OHFD) & iGate / ohfd.org Directory",
                "desc": "Opt-in PSKReporter spotting, parallel OHFD30/60/120 RX, APRS-IS / SondeHub iGate & ohfd.org directory.",
            },
            {
                "box": (10, 924, 1220, 1218),
                "badge": (1186, 1074),
                "heading": "1c. ML Telemetry, ACM/BUSY Policy, Talkgroups, QSY & Bandplan",
                "desc": "Opt-in ML data, Classic/ML policy selectors, #GROUP auto-join, Coord QSY & verified country bandplans.",
            },
            {
                "box": (10, 1236, 1012, 1446),
                "badge": (1062, 1342),
                "target": (1012, 1342),
                "heading": "2. USB-DATA Audio, BUSY & CAT/PTT (scroll for Steps 3-4)",
                "desc": "Name-based RX/TX audio pickers, BUSY Normal/Low + offset & per-band TX gain; scroll for CAT/PTT.",
            },
        ],
    )

    # 5. Roundtable (#TALKGROUP, 1-Hop Relay & FLAMP Multicast Bulletins)
    annotate_image(
        "05_roundtable.png",
        "gui_05_roundtable.png",
        crop_h=916,
        title="Roundtable — Shared-Channel MAC, #TALKGROUP Nets, 1-Hop Relay & FLAMP Multicast Bulletins",
        callouts=[
            {
                "box": (6, 434, 656, 466),
                "badge": (706, 450),
                "target": (656, 450),
                "heading": "Shared-Channel MAC (NAV / CSMA) & 1-Hop Relay",
                "desc": "Live Virtual Carrier Sense (NAV) status, attended 1-Hop Auto-Relay toggle & Relay Last button.",
            },
            {
                "box": (6, 474, 618, 728),
                "badge": (588, 506),
                "heading": "#TALKGROUP Roundtable Chat & Skip-Zone Relay",
                "desc": "Join/leave #GROUP pills and chat on a shared channel; relayed messages show (via <CALL>) badges.",
            },
            {
                "box": (626, 474, 1242, 636),
                "badge": (1210, 506),
                "heading": "FLAMP-Style Multicast Bulletin Composer (<= 64 KiB)",
                "desc": "Send zstd-compressed text or file bulletins to #GROUP or QST in numbered blocks (attended-only).",
            },
            {
                "box": (626, 640, 1242, 896),
                "badge": (1210, 686),
                "heading": "Active & Received Bulletins + Missing-Block Fills",
                "desc": "Live [have/total] progress, Request Fills / Send Fills repair, SHA OK check & Rebroadcast All.",
            },
        ],
    )

    # 6. Deep-SNR (OHFD30 / OHFD60 / OHFD120)
    annotate_image(
        "06_deep_snr.png",
        "gui_06_deep_snr.png",
        crop_h=1072,
        title="Deep-SNR (OHFD) — Asynchronous -28 dB Beacons, Repeating TX Sequencer & Telemetry",
        callouts=[
            {
                "box": (6, 436, 1126, 484),
                "badge": (1176, 460),
                "target": (1126, 460),
                "heading": "OHFD Sub-Band & iGate Status Strip",
                "desc": "Toggle parallel OHFD30/60/120 RX, 2600 Hz center, 1s/2s scroll, Dump IQ & live APRS/SondeHub/PSK counts.",
            },
            {
                "box": (6, 488, 1244, 804),
                "badge": (1212, 526),
                "heading": "Zoomed 200 Hz Slow Waterfall (0.78 Hz/bin)",
                "desc": "Resolves ultra-faint 4-FSK/8-FSK tracks down to -28 dB SNR with floating callsign/SNR markers.",
            },
            {
                "box": (6, 810, 1164, 904),
                "badge": (1212, 856),
                "target": (1164, 856),
                "heading": "OHFD TX Composer, Drive & Repeat Sequencer",
                "desc": "Single-shot or repeating TX: tier cycle (30/60/120), PA cool-down, jitter, spread offset & power step.",
            },
            {
                "box": (6, 910, 1244, 1054),
                "badge": (1212, 982),
                "heading": "Live OHFD Decodes Table & JSONL Log",
                "desc": "Decodes Beacons, Balloon (SondeHub), Weather & Short Text with UTC, Grid, SNR, Drift & Decoder Stage.",
            },
        ],
    )

    # 7. Band Advisor (Best-Band & Propagation Advisor)
    annotate_image(
        "07_band_advisor.png",
        "gui_07_band_advisor.png",
        crop_h=894,
        title="Band Advisor — Physics + ML Propagation Forecast, NOAA Solar Indices & One-Click QSY",
        callouts=[
            {
                "box": (6, 436, 742, 520),
                "badge": (792, 478),
                "target": (742, 478),
                "heading": "Target Query & NOAA SWPC Solar Indices",
                "desc": "Enter any callsign, Maidenhead grid, or Local/Regional/DX preset; refresh live NOAA SFI/Kp or override.",
            },
            {
                "box": (6, 528, 810, 868),
                "badge": (860, 698),
                "target": (810, 698),
                "heading": "Ranked HF Band Forecast with Live Spot Fusion & One-Click Tune",
                "desc": "Combines great-circle physics, GBDT ML & live overheard spots into Open %, Expected SNR, Gear & CAT Tune.",
            },
        ],
    )


if __name__ == "__main__":
    main()

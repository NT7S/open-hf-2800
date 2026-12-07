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


def draw_badge(draw: ImageDraw.ImageDraw, cx: int, cy: int, num: int, r: int = 16) -> None:
    font = load_font(18, bold=True)
    # Subtle outer halo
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
) -> None:
    """Annotate one screenshot with translucent region highlights, numbered badges, and a legend panel."""
    base = Image.open(SRC_DIR / src_name).convert("RGBA")
    w, h = base.size
    crop_h = min(h, crop_h)
    base = base.crop((0, 0, w, crop_h))

    # Overlay translucent highlight boxes onto the screenshot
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
        draw_badge(cdraw, bx, by, idx, r=16)

    # Build clean 1-column full-width legend panel underneath (zero column collision or clipping!)
    f_title = load_font(19, bold=True)
    f_lbl = load_font(15, bold=True)
    f_desc = load_font(15, bold=False)

    row_h = 38
    pad_top = 48
    pad_bot = 16
    legend_h = pad_top + len(callouts) * row_h + pad_bot

    final = Image.new("RGB", (w, crop_h + legend_h), BG_LEGEND)
    final.paste(composed, (0, 0))
    fdraw = ImageDraw.Draw(final)

    # Divider line + legend title
    fdraw.line((0, crop_h, w, crop_h), fill=BORDER_COL, width=2)
    fdraw.text((22, crop_h + 13), title, font=f_title, fill=(105, 220, 245))

    for idx, c in enumerate(callouts, 1):
        x = 24
        y = crop_h + pad_top + (idx - 1) * row_h
        draw_badge(fdraw, x + 13, y + 14, idx, r=12)
        head_txt = c["heading"] + " — "
        fdraw.text((x + 34, y + 5), head_txt, font=f_lbl, fill=TEXT_TITLE)
        hb = fdraw.textbbox((0, 0), head_txt, font=f_lbl)
        hw = hb[2] - hb[0]
        fdraw.text((x + 34 + hw, y + 5), c["desc"], font=f_desc, fill=TEXT_BODY)

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    out_path = OUT_DIR / out_name
    final.save(out_path, optimize=True)
    print(f"Wrote {out_path} ({final.size[0]}x{final.size[1]}, {out_path.stat().st_size // 1024} KB)")


def main() -> None:
    # 1. Overview + Chat & Files
    annotate_image(
        "01_chat_files.png",
        "gui_01_overview_chat_files.png",
        crop_h=975,
        title="open-hf-2800 Main Window — Top HUD, High-Refresh RF Deck & Chat/Files",
        callouts=[
            {
                "box": (6, 4, 1244, 78),
                "badge": (985, 42),
                "heading": "Top RF & Link HUD",
                "desc": "Callsign, daemon status, live CAT MHz, RX/BUSY/TX, gear, ID timer & TX CLEAN badge.",
            },
            {
                "box": (8, 86, 892, 526),
                "badge": (780, 120),
                "heading": "Spectrum Scope & 120 Hz GPU Waterfall",
                "desc": "0-3.6 kHz passband, S1-S4 slots, click-to-tune, floating callsign tags & FPS/Ref/Span.",
            },
            {
                "box": (902, 86, 1244, 526),
                "badge": (1216, 114),
                "heading": "Constellation & Audio Meters",
                "desc": "Post-EQ symbol cloud (SNR/EVM) + live RX/TX RMS & peak dBFS level bars.",
            },
            {
                "box": (8, 586, 1106, 626),
                "badge": (1142, 606),
                "target": (1106, 606),
                "heading": "Session & CQ Bar",
                "desc": "CONNECTED/IDLE badge, auto-filled Peer, initial gear, Connect/Disconnect & Send CQ.",
            },
            {
                "box": (8, 634, 816, 882),
                "badge": (786, 668),
                "heading": "Preemptive UTF-8 Chat (URGENT Stream #1)",
                "desc": "Interactive messages jump ahead of active file transfers; press Enter to send.",
            },
            {
                "box": (826, 634, 1244, 960),
                "badge": (1214, 932),
                "heading": "Resumable Files & Auto-Inbox (Stream #2)",
                "desc": "Choose & Send File picker, SHA-256 check, double-click any received file to open.",
            },
        ],
    )

    # 2. Rapid QSO (4-Slot)
    annotate_image(
        "02_rapid_qso.png",
        "gui_02_rapid_qso.png",
        crop_h=975,
        title="Rapid QSO (4-Slot) — Simultaneous 500 Hz POTA / SOTA / Contest & Micro-Beacons",
        callouts=[
            {
                "box": (8, 584, 1016, 626),
                "badge": (1062, 605),
                "target": (1016, 605),
                "heading": "Active Slot & Micro-Beacon Controls",
                "desc": "Pick S1-S4 (500 Hz) or Wide (1500 Hz), or send a 0.45 s Wide / 3.14 s Narrow beacon.",
            },
            {
                "box": (8, 632, 1054, 712),
                "badge": (1100, 672),
                "target": (1054, 672),
                "heading": "QSO Exchange Macros & ADIF 3.1.4 Logger",
                "desc": "Work callsign, Grid, S/R reports, CQ / Reply / RRR 73 macros, custom burst & Log ADIF.",
            },
            {
                "box": (8, 720, 616, 945),
                "badge": (586, 916),
                "heading": "Heard Stations (Double-Click to Work)",
                "desc": "Double-click any row to fill Work, Grid, SNR, active slot & Peer in Chat/Files.",
            },
            {
                "box": (626, 720, 1244, 960),
                "badge": (1214, 748),
                "heading": "Live 4-Slot Activity Feed",
                "desc": "Real-time overheard CQs, QSOs & beacons across all slots; double-click callsigns here too.",
            },
        ],
    )

    # 3. Winlink / Pat Bridge
    annotate_image(
        "03_winlink.png",
        "gui_03_winlink.png",
        crop_h=980,
        title="Winlink / Pat Bridge — Built-In VARA-HF Compatible P2P Email TNC Shim",
        callouts=[
            {
                "box": (8, 636, 670, 674),
                "badge": (720, 655),
                "target": (670, 655),
                "heading": "Enable Built-In TNC Shim",
                "desc": "Exposes local VARA-HF-compatible ports 127.0.0.1:8300 (control) & :8301 (B2F data).",
            },
            {
                "box": (10, 682, 574, 772),
                "badge": (624, 726),
                "target": (574, 726),
                "heading": "Live Pat Connection & Buffer Status",
                "desc": "Monitor Pat connection state and in-flight B2F bytes while watching the live waterfall.",
            },
            {
                "box": (10, 780, 608, 964),
                "badge": (658, 872),
                "target": (608, 872),
                "heading": "Ready-to-Copy Pat Configuration",
                "desc": "Add this varahf block in `pat configure` (2750 Wide or 500 Narrow; keep ptt_ctrl: false).",
            },
        ],
    )

    # 4. Setup & Calibration
    annotate_image(
        "04_setup.png",
        "gui_04_setup.png",
        crop_h=1365,
        title="Setup & Calibration — Four-Step Station Onboarding & Zero-ALC Check",
        callouts=[
            {
                "box": (8, 592, 1062, 836),
                "badge": (1112, 714),
                "target": (1062, 714),
                "heading": "1. Station Identity & Daemon Mode",
                "desc": "Callsign (+SSID), Grid, Managed Local vs. Remote (LAN/Pi) & 4-Slot/Narrow options.",
            },
            {
                "box": (8, 848, 1144, 1012),
                "badge": (1192, 930),
                "target": (1144, 930),
                "heading": "2. USB-DATA Audio Interfaces",
                "desc": "Auto-enumerated RX/TX audio pickers + Digital TX Gain (keep OS mixer near 100%).",
            },
            {
                "box": (8, 1022, 846, 1140),
                "badge": (896, 1081),
                "target": (846, 1081),
                "heading": "3. CAT & PTT Control",
                "desc": "FLRIG, rigctld, Icom CI-V (auto-detected port, 0x94/0xA4), RTS/DTR, or VOX.",
            },
            {
                "box": (8, 1152, 742, 1198),
                "badge": (792, 1175),
                "target": (742, 1175),
                "heading": "Save & Start Modem (Verify Live CAT)",
                "desc": "Apply settings and confirm green 'Modem live · CAT MHz' before testing PTT.",
            },
            {
                "box": (8, 1208, 1236, 1344),
                "badge": (1206, 1312),
                "heading": "4. Test PTT & Zero-ALC Calibration",
                "desc": "0.5 s Test PTT, dummy-load G4 calibration burst (0-1 bar ALC) & peer tx_check.",
            },
        ],
    )


if __name__ == "__main__":
    main()

//! Terminal, Markdown, JSON, and self-contained SVG/HTML Gap-to-Capacity report formatters.

use std::fmt::Write as _;

use crate::capacity::QsoScorecard;

/// Render a crisp ASCII/terminal summary table of 4-rung Gap-to-Capacity scorecards.
pub fn format_terminal_table(cards: &[QsoScorecard]) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<24} | {:>5} | {:>6} | {:>7} | {:>7} | {:>7} | {:>7} | {:>6} | {:>6} | {:>6} | Primary Bottleneck",
        "Scenario",
        "SNR",
        "Status",
        "ShanRX",
        "G-PHY",
        "G-L2",
        "Actual",
        "n_GL2",
        "n_ShRX",
        "Eb/N0"
    );
    let _ = writeln!(out, "{}", "-".repeat(132));
    for c in cards {
        let status = if c.completed && c.sha256_ok {
            "PASS"
        } else if c.connected {
            "PART"
        } else {
            "FAIL"
        };
        let eb = c
            .eb_n0_rx_db
            .map(|v| format!("{v:+5.1}"))
            .unwrap_or_else(|| "  n/a".to_owned());
        let _ = writeln!(
            out,
            "{:<24} | {:+5.1} | {:>6} | {:>7.0} | {:>7.0} | {:>7.0} | {:>7.0} | {:>5.1}% | {:>5.1}% | {:>6} | {}",
            &c.scenario_name[..c.scenario_name.len().min(24)],
            c.mean_rx_snr_db,
            status,
            c.shannon_rx_bps,
            c.genie_phy_bps,
            c.genie_l2_bps,
            c.actual_goodput_bps,
            c.eta_genie_l2 * 100.0,
            c.eta_shannon_rx * 100.0,
            eb,
            c.loss_budget.primary_bottleneck
        );
    }
    out
}

/// Render a GitHub-Flavored Markdown table suitable for PRs, docs, and technical papers.
pub fn format_markdown_report(title: &str, cards: &[QsoScorecard]) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# {title}\n");
    let _ = writeln!(
        out,
        "| Scenario | Mode | RX SNR (dB) | Delay / Doppler | Rung 1: Shannon RX (bps) | Rung 2: Genie-PHY (bps) | Rung 3: Genie-L2 (bps) | Rung 4: Actual L2 (bps) | η_GenieL2 | η_Shannon | L2 Eb/N0 (dB) | Status | Primary Bottleneck |"
    );
    let _ = writeln!(
        out,
        "| :--- | :---: | ---: | :---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: | :--- |"
    );
    for c in cards {
        let status = if c.completed && c.sha256_ok {
            "PASS"
        } else if c.connected {
            "PARTIAL"
        } else {
            "FAIL"
        };
        let eb = c
            .eb_n0_rx_db
            .map(|v| format!("{v:+.1}"))
            .unwrap_or_else(|| "—".to_owned());
        let _ = writeln!(
            out,
            "| `{}` | {} | {:+.1} | {:.1} ms / {:.1} Hz | {:.0} | {:.0} | {:.0} | **{:.0}** | **{:.1}%** | {:.1}% | {} | {} | {} |",
            c.scenario_name,
            c.mode,
            c.mean_rx_snr_db,
            c.mean_delay_spread_ms,
            c.mean_doppler_hz,
            c.shannon_rx_bps,
            c.genie_phy_bps,
            c.genie_l2_bps,
            c.actual_goodput_bps,
            c.eta_genie_l2 * 100.0,
            c.eta_shannon_rx * 100.0,
            eb,
            status,
            c.loss_budget.primary_bottleneck
        );
    }
    out
}

/// Render a self-contained pure-Rust HTML/SVG 4-Rung Gap-to-Capacity Waterfall report.
pub fn render_html_report(title: &str, cards: &[QsoScorecard]) -> String {
    let max_bps = cards
        .iter()
        .map(|c| c.shannon_rx_bps.max(c.genie_phy_bps).max(c.actual_goodput_bps))
        .fold(1000.0_f64, f64::max);
    let row_h = 62usize;
    let top_pad = 36usize;
    let left_pad = 195usize;
    let bar_w = 560.0_f64;
    let svg_w = left_pad + (bar_w as usize) + 165;
    let svg_h = top_pad + cards.len() * row_h + 45;

    let mut bars = String::new();
    for (idx, c) in cards.iter().enumerate() {
        let y = top_pad + idx * row_h;
        let w_sh = (c.shannon_rx_bps / max_bps * bar_w).clamp(1.0, bar_w);
        let w_gp = (c.genie_phy_bps / max_bps * bar_w).clamp(1.0, bar_w);
        let w_gl = (c.genie_l2_bps / max_bps * bar_w).clamp(1.0, bar_w);
        let w_ac = (c.actual_goodput_bps / max_bps * bar_w).clamp(1.0, bar_w);
        let status_col = if c.completed && c.sha256_ok {
            "#16a34a"
        } else {
            "#dc2626"
        };

        let _ = writeln!(
            bars,
            r##"<g transform="translate(0,{y})">
  <text x="{lx}" y="18" text-anchor="end" font-size="12" font-weight="600" fill="#e2e8f0">{name}</text>
  <text x="{lx}" y="34" text-anchor="end" font-size="10" fill="#94a3b8">SNR {snr:+.1} dB | τ={tau:.1}ms fd={dop:.1}Hz</text>
  <rect x="{left_pad}" y="4" width="{w_sh:.1}" height="10" rx="2" fill="#334155"/>
  <rect x="{left_pad}" y="16" width="{w_gp:.1}" height="10" rx="2" fill="#0284c7"/>
  <rect x="{left_pad}" y="28" width="{w_gl:.1}" height="10" rx="2" fill="#f59e0b"/>
  <rect x="{left_pad}" y="40" width="{w_ac:.1}" height="11" rx="2" fill="{status_col}"/>
  <text x="{tx}" y="13" font-size="10" fill="#94a3b8">Shannon {sh:.0}</text>
  <text x="{tx}" y="25" font-size="10" fill="#38bdf8">G-PHY {gp:.0}</text>
  <text x="{tx}" y="37" font-size="10" fill="#fbbf24">G-L2 {gl:.0}</text>
  <text x="{tx}" y="49" font-size="11" font-weight="700" fill="#f8fafc">Actual {ac:.0} bps ({eta:.0}% G-L2)</text>
</g>"##,
            lx = left_pad - 12,
            tx = left_pad + (bar_w as usize) + 10,
            name = xml_escape(&c.scenario_name),
            snr = c.mean_rx_snr_db,
            tau = c.mean_delay_spread_ms,
            dop = c.mean_doppler_hz,
            sh = c.shannon_rx_bps,
            gp = c.genie_phy_bps,
            gl = c.genie_l2_bps,
            ac = c.actual_goodput_bps,
            eta = c.eta_genie_l2 * 100.0,
        );
    }

    let md = format_markdown_report(title, cards);
    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<title>{title_esc}</title>
<style>
  body {{ font-family: system-ui, -apple-system, sans-serif; background: #0f172a; color: #e2e8f0; margin: 24px; }}
  h1 {{ font-size: 20px; margin-bottom: 6px; }}
  .legend {{ display: flex; gap: 18px; font-size: 12px; margin-bottom: 14px; color: #cbd5e1; }}
  .sw {{ display: inline-block; width: 12px; height: 12px; border-radius: 2px; vertical-align: middle; margin-right: 5px; }}
  svg {{ background: #1e293b; border-radius: 8px; padding: 8px; max-width: 100%; }}
  pre {{ background: #1e293b; padding: 14px; border-radius: 8px; overflow-x: auto; font-size: 12px; }}
</style>
</head>
<body>
<h1>{title_esc}</h1>
<div class="legend">
  <span><i class="sw" style="background:#334155"></i>Rung 1: Shannon Fading RX</span>
  <span><i class="sw" style="background:#0284c7"></i>Rung 2: Genie-PHY</span>
  <span><i class="sw" style="background:#f59e0b"></i>Rung 3: Genie-L2 Half-Duplex</span>
  <span><i class="sw" style="background:#16a34a"></i>Rung 4: Actual Two-Station QSO (PASS)</span>
</div>
<svg width="{svg_w}" height="{svg_h}" viewBox="0 0 {svg_w} {svg_h}" xmlns="http://www.w3.org/2000/svg">
{bars}
</svg>
<h2>Detailed Markdown Table</h2>
<pre>{md_esc}</pre>
</body>
</html>
"##,
        title_esc = xml_escape(title),
        md_esc = xml_escape(&md),
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

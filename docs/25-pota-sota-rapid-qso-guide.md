# Rapid POTA / SOTA / Contest QSO Operator Guide (`OHF500`)

**`open-hf-2800`** supports fast, **2-turn Quick-ACK narrowband (`OHF500`, 500 Hz)** QSOs across four simultaneous narrow slots (`S1 = 600 Hz`, `S2 = 1150 Hz`, `S3 = 1700 Hz`, `S4 = 2250 Hz`) — with **zero clock synchronization** and **automatic Layer-2 delivery confirmation (`SACK`) + Chase `rv = 3` soft-combining retries**.

This guide explains how the **Activator** and **Hunter** flows work step by step, why you do **not** need extra `RR73` bursts when **Quick-ACK** is enabled, how Hunter queue standby prevents pileup spam, and how `Auto-CQ`, `TU + Next`, dupes, `OHFD30` Self-Spotting, and ADIF 3.1.4 Auto-Logging work across both `ohf-gui` and `ohf-tui`.

---

## 1. Why a Quick-ACK QSO Takes Only 2 Turns (~25 s)

In traditional HF modes (CW, SSB, FT8), there is no automatic Layer-2 acknowledgment: after an Activator sends a signal report, they have no way to know the Hunter copied it unless the Hunter transmits a third over (`RR73` / `TU 73`).

In `open-hf-2800` **Field Mode (`POTA` / `SOTA` / `Contest`) with Quick-ACK ON (default)**:
1. **Turn 1 (Hunter → Activator):** The Hunter sends a compact CBOR `EXCH` frame carrying their **callsign, measured SNR report, grid, and optional P2P/S2S park ref** in one burst. The Activator's modem **automatically replies with a tiny L2 `SACK`** (`1.5–4.3 s`) the instant it decodes the call and adds the Hunter to the **Narrow Pileup Queue**.
2. **Turn 2 (Activator → Hunter):** Because the Activator already has the Hunter's report, the Activator clicks **`EXCH + 73 (ACK)`** (sending their report, grid, park ref, and `RR73` in a single burst). The Hunter's modem **automatically replies with an L2 `SACK`**.
3. **Both stations Auto-Log immediately!** No Turn-3 `RR73` click is required — sending an extra `RR73` would add unnecessary airtime and trigger another automatic `SACK`.

```mermaid
sequenceDiagram
    participant Act as Activator (NT7S-1, US-1234)
    participant Hun as Hunter (W1AW, US-5678)

    Act->>Hun: CQ POTA US-1234 DE NT7S-1 CN84 (N1, 5.5 s)
    Hun->>Act: Turn 1: EXCH +15 CN85 US-5678 [ACK_REQ] (N2, 4.7 s)
    Act-->>Hun: Auto L2 SACK (N1, 1.5-4.3 s)
    Note over Hun: Stand By in Queue (60 s Call cooldown — do not spam!)
    Act->>Hun: Turn 2: EXCH +18 CN84 US-1234 RR73 [ACK_REQ] (N2, 4.7 s)
    Hun-->>Act: Auto L2 SACK (N1, 1.5-4.3 s)
    Note over Hun: Auto-Logged ✓ (QSO Complete!)
    Note over Act: Auto-Logged ✓ (QSO Complete! -> TU + Next or CQ)
```

---

## 2. Activator Flow (Quick-ACK ON — Default)

Open **Tab 2 (`⚡ Rapid QSO`)**, set **Mode** to **`POTA`** (or **`SOTA`** / **`Contest`**), **Role** to **`Activator`**, enter **`My Ref`** (e.g., `US-1234`), and verify **4-Slot 500 Hz RX** is enabled.

The **QSO Progress** strip at the top of Tab 2 highlights the single recommended next button (**`Next → ...`**) and dims completed steps (`✓`).

```mermaid
flowchart TD
    A["1. Call CQ or start Auto-CQ (optional: Spot OHFD30 first)"] --> B["2. Caller arrives in Narrow Pileup Queue (report, grid & ref already decoded; x to dismiss)"]
    B --> C["3. Click Work (loads fields without TX) -> Click Next -> EXCH + 73 (ACK)"]
    C --> D["4. Wait for Hunter's automatic L2 SACK (auto Chase RV3 retries on fade)"]
    D --> E{"SACK received?"}
    E -- "No (timeout after retries)" --> F["Status: Not copied (No ACK) -> Retry EXCH + 73 or pick next caller / Clear"]
    E -- "Yes" --> G["5. QSO Complete & Auto-Logged (or Complete - Dupe if already logged today)"]
    G --> H{"More callers waiting in Pileup Queue?"}
    H -- "Yes (non-dupes prioritized)" --> I["Click Next -> TU + Next (sends TU prev + EXCH to next caller in 1 burst)"]
    I --> D
    H -- "No (pileup empty)" --> A
```

### Activator Tips
- **Self-Spotting (`Spot (OHFD30)`):** Click twice within 5 s to transmit a `27.5 s` `OHF-002` Schema 5 Self-Spot in the `2500–2700 Hz` OHFD sub-band carrying your snapped RF frequency, `OHF500` mode, and park/summit ref.
- **Field `Auto-CQ`:** Click **`Auto-CQ`** right next to **`CQ`** (configurable interval/timeout, e.g., `30s/15m`) to call periodic CBOR POTA/SOTA CQs on your active slot while waiting for callers. It obeys LBT/BUSY deferrals and **stops automatically** the moment a Hunter calls you or you click **`EXCH + 73 (ACK)`**.
- **Automatic Retry Timing:** While waiting for the Hunter's `SACK`, the modem automatically performs up to **2 Chase `rv = 3` soft-combining retries (3 total attempts)** using `9.5 s` per attempt on `N1–N5` (`12.5 s` on `G0`/`N0`, `6.0 s` on Wide). **`EXCH + 73 (ACK)`** stays locked during those automatic retries so you cannot double-key over yourself.
- **Pileup Tail-Ending (`TU + Next`):** **`TU + Next`** activates automatically whenever **another waiting station (distinct from your current target)** is in your Narrow Pileup Queue. One click thanks the station you just finished and sends the exchange to the next **non-dupe** caller in a single burst (`TU W1AW | K7POTA +14 US-1234`). When no other caller is waiting, `TU + Next` stays disabled and **`Next → CQ`** lights up instead.

---

## 3. Hunter Flow (Quick-ACK ON + Anti-Spam Queue Standby)

Open **Tab 2 (`⚡ Rapid QSO`)**, set **Mode** to **`POTA`** (or **`SOTA`** / **`Contest`**), **Role** to **`Hunter`**, and optionally enter your own park/summit in **`My Ref`** for automatic **Park-to-Park (P2P)** / **Summit-to-Summit (S2S)** logging.

```mermaid
flowchart TD
    H1["1. Hear Activator CQ in Heard Activators / Replies"] --> H2["2. Click Select (loads call, ref, SNR & slot without transmitting)"]
    H2 --> H3["3. Click Next -> Call (EXCH + ACK) when ready"]
    H3 --> H4{"Activator modem auto-SACK received?"}
    H4 -- "No (No ACK - fade or collision)" --> H5["Status: Not copied -> Wait for gap or quieter slot, click Re-Call"]
    H5 --> H3
    H4 -- "Yes (Copied - you are in Activator's queue!)" --> H6["4. Stand By in Queue (60 s Call cooldown; live 'Working N7XYZ' updates)"]
    H6 --> H7{"What arrives next?"}
    H7 -- "Activator sends EXCH + 73 (or TU + Next) to you" --> H8["5. Modem auto-SACKs & Auto-Logs -> QSO Complete! (No RR73 needed)"]
    H7 -- "Activator calls CQ again (queue cleared/missed)" --> H9["Early unlock: Activator called CQ again -> Click Re-Call"]
    H9 --> H3
    H7 -- "60 s elapsed with no reply" --> H10["Cooldown expired -> Re-Call unlocked if you want to try again"]
    H10 --> H3
```

### How Hunter Queue Standby Prevents Pileup Spam
- **When you receive the Activator's `SACK` (`✓ Copied by K7POTA · Stand by`):** Your call is already decoded and sitting in the Activator's Narrow Pileup Queue! The **`Call`** button cools down for **`60 seconds`** (`In Queue — Wait Xs`) so hunters do not stomp on the pileup.
- **Live Pileup Progress:** If your receiver hears the Activator working another station (`K7POTA -> N7XYZ`), the status bar shows **`K7POTA is working N7XYZ — stand by (you are already in their queue)`**.
- **Early Unlock:** If the Activator calls **`CQ` again** (meaning their pileup emptied or your row was dismissed/cleared), **`Re-Call`** unlocks immediately.
- **No-ACK Retry:** If the Activator never decoded your call (`✗ Not copied (No ACK)`), there is **no 60 s wait** — **`Next → Re-Call`** lights right back up so you can try again in a clear moment.

---

## 4. Handling Dupes & P2P/S2S Rovers

`open-hf-2800` follows standard POTA / SOTA / Contest practice (**"work all dupes"**):
- **Amber `DUPE` badge & non-dupe priority:** A station already worked on the same band, UTC day, and park ref gets an amber **`DUPE`** badge in the pileup queue, and **`TU + Next`** automatically prioritizes fresh (non-dupe) callers first.
- **Working a dupe:** You can still click **`Work`** → **`EXCH + 73 (ACK)`** normally (~4.7 s) so the Hunter gets their confirmation if they missed an earlier reply. `Auto-Log` skips adding a duplicate ADIF entry and displays **`✓ <CALL> QSO Complete · Dupe (already logged today)`**.
- **Dismissing a persistent dupe (`×`):** Click the **`×`** button on any pileup row in `ohf-gui` — or press **`x`** (dismisses the highlighted Heard station if in the pileup, else the top pileup row) or `/dismiss <CALL>` in `ohf-tui` — to drop a station from the queue individually without clearing the rest of the pileup.
- **P2P / S2S Rovers:** Duplicate detection checks both **your** `My Ref` (`MY_SIG_INFO`) and **their** park/summit ref (`SIG_INFO`). If either station roves to a different park/summit on the same band and UTC day, it is recognized as a fresh valid QSO — not a dupe!

---

## 5. Classic 3-Turn Mode (Quick-ACK OFF)

If you uncheck **Quick-ACK** (or operate in `Casual` mode), no automatic L2 `SACK` is requested, and the guided UI automatically switches to a classic 3-turn ham QSO:

```mermaid
flowchart TD
    subgraph Activator["Activator (Quick-ACK OFF)"]
        direction TB
        CA1["1. Call CQ / Auto-CQ"] --> CA2["2. Click Work -> Send EXCH (20 s cooldown)"]
        CA2 --> CA3["3. Receive Hunter's RR73"]
        CA3 --> CA4["4. Auto-Log (or Log ADIF)"]
        CA4 --> CA5{"More callers?"}
        CA5 -- "Yes" --> CA6["Click TU + Next"]
        CA6 --> CA3
        CA5 -- "No" --> CA7["Optional RR73 -> Call CQ"]
    end

    subgraph Hunter["Hunter (Quick-ACK OFF)"]
        direction TB
        CH1["1. Select Activator"] --> CH2["2. Click Call (EXCH) (25 s cooldown; unlocks on CQ)"]
        CH2 --> CH3["3. Receive Activator EXCH"]
        CH3 --> CH4["4. Click Next -> RR73 (Auto-Logs & completes)"]
    end
```

---

## 6. ADIF 3.1.4 Auto-Log, Undo & Activation Counter

- Every confirmed Field QSO is automatically appended to `ohf_qso_log.adi` with full ADIF 3.1.4 portable fields (`STATION_CALLSIGN`, `OPERATOR`, `MY_GRIDSQUARE`, `MY_SIG`/`MY_SIG_INFO`, `SIG`/`SIG_INFO`, `SUBMODE=OHF500`/`OHF2800`, and snapped RF `FREQ`).
- Click **`Undo <CALL>`** (or press **`u`** / `/autolog undo` in `ohf-tui`) to atomically remove the last auto-logged QSO from both the session log and disk.
- The activation counter tracks your live UTC-day progress (**POTA `X/10` + `P2P`** unique `(call, band, submode)`; **SOTA `X/4` + `S2S`** unique `call`).

---

## 7. Quick Reference: `ohf-gui` vs. `ohf-tui`

| Action | `ohf-gui` (Tab 2 `⚡ Rapid QSO`) | `ohf-tui` (Tab `2`) |
| :--- | :--- | :--- |
| Switch mode / ref | `Mode:` dropdown + `My Ref:` | `/pota US-1234`, `/sota W7O/WV-001`, `/contest` |
| Switch role | `Role:` (`Activator` / `Hunter`) | `/role activator` or `/role hunter` |
| Call CQ / Field Auto-CQ | **`CQ`** · **`Auto-CQ`** (`30s/15m`) | `c` · `a` (or `/autocq start 30 15`) |
| Select / Work caller | **`Work`** / **`Select`** (loads row, no TX) → **`EXCH + 73 (ACK)`** / **`Call`** (TX) | `w` or `/work <CALL>` (**transmits EXCH immediately**) |
| Tail-end next caller | **`TU + Next (<CALL>)`** | `t` or `/tunext` |
| Dismiss pileup row | **`×`** on pileup row | `x` (selected/top) or `/dismiss <CALL>` |
| Optional / Classic RR73 | **`RR73`** | `r` or `/rr73 <CALL>` |
| Clear inputs & ACK pill | **`Clear`** (clears fields/cooldowns; use **`Cancel TX`** to abort an in-flight burst) | `/qack clear` (`Shift+C` also clears Heard & Pileup; `/cancel` aborts in-flight TX) |
| Undo last Auto-Log | **`Undo <CALL>`** | `u` or `/autolog undo` |
| `OHFD30` Self-Spot | **`Spot (OHFD30)`** (2-click) | `p` (2-press) or `/spot confirm` |

> **Note (`ohf-gui` vs. `ohf-tui`):** In `ohf-gui`, clicking **`Work`** or **`Select`** only populates the Work / Grid / Ref / S / R fields and snaps the active narrow slot without transmitting, so you review before clicking **`EXCH + 73 (ACK)`** or **`Call`**. In `ohf-tui`, pressing **`w`** (or running `/work <CALL>`) transmits the `EXCH` burst immediately for keyboard-speed operation.

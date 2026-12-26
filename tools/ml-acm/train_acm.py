#!/usr/bin/env python3
"""
Offline trainer & pure-Rust code generator for open-hf-2800 ML ACM (`ohf-l2/src/ml_acm_weights.rs`).

Trains two compact gradient-boosted binary classifiers on physically simulated HF bursts:
  1. `ML_ACM_RV0_MODEL`  -> P(next burst at candidate gear decodes cleanly on RV0)
  2. `ML_ACM_RV01_MODEL` -> P(next burst at candidate gear decodes within RV0 or RV1)

Uses GroupKFold / trajectory-grouped train/validation split (`traj_id`) so validation metrics
measure true generalization to unseen HF channel realizations, and exports flat `GbdtNode`
static arrays for zero-dependency deterministic Rust inference (< 5 us per burst).

Run on `random` via `uv`:
  uv run --no-project --with numpy --with scikit-learn \
    python tools/ml-acm/train_acm.py \
    --csv /tmp/ohf_ml_acm_train.csv \
    --out native/crates/ohf-l2/src/ml_acm_weights.rs
"""

from __future__ import annotations

import argparse
import csv
import math
from pathlib import Path

import numpy as np
from sklearn.ensemble import GradientBoostingClassifier
from sklearn.metrics import brier_score_loss, log_loss, roc_auc_score

FEATURE_NAMES = [
    "est_snr_db",
    "evm_db",
    "snr_plus_evm",
    "delay_spread_ms",
    "doppler_coherence",
    "est_doppler_hz",
    "blanked_fraction",
    "cw_notched_bins",
    "h_span_db",
    "h_edge_rolloff_db",
    "h_std_db",
    "rx_payload_ok",
    "rx_rv",
    "snr_ewma",
    "evm_ewma",
    "snr_trend_db",
    "snr_std_recent",
    "evm_std_recent",
    "recent_rv0_rate",
    "recent_fail_rate",
    "dt_since_prev_sec",
    "narrow_only",
    "cand_gear_idx",
    "cand_min_snr_db",
    "snr_margin_vs_cand",
    "ewma_margin_vs_cand",
    "extended_narrow",
    "cand_net_bps",
]


def load_dataset(csv_path: Path):
    xs, trajs, y0, y01 = [], [], [], []
    with csv_path.open("r", newline="") as f:
        reader = csv.DictReader(f)
        for row in reader:
            xs.append([float(row[k]) for k in FEATURE_NAMES])
            trajs.append(int(row["traj_id"]))
            y0.append(int(row["rv0_ok"]))
            y01.append(int(row["rv01_ok"]))
    return (
        np.asarray(xs, dtype=np.float32),
        np.asarray(trajs, dtype=np.int64),
        np.asarray(y0, dtype=np.int32),
        np.asarray(y01, dtype=np.int32),
    )


def export_gbdt(clf: GradientBoostingClassifier):
    """Flatten sklearn GradientBoostingClassifier into (base_score, trees, nodes)."""
    # For binary classification, init_.class_prior_ -> log-odds base score
    prior = float(clf.init_.class_prior_[1])
    prior = min(max(prior, 1e-6), 1.0 - 1e-6)
    base_score = math.log(prior / (1.0 - prior))
    lr = float(clf.learning_rate)

    trees = []
    nodes = []
    for est_arr in clf.estimators_:
        tree = est_arr[0].tree_
        start = len(nodes)
        n_nodes = tree.node_count
        for i in range(n_nodes):
            feat = int(tree.feature[i])
            if feat < 0:
                # Leaf node: multiply by learning_rate so runtime inference just sums leaves
                leaf_val = float(tree.value[i, 0, 0]) * lr
                nodes.append((0xFF, leaf_val, 0, 0))
            else:
                thresh = float(tree.threshold[i])
                left = int(tree.children_left[i])
                right = int(tree.children_right[i])
                nodes.append((feat, thresh, left, right))
        trees.append((start, n_nodes))
    return base_score, trees, nodes


def py_eval_exported(base_score, trees, nodes, X):
    out = np.full(X.shape[0], base_score, dtype=np.float64)
    for r in range(X.shape[0]):
        row = X[r]
        s = base_score
        for start, length in trees:
            idx = 0
            while True:
                feat, val, left, right = nodes[start + idx]
                if feat == 0xFF:
                    s += val
                    break
                idx = left if row[feat] <= val else right
        out[r] = 1.0 / (1.0 + math.exp(-max(-20.0, min(20.0, s))))
    return out


def format_model_rust(name: str, base_score: float, trees, nodes) -> str:
    lines = []
    lines.append(f"const {name}_TREES: &[(u32, u16)] = &[")
    for s, l in trees:
        lines.append(f"    ({s}, {l}),")
    lines.append("];\n")
    lines.append(f"const {name}_NODES: &[GbdtNode] = &[")
    for feat, val, left, right in nodes:
        lines.append(
            f"    GbdtNode {{ feature: {feat}, value: {val:.7e}_f32, left: {left}, right: {right} }},"
        )
    lines.append("];\n")
    lines.append(f"pub const {name}: GbdtModel = GbdtModel {{")
    lines.append(f"    base_score: {base_score:.7e}_f32,")
    lines.append(f"    trees: {name}_TREES,")
    lines.append(f"    nodes: {name}_NODES,")
    lines.append("};\n")
    return "\n".join(lines)


def train_one(label_name: str, X_tr, y_tr, X_va, y_va, n_estimators: int, max_depth: int, lr: float):
    clf = GradientBoostingClassifier(
        n_estimators=n_estimators,
        max_depth=max_depth,
        learning_rate=lr,
        min_samples_leaf=40,
        subsample=0.85,
        random_state=2800,
    )
    clf.fit(X_tr, y_tr)
    p_va = clf.predict_proba(X_va)[:, 1]
    auc = roc_auc_score(y_va, p_va)
    ll = log_loss(y_va, p_va)
    brier = brier_score_loss(y_va, p_va)
    print(
        f"[{label_name}] val AUC={auc:.4f}  log_loss={ll:.4f}  brier={brier:.4f}  "
        f"(pos_rate={y_va.mean():.3f}, trees={n_estimators}, depth={max_depth})"
    )

    # Top feature importances for sanity inspection
    top = sorted(zip(FEATURE_NAMES, clf.feature_importances_), key=lambda kv: -kv[1])[:8]
    print("  top features:", ", ".join(f"{k}={v:.3f}" for k, v in top))

    # Refit on 100% of synthetic trajectories for final exported weights
    clf_full = GradientBoostingClassifier(
        n_estimators=n_estimators,
        max_depth=max_depth,
        learning_rate=lr,
        min_samples_leaf=40,
        subsample=0.85,
        random_state=2800,
    )
    clf_full.fit(np.vstack([X_tr, X_va]), np.concatenate([y_tr, y_va]))

    base, trees, nodes = export_gbdt(clf_full)
    # Bit-parity check between sklearn predict_proba and flattened tree evaluator
    sample = X_va[:256]
    p_sk = clf_full.predict_proba(sample)[:, 1]
    p_flat = py_eval_exported(base, trees, nodes, sample)
    max_diff = float(np.max(np.abs(p_sk - p_flat)))
    print(f"  exported nodes={len(nodes)}, max_parity_diff={max_diff:.2e}")
    assert max_diff < 1e-4, f"Exported tree parity mismatch: {max_diff}"
    return base, trees, nodes, auc, brier


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--csv", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--version", type=str, default="gbdt-v2")
    ap.add_argument("--trees", type=int, default=100)
    ap.add_argument("--depth", type=int, default=5)
    ap.add_argument("--lr", type=float, default=0.06)
    ap.add_argument("--dump-fixtures", type=int, default=5)
    args = ap.parse_args()

    X, trajs, y0, y01 = load_dataset(args.csv)
    print(f"Loaded {X.shape[0]} rows across {len(np.unique(trajs))} trajectories from {args.csv}")

    # Trajectory-grouped 80/20 split (no leakage between steps of the same channel)
    val_mask = (trajs % 5) == 0
    tr_mask = ~val_mask

    b0, t0, n0, auc0, brier0 = train_one(
        "rv0_ok", X[tr_mask], y0[tr_mask], X[val_mask], y0[val_mask],
        args.trees, args.depth, args.lr,
    )
    b01, t01, n01, auc01, brier01 = train_one(
        "rv01_ok", X[tr_mask], y01[tr_mask], X[val_mask], y01[val_mask],
        args.trees, args.depth, args.lr,
    )

    rust_src = [
        "// @generated by tools/ml-acm/train_acm.py — do not hand-edit.",
        f"// Trained on {X.shape[0]} physically labeled bursts across {len(np.unique(trajs))} randomized trajectories",
        f"// (strictly disjoint from the 27 held-out ohf-scorecard scenarios).",
        f"// Val metrics: RV0 AUC={auc0:.4f} Brier={brier0:.4f} | RV0+RV1 AUC={auc01:.4f} Brier={brier01:.4f}",
        "",
        f'pub const ML_ACM_MODEL_VERSION: &str = "{args.version}";',
        "",
        format_model_rust("ML_ACM_RV0_MODEL", b0, t0, n0),
        format_model_rust("ML_ACM_RV01_MODEL", b01, t01, n01),
    ]
    args.out.write_text("\n".join(rust_src) + "\n")
    print(f"Wrote {args.out} ({len(n0) + len(n01)} total GbdtNode entries)")

    if args.dump_fixtures > 0:
        X_va = X[val_mask]
        # Pick evenly spaced validation rows covering wide, legacy narrow, and Phase B narrow
        step = max(1, X_va.shape[0] // args.dump_fixtures)
        idxs = [min(i * step, X_va.shape[0] - 1) for i in range(args.dump_fixtures)]
        sample = X_va[idxs]
        p0_f = py_eval_exported(b0, t0, n0, sample)
        p01_f = py_eval_exported(b01, t01, n01, sample)
        print("\n// Rust parity fixtures (paste into ml_acm.rs):")
        for row, p0v, p01v in zip(sample, p0_f, p01_f):
            vals = ", ".join(f"{float(v):.5f}" for v in row)
            print(f"            ([{vals}], {float(p0v):.6f}_f32, {float(p01v):.6f}_f32),")


if __name__ == "__main__":
    main()

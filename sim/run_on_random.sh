#!/usr/bin/env bash
# Sync sim/ to random (16-core compute host), run full Phase 1 Monte Carlo sweep,
# and pull benchmark_results.json back to sim/results/ (keeping ghostwheel build-free).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REMOTE_HOST="${REMOTE_HOST:-random}"
REMOTE_DIR="${REMOTE_DIR:-~/sim-runs/open-hf-2800}"
MODE="${1:-full}"
BURSTS="${2:-32}"
WORKERS="${3:-14}"

echo "[sync] Copying sim/ to ${REMOTE_HOST}:${REMOTE_DIR}/sim ..."
ssh "${REMOTE_HOST}" "mkdir -p ${REMOTE_DIR}/sim"
rsync -az --delete \
  --exclude '.venv' \
  --exclude '__pycache__' \
  --exclude 'results' \
  "${SCRIPT_DIR}/" "${REMOTE_HOST}:${REMOTE_DIR}/sim/"

echo "[env] Ensuring pure-Python numpy venv on ${REMOTE_HOST} via uv ..."
ssh "${REMOTE_HOST}" "bash -lc '
  set -euo pipefail
  cd ${REMOTE_DIR}
  UV_BIN="\${UV_BIN:-\$(command -v uv || ls \"\$HOME/.local/bin/uv\" \"\$HOME/.hermes/bin/uv\" 2>/dev/null | head -n1)}"
  if [ ! -d .venv ]; then
    \${UV_BIN} venv --python python3 .venv
  fi
  if ! .venv/bin/python -c \"import numpy\" >/dev/null 2>&1; then
    \${UV_BIN} pip install --python .venv/bin/python numpy
  fi
'"

echo "[run] Executing Phase 1 Monte Carlo sweep on ${REMOTE_HOST} (mode=${MODE}, bursts=${BURSTS}, workers=${WORKERS}) ..."
ssh "${REMOTE_HOST}" "bash -lc '
  set -euo pipefail
  cd ${REMOTE_DIR}
  OMP_NUM_THREADS=1 OPENBLAS_NUM_THREADS=1 MKL_NUM_THREADS=1 \
    .venv/bin/python sim/run_benchmark.py --mode ${MODE} --bursts ${BURSTS} --workers ${WORKERS} --no-plots --out sim/results
'"

echo "[pull] Pulling results back to ${SCRIPT_DIR}/results/ ..."
mkdir -p "${SCRIPT_DIR}/results"
rsync -az "${REMOTE_HOST}:${REMOTE_DIR}/sim/results/" "${SCRIPT_DIR}/results/"

echo "[plot] Rendering local figures and Markdown tables from pulled JSON ..."
python3 "${SCRIPT_DIR}/run_benchmark.py" --plot-only --out "${SCRIPT_DIR}/results"
echo "[done] Results available in ${SCRIPT_DIR}/results/"

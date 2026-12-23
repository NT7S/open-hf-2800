#!/usr/bin/env bash
# Build standalone freestanding ohfd_encode.wasm (~6 KB, zero runtime deps) from ohf_deep_encode.c.
# Usage: web/ohfd-tx/build_wasm.sh [--out <path>]
# Requires clang + wasm-ld (or rust-lld on PATH / RUSTUP_HOME).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CREF_DIR="$(cd "$SCRIPT_DIR/../../native/crates/ohf-phy/c_ref" && pwd)"
OUT_PATH="$SCRIPT_DIR/ohfd_encode.wasm"

if [[ "${1:-}" == "--out" && -n "${2:-}" ]]; then
    OUT_PATH="$2"
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

WASM_LD=()
if command -v wasm-ld >/dev/null 2>&1; then
    WASM_LD=("wasm-ld")
elif command -v rust-lld >/dev/null 2>&1; then
    WASM_LD=("rust-lld" "-flavor" "wasm")
else
    RUSTUP_DIR="${RUSTUP_HOME:-$HOME/.rustup}"
    RUST_LLD="$(find "$RUSTUP_DIR" -name rust-lld 2>/dev/null | head -n 1 || true)"
    if [[ -n "$RUST_LLD" ]]; then
        WASM_LD=("$RUST_LLD" "-flavor" "wasm")
    else
        echo "ERROR: neither wasm-ld nor rust-lld found in PATH or $RUSTUP_DIR" >&2
        exit 1
    fi
fi

CFLAGS=(
    --target=wasm32
    -std=c99
    -Oz
    -ffreestanding
    -fno-builtin
    -fvisibility=hidden
    -Wall -Wextra -Werror
    -I"$SCRIPT_DIR/freestanding_inc"
    -I"$CREF_DIR"
)

clang "${CFLAGS[@]}" -c "$CREF_DIR/ohf_deep_encode.c" -o "$TMP_DIR/ohf_deep_encode.o"
clang "${CFLAGS[@]}" -c "$SCRIPT_DIR/wasm_shim.c" -o "$TMP_DIR/wasm_shim.o"

"${WASM_LD[@]}" \
    --no-entry \
    --export-dynamic \
    --gc-sections \
    --strip-all \
    -o "$OUT_PATH" \
    "$TMP_DIR/ohf_deep_encode.o" \
    "$TMP_DIR/wasm_shim.o"

ls -lh "$OUT_PATH"

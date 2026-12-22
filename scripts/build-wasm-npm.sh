#!/usr/bin/env sh
# Build the publish-ready @kestrel-code/wasm npm package via wasm-pack.
# Usage:
#   ./scripts/build-wasm-npm.sh [output-dir]

set -eu

OUT_DIR="${1:-dist/wasm-npm}"
ROOT_DIR="$(pwd)"

if ! command -v wasm-pack >/dev/null 2>&1; then
    printf 'error: wasm-pack is required to build the npm package (install via: cargo install wasm-pack)\n' >&2
    exit 1
fi

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

# wasm-pack resolves --out-dir relative to the crate directory; pass an absolute path.
ABS_OUT_DIR="$(cd "$OUT_DIR" && pwd)"

wasm-pack build crates/kestrel-wasm \
    --target web \
    --release \
    --out-dir "$ABS_OUT_DIR" \
    --out-name kestrel_wasm

# Overlay our curated @kestrel-code/wasm package.json, web demo, and docs.
cp "${ROOT_DIR}/crates/kestrel-wasm/package.json" "${ABS_OUT_DIR}/package.json"
mkdir -p "${ABS_OUT_DIR}/web"
cp "${ROOT_DIR}/crates/kestrel-wasm/web/index.html" "${ABS_OUT_DIR}/web/index.html"
cp "${ROOT_DIR}/README.md" "${ABS_OUT_DIR}/README.md"
cp "${ROOT_DIR}/LICENSE" "${ABS_OUT_DIR}/LICENSE"
rm -f "${ABS_OUT_DIR}/.gitignore"

printf 'Built @kestrel-code/wasm package in %s\n' "$ABS_OUT_DIR"

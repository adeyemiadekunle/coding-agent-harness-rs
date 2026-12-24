#!/bin/sh
# Reads changed file paths, one per line, and prints which CI jobs they can affect, as
# `job=true|false` lines. With the argument `all`, or for a path that no rule names, every job runs.
set -eu

lint=false unit=false integration=false wasm=false bench=false sdk=false
everything() { lint=true unit=true integration=true wasm=true bench=true sdk=true; }

if [ "${1:-}" = all ]; then
  everything
else
  while IFS= read -r path || [ -n "$path" ]; do
    case "$path" in
      "") ;;
      # Built into the binary, and checked by tests/eval_tasks.rs.
      evals/*) integration=true ;;
      sdks/*.md) ;;
      sdks/*) sdk=true ;;
      src/*) lint=true unit=true integration=true bench=true sdk=true ;;
      tests/*) lint=true integration=true ;;
      crates/kestrel-sdk/*) lint=true unit=true integration=true ;;
      examples/wasm-vite/*.md) ;;
      examples/wasm-vite/*) wasm=true ;;
      crates/kestrel-wasm/*) lint=true unit=true integration=true wasm=true ;;
      # No CI job reads these.
      README.md | CONTRIBUTING.md | CHANGELOG.md | LICENSE | kestrel.example.toml | Formula/*) ;;
      scripts/install.sh | scripts/update-formula.sh | scripts/build-wasm-npm.sh) ;;
      .github/workflows/release.yml | .github/workflows/cross-platform.yml | .github/workflows/pages.yml) ;;
      # The core crate, Cargo files, ci.yml, this script, and anything new.
      *) everything ;;
    esac
  done
fi

for job in lint unit integration wasm bench sdk; do
  eval "echo $job=\$$job"
done

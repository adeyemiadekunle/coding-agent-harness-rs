#!/bin/sh
# Checks that every package has the same version, and with an argument (`v0.10.0`) that it is this one.
set -eu
cd "$(dirname "$0")/.."
found=$(mktemp)
trap 'rm -f "$found"' EXIT

cargo metadata --no-deps --format-version 1 | jq -r '
  .packages[] | "\(.name) \(.version)",
  (.name as $in | .dependencies[] | select(.path) | "\($in)->\(.name) \(.req | ltrimstr("^"))")' > "$found"
jq -r '"\(.name) \(.version)"' sdks/node/package.json crates/kestrel-wasm/package.json editors/vscode/package.json >> "$found"
sed -n 's/^version = "\(.*\)"$/pyproject.toml \1/p' sdks/python/pyproject.toml >> "$found"
sed -n 's/^__version__ = "\(.*\)"$/kestrel_sdk.__version__ \1/p' \
  sdks/python/src/kestrel_sdk/__init__.py >> "$found"
cat "$found"

expected=${1:-$(sed -n '1s/.* //p' "$found")}
expected=${expected#v}
if ! awk -v v="$expected" '$2 != v { bad = 1 } END { exit bad }' "$found"; then
  echo "Not every package has version $expected" >&2
  exit 1
fi

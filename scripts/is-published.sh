#!/usr/bin/env sh
# Says whether a version of a package is on a registry: prints "yes" or "no", or fails if the
# registry gives no clear answer.
# Usage:
#   ./scripts/is-published.sh <crates.io|npm|pypi> <package> <version>

set -eu

if [ "$#" -ne 3 ]; then
    printf 'Usage: %s <crates.io|npm|pypi> <package> <version>\n' "$0" >&2
    exit 2
fi

NAME="$2"
VERSION="$3"
case "$1" in
    # The index lists all versions of a crate, one on each line. Its folders are the first letters.
    crates.io) URL="https://index.crates.io/$(printf %s "$NAME" | cut -c1-2)/$(printf %s "$NAME" | cut -c3-4)/$NAME" ;;
    npm) URL="https://registry.npmjs.org/$NAME/$VERSION" ;;
    pypi) URL="https://pypi.org/pypi/$NAME/$VERSION/json" ;;
    *) printf 'error: unknown registry: %s\n' "$1" >&2; exit 2 ;;
esac

ANSWER="$(mktemp)"
trap 'rm -f "$ANSWER"' EXIT
STATUS="$(curl -sSL --retry 3 --max-time 30 -o "$ANSWER" -w '%{http_code}' "$URL")"
case "$1 $STATUS" in
    "crates.io 200") if grep -qF "\"vers\":\"$VERSION\"" "$ANSWER"; then echo yes; else echo no; fi ;;
    *" 200") echo yes ;;
    *" 404") echo no ;;
    *) printf 'error: %s answered with status %s\n' "$URL" "$STATUS" >&2; exit 1 ;;
esac

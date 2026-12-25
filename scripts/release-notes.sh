#!/bin/sh
# Prints what CHANGELOG.md says about a version (`v0.10.0`, or `Unreleased`), for the page of the
# release. Fails if that is missing, or if an entry is not under a heading such as "Added".
set -eu
cd "$(dirname "$0")/.."
version=${1:-Unreleased}
version=${version#v}
notes=$(mktemp)
trap 'rm -f "$notes"' EXIT

awk -v v="$version" '
  function wrong(what) { print "CHANGELOG.md, line " NR ": " what > "/dev/stderr"; bad = 1 }
  /^## / { inside = index($0, "## [" v "]") == 1; if (inside) found = 1; group = ""; next }
  !inside { next }
  /^### / {
    if (group != "" && !entries) wrong("nothing is under \"" group "\"")
    group = substr($0, 5); entries = 0
    if (group !~ /^(Added|Changed|Deprecated|Removed|Security|Fixed)$/) wrong("unknown heading \"" group "\"")
    if (seen[group]++) wrong("a second \"" group "\"")
  }
  /^- / { entries++; all++; if (group == "") wrong("this entry is under no heading") }
  { print }
  END {
    if (!found) { print "CHANGELOG.md has no version " v > "/dev/stderr"; exit 1 }
    if (!all && v != "Unreleased") { print "CHANGELOG.md says nothing about " v > "/dev/stderr"; exit 1 }
    exit bad
  }' CHANGELOG.md > "$notes"

# Links to files work on the page of a release only with their whole address.
repo=https://github.com/adeyemiadekunle/kestrel
at=main
[ "$version" = Unreleased ] || at="v$version"
sed -E "s#\]\(([A-Za-z0-9_./-]+\.md)#](${repo}/blob/${at}/\1#g" "$notes" | sed '/./,$!d'

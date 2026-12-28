#!/usr/bin/env bash
# Read or replace the [workspace.package] version in a Cargo.toml.
#
#   deploy/workspace-version.sh Cargo.toml         # print the current version
#   deploy/workspace-version.sh Cargo.toml 1.2.3   # replace it in place
#
# Only the version key directly inside [workspace.package] is read or changed. The edit uses
# POSIX awk and a temporary file instead of GNU-only `sed -i`, so it works with BSD userland on
# macOS as well as GNU/Linux.
set -euo pipefail
die() { printf 'workspace-version: %s\n' "$*" >&2; exit 1; }
[ $# -ge 1 ] && [ $# -le 2 ] || { printf 'usage: %s CARGO_TOML [VERSION]\n' "$0" >&2; exit 2; }
file="$1"
[ -f "$file" ] || die "$file not found"

if [ $# -eq 1 ]; then
  awk '
    /^[[:space:]]*\[/ { in_pkg = ($0 ~ /^[[:space:]]*\[workspace\.package\][[:space:]]*(#.*)?$/) }
    in_pkg && /^[[:space:]]*version[[:space:]]*=[[:space:]]*"[^"]*"/ {
      line = $0
      sub(/^[[:space:]]*version[[:space:]]*=[[:space:]]*"/, "", line)
      sub(/".*$/, "", line)
      print line
      found = 1
      exit
    }
    END { if (!found) exit 1 }
  ' "$file"
  exit
fi

ver="$2"
printf '%s' "$ver" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' || die "version must look like 1.2.3, not '$ver'"
tmp="$(mktemp "$(dirname "$file")/.$(basename "$file").XXXXXX")" || die "cannot create a temporary file beside $file"
trap 'rm -f "$tmp"' EXIT
awk -v ver="$ver" '
  /^[[:space:]]*\[/ { in_pkg = ($0 ~ /^[[:space:]]*\[workspace\.package\][[:space:]]*(#.*)?$/) }
  in_pkg && !done && /^[[:space:]]*version[[:space:]]*=[[:space:]]*"[^"]*"/ {
    sub(/version[[:space:]]*=[[:space:]]*"[^"]*"/, "version = \"" ver "\"")
    done = 1
  }
  { print }
  END { if (!done) exit 1 }
' "$file" > "$tmp" || die "cannot find the version in [workspace.package] of $file"
cat "$tmp" > "$file"

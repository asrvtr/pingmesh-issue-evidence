#!/usr/bin/env bash
# Cut a release: set the version, commit, tag vX.Y.Z and (with --push) publish it.
#
#   deploy/cut-release.sh 0.2.0           # bump + test + commit + tag, push nothing
#   deploy/cut-release.sh 0.2.0 --push    # ... and push the commit and the tag to origin
#
# Pushing the tag starts .github/workflows/release.yml, which builds the static x86-64 binary
# and attaches pingmesh-linux-x86_64 (and its .sha256) to a GitHub Release. Then:
#
#   deploy/upgrade-cluster.sh pingmesh-deploy --release v0.2.0
#
# The version is what `pingmesh agent version` prints, and `upgrade-agents` checks every Probe
# answers with it, so every build you roll out needs a new version. Run it from a clean, up-to-date
# checkout of main.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$here/.."
die() { printf 'cut-release: %s\n' "$*" >&2; exit 1; }
say() { printf '==> %s\n' "$*"; }

[ $# -ge 1 ] || { sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }
ver="${1#v}"; shift
push=0
while [ $# -gt 0 ]; do case "$1" in --push) push=1; shift ;; *) die "unknown option $1" ;; esac; done
printf '%s' "$ver" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' || die "version must look like 1.2.3, not '$ver'"
[ -z "$(git status --porcelain)" ] || die "the working tree has uncommitted changes"
git rev-parse -q --verify "refs/tags/v$ver" >/dev/null && die "tag v$ver already exists"
branch="$(git rev-parse --abbrev-ref HEAD)"
[ "$branch" = main ] || die "run this on main (you are on $branch)"
git fetch -q origin main
[ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] || die "main is not the same as origin/main: pull or push first"

version_script="$here/workspace-version.sh"
cur="$("$version_script" Cargo.toml)" || die "cannot find the workspace version in Cargo.toml"
say "version $cur -> $ver"
"$version_script" Cargo.toml "$ver" || die "could not set the workspace version in Cargo.toml"
cargo update --workspace --offline >/dev/null 2>&1 || cargo update --workspace >/dev/null
say "running the tests that need no Docker"
cargo test --workspace --lib --locked
git add Cargo.toml Cargo.lock
git commit -q -m "Release v$ver"
git tag -a "v$ver" -m "Pingmesh v$ver"
say "committed and tagged v$ver"
if [ "$push" = 1 ]; then
  git push origin main "v$ver"
  say "pushed. The build runs on GitHub (Actions tab); when the release appears:"
else
  say "not pushed. To publish:  git push origin main v$ver"
fi
echo "   deploy/upgrade-cluster.sh pingmesh-deploy --release v$ver"

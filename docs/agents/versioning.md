# Versioning: a number for every build

Every merge to `main` cuts a new version. No two different binaries ever
answer `pingmesh agent version` with the same string.

This is not bookkeeping. `upgrade-agents` asks each Probe its version and
compares it to the release's version **exactly**
(`crates/controller/src/upgrade.rs`); a Probe that answers anything else is
reported as not upgraded. If two builds share a number, the Controller
cannot tell a Probe running the old one from a Probe running the new one,
and a half-finished rollout looks finished.

## Conventions

- One version per merge to `main`. Cut it as the last step of the merge, not
  later and not in a batch.
- Pre-1.0 the number moves like this:
  - **minor** (`0.2.0` -> `0.3.0`) for a new capability an operator can see;
  - **patch** (`0.3.0` -> `0.3.1`) for a fix, a refactor, a test or a doc
    change.
  - Going to `1.0.0` is the user's call. Never do it unasked.
- Never skip a number, never reuse one, never move a tag that has been
  pushed: a Probe may already have downloaded it.
- Never hand-edit `version` in `Cargo.toml`. The tag and `Cargo.toml` must
  agree or `release.yml` fails the build on purpose.

## How to cut one

From a clean checkout of `main` that is level with `origin/main`:

```
deploy/cut-release.sh 0.3.0 --push
```

The script sets the workspace version, refreshes `Cargo.lock`, runs the
tests that need no Docker, commits `Release v0.3.0`, tags `v0.3.0`, and
pushes the commit and the tag. The tag starts
`.github/workflows/release.yml`, which builds the static x86-64 binary and
attaches it, with its SHA-256, to a GitHub Release. That is what
`deploy/upgrade-cluster.sh pingmesh-deploy --release v0.3.0` downloads.

Run it without `--push` to commit and tag but publish nothing.

The version read and edit go through `deploy/workspace-version.sh`, which
uses POSIX `awk` rather than GNU-only `sed -i` and only touches the
`version` key inside `[workspace.package]`. `deploy/tests/test_cut_release.py`
covers the scoping and the one-commit/annotated-tag release path, so cutting
a release works on macOS and Linux.

## Afterwards: bring the owner's checkout level

Releases are usually cut from a worktree or another clone, so nothing else
moves `~/src/pingmesh`, where new work starts and `deploy/update` builds. It
once fell 19 releases behind that way. After the push:

```
git -C ~/src/pingmesh fetch origin
git -C ~/src/pingmesh merge --ff-only origin/main
```

Run the merge only when that checkout is on `main`. git refuses when it would
overwrite uncommitted edits: never discard, reset or force past them; tell the
owner which files are in the way. Say in the final report whether the checkout
is level.

`deploy/update` refuses to build from a checkout that lacks commits of
`origin/main`, unless given `--allow-stale`.

## When the release build fails

Fix it forward with a new patch version. Do not delete the tag, do not
retag, do not force-push `main`. A tag that reached GitHub is something a
cluster may already be running.

## Not this number

The export format version (`pingmesh_export::FORMAT_VERSION`) is a separate
thing and is **not** touched when cutting a release. It changes only when
the wire format between an Agent and a Controller changes, under the rules
in `docs/adr/0005-*.md`: a Controller reads exactly two versions, so bumping
it is a compatibility decision, not a release step.

## The version banner and the embedded commit

Every HTML page has a small white-text footer at the bottom of the screen
showing the running Pingmesh version and an abbreviated commit hash. The
metadata is compiled in by `crates/buildinfo/build.rs`; the running binary
never reads `.git` and needs no repository on the VM.

- **Release builds:** `.github/workflows/release.yml` passes
  `PINGMESH_GIT_COMMIT: ${{ github.sha }}` and `PINGMESH_GIT_DIRTY: "false"`
  to the build, so the published binary's banner names the tagged commit.
- **Local builds:** with no override, the build script runs
  `git rev-parse HEAD` and `git status --porcelain` from the repository root.
  It embeds the full hash and marks an uncommitted tree as `-dirty` (so a
  local build is not presented as a clean commit). The build script watches
  the workspace sources and the checkout's git ref files (including the common
  git dir in a linked worktree), so an incremental build after an edit
  recomputes the metadata rather than reusing stale values. If git or a
  checkout is unavailable it embeds `unknown`; it never invents a hash.
- **Overrides:** `PINGMESH_GIT_COMMIT` sets the full commit hash (for a source
  archive or non-git build) and `PINGMESH_GIT_DIRTY` sets `true`, `false` or
  `unknown`. If the commit is set but dirty state is not, the script checks
  git only when that checkout's HEAD matches the commit; otherwise it keeps
  the state `unknown` rather than guessing.
- **Display:** the banner abbreviates the hash to 12 characters and appends
  `-dirty` or `-unknown` when needed; the full hash is in the footer's
  `data-commit` attribute and tooltip. `pingmesh agent version` is unchanged,
  so `upgrade-agents`' exact version check is unaffected.

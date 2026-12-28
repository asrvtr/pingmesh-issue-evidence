//! Embeds the source revision in the binary at compile time.
//!
//! The running binary does not need a `.git` directory: it only carries the
//! constants this script emits. The revision comes from `PINGMESH_GIT_COMMIT`
//! when set (the release workflow passes `github.sha`), else from
//! `git rev-parse HEAD`. Dirty state comes from `PINGMESH_GIT_DIRTY`
//! (`true`, `false` or `unknown`), else from `git status --porcelain` when an
//! override matches the checkout's HEAD. If no commit can be determined, the
//! value is `unknown` rather than a made-up hash, and a dirty working tree is
//! marked `-dirty`.

#[path = "src/metadata.rs"]
#[allow(dead_code)]
mod metadata;

use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=PINGMESH_GIT_COMMIT");
    println!("cargo:rerun-if-env-changed=PINGMESH_GIT_DIRTY");
    println!("cargo:rerun-if-changed=build.rs");

    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let root = metadata::repo_root(&manifest).or_else(|| metadata::fallback_root(&manifest));

    // This is a separate workspace package, so Cargo will not rebuild it just
    // because another crate's source changed. Watch the workspace sources and
    // the git ref files explicitly so incremental builds recompute both the
    // commit and dirty state instead of reusing stale metadata.
    if let Some(root) = &root {
        for path in metadata::watch_paths(root) {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }

    let commit_override = env::var("PINGMESH_GIT_COMMIT").ok();
    let dirty_override = env::var("PINGMESH_GIT_DIRTY").ok();
    let (commit, dirty) = metadata::resolve_build_info(
        root.as_deref(),
        commit_override.as_deref(),
        dirty_override.as_deref(),
    );

    println!("cargo:rustc-env=PINGMESH_BUILD_COMMIT={commit}");
    println!("cargo:rustc-env=PINGMESH_BUILD_DIRTY={dirty}");
}

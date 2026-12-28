//! Regression test: an incremental build must recompute the embedded commit
//! and dirty state when workspace sources or branch refs change.
//!
//! Cargo treats `pingmesh-buildinfo` as an independent package, so its build
//! script is not rerun for edits elsewhere in the workspace unless the script
//! watches those sources and the git ref files explicitly.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempTree(PathBuf);

impl TempTree {
    fn new() -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "pingmesh-buildinfo-rebuild-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(cmd: &mut Command) -> String {
    let out = cmd.output().expect("spawn command");
    assert!(
        out.status.success(),
        "command failed: {cmd:?}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git(repo: &Path, args: &[&str]) -> String {
    run(Command::new("git").arg("-C").arg(repo).args(args))
}

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

fn cargo_tree(worktree: &Path, target: &Path, package: &str) -> String {
    run(Command::new(env!("CARGO"))
        .current_dir(worktree)
        .args(["run", "-q", "--offline", "-p", package])
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("PINGMESH_GIT_COMMIT")
        .env_remove("PINGMESH_GIT_DIRTY")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE"))
}

#[test]
fn incremental_builds_refresh_dirty_state_and_commit_in_a_linked_worktree() {
    let tmp = TempTree::new();
    let repo = tmp.0.join("repo");
    let linked = tmp.0.join("linked");
    let target = tmp.0.join("target");
    std::fs::create_dir_all(&repo).unwrap();

    write(&repo.join(".gitignore"), "/target\n");
    write(
        &repo.join("Cargo.toml"),
        "[workspace]\nresolver = \"3\"\nmembers = [\"crates/buildinfo\", \"crates/consumer\"]\n",
    );
    write(
        &repo.join("crates/buildinfo/Cargo.toml"),
        "[package]\nname = \"pingmesh-buildinfo\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
    );
    write(
        &repo.join("crates/buildinfo/build.rs"),
        include_str!("../build.rs"),
    );
    write(
        &repo.join("crates/buildinfo/src/metadata.rs"),
        include_str!("../src/metadata.rs"),
    );
    write(
        &repo.join("crates/buildinfo/src/lib.rs"),
        "pub const COMMIT: &str = env!(\"PINGMESH_BUILD_COMMIT\");\npub const DIRTY: &str = env!(\"PINGMESH_BUILD_DIRTY\");\n",
    );
    write(
        &repo.join("crates/consumer/Cargo.toml"),
        "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\npingmesh-buildinfo = { path = \"../buildinfo\" }\n",
    );
    let consumer_src = repo.join("crates/consumer/src/main.rs");
    write(
        &consumer_src,
        "fn main() { println!(\"{} {}\", pingmesh_buildinfo::COMMIT, pingmesh_buildinfo::DIRTY); }\n",
    );

    run(Command::new("git").arg("init").arg("-q").arg(&repo));
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    run(Command::new(env!("CARGO"))
        .current_dir(&repo)
        .args(["generate-lockfile", "--offline"])
        .env("CARGO_TARGET_DIR", &target));
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "initial"]);

    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked",
            linked.to_str().unwrap(),
        ],
    );

    let first = git(&linked, &["rev-parse", "HEAD"]);
    assert_eq!(
        cargo_tree(&linked, &target, "consumer"),
        format!("{first} false")
    );

    // Editing another crate's source must rerun the build script and mark the
    // embedded commit dirty even though no git metadata changed.
    let linked_consumer = linked.join("crates/consumer/src/main.rs");
    std::fs::write(
        &linked_consumer,
        "// local edit\nfn main() { println!(\"{} {}\", pingmesh_buildinfo::COMMIT, pingmesh_buildinfo::DIRTY); }\n",
    )
    .unwrap();
    assert_eq!(
        cargo_tree(&linked, &target, "consumer"),
        format!("{first} true")
    );

    // Reverting the edit restores the clean state on the next build.
    git(&linked, &["checkout", "--", "crates/consumer/src/main.rs"]);
    assert_eq!(
        cargo_tree(&linked, &target, "consumer"),
        format!("{first} false")
    );

    // A ref-only update (empty commit) changes HEAD without touching the index
    // or HEAD file. In a linked worktree the branch ref lives in the common git
    // dir, so that directory's refs must be watched too.
    git(&linked, &["commit", "--allow-empty", "-qm", "bump"]);
    let second = git(&linked, &["rev-parse", "HEAD"]);
    assert_ne!(second, first);
    assert_eq!(
        cargo_tree(&linked, &target, "consumer"),
        format!("{second} false")
    );
}

//! Build-time metadata discovery shared by `build.rs` and unit tests.
//!
//! This module only uses `std` so the build script can include it directly.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Returns a successful git command's trimmed stdout, or `None` when git is
/// missing or the command fails (for example, outside a checkout).
pub(crate) fn git_output(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        // Reading build identity must not refresh or lock the checkout's index.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The repository worktree root, when `manifest` is inside a git checkout.
pub(crate) fn repo_root(manifest: &Path) -> Option<PathBuf> {
    git_output(manifest, &["rev-parse", "--show-toplevel"])
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Fallback for a source archive without `.git`: `crates/buildinfo` -> root.
pub(crate) fn fallback_root(manifest: &Path) -> Option<PathBuf> {
    manifest.ancestors().nth(2).map(Path::to_path_buf)
}

/// Whether the checkout has uncommitted (including untracked) changes.
pub(crate) fn git_dirty(root: &Path) -> Option<bool> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["status", "--porcelain"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(!out.stdout.is_empty())
}

/// Parses a `PINGMESH_GIT_DIRTY` override.
pub(crate) fn dirty_from_env(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some("true"),
        "false" | "0" | "no" => Some("false"),
        "unknown" => Some("unknown"),
        _ => None,
    }
}

fn absolute_from(root: &Path, raw: String) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        root.join(path)
    }
}

/// The per-worktree git directory and the common git directory. They differ in
/// a linked worktree: `HEAD`/`index` live in the former, while `refs` and
/// `packed-refs` live in the latter.
pub(crate) fn git_dirs(root: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    let git_dir = git_output(root, &["rev-parse", "--absolute-git-dir"])
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let common_dir = git_output(root, &["rev-parse", "--git-common-dir"])
        .filter(|s| !s.is_empty())
        .map(|raw| absolute_from(root, raw));
    (git_dir, common_dir)
}

/// Files and directories whose changes alter the commit/dirty state.
pub(crate) fn collect_git_watch_paths(
    git_dir: Option<&Path>,
    common_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for dir in [git_dir, common_dir].into_iter().flatten() {
        for name in ["HEAD", "index", "packed-refs"] {
            paths.push(dir.join(name));
        }
        paths.push(dir.join("refs"));
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Workspace top-level entries, excluding git metadata and build output.
/// Cargo scans directories recursively, so this covers every source file and
/// new files added under existing directories without walking `target/`.
pub(crate) fn workspace_watch_paths(root: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return paths;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == ".git" || name == "target" {
            continue;
        }
        paths.push(entry.path());
    }
    paths.sort();
    paths
}

/// All build-script rebuild inputs: workspace sources plus the actual git
/// refs/files for both the checkout and its common directory.
pub(crate) fn watch_paths(root: &Path) -> Vec<PathBuf> {
    let (git_dir, common_dir) = git_dirs(root);
    let mut paths = workspace_watch_paths(root);
    paths.extend(collect_git_watch_paths(
        git_dir.as_deref(),
        common_dir.as_deref(),
    ));
    paths.sort();
    paths.dedup();
    paths
}

/// Resolves the commit and dirty state from overrides and/or the checkout.
/// Returns `("unknown", "unknown")` when no commit can be determined, never a
/// fabricated hash.
pub(crate) fn resolve_build_info(
    root: Option<&Path>,
    commit_override: Option<&str>,
    dirty_override: Option<&str>,
) -> (String, String) {
    let commit_override = commit_override.map(str::trim).filter(|s| !s.is_empty());
    match commit_override {
        Some(commit) => {
            let same_as_checkout = root
                .and_then(|r| git_output(r, &["rev-parse", "--verify", "HEAD"]))
                .is_some_and(|head| head.eq_ignore_ascii_case(commit));
            let dirty = dirty_override
                .and_then(dirty_from_env)
                .map(str::to_string)
                .or_else(|| {
                    if same_as_checkout {
                        root.and_then(git_dirty)
                            .map(|d| if d { "true" } else { "false" }.to_string())
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| "unknown".to_string());
            (commit.to_string(), dirty)
        }
        None => match root.and_then(|r| git_output(r, &["rev-parse", "--verify", "HEAD"])) {
            Some(commit) if !commit.is_empty() => {
                let dirty = dirty_override
                    .and_then(dirty_from_env)
                    .map(str::to_string)
                    .or_else(|| {
                        root.and_then(git_dirty)
                            .map(|d| if d { "true" } else { "false" }.to_string())
                    })
                    .unwrap_or_else(|| "unknown".to_string());
                (commit, dirty)
            }
            _ => ("unknown".to_string(), "unknown".to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "pingmesh-buildinfo-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn dirty_env_accepts_the_documented_forms_and_rejects_garbage() {
        for raw in ["true", "TRUE", " 1 ", "yes"] {
            assert_eq!(dirty_from_env(raw), Some("true"), "{raw}");
        }
        for raw in ["false", "FALSE", "0", "no"] {
            assert_eq!(dirty_from_env(raw), Some("false"), "{raw}");
        }
        assert_eq!(dirty_from_env(" unknown "), Some("unknown"));
        assert_eq!(dirty_from_env("maybe"), None);
        assert_eq!(dirty_from_env(""), None);
    }

    #[test]
    fn overrides_work_without_a_git_checkout() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            resolve_build_info(None, Some(commit), Some("false")),
            (commit.to_string(), "false".to_string())
        );
        assert_eq!(
            resolve_build_info(None, Some(commit), Some("true")),
            (commit.to_string(), "true".to_string())
        );
        // A commit without a matching checkout cannot know its dirty state.
        assert_eq!(
            resolve_build_info(None, Some(commit), None),
            (commit.to_string(), "unknown".to_string())
        );
        assert_eq!(
            resolve_build_info(None, None, Some("false")),
            ("unknown".to_string(), "unknown".to_string())
        );
    }

    #[test]
    fn dirty_override_applies_even_when_the_commit_comes_from_git() {
        let tmp = TempDir::new("dirtyoverride");
        let repo = tmp.0.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |cmd: &mut Command| {
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{cmd:?}: {out:?}");
        };
        run(Command::new("git").arg("init").arg("-q").arg(&repo));
        run(Command::new("git").arg("-C").arg(&repo).args([
            "config",
            "user.email",
            "t@example.com",
        ]));
        run(Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["config", "user.name", "T"]));
        run(Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["config", "commit.gpgsign", "false"]));
        std::fs::write(repo.join("f"), "x").unwrap();
        run(Command::new("git").arg("-C").arg(&repo).args(["add", "f"]));
        run(Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["commit", "-qm", "initial"]));
        std::fs::write(repo.join("f"), "changed").unwrap();
        let head = git_output(&repo, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(
            resolve_build_info(Some(&repo), None, Some("false")),
            (head.clone(), "false".to_string())
        );
        assert_eq!(
            resolve_build_info(Some(&repo), None, None),
            (head, "true".to_string())
        );
    }

    #[test]
    fn source_watch_paths_exclude_git_and_target_but_include_workspace_dirs() {
        let tmp = TempDir::new("watch");
        std::fs::create_dir_all(tmp.0.join(".git")).unwrap();
        std::fs::create_dir_all(tmp.0.join("target")).unwrap();
        std::fs::create_dir_all(tmp.0.join("crates/consumer/src")).unwrap();
        std::fs::write(tmp.0.join("Cargo.toml"), "").unwrap();

        let paths = workspace_watch_paths(&tmp.0);
        assert!(paths.contains(&tmp.0.join("crates")));
        assert!(paths.contains(&tmp.0.join("Cargo.toml")));
        assert!(!paths.contains(&tmp.0.join(".git")));
        assert!(!paths.contains(&tmp.0.join("target")));
        // A directory entry lets Cargo recursively notice edits below it.
        assert!(!paths.iter().any(|p| p.ends_with("src")));
    }

    #[test]
    fn git_watch_paths_cover_per_worktree_and_common_ref_files() {
        let tmp = TempDir::new("gitpaths");
        let git_dir = tmp.0.join("worktrees/wt");
        let common_dir = tmp.0.join("common");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(common_dir.join("refs/heads")).unwrap();

        let paths = collect_git_watch_paths(Some(&git_dir), Some(&common_dir));
        assert!(paths.contains(&git_dir.join("HEAD")));
        assert!(paths.contains(&git_dir.join("index")));
        assert!(paths.contains(&git_dir.join("packed-refs")));
        assert!(paths.contains(&git_dir.join("refs")));
        assert!(paths.contains(&common_dir.join("HEAD")));
        assert!(paths.contains(&common_dir.join("index")));
        assert!(paths.contains(&common_dir.join("packed-refs")));
        assert!(paths.contains(&common_dir.join("refs")));
    }
}

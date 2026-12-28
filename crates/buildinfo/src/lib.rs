//! Build identity compiled into the Pingmesh binary.
//!
//! [`VERSION`] is the workspace package version. [`COMMIT`] is the full source
//! revision known at compile time, or `"unknown"` when the build had no
//! revision (for example, a source archive built without the override
//! variables). [`DIRTY`] is `"true"`, `"false"`, or `"unknown"`. None of this
//! reads `.git` at run time; see `build.rs` for how it is embedded.

#[allow(dead_code)]
mod metadata;

/// The workspace/package version, e.g. `1.2.3`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The full source commit hash embedded by the build script, or `"unknown"`.
pub const COMMIT: &str = env!("PINGMESH_BUILD_COMMIT");

/// Whether the build came from a dirty tree: `"true"`, `"false"`, or `"unknown"`.
pub const DIRTY: &str = env!("PINGMESH_BUILD_DIRTY");

/// Number of hash characters shown in the UI.
pub const SHORT_COMMIT_LEN: usize = 12;

/// Parses the `DIRTY` value into `Some(true)` (dirty), `Some(false)` (clean),
/// or `None` when the build could not tell.
pub fn dirty_state(raw: &str) -> Option<bool> {
    match raw.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// A useful abbreviation of `commit` for display, with an explicit marker when
/// the tree was dirty or its state is unknown. An unavailable commit stays
/// `"unknown"` rather than looking like a real hash.
pub fn short_commit(commit: &str, dirty: Option<bool>) -> String {
    let commit = commit.trim();
    if commit.is_empty() || commit.eq_ignore_ascii_case("unknown") {
        return "unknown".to_string();
    }
    let base: String = commit.chars().take(SHORT_COMMIT_LEN).collect();
    match dirty {
        Some(true) => format!("{base}-dirty"),
        Some(false) => base,
        None => format!("{base}-unknown"),
    }
}

/// The compiled-in build's abbreviated commit, the same text the UI banner
/// shows.
pub fn current_short_commit() -> String {
    short_commit(COMMIT, dirty_state(DIRTY))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abbreviates_a_full_hash_and_marks_dirty_or_unknown_state() {
        let full = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(short_commit(full, Some(false)), "0123456789ab");
        assert_eq!(short_commit(full, Some(true)), "0123456789ab-dirty");
        assert_eq!(short_commit(full, None), "0123456789ab-unknown");
    }

    #[test]
    fn an_unavailable_commit_never_looks_like_a_real_hash() {
        assert_eq!(short_commit("unknown", Some(false)), "unknown");
        assert_eq!(short_commit("", Some(true)), "unknown");
        assert_eq!(short_commit("  ", None), "unknown");
    }

    #[test]
    fn a_short_or_custom_commit_is_not_padded_or_truncated_into_a_fake_hash() {
        assert_eq!(short_commit("abc123", Some(false)), "abc123");
        assert_eq!(short_commit("abc123", Some(true)), "abc123-dirty");
    }

    #[test]
    fn dirty_state_only_accepts_the_three_embedded_values() {
        assert_eq!(dirty_state("true"), Some(true));
        assert_eq!(dirty_state("false"), Some(false));
        assert_eq!(dirty_state("unknown"), None);
        assert_eq!(dirty_state(""), None);
    }

    #[test]
    fn embedded_values_are_non_empty() {
        assert!(!VERSION.is_empty());
        assert!(!COMMIT.is_empty());
        assert!(matches!(
            dirty_state(DIRTY),
            Some(true) | Some(false) | None
        ));
    }
}

//! The state dir: the only state shared by `run`, `apply-config` and `export`.
//!
//! Layout:
//! - `config.json`: the current [`AgentConfig`].
//! - `last-export`: Unix seconds of the last `export` (or of the first `run`,
//!   if there was none yet), for the fail-closed watchdog.
//! - `firewall-applied`: `<generation> <unix seconds>` written whenever the
//!   Agent applies or removes its host firewall, so a Controller reading host
//!   state can see when the nft counters restarted (issue #25).
//! - `windows/<start>.json`: one complete [`Window`] per file, named by its
//!   start (Unix seconds). Written once, via a rename, so never seen
//!   half-written. The oldest may be removed at any time to keep the buffer
//!   within its cap (see `buffer`).

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use pingmesh_export::{AgentConfig, ConfigSourceState, Window};

#[derive(Clone)]
pub struct StateDir {
    root: PathBuf,
}

impl StateDir {
    pub fn new(root: PathBuf) -> StateDir {
        StateDir { root }
    }

    /// Root state directory (for the shared trace lock and trace outbox).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// An independent handle to the same state directory.
    pub fn clone_for_pull(&self) -> StateDir {
        StateDir {
            root: self.root.clone(),
        }
    }

    fn config_path(&self) -> PathBuf {
        self.root.join("config.json")
    }

    fn last_export_path(&self) -> PathBuf {
        self.root.join("last-export")
    }

    fn windows_dir(&self) -> PathBuf {
        self.root.join("windows")
    }

    fn window_path(&self, start: i64) -> PathBuf {
        self.windows_dir().join(format!("{start}.json"))
    }

    /// Stores a complete Window, already serialized as `json`.
    pub fn write_window(&self, start: i64, json: &[u8]) -> io::Result<()> {
        fs::create_dir_all(self.windows_dir())?;
        write_atomic(&self.window_path(start), json)
    }

    /// Removes a stored Window; Ok if it is already gone.
    pub fn remove_window(&self, start: i64) -> io::Result<()> {
        match fs::remove_file(self.window_path(start)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Start and size in bytes of every stored Window, oldest first.
    pub fn window_sizes(&self) -> io::Result<BTreeMap<i64, u64>> {
        let entries = match fs::read_dir(self.windows_dir()) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(e),
        };
        let mut sizes = BTreeMap::new();
        for entry in entries {
            let entry = entry?;
            // Skip anything else, such as a temporary file mid-write.
            let Some(start) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".json"))
                .and_then(|n| n.parse::<i64>().ok())
            else {
                continue;
            };
            match entry.metadata() {
                Ok(meta) => sizes.insert(start, meta.len()),
                // Dropped meanwhile.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
        }
        Ok(sizes)
    }

    /// Stored Windows starting after `after` (all if None), oldest first.
    /// Each is read through the export format's version reader
    /// ([`pingmesh_export::decode_window`], ADR-0005), so a Window the
    /// previous Agent version buffered is still exported in its own version
    /// and a version this build cannot read is refused rather than passed on.
    pub fn windows_after(&self, after: Option<i64>) -> io::Result<Vec<Window>> {
        let mut windows = Vec::new();
        for start in self.window_sizes()?.into_keys() {
            if after.is_some_and(|after| start <= after) {
                continue;
            }
            match fs::read(self.window_path(start)) {
                Ok(bytes) => {
                    let json = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
                    windows.push(pingmesh_export::decode_window(json).map_err(io::Error::other)?)
                }
                // Dropped by the running Agent to keep within the buffer cap.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(windows)
    }

    /// Records the time (Unix seconds) of the last export.
    pub fn write_last_export(&self, unix_secs: i64) -> io::Result<()> {
        fs::create_dir_all(&self.root)?;
        write_atomic(&self.last_export_path(), unix_secs.to_string().as_bytes())
    }

    /// The time (Unix seconds) of the last export, or None if none was recorded.
    pub fn read_last_export(&self) -> io::Result<Option<i64>> {
        match fs::read_to_string(self.last_export_path()) {
            Ok(text) => text.trim().parse().map(Some).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Replaces the config atomically: readers see the old or the new one.
    pub fn write_config(&self, config: &AgentConfig) -> io::Result<()> {
        fs::create_dir_all(&self.root)?;
        let json = serde_json::to_vec_pretty(config).map_err(io::Error::other)?;
        write_atomic(&self.config_path(), &json)
    }

    /// Records one successful firewall apply/removal as a monotonic
    /// generation plus the Unix time, returning the new generation.
    pub fn record_firewall_apply(&self, unix_secs: i64) -> io::Result<u64> {
        fs::create_dir_all(&self.root)?;
        let generation = self
            .read_firewall_apply()?
            .map(|(generation, _)| generation)
            .unwrap_or(0)
            .saturating_add(1);
        write_atomic(
            &self.root.join("firewall-applied"),
            format!("{generation} {unix_secs}\n").as_bytes(),
        )?;
        Ok(generation)
    }

    /// The last recorded firewall apply generation and Unix time, if any.
    pub fn read_firewall_apply(&self) -> io::Result<Option<(u64, i64)>> {
        let text = match fs::read_to_string(self.root.join("firewall-applied")) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut fields = text.split_whitespace();
        let (Some(generation), Some(unix_secs)) = (fields.next(), fields.next()) else {
            return Ok(None);
        };
        let (Ok(generation), Ok(unix_secs)) = (generation.parse(), unix_secs.parse()) else {
            return Ok(None);
        };
        Ok(Some((generation, unix_secs)))
    }

    /// The last HTTPS-pulled generation accepted by this Agent. Absent until
    /// the first applied pull, and never touched by SSH `apply-config`, so a
    /// local SSH rollback keeps the accepted generation high-water mark.
    pub fn read_config_source(&self) -> io::Result<Option<ConfigSourceState>> {
        match fs::read(self.root.join("config-source.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn write_config_source(&self, state: &ConfigSourceState) -> io::Result<()> {
        fs::create_dir_all(&self.root)?;
        let json = serde_json::to_vec_pretty(state).map_err(io::Error::other)?;
        write_atomic(&self.root.join("config-source.json"), &json)
    }

    /// A read-only shadow poll record (`shadow-config.json`), kept apart from
    /// the active config and its accepted generation.
    pub fn write_shadow_report(&self, bytes: &[u8]) -> io::Result<()> {
        fs::create_dir_all(&self.root)?;
        write_atomic(&self.root.join("shadow-config.json"), bytes)
    }

    pub fn read_shadow_report(&self) -> io::Result<Option<String>> {
        match fs::read_to_string(self.root.join("shadow-config.json")) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The current config, or None if none was applied yet.
    pub fn read_config(&self) -> io::Result<Option<AgentConfig>> {
        match fs::read(self.config_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Writes `path` via a temporary file and a rename, so it is never seen half-written.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut file = fs::File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pingmesh_export::Protocol;

    const V1_BARE: &str = r#"{"version":1,"metro":"fra","start":1766102400,"pairs":[{"dst":"ams","family":"ipv6","protocol":"icmp","sent":3,"answered":2,"histogram":[[268,2]]},{"dst":"ams","family":"ipv4","protocol":"tcp","sent":1,"answered":1,"histogram":[[270,1]]}],"lost_pings":[{"at_ms":1766102401234,"dst":"ams","family":"ipv6","protocol":"icmp","src_port":4242}],"health":{"steal_pct":1.5}}"#;

    fn state_with(window: &str) -> (tempfile::TempDir, StateDir) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::new(tmp.path().to_path_buf());
        dir.write_window(1_766_102_400, window.as_bytes()).unwrap();
        (tmp, dir)
    }

    #[test]
    fn windows_after_reads_a_buffered_previous_version_window() {
        let (_tmp, dir) = state_with(V1_BARE);
        let windows = dir.windows_after(None).unwrap();
        assert_eq!(windows.len(), 1);
        let w = &windows[0];
        assert_eq!(
            (w.version, w.metro.as_str(), w.start),
            (1, "fra", 1_766_102_400)
        );
        assert_eq!(w.pairs.len(), 2);
        assert_eq!(w.pairs[0].protocol, Protocol::Icmp);
        assert_eq!(w.pairs[0].reflected, None);
        assert!(w.pairs[0].forward_histogram.is_empty());
        assert!(w.pairs[0].reverse_histogram.is_empty());
        assert_eq!(w.lost_pings[0].src_port, Some(4242));
        assert_eq!(w.lost_pings[0].direction, None);
        assert_eq!(w.health.as_ref().and_then(|h| h.steal_pct), Some(1.5));
    }

    #[test]
    fn firewall_apply_generation_is_monotonic_and_persistent() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::new(tmp.path().to_path_buf());
        assert_eq!(dir.read_firewall_apply().unwrap(), None);
        assert_eq!(dir.record_firewall_apply(100).unwrap(), 1);
        assert_eq!(dir.record_firewall_apply(200).unwrap(), 2);
        assert_eq!(dir.read_firewall_apply().unwrap(), Some((2, 200)));
        // A corrupt marker restarts at generation 1 rather than failing.
        fs::write(dir.root.join("firewall-applied"), "garbage\n").unwrap();
        assert_eq!(dir.read_firewall_apply().unwrap(), None);
        assert_eq!(dir.record_firewall_apply(300).unwrap(), 1);
    }

    #[test]
    fn windows_after_refuses_a_buffered_window_from_a_version_it_does_not_read() {
        let v3 = V1_BARE.replace(r#""version":1"#, r#""version":3"#);
        let (_tmp, dir) = state_with(&v3);
        let err = dir.windows_after(None).unwrap_err();
        assert!(
            err.to_string()
                .contains("unsupported export format version 3"),
            "{err}"
        );
    }

    #[test]
    fn windows_after_refuses_a_version_1_window_naming_a_protocol_version_1_never_had() {
        let bad = V1_BARE.replace(r#""protocol":"icmp""#, r#""protocol":"stamp""#);
        let (_tmp, dir) = state_with(&bad);
        let err = dir.windows_after(None).unwrap_err();
        assert!(err.to_string().contains("unknown variant `stamp`"), "{err}");
    }
}

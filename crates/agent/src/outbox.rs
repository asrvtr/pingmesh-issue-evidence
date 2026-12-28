//! Local early-trace outbox under `<state_dir>/traces/` (issue #68 Release B1).
//!
//! Entries are written atomically, bounded to 64 entries / 2 MiB / 6 h TTL,
//! and exported non-destructively by cursor `<outbox_id>:<sequence>`. The
//! outbox is separate from Window storage/export and the fail-closed watchdog,
//! so an outbox failure never changes the Window cursor or watchdog state.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use pingmesh_export::trace_outbox::{
    MAX_OUTBOX_BYTES, MAX_OUTBOX_ENTRIES, MAX_OUTBOX_ENTRY_BYTES, MAX_OUTBOX_EXPORT_ENTRIES,
    OUTBOX_FORMAT, OUTBOX_TTL_SECS, TraceExportLine, TraceOutboxEntry, parse_outbox_cursor,
};

use crate::state::StateDir;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Atomic-write temporaries younger than this are left alone because an
/// append or export may currently be writing or renaming them. Writes complete
/// in well under a second, so one hour safely bounds any live temporary while
/// still allowing crash leftovers to be cleaned outside the entry/size caps.
const STALE_TMP_MS: i64 = 60 * 60 * 1000;

fn traces_dir(dir: &StateDir) -> PathBuf {
    dir.root().join("traces")
}

fn id_path(dir: &StateDir) -> PathBuf {
    dir.root().join("outbox-id")
}

fn seq_path(dir: &StateDir) -> PathBuf {
    dir.root().join("outbox-sequence")
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let result = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Persist a random cryptographic outbox id in the state directory. A
/// Rebuild/new VM gets a different id, which forces the Controller cursor to
/// read from the beginning rather than trust a stale sequence.
pub fn ensure_outbox_id(dir: &StateDir) -> io::Result<String> {
    let path = id_path(dir);
    if let Ok(text) = fs::read_to_string(&path) {
        let id = text.trim();
        if !id.is_empty() {
            return Ok(id.to_string());
        }
    }
    fs::create_dir_all(dir.root())?;
    let mut bytes = [0u8; 16];
    let mut source = fs::File::open("/dev/urandom").map_err(io::Error::other)?;
    source.read_exact(&mut bytes)?;
    let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    write_atomic(&path, format!("{id}\n").as_bytes())?;
    Ok(id)
}

fn sequence_number(dir: &StateDir) -> io::Result<u64> {
    match fs::read_to_string(seq_path(dir)) {
        Ok(text) => text.trim().parse::<u64>().map_err(io::Error::other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

fn write_sequence(dir: &StateDir, seq: u64) -> io::Result<()> {
    write_atomic(&seq_path(dir), format!("{seq}\n").as_bytes())
}

/// Numeric sequences of every `.json` file in the outbox, including poison
/// entries so the cursor can advance past them.
fn entry_files(dir: &StateDir) -> io::Result<Vec<(u64, PathBuf)>> {
    let dir_path = traces_dir(dir);
    let entries = match fs::read_dir(&dir_path) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        let Ok(seq) = stem.parse::<u64>() else {
            continue;
        };
        files.push((seq, entry.path()));
    }
    files.sort_by_key(|(seq, _)| *seq);
    Ok(files)
}

fn read_entry(path: &Path) -> Result<TraceOutboxEntry, String> {
    let meta = fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > MAX_OUTBOX_ENTRY_BYTES as u64 {
        return Err(format!("entry exceeds {MAX_OUTBOX_ENTRY_BYTES} bytes"));
    }
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let entry: TraceOutboxEntry =
        serde_json::from_slice(&bytes).map_err(|e| format!("malformed JSON: {e}"))?;
    entry.validate()?;
    Ok(entry)
}

fn entry_timestamp(path: &Path) -> i64 {
    read_entry(path)
        .map(|e| e.started_at_ms)
        .unwrap_or_else(|_| {
            fs::metadata(path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0)
        })
}

/// Drops expired entries, then oldest entries until both the 64-entry and
/// 2 MiB caps hold. Malformed/poison files are counted and pruned by age so
/// they cannot make the outbox unbounded.
pub fn prune(dir: &StateDir, now_ms: i64) -> io::Result<usize> {
    // Remove only aged atomic-write temporaries; recent temporaries may belong
    // to a concurrent append/export and must survive this prune. They are not
    // entries, so aged ones must not escape the entry/size bound.
    if let Ok(entries) = fs::read_dir(traces_dir(dir)) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.contains(".tmp.") {
                continue;
            }
            let age_ms = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| now_ms.saturating_sub(d.as_millis() as i64))
                .unwrap_or(0);
            if age_ms >= STALE_TMP_MS {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let files = entry_files(dir)?;
    // (seq, path, size, timestamp, valid)
    let mut kept: Vec<(u64, PathBuf, u64, i64, bool)> = Vec::new();
    let mut dropped = 0usize;
    for (seq, path) in files {
        let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let valid = read_entry(&path).is_ok();
        let ts = if valid {
            entry_timestamp(&path)
        } else {
            fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0)
        };
        let expired = now_ms.saturating_sub(ts) > OUTBOX_TTL_SECS * 1000;
        if expired {
            let _ = fs::remove_file(&path);
            dropped += 1;
        } else {
            kept.push((seq, path, size, ts, valid));
        }
    }
    let mut total: u64 = kept.iter().map(|(_, _, s, _, _)| *s).sum();
    while kept.len() > MAX_OUTBOX_ENTRIES || total > MAX_OUTBOX_BYTES as u64 {
        // Poison/malformed entries yield before any valid queued trace.
        let idx = kept
            .iter()
            .position(|(_, _, _, _, valid)| !*valid)
            .unwrap_or(0);
        let (_, path, size, _, _) = kept.remove(idx);
        let _ = fs::remove_file(&path);
        total = total.saturating_sub(size);
        dropped += 1;
    }
    Ok(dropped)
}

/// Assigns the next sequence and atomically appends one entry. Returns the
/// stored entry, or an error if the entry is invalid/too large or the write
/// failed. Callers log the error; it never affects Window storage/export.
pub fn append(mut entry: TraceOutboxEntry, dir: &StateDir) -> io::Result<TraceOutboxEntry> {
    let _ = ensure_outbox_id(dir)?;
    let out_dir = traces_dir(dir);
    fs::create_dir_all(&out_dir)?;
    let files = entry_files(dir)?;
    let next = files
        .iter()
        .map(|(seq, _)| *seq)
        .max()
        .unwrap_or(0)
        .max(sequence_number(dir)?)
        .saturating_add(1);
    entry.outbox_format = OUTBOX_FORMAT;
    entry.sequence = next;
    entry.validate().map_err(io::Error::other)?;
    let bytes = serde_json::to_vec(&entry).map_err(io::Error::other)?;
    if bytes.len() > MAX_OUTBOX_ENTRY_BYTES {
        return Err(io::Error::other(format!(
            "trace outbox entry {} bytes exceeds {}",
            bytes.len(),
            MAX_OUTBOX_ENTRY_BYTES
        )));
    }
    let path = out_dir.join(format!("{next:020}.json"));
    write_atomic(&path, &bytes)?;
    // Publish the sequence after the entry exists; crash recovery also takes
    // the max existing filename, so a missing update can never reuse a seq.
    if let Err(e) = write_sequence(dir, next) {
        eprintln!("pingmesh agent: updating trace outbox sequence: {e}");
    }
    if let Err(e) = prune(dir, now_ms()) {
        eprintln!("pingmesh agent: pruning trace outbox: {e}");
    }
    Ok(entry)
}

/// Reads entries after `since` without removing them and returns the NDJSON
/// lines plus the new cursor. A cursor from another outbox id reads from the
/// beginning; malformed/oversized entries are skipped and the cursor still
/// advances past them with a bounded log line.
pub fn export_lines(
    dir: &StateDir,
    since: &str,
    now_ms: i64,
) -> Result<Vec<TraceExportLine>, String> {
    let outbox_id = ensure_outbox_id(dir).map_err(|e| format!("reading outbox id: {e}"))?;
    if let Err(e) = prune(dir, now_ms) {
        eprintln!("pingmesh agent: pruning trace outbox: {e}");
    }
    let (same_outbox, since_seq) = match parse_outbox_cursor(since) {
        Some((id, seq)) if id == outbox_id => (true, seq),
        _ => (false, 0),
    };
    let files = entry_files(dir).map_err(|e| format!("reading trace outbox: {e}"))?;
    let mut lines = Vec::new();
    let mut last_seq = since_seq;
    let mut exported = 0usize;
    for (file_seq, path) in files {
        if same_outbox && file_seq <= since_seq {
            continue;
        }
        // Return at most 32 entries per pull; the cursor stays at the last
        // file considered so the next pull continues after it.
        if exported >= MAX_OUTBOX_EXPORT_ENTRIES {
            break;
        }
        // Any entry considered (valid, malformed, oversized or stale) moves
        // the cursor past its sequence so poison cannot stall collection.
        if file_seq > last_seq || !same_outbox {
            last_seq = last_seq.max(file_seq);
        }
        match read_entry(&path) {
            Ok(entry) if entry.sequence == file_seq => {
                lines.push(TraceExportLine::Trace(entry));
                exported += 1;
            }
            Ok(entry) => {
                eprintln!(
                    "pingmesh agent: trace outbox entry {file_seq} skipped: sequence mismatch ({})",
                    entry.sequence
                );
            }
            Err(e) => {
                let e: String = e.chars().take(200).collect();
                eprintln!("pingmesh agent: trace outbox entry {file_seq} skipped: {e}");
            }
        }
    }
    let cursor_seq = if same_outbox {
        since_seq.max(last_seq)
    } else {
        last_seq
    };
    let cursor = format!("{outbox_id}:{cursor_seq}");
    lines.push(TraceExportLine::Cursor { cursor });
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pingmesh_export::{Family, TraceTiming, early_trace_id};

    fn entry(started_at_ms: i64, peer: &str) -> TraceOutboxEntry {
        let id = early_trace_id("ams", started_at_ms, peer, Family::Ipv4);
        TraceOutboxEntry {
            outbox_format: OUTBOX_FORMAT,
            sequence: 0,
            id: id.clone(),
            trace_id: id,
            origin: pingmesh_export::EARLY_ORIGIN.into(),
            episode_key: "ams>fra|ipv4|1766102400|early".into(),
            started_at_ms,
            peer: peer.into(),
            addr: "203.0.113.9".into(),
            family: 4,
            protocol: "icmp".into(),
            port: None,
            count: 30,
            hops: serde_json::json!([]),
            raw: String::new(),
            dest_probe: serde_json::json!({"ttl":30,"requested":0,"late_ms":900,"mtr_version":"unknown","probes":[]}),
            path_error: None,
            timing: TraceTiming {
                dest_probe_start_ms: 0,
                dest_probe_end_ms: 20000,
                path_report_start_ms: 20000,
                path_report_end_ms: 30000,
                measurement_order: "dest_first".into(),
            },
        }
    }

    fn traces(lines: &[TraceExportLine]) -> Vec<&TraceOutboxEntry> {
        lines
            .iter()
            .filter_map(|l| match l {
                TraceExportLine::Trace(e) => Some(e),
                _ => None,
            })
            .collect()
    }

    fn now_base() -> i64 {
        now_ms() / 1000 * 1000
    }

    #[test]
    fn export_returns_at_most_32_entries_per_pull_and_resumes_after_cursor() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::new(tmp.path().to_path_buf());
        let base = now_base();
        for i in 0..35 {
            append(entry(base + i * 1000, "fra"), &dir).unwrap();
        }
        let first = export_lines(&dir, "", base + 40_000).unwrap();
        assert_eq!(traces(&first).len(), 32);
        let cursor = match first.last().unwrap() {
            TraceExportLine::Cursor { cursor } => cursor.clone(),
            _ => panic!("cursor last"),
        };
        assert!(cursor.ends_with(":32"), "{cursor}");
        let second = export_lines(&dir, &cursor, base + 40_000).unwrap();
        assert_eq!(traces(&second).len(), 3);
        let cursor2 = match second.last().unwrap() {
            TraceExportLine::Cursor { cursor } => cursor.clone(),
            _ => panic!("cursor last"),
        };
        assert!(cursor2.ends_with(":35"), "{cursor2}");
        // Non-destructive: all 35 entries are still present.
        let all = export_lines(&dir, "", base + 40_000).unwrap();
        assert_eq!(traces(&all).len(), 32);
    }

    #[test]
    fn repeated_non_destructive_reads_and_cursor() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::new(tmp.path().to_path_buf());
        let a = append(entry(now_base(), "fra"), &dir).unwrap();
        let b = append(entry(now_base() + 1000, "lon"), &dir).unwrap();
        assert_eq!((a.sequence, b.sequence), (1, 2));

        let first = export_lines(&dir, "", now_base() + 2000).unwrap();
        assert_eq!(traces(&first).len(), 2);
        let cursor = match first.last().unwrap() {
            TraceExportLine::Cursor { cursor } => cursor.clone(),
            _ => panic!("cursor last"),
        };
        // Repeat the same cursor: no entries, entries still present.
        let again = export_lines(&dir, &cursor, now_base() + 2000).unwrap();
        assert!(traces(&again).is_empty());
        assert_eq!(export_lines(&dir, "", now_base() + 2000).unwrap().len(), 3);
    }

    #[test]
    fn rebuild_with_new_outbox_id_reads_from_beginning_and_old_cursor_cannot_hide_it() {
        let tmp1 = tempfile::tempdir().unwrap();
        let dir1 = StateDir::new(tmp1.path().to_path_buf());
        append(entry(now_base(), "fra"), &dir1).unwrap();
        let old = export_lines(&dir1, "", now_base()).unwrap();
        let old_cursor = match old.last().unwrap() {
            TraceExportLine::Cursor { cursor } => cursor.clone(),
            _ => panic!(),
        };
        let tmp2 = tempfile::tempdir().unwrap();
        let dir2 = StateDir::new(tmp2.path().to_path_buf());
        append(entry(now_base(), "fra"), &dir2).unwrap();
        let fresh = export_lines(&dir2, &old_cursor, now_base()).unwrap();
        assert_eq!(traces(&fresh).len(), 1);
        assert_ne!(
            parse_outbox_cursor(&old_cursor).unwrap().0,
            parse_outbox_cursor(match fresh.last().unwrap() {
                TraceExportLine::Cursor { cursor } => cursor,
                _ => panic!(),
            })
            .unwrap()
            .0
        );
    }

    #[test]
    fn ttl_prune_64_cap_and_2mib_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::new(tmp.path().to_path_buf());
        for i in 0..70 {
            append(entry(now_base() + i * 1000, "fra"), &dir).unwrap();
        }
        let files = entry_files(&dir).unwrap();
        assert_eq!(files.len(), MAX_OUTBOX_ENTRIES);
        // Everything older than 6h is pruned.
        assert!(prune(&dir, now_base() + 70_000 + (OUTBOX_TTL_SECS + 1) * 1000).unwrap() > 0);
        assert!(entry_files(&dir).unwrap().is_empty());
        // Oversized entry is refused before writing.
        let mut big = entry(now_base(), "fra");
        big.raw = "x".repeat(1024 * 1024 + 1);
        assert!(append(big, &dir).is_err());
    }

    #[test]
    fn several_large_entries_are_pruned_to_the_actual_2mib_total_size() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::new(tmp.path().to_path_buf());
        let blob = "x".repeat(900 * 1024);
        let mut seqs = Vec::new();
        for i in 0..3 {
            let mut e = entry(now_base() + i * 1000, "fra");
            e.raw = blob.clone();
            let stored = append(e, &dir).unwrap();
            seqs.push(stored.sequence);
        }
        // Three 900 KiB entries exceed 2 MiB in total; the oldest was dropped
        // so the on-disk total stays within the size bound.
        let files = entry_files(&dir).unwrap();
        let total: u64 = files
            .iter()
            .map(|(_, p)| fs::metadata(p).unwrap().len())
            .sum();
        assert!(3 * 900 * 1024 > MAX_OUTBOX_BYTES);
        assert!(total <= MAX_OUTBOX_BYTES as u64, "total {total}");
        assert!(!files.iter().any(|(seq, _)| *seq == seqs[0]));
        assert_eq!(files.len(), 2, "{files:?}");
        let lines = export_lines(&dir, "", now_base() + 4000).unwrap();
        assert_eq!(traces(&lines).len(), 2);

        // A stale leftover atomic-write temporary is ignored and cleaned by
        // prune, while the retained entry bound still holds.
        let leftover = traces_dir(&dir).join(format!("{:020}.tmp.999", 99));
        fs::write(&leftover, vec![b'z'; 3 * 1024 * 1024]).unwrap();
        set_mtime_secs(&leftover, now_base() / 1000 - STALE_TMP_MS / 1000 - 1);
        prune(&dir, now_base() + 4000).unwrap();
        assert!(!leftover.exists());
        assert!(entry_files(&dir).unwrap().len() <= MAX_OUTBOX_ENTRIES);
    }

    #[test]
    fn recent_temporary_survives_prune_and_export_and_concurrent_append_completes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::new(tmp.path().to_path_buf());
        append(entry(now_base(), "fra"), &dir).unwrap();
        // A temporary being written by a concurrent append must not be pruned.
        let active = traces_dir(&dir).join(format!("{:020}.tmp.999999", 2));
        fs::write(&active, b"partial").unwrap();
        prune(&dir, now_ms()).unwrap();
        assert!(active.exists(), "recent temporary was pruned");
        let lines = export_lines(&dir, "", now_ms()).unwrap();
        assert_eq!(traces(&lines).len(), 1);
        assert!(active.exists(), "export prune removed a recent temporary");

        // Concurrent appends and non-destructive exports/prunes must all
        // succeed without deleting each other's in-flight temporaries.
        let dir = std::sync::Arc::new(dir);
        let base = now_base();
        let writer = {
            let dir = dir.clone();
            std::thread::spawn(move || {
                for i in 0..40 {
                    append(entry(base + i * 10, "fra"), &dir).expect("concurrent append");
                }
            })
        };
        for _ in 0..80 {
            let _ = export_lines(&dir, "", now_ms()).unwrap();
        }
        writer.join().unwrap();
        assert!(
            active.exists(),
            "recent temporary vanished during concurrent access"
        );
        let lines = export_lines(&dir, "", now_ms()).unwrap();
        assert_eq!(traces(&lines).len(), 32, "bounded to 32 entries per pull");
        let cursor = match lines.last().unwrap() {
            TraceExportLine::Cursor { cursor } => cursor.clone(),
            _ => panic!("cursor last"),
        };
        let rest = export_lines(&dir, &cursor, now_ms()).unwrap();
        assert_eq!(traces(&rest).len(), 9, "remaining entries drain next pull");
    }

    fn set_mtime_secs(path: &Path, secs: i64) {
        use std::ffi::CString;
        let c = CString::new(path.to_str().unwrap()).unwrap();
        let times = [
            libc::timespec {
                tv_sec: secs as libc::time_t,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: secs as libc::time_t,
                tv_nsec: 0,
            },
        ];
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(rc, 0, "utimensat failed: {}", io::Error::last_os_error());
    }

    #[test]
    fn poison_and_oversized_entries_are_skipped_and_cursor_advances() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::new(tmp.path().to_path_buf());
        append(entry(now_base(), "fra"), &dir).unwrap();
        let out = traces_dir(&dir);
        fs::write(out.join(format!("{:020}.json", 2)), "{not json").unwrap();
        fs::write(
            out.join(format!("{:020}.json", 3)),
            vec![b'x'; MAX_OUTBOX_ENTRY_BYTES + 1],
        )
        .unwrap();
        append(entry(now_base() + 1000, "lon"), &dir).unwrap();
        let lines = export_lines(&dir, "", now_base() + 2000).unwrap();
        assert_eq!(traces(&lines).len(), 2);
        let cursor = match lines.last().unwrap() {
            TraceExportLine::Cursor { cursor } => cursor.clone(),
            _ => panic!(),
        };
        assert!(cursor.ends_with(":4"), "{cursor}");
        assert!(
            export_lines(&dir, &cursor, now_base() + 2000)
                .unwrap()
                .len()
                == 1
        );
    }
}

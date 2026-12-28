//! Shared host trace lock: `<state_dir>/trace.lock`, advisory `flock`.
//!
//! All trace origins on one Probe (Agent early, Controller-issued automatic
//! and manual `agent trace`, and operator CLI) take this nonblocking exclusive
//! lock for the whole trace execution (destination probe and path mtr). The
//! kernel releases it on process death, so a crashed Agent or trace process
//! cannot wedge the Probe.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::io::AsRawFd;

use crate::state::StateDir;

/// Held for the full trace execution; dropping unlocks and closes the file.
pub struct TraceLock {
    _file: File,
}

/// Tries to take the exclusive trace lock without blocking. `Ok(None)` means
/// another trace (or CLI/early trace) holds it.
pub fn try_acquire(dir: &StateDir) -> io::Result<Option<TraceLock>> {
    let root = dir.root();
    std::fs::create_dir_all(root)?;
    let path = root.join("trace.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    // SAFETY: file owns a valid descriptor for the duration of the call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(Some(TraceLock { _file: file }));
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN || code == libc::EACCES => {
            Ok(None)
        }
        _ => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_lock_is_busy_and_released_on_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::new(tmp.path().to_path_buf());
        let first = try_acquire(&dir).unwrap().expect("first lock");
        assert!(
            try_acquire(&dir).unwrap().is_none(),
            "second lock must be busy"
        );
        drop(first);
        assert!(
            try_acquire(&dir).unwrap().is_some(),
            "released lock is free"
        );
    }
}

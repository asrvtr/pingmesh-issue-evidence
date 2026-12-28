//! The bounded local buffer: complete Windows wait on disk for the
//! Controllers, within a size cap. When a new Window would not fit, the
//! oldest are dropped first, before it is written, so the buffer's disk use
//! never exceeds the cap.
//!
//! Disk use is the apparent size of the stored Window files.

use std::io;

use pingmesh_export::Window;

use crate::state::StateDir;

/// Stores `window`, first dropping the oldest stored Windows until it fits
/// within `cap` bytes. A Window larger than the whole cap is dropped itself.
pub fn store(dir: &StateDir, window: &Window, cap: u64) -> io::Result<()> {
    let json = serde_json::to_vec(window).map_err(io::Error::other)?;
    let size = json.len() as u64;
    if size > cap {
        eprintln!(
            "pingmesh agent: dropped Window {}: its {size} B alone exceed the {cap} B buffer cap",
            window.start
        );
        return Ok(());
    }
    shrink_to(dir, cap - size)?;
    dir.write_window(window.start, &json)
}

/// Drops the oldest stored Windows until the buffer fits within `cap` bytes,
/// e.g. after the cap was lowered.
pub fn trim(dir: &StateDir, cap: u64) -> io::Result<()> {
    shrink_to(dir, cap)
}

fn shrink_to(dir: &StateDir, budget: u64) -> io::Result<()> {
    let sizes = dir.window_sizes()?;
    let mut total: u64 = sizes.values().sum();
    for (start, size) in sizes {
        if total <= budget {
            break;
        }
        dir.remove_window(start)?;
        total -= size;
        eprintln!("pingmesh agent: buffer full; dropped the oldest Window, {start}");
    }
    Ok(())
}

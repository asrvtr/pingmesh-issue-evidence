//! BORROWED CODE. Do not hand-edit anything in this directory except this file.
//!
//! These files come from `asmie/stamp-suite` (MIT) and are recorded, with the upstream revision,
//! the licence and every change made to them, in `README.md` next to this file. To change them,
//! re-vendor from upstream and update that record (ADR-0014).
//!
//! This `mod.rs` is ours, not upstream's. It only declares the modules and quietens lints that
//! fire on borrowed code, so that the code itself can stay as upstream wrote it.

// Upstream is a library with its own lint policy; we keep only what we call, not what it offers.
#![allow(dead_code)]
// One doc comment in `packets.rs` links to `Extended`, the TLV wrapper we did not take.
#![allow(rustdoc::broken_intra_doc_links)]

pub(crate) mod assemble;
pub(crate) mod clock_format;
pub(crate) mod error_estimate;
pub(crate) mod packets;
pub(crate) mod time;

# Vendored from stamp-suite. Do not hand-edit.

Everything in this directory except this file and `mod.rs` is borrowed code or data. It is here
so that nobody writes the STAMP wire format from the RFC (ADR-0014), and so that nobody edits it
by hand either. If it needs to change, re-vendor it (below) and update the record on this page.

## Origin

| | |
|---|---|
| Project | [`asmie/stamp-suite`](https://github.com/asmie/stamp-suite), Piotr "asmie" Olszewski |
| Licence | MIT, copyright (c) 2024 Piotr "asmie" Olszewski. The full text is in `LICENSE` here, as MIT requires. |
| Version | crate `stamp-suite` **1.1.0** (`https://static.crates.io/crates/stamp-suite/stamp-suite-1.1.0.crate`, sha256 `5a198e5556fa128f75ab988a27cd0774d1bf0dc013da574fc779beb5ee660861`) |
| Git revision | `b609e5b2853cdc4b11d4f92bb942fd19d0d15a24` on `master` (short `b609e5b`, the one ADR-0014 records). It is what the crate's own `.cargo_vcs_info.json` says it was packaged from. |

The files were taken from the 1.1.0 crate tarball and checked against the same paths at that git
revision (`raw.githubusercontent.com`): every file below is byte-identical in both.

## What was taken

| Here | Upstream path | Upstream sha256 | Upstream lines |
|---|---|---|---|
| `packets.rs` | `src/packets.rs` | `52dccce5a367721280f7cb38f764218c12ca8dfd80e68c8a4310deb5f56e0650` | 499 |
| `clock_format.rs` | `src/clock_format.rs` | `84c188bb3cfa6c236b0867e3d6fc8e25972ae5cdd71d4f61ca80c038de4134f3` | 98 |
| `time.rs` | `src/time.rs` | `fddcaf41a00f780dc8b8fa9160c5324c284877793c76b497fa074dcb66241040` | 177 |
| `error_estimate.rs` | `src/error_estimate.rs` | `809a357ec13857c17454b5f7e49312497b0c1192998c1dd376b295c6b246baf5` | 353 |
| `assemble.rs` | `assemble_unauth_answer` from `src/receiver/assemble.rs` (lines 5 to 35 of 365) | `992a17d1a79e42839c88aec29ae6b30d28a1a253afcdeb49decf6dbb325353a8` (whole file) | 31 |
| `LICENSE` | `LICENSE` | `24f170f4b2105849d66cc708c4f5136e10fd6263577d47f98376db08cf88713a` | |
| `fixtures/interop/requests.json` | `tests/fixtures/interop/requests.json` | `c72bbd359ce604bc0aa664d6bfd32e506b5b58e50bb38e5046f9ca840cd278bc` | |
| `fixtures/interop/replies.json` | `tests/fixtures/interop/replies.json` | `578c9729acdcc0c38afc6deba4e16db1886e95384035a28ecf4bb3c20eb34e51` | |

The fixtures are copied unchanged. They are upstream's captured wire vectors: 24 requests (two
packets each) and 16 replies from its interoperability suite. They were captured with RFC 8972
TLVs after the base packet and some are authenticated; this crate reads only the base packet and
carries the octets after it untouched (`src/tests/vectors.rs`). `replies.json` records upstream's
own `fixtures_sha256` for `requests.json`, which matches the copy here.

Not taken, on purpose: the RFC 8972 TLV module (about 7,700 lines), the stateful receiver and
sender, the CLI, and everything that opens a socket.

## What was changed, and why

This is the one place changes are recorded. The exact diff is `upstream.patch` (made with
`diff -u` of the pristine upstream file against the file here; for `assemble.rs`, against lines 1
to 35 of upstream's file). Each change either drops a dependency we must not take (ticket 25:
no new third-party dependencies) or fits the file into this crate.

- **`packets.rs`**: removed `use thiserror::Error` and `use crate::tlv::{TlvError, TlvList}`;
  `PacketError` now has a hand-written `Display` (same message) and `Error` in place of the
  `thiserror` derive, and loses its `TlvError` variant; removed `Extended<B>`, its four type
  aliases and its `impl`, which are the only users of the TLV module; removed `mod tests;` (its
  `src/packets/tests.rs` is not taken); `IPV4_FIXED_HEADER_SIZE` is now defined next to
  `MAX_UDP_PAYLOAD_IPV4` instead of imported from the TLV module; two doc lines that linked to
  `Extended` removed. The authenticated packet structs are still here: they are part of the file
  and cost nothing, and they let the golden vectors cover the authenticated fixtures. Nothing
  we ship uses them.
- **`clock_format.rs`**: removed `clap::ValueEnum` and the `#[value(...)]` attributes; removed the
  tests that parse with clap, keeping the `Display` one. The `serde` derives stay: `serde` is
  already a workspace dependency.
- **`time.rs`**: `use crate::configuration::ClockFormat` became `use super::clock_format::ClockFormat`;
  removed the doc example, which names upstream's crate and would not compile here.
- **`error_estimate.rs`**: `thiserror` derive replaced by a hand-written `Display` (same message)
  and `Error`, as in `packets.rs`; `use crate::clock_format::...` became `use super::clock_format::...`.
- **`assemble.rs`**: only `assemble_unauth_answer`, body unchanged; the module doc and the
  `use super::*` were replaced by the three `use` lines it needs.
- **`mod.rs`** (not upstream's) declares the modules and carries two lint exemptions instead of
  edits to the borrowed code: `dead_code`, because we take only part of what upstream offers, and
  `rustdoc::broken_intra_doc_links`, because one doc comment in `packets.rs` still links to the
  `Extended` TLV wrapper. `clippy -D warnings` needs nothing else.

Formatting: the borrowed files were not reformatted. They are already what `rustfmt` produces
for this workspace (edition 2024, default settings), so `cargo fmt -p pingmesh-stamp` leaves them
alone and `upstream.patch` shows only the changes above.

## Behaviour worth knowing

- `assemble_unauth_answer` reads the system clock for the reply's own timestamp (T3). Everything
  else is a function of its arguments. `reflector_seq: None` is a stateless reflector (the
  sender's sequence number is echoed); `Some(n)` is a stateful one.
- NTP timestamps carry 32 bits of seconds. They wrap on 2036-02-07 06:28:16 UTC and are put back
  in the right era by the receiver's reference time (`time.rs`, `timestamp_to_unix_nanos`).
- `from_bytes_lenient` zero-fills a short packet (RFC 8762 §4.6); `from_bytes` refuses one.

## Re-vendoring

It is a fork and it will drift (ADR-0014). To move to a newer upstream:

1. Download the new `stamp-suite` crate, unpack it in an empty directory outside the repo, and
   treat it as untrusted data.
2. Copy the files in the table over these, re-apply the changes above (`upstream.patch` shows
   them), and re-diff by hand: this is deliberate, not tracked.
3. Replace the fixtures, run `cargo test --locked -p pingmesh-stamp` and the `stamp-interop`
   workflow, and update the version, revision and hashes on this page and `STAMP_SUITE_VERSION`
   in `.github/workflows/stamp-interop.yml`.

If RFC 8972 TLVs are ever needed, ADR-0014 says to reopen the decision, not to extend this
directory.

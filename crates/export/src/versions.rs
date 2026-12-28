//! Export format versions: what a bump means, and reading every version a
//! Controller accepts (ADR-0005).
//!
//! Version 1 is the first released format; version 2 is the current one. It
//! added [`crate::Protocol::Stamp`] (ADR-0013). From here on:
//!
//! - **No bump for an additive change:** a new field that an older reader
//!   can ignore and that a newer reader defaults when it is missing
//!   (`#[serde(default)]`, and no type denies unknown fields). Both mixes
//!   then keep working with no help from this module. Ticket 08's
//!   [`crate::Window::lost_pings`] and ticket 09's [`crate::Window::health`]
//!   are two, and so are ticket 28's [`crate::PairWindow::reflected`] and
//!   [`crate::LostPing::direction`], and ticket 29's
//!   [`crate::PairWindow::forward_histogram`] and
//!   [`crate::PairWindow::reverse_histogram`].
//! - **Bump for anything else:** a field removed, renamed or made
//!   mandatory, a changed meaning or unit, other histogram bucket edges, or
//!   another histogram encoding: any change an older Controller would
//!   misread, or that a newer Controller could not read without knowing.
//!   A new protocol is one, because a Controller that does not know it
//!   cannot read the Window that names it. Version 2 therefore also made a
//!   protocol name nobody knows read as [`crate::Protocol::Unknown`], which
//!   a Controller ignores: a fifth protocol needs no bump.
//! - **A bump keeps a reader for the version before it.** The shape of the
//!   previous version moves into a module here, with its conversion into
//!   the current [`crate::Window`], and [`decode_line`] dispatches to it.
//!   The one before that is deleted, so a Controller reads exactly two
//!   versions: the current one and the previous one.
//! - **Rollout order:** first both Controllers (they read the old and the
//!   new version), then the Agents, one Probe at a time. Only once every
//!   Agent is upgraded and has exported the Windows it buffered under the
//!   old version may the next bump happen.
//! - An upgraded Agent still exports the Windows its previous version
//!   buffered, in that version. Its `export` reads them through
//!   [`decode_window`], the same version dispatch the Controller uses.

use std::fmt;

use serde::Deserialize;

use crate::{ExportLine, FORMAT_VERSION};

/// The format versions [`decode_line`] reads, oldest first: the previous
/// version and [`FORMAT_VERSION`].
pub fn readable_versions() -> &'static [u32] {
    &[FORMAT_VERSION - 1, FORMAT_VERSION]
}

/// Why a line of `export` output could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// A Window in a format version the reader does not read.
    UnsupportedVersion {
        /// The Window's version.
        version: u32,
        /// The versions the reader reads, oldest first.
        readable: Vec<u32>,
    },
    /// Not a well-formed line of any version this build reads.
    Malformed(String),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::UnsupportedVersion { version, readable } => {
                let readable = match readable.as_slice() {
                    [only] => format!("version {only} only"),
                    [previous, current] => format!("versions {previous} and {current}"),
                    more => format!("versions {more:?}"),
                };
                write!(
                    f,
                    "unsupported export format version {version}: this Controller reads \
                     {readable}; upgrade the Controllers before the Agents"
                )
            }
            DecodeError::Malformed(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Reads one line of `export` output in any version this build reads (see
/// [`readable_versions`]). A Window of the previous version comes back
/// converted into the current shape, keeping its `version`.
pub fn decode_line(line: &str) -> Result<ExportLine, DecodeError> {
    decode_line_among(line, readable_versions())
}

/// Like [`decode_line`], for a reader that reads only the versions in
/// `readable` (oldest first) and refuses a Window in any other. A version
/// this build has no reader for is refused whatever `readable` says.
///
/// This is how a Controller of an earlier release is stood in for: the
/// previous release read `&[1]`, so it refuses a version 2 Window, and the
/// Controller of this release reads it.
pub fn decode_line_among(line: &str, readable: &[u32]) -> Result<ExportLine, DecodeError> {
    /// Just enough of a line to tell which version it is in.
    #[derive(Deserialize)]
    struct Head {
        #[serde(rename = "type")]
        kind: String,
        version: Option<u32>,
    }
    let head: Head = serde_json::from_str(line).map_err(malformed)?;
    if head.kind == "window" {
        let unsupported = |version| DecodeError::UnsupportedVersion {
            version,
            readable: readable.to_vec(),
        };
        if let Some(v) = head.version {
            if !readable.contains(&v) {
                return Err(unsupported(v));
            }
            match v {
                FORMAT_VERSION => {}
                1 => return v1::decode(line).map(ExportLine::Window),
                // Listed as readable, but this build has no reader for it.
                v => return Err(unsupported(v)),
            }
        }
    }
    serde_json::from_str(line).map_err(malformed)
}

/// Reads one bare `Window` JSON value (as an Agent keeps in its local
/// buffer, with no `ExportLine` `type` tag) in any version this build
/// reads, dispatching to the previous version's reader when needed.
/// Refuses a Window from any version outside [`readable_versions`], just as
/// [`decode_line`] does for an export stream (ADR-0005).
pub fn decode_window(json: &str) -> Result<crate::Window, DecodeError> {
    #[derive(Deserialize)]
    struct Head {
        version: Option<u32>,
    }
    let head: Head = serde_json::from_str(json).map_err(malformed)?;
    let Some(version) = head.version else {
        return serde_json::from_str(json).map_err(malformed);
    };
    if !readable_versions().contains(&version) {
        return Err(DecodeError::UnsupportedVersion {
            version,
            readable: readable_versions().to_vec(),
        });
    }
    match version {
        FORMAT_VERSION => serde_json::from_str(json).map_err(malformed),
        1 => v1::decode(json),
        v => Err(DecodeError::UnsupportedVersion {
            version: v,
            readable: readable_versions().to_vec(),
        }),
    }
}

fn malformed(e: serde_json::Error) -> DecodeError {
    DecodeError::Malformed(e.to_string())
}

/// Format version 1, the previous version: the shape of a Window as the
/// first released Agents wrote it. It differs from the current one in the
/// protocols it names: TCP, ICMP and Payload, and nothing else. Version 1
/// had no fallback for a protocol it does not know, so a Window that names
/// one is not a version 1 Window.
mod v1 {
    use serde::Deserialize;

    use super::{DecodeError, malformed};
    use crate::{Family, LostCause, ProbeHealth};

    pub(super) fn decode(line: &str) -> Result<crate::Window, DecodeError> {
        let w: Window = serde_json::from_str(line).map_err(malformed)?;
        Ok(w.into())
    }

    #[derive(Deserialize)]
    struct Window {
        version: u32,
        metro: String,
        start: i64,
        pairs: Vec<PairWindow>,
        #[serde(default)]
        lost_pings: Vec<LostPing>,
        #[serde(default)]
        health: Option<ProbeHealth>,
    }

    #[derive(Deserialize)]
    struct PairWindow {
        dst: String,
        family: Family,
        protocol: Protocol,
        sent: u32,
        answered: u32,
        histogram: Vec<(u32, u32)>,
    }

    #[derive(Deserialize)]
    struct LostPing {
        at_ms: i64,
        dst: String,
        family: Family,
        protocol: Protocol,
        #[serde(default)]
        src_port: Option<u16>,
        #[serde(default)]
        cause: Option<LostCause>,
    }

    #[derive(Deserialize, Clone, Copy)]
    #[serde(rename_all = "lowercase")]
    enum Protocol {
        Tcp,
        Icmp,
        Payload,
    }

    impl From<Protocol> for crate::Protocol {
        fn from(p: Protocol) -> Self {
            match p {
                Protocol::Tcp => Self::Tcp,
                Protocol::Icmp => Self::Icmp,
                Protocol::Payload => Self::Payload,
            }
        }
    }

    impl From<Window> for crate::Window {
        fn from(w: Window) -> Self {
            Self {
                version: w.version,
                metro: w.metro,
                start: w.start,
                pairs: w
                    .pairs
                    .into_iter()
                    .map(|p| crate::PairWindow {
                        dst: p.dst,
                        family: p.family,
                        protocol: p.protocol.into(),
                        sent: p.sent,
                        answered: p.answered,
                        histogram: p.histogram,
                        // Version 1 had no STAMP, so no reflected count.
                        reflected: None,
                        forward_histogram: Vec::new(),
                        reverse_histogram: Vec::new(),
                    })
                    .collect(),
                lost_pings: w
                    .lost_pings
                    .into_iter()
                    .map(|l| crate::LostPing {
                        at_ms: l.at_ms,
                        dst: l.dst,
                        family: l.family,
                        protocol: l.protocol.into(),
                        src_port: l.src_port,
                        cause: l.cause,
                        // Version 1 had no STAMP, so no direction to tell.
                        direction: None,
                    })
                    .collect(),
                health: w.health,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Family, LossDirection, Protocol};

    const V2_STAMP: &str = r#"{"type":"window","version":2,"metro":"ams","start":1766102400,"pairs":[{"dst":"fra","family":"ipv4","protocol":"stamp","sent":3,"answered":2,"histogram":[[268,2]]}],"lost_pings":[{"at_ms":1766102401234,"dst":"fra","family":"ipv4","protocol":"stamp","src_port":40001,"cause":"timeout"}]}"#;

    /// A Window as a version 1 Agent writes it: TCP and ICMP Pairs, a
    /// lost-Ping record and Probe health.
    const V1: &str = r#"{"type":"window","version":1,"metro":"fra","start":1766102400,"pairs":[{"dst":"ams","family":"ipv6","protocol":"icmp","sent":3,"answered":2,"histogram":[[268,2]]},{"dst":"ams","family":"ipv4","protocol":"tcp","sent":1,"answered":1,"histogram":[[270,1]]}],"lost_pings":[{"at_ms":1766102401234,"dst":"ams","family":"ipv6","protocol":"icmp","src_port":4242}],"health":{"steal_pct":1.5}}"#;

    fn window(line: &str) -> crate::Window {
        match decode_line(line) {
            Ok(ExportLine::Window(w)) => w,
            other => panic!("not a Window: {other:?}"),
        }
    }

    /// A Window as it sits in an Agent's buffer: the bare `Window` JSON
    /// (no `type` tag), as a previous release's Agent wrote it.
    const V1_BARE: &str = r#"{"version":1,"metro":"fra","start":1766102400,"pairs":[{"dst":"ams","family":"ipv6","protocol":"icmp","sent":3,"answered":2,"histogram":[[268,2]]},{"dst":"ams","family":"ipv4","protocol":"tcp","sent":1,"answered":1,"histogram":[[270,1]]}],"lost_pings":[{"at_ms":1766102401234,"dst":"ams","family":"ipv6","protocol":"icmp","src_port":4242}],"health":{"steal_pct":1.5}}"#;
    const V2_STAMP_BARE: &str = r#"{"version":2,"metro":"ams","start":1766102400,"pairs":[{"dst":"fra","family":"ipv4","protocol":"stamp","sent":3,"answered":2,"histogram":[[268,2]],"reflected":2,"forward_histogram":[[100,2]],"reverse_histogram":[[110,2]]}],"lost_pings":[{"at_ms":1766102401234,"dst":"fra","family":"ipv4","protocol":"stamp","src_port":40001,"cause":"timeout","direction":"forward"}],"health":{"clock_offset_ms":0.4}}"#;

    #[test]
    fn a_buffered_window_is_read_by_its_own_version_reader() {
        let v1 = decode_window(V1_BARE).unwrap();
        assert_eq!((v1.version, v1.metro.as_str()), (1, "fra"));
        assert_eq!(v1.pairs[0].protocol, Protocol::Icmp);
        assert_eq!(v1.pairs[0].reflected, None);
        assert!(v1.pairs[0].forward_histogram.is_empty());
        assert!(v1.pairs[0].reverse_histogram.is_empty());
        assert_eq!(v1.lost_pings[0].direction, None);
        assert_eq!(v1.health.and_then(|h| h.steal_pct), Some(1.5));

        let v2 = decode_window(V2_STAMP_BARE).unwrap();
        assert_eq!((v2.version, v2.metro.as_str()), (2, "ams"));
        assert_eq!(v2.pairs[0].protocol, Protocol::Stamp);
        assert_eq!(v2.pairs[0].reflected, Some(2));
        assert_eq!(v2.pairs[0].forward_histogram, [(100, 2)]);
        assert_eq!(v2.lost_pings[0].direction, Some(LossDirection::Forward));
    }

    #[test]
    fn a_buffered_window_from_a_version_this_build_does_not_read_is_refused() {
        let v3 = V1_BARE.replace(r#""version":1"#, r#""version":3"#);
        let err = decode_window(&v3).unwrap_err();
        assert_eq!(
            err,
            DecodeError::UnsupportedVersion {
                version: 3,
                readable: readable_versions().to_vec()
            }
        );
    }

    #[test]
    fn a_buffered_version_1_window_naming_stamp_is_malformed() {
        let line = V1_BARE.replace(r#""protocol":"icmp""#, r#""protocol":"stamp""#);
        assert!(matches!(
            decode_window(&line),
            Err(DecodeError::Malformed(_))
        ));
    }

    #[test]
    fn a_controller_reads_version_2_and_version_1() {
        assert_eq!(FORMAT_VERSION, 2);
        assert_eq!(readable_versions(), [1, 2]);
    }

    #[test]
    fn a_version_2_window_carries_stamp_pairs_and_lost_pings() {
        let w = window(V2_STAMP);
        assert_eq!(w.version, 2);
        assert_eq!(w.pairs[0].protocol, Protocol::Stamp);
        assert_eq!(w.pairs[0].histogram, [(268, 2)]);
        assert_eq!(w.lost_pings[0].protocol, Protocol::Stamp);
        // And it writes back as it came.
        let again = serde_json::to_string(&ExportLine::Window(w)).unwrap();
        assert_eq!(again, V2_STAMP);
    }

    #[test]
    fn a_version_1_window_is_read_by_its_own_reader_and_keeps_its_version() {
        let w = window(V1);
        assert_eq!(
            (w.version, w.metro.as_str(), w.start),
            (1, "fra", 1_766_102_400)
        );
        assert_eq!(w.pairs.len(), 2);
        assert_eq!(
            (
                w.pairs[0].family,
                w.pairs[0].protocol,
                w.pairs[0].sent,
                w.pairs[0].answered
            ),
            (Family::Ipv6, Protocol::Icmp, 3, 2)
        );
        assert_eq!(w.pairs[0].histogram, [(268, 2)]);
        assert_eq!(w.pairs[1].protocol, Protocol::Tcp);
        assert_eq!(w.lost_pings.len(), 1);
        assert_eq!(w.lost_pings[0].src_port, Some(4242));
        assert_eq!(w.lost_pings[0].cause, None);
        assert_eq!(w.health.and_then(|h| h.steal_pct), Some(1.5));
    }

    #[test]
    fn a_version_1_window_without_the_optional_fields_still_reads() {
        let line = r#"{"type":"window","version":1,"metro":"ams","start":1766102400,"pairs":[]}"#;
        let w = window(line);
        assert!(w.lost_pings.is_empty());
        assert_eq!(w.health, None);
    }

    #[test]
    fn version_1_never_named_stamp_so_a_version_1_window_that_does_is_malformed() {
        for protocol in ["stamp", "sctp"] {
            let line = V1.replace(
                r#""protocol":"icmp""#,
                &format!(r#""protocol":"{protocol}""#),
            );
            let err = decode_line(&line).unwrap_err();
            assert!(
                matches!(err, DecodeError::Malformed(_)),
                "{protocol}: {err:?}"
            );
        }
    }

    #[test]
    fn a_version_2_window_with_an_unknown_protocol_still_decodes() {
        let line = V2_STAMP.replace("stamp", "sctp");
        let w = window(&line);
        assert_eq!(w.pairs[0].protocol, Protocol::Unknown);
        assert_eq!(w.lost_pings[0].protocol, Protocol::Unknown);
    }

    #[test]
    fn a_window_in_any_other_version_is_refused_with_the_upgrade_message() {
        for v in [0, 3] {
            let line = V1.replace(r#""version":1"#, &format!(r#""version":{v}"#));
            let err = decode_line(&line).unwrap_err();
            assert_eq!(
                err,
                DecodeError::UnsupportedVersion {
                    version: v,
                    readable: vec![1, 2]
                }
            );
            assert_eq!(
                err.to_string(),
                format!(
                    "unsupported export format version {v}: this Controller reads versions 1 and 2; \
                     upgrade the Controllers before the Agents"
                )
            );
        }
    }

    #[test]
    fn a_controller_of_the_previous_version_refuses_version_2() {
        // The previous release read version 1 only.
        let readable = [1];
        let err = decode_line_among(V2_STAMP, &readable).unwrap_err();
        assert_eq!(
            err.to_string(),
            "unsupported export format version 2: this Controller reads version 1 only; \
             upgrade the Controllers before the Agents"
        );
        // What it read before, it still reads.
        assert!(matches!(
            decode_line_among(V1, &readable),
            Ok(ExportLine::Window(w)) if w.version == 1
        ));
        // The upgraded Controller reads that same line.
        assert!(matches!(decode_line(V2_STAMP), Ok(ExportLine::Window(_))));
    }

    #[test]
    fn a_line_that_is_not_a_window_is_read_whatever_the_versions() {
        let cursor = r#"{"type":"cursor","cursor":"1766102400"}"#;
        for readable in [&[1][..], &[1, 2][..]] {
            assert_eq!(
                decode_line_among(cursor, readable),
                Ok(ExportLine::Cursor {
                    cursor: "1766102400".into()
                })
            );
        }
        assert!(matches!(
            decode_line("not json"),
            Err(DecodeError::Malformed(_))
        ));
    }
}

//! Sparse histogram wire encoding/decoding (issue #69).
//!
//! The narrowed Triage read fetches hourly and minute histograms as sparse
//! packed non-zero buckets (`(bucket << 32) | count`) instead of dense
//! 468-element arrays. The rows are streamed from ClickHouse as `RowBinary`
//! so the decimal-text JSON encoding of those `UInt64`s is not paid on the
//! wire or in the Controller's parser. These incremental decoders tolerate
//! a network chunk ending anywhere, including inside a row, and validate
//! every length before allocating.

use anyhow::{anyhow, bail};

use pingmesh_export::BUCKETS;

/// The longest String field a RowBinary row may carry. Metro names are
/// tiny; this is only a guard against a corrupt length turning into an
/// enormous allocation.
const MAX_STRING_BYTES: u64 = 64 * 1024;

/// One `windows_hourly` row fetched by the narrowed day read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SparseHourRow {
    pub source: String,
    pub destination: String,
    pub start: i64,
    pub windows: u64,
    pub sent: u64,
    pub answered: u64,
    pub rolled_us: i64,
    pub hist_len: u64,
    pub nonzero: Vec<u64>,
}

/// One minute Window as the narrowed day read fetches it: counts plus its
/// non-zero histogram buckets packed into `u64`s.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SparseMinuteRow {
    pub source: String,
    pub destination: String,
    pub start: i64,
    pub sent: u32,
    pub answered: u32,
    pub hist_len: u32,
    pub nonzero: Vec<u64>,
}

/// An incremental `RowBinary` sparse-row decoder.
pub(crate) trait SparseDecoder: Default {
    type Row;
    fn push(&mut self, chunk: &[u8], out: &mut Vec<Self::Row>) -> anyhow::Result<()>;
    fn finish(&mut self) -> anyhow::Result<()>;
    /// The bytes of an incomplete row still buffered.
    fn pending(&self) -> &[u8];
}

/// Incremental decoder for the `RowBinary` rows of
/// [`crate::store::Store::select_sparse_hour_rows`].
#[derive(Default)]
pub(crate) struct SparseHourDecoder {
    buf: Vec<u8>,
}

impl SparseDecoder for SparseHourDecoder {
    type Row = SparseHourRow;

    fn push(&mut self, chunk: &[u8], out: &mut Vec<Self::Row>) -> anyhow::Result<()> {
        SparseHourDecoder::push(self, chunk, out)
    }

    fn finish(&mut self) -> anyhow::Result<()> {
        SparseHourDecoder::finish(self)
    }

    fn pending(&self) -> &[u8] {
        &self.buf
    }
}

impl SparseHourDecoder {
    pub(crate) fn push(
        &mut self,
        chunk: &[u8],
        out: &mut Vec<SparseHourRow>,
    ) -> anyhow::Result<()> {
        self.buf.extend_from_slice(chunk);
        let mut used = 0;
        while let Some((row, n)) = parse_hour_row(&self.buf[used..])? {
            out.push(row);
            used += n;
        }
        if used > 0 {
            self.buf.drain(..used);
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self) -> anyhow::Result<()> {
        if !self.buf.is_empty() {
            bail!(
                "truncated ClickHouse RowBinary row: {} byte(s) left over",
                self.buf.len()
            );
        }
        Ok(())
    }
}

/// Incremental decoder for the `RowBinary` rows of
/// [`crate::store::Store::select_sparse_minute_rows`].
#[derive(Default)]
pub(crate) struct SparseMinuteDecoder {
    buf: Vec<u8>,
}

impl SparseDecoder for SparseMinuteDecoder {
    type Row = SparseMinuteRow;

    fn push(&mut self, chunk: &[u8], out: &mut Vec<Self::Row>) -> anyhow::Result<()> {
        SparseMinuteDecoder::push(self, chunk, out)
    }

    fn finish(&mut self) -> anyhow::Result<()> {
        SparseMinuteDecoder::finish(self)
    }

    fn pending(&self) -> &[u8] {
        &self.buf
    }
}

impl SparseMinuteDecoder {
    pub(crate) fn push(
        &mut self,
        chunk: &[u8],
        out: &mut Vec<SparseMinuteRow>,
    ) -> anyhow::Result<()> {
        self.buf.extend_from_slice(chunk);
        let mut used = 0;
        while let Some((row, n)) = parse_minute_row(&self.buf[used..])? {
            out.push(row);
            used += n;
        }
        if used > 0 {
            self.buf.drain(..used);
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self) -> anyhow::Result<()> {
        if !self.buf.is_empty() {
            bail!(
                "truncated ClickHouse RowBinary row: {} byte(s) left over",
                self.buf.len()
            );
        }
        Ok(())
    }
}

fn parse_hour_row(buf: &[u8]) -> anyhow::Result<Option<(SparseHourRow, usize)>> {
    let mut r = Reader { buf, pos: 0 };
    let Some(source) = r.string()? else {
        return Ok(None);
    };
    let Some(destination) = r.string()? else {
        return Ok(None);
    };
    let Some(start) = r.i64() else {
        return Ok(None);
    };
    let Some(windows) = r.u64() else {
        return Ok(None);
    };
    let Some(sent) = r.u64() else {
        return Ok(None);
    };
    let Some(answered) = r.u64() else {
        return Ok(None);
    };
    let Some(rolled_us) = r.i64() else {
        return Ok(None);
    };
    let Some(hist_len) = r.u64() else {
        return Ok(None);
    };
    let Some(nonzero) = r.packed_array()? else {
        return Ok(None);
    };
    Ok(Some((
        SparseHourRow {
            source,
            destination,
            start,
            windows,
            sent,
            answered,
            rolled_us,
            hist_len,
            nonzero,
        },
        r.pos,
    )))
}

fn parse_minute_row(buf: &[u8]) -> anyhow::Result<Option<(SparseMinuteRow, usize)>> {
    let mut r = Reader { buf, pos: 0 };
    let Some(source) = r.string()? else {
        return Ok(None);
    };
    let Some(destination) = r.string()? else {
        return Ok(None);
    };
    let Some(start) = r.i64() else {
        return Ok(None);
    };
    let Some(sent) = r.u32() else {
        return Ok(None);
    };
    let Some(answered) = r.u32() else {
        return Ok(None);
    };
    let Some(hist_len) = r.u32() else {
        return Ok(None);
    };
    let Some(nonzero) = r.packed_array()? else {
        return Ok(None);
    };
    Ok(Some((
        SparseMinuteRow {
            source,
            destination,
            start,
            sent,
            answered,
            hist_len,
            nonzero,
        },
        r.pos,
    )))
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.remaining() < n {
            return None;
        }
        let bytes = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Some(bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Option<u64> {
        self.take(8)
            .map(|b| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    fn i64(&mut self) -> Option<i64> {
        self.take(8)
            .map(|b| i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    fn varint(&mut self) -> anyhow::Result<Option<u64>> {
        let mut value = 0u64;
        let mut shift = 0u32;
        loop {
            if self.pos >= self.buf.len() {
                return Ok(None);
            }
            let byte = self.buf[self.pos];
            self.pos += 1;
            if shift == 63 && byte > 1 {
                bail!("ClickHouse RowBinary varint overflows u64");
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(Some(value));
            }
            shift += 7;
            if shift >= 64 {
                bail!("ClickHouse RowBinary varint is too long");
            }
        }
    }

    fn string(&mut self) -> anyhow::Result<Option<String>> {
        let Some(len) = self.varint()? else {
            return Ok(None);
        };
        if len > MAX_STRING_BYTES {
            bail!(
                "ClickHouse RowBinary string length {len} is over the {MAX_STRING_BYTES} byte limit"
            );
        }
        let len = usize::try_from(len).map_err(|_| anyhow!("string length does not fit"))?;
        let Some(bytes) = self.take(len) else {
            return Ok(None);
        };
        let s = std::str::from_utf8(bytes)
            .map_err(|e| anyhow!("ClickHouse RowBinary row: invalid UTF-8 string: {e}"))?;
        Ok(Some(s.to_string()))
    }

    /// An `Array(UInt64)` of packed sparse histogram buckets. The length is
    /// checked against the histogram bucket count before any allocation.
    fn packed_array(&mut self) -> anyhow::Result<Option<Vec<u64>>> {
        let Some(count) = self.varint()? else {
            return Ok(None);
        };
        if count > BUCKETS as u64 {
            bail!(
                "ClickHouse RowBinary row: sparse histogram has {count} buckets, expected at most {BUCKETS}"
            );
        }
        let count = usize::try_from(count).map_err(|_| anyhow!("array length does not fit"))?;
        let Some(raw) = self.take(count.saturating_mul(8)) else {
            return Ok(None);
        };
        let values = raw
            .as_chunks::<8>()
            .0
            .iter()
            .map(|b| u64::from_le_bytes(*b))
            .collect();
        Ok(Some(values))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn varint(mut v: usize, out: &mut Vec<u8>) {
        loop {
            let mut byte = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if v == 0 {
                break;
            }
        }
    }

    fn hour_bytes(
        source: &str,
        destination: &str,
        start: i64,
        windows: u64,
        sent: u64,
        answered: u64,
        rolled_us: i64,
        hist_len: u64,
        nonzero: &[u64],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        varint(source.len(), &mut out);
        out.extend_from_slice(source.as_bytes());
        varint(destination.len(), &mut out);
        out.extend_from_slice(destination.as_bytes());
        out.extend_from_slice(&start.to_le_bytes());
        out.extend_from_slice(&windows.to_le_bytes());
        out.extend_from_slice(&sent.to_le_bytes());
        out.extend_from_slice(&answered.to_le_bytes());
        out.extend_from_slice(&rolled_us.to_le_bytes());
        out.extend_from_slice(&hist_len.to_le_bytes());
        varint(nonzero.len(), &mut out);
        for v in nonzero {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    fn minute_bytes(
        source: &str,
        destination: &str,
        start: i64,
        sent: u32,
        answered: u32,
        hist_len: u32,
        nonzero: &[u64],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        varint(source.len(), &mut out);
        out.extend_from_slice(source.as_bytes());
        varint(destination.len(), &mut out);
        out.extend_from_slice(destination.as_bytes());
        out.extend_from_slice(&start.to_le_bytes());
        out.extend_from_slice(&sent.to_le_bytes());
        out.extend_from_slice(&answered.to_le_bytes());
        out.extend_from_slice(&hist_len.to_le_bytes());
        varint(nonzero.len(), &mut out);
        for v in nonzero {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    #[test]
    fn hour_decoder_handles_split_chunks() {
        let long = "s".repeat(130);
        let first = hour_bytes(
            &long,
            "fra",
            1_700_000_000,
            60,
            600,
            599,
            1_700_000_100,
            468,
            &[1 << 32 | 3, 4 << 32 | 7],
        );
        let second = hour_bytes("ams", "sjc", 1_700_000_060, 5, 50, 0, 0, 468, &[]);
        let mut all = first.clone();
        all.extend_from_slice(&second);
        let mut decoder = SparseHourDecoder::default();
        let mut rows = Vec::new();
        for byte in &all {
            decoder.push(std::slice::from_ref(byte), &mut rows).unwrap();
        }
        decoder.finish().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].source, long);
        assert_eq!(rows[0].destination, "fra");
        assert_eq!(rows[0].start, 1_700_000_000);
        assert_eq!(rows[0].windows, 60);
        assert_eq!(rows[0].sent, 600);
        assert_eq!(rows[0].answered, 599);
        assert_eq!(rows[0].rolled_us, 1_700_000_100);
        assert_eq!(rows[0].hist_len, 468);
        assert_eq!(rows[0].nonzero, vec![1 << 32 | 3, 4 << 32 | 7]);
        assert!(rows[1].nonzero.is_empty());
    }

    #[test]
    fn minute_decoder_handles_split_chunks() {
        let first = minute_bytes("ams", "fra", 1_700_000_000, 10, 9, 468, &[42]);
        let second = minute_bytes("sjc", "lhr", 1_700_000_060, 0, 0, 468, &[]);
        let mut all = first.clone();
        all.extend_from_slice(&second);
        let mut decoder = SparseMinuteDecoder::default();
        let mut rows = Vec::new();
        for chunk in all.chunks(7) {
            decoder.push(chunk, &mut rows).unwrap();
        }
        decoder.finish().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].source, "ams");
        assert_eq!(rows[0].sent, 10);
        assert_eq!(rows[0].answered, 9);
        assert_eq!(rows[0].nonzero, vec![42]);
        assert_eq!(rows[1].destination, "lhr");
        assert_eq!(rows[1].sent, 0);
    }

    #[test]
    fn decoders_refuse_truncated_and_oversized_rows() {
        let row = hour_bytes("ams", "fra", 0, 1, 1, 1, 0, 468, &[1]);
        let mut decoder = SparseHourDecoder::default();
        let mut rows = Vec::new();
        decoder.push(&row[..row.len() - 3], &mut rows).unwrap();
        assert!(rows.is_empty());
        let err = decoder.finish().unwrap_err().to_string();
        assert!(err.contains("truncated"), "{err}");

        let mut too_many = Vec::new();
        varint(1, &mut too_many);
        too_many.extend_from_slice(b"a");
        varint(1, &mut too_many);
        too_many.extend_from_slice(b"b");
        too_many.extend_from_slice(&0i64.to_le_bytes());
        too_many.extend_from_slice(&1u32.to_le_bytes());
        too_many.extend_from_slice(&1u32.to_le_bytes());
        too_many.extend_from_slice(&468u32.to_le_bytes());
        varint(BUCKETS + 1, &mut too_many);
        let mut decoder = SparseMinuteDecoder::default();
        let err = decoder
            .push(&too_many, &mut Vec::new())
            .unwrap_err()
            .to_string();
        assert!(err.contains("sparse histogram"), "{err}");

        let mut bad_utf8 = Vec::new();
        varint(1, &mut bad_utf8);
        bad_utf8.push(0xff);
        let err = SparseMinuteDecoder::default()
            .push(&bad_utf8, &mut Vec::new())
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid UTF-8"), "{err}");
    }
}

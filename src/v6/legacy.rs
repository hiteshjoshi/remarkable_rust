//! Reader for the pre-v6 reMarkable "lines" format (v3 and v5).
//!
//! Notebooks written by older firmware — 2022 and earlier — use a flat
//! sequential format with none of v6's CRDT machinery: no tagged blocks,
//! no LWW values, no scene tree. Just counts and floats:
//!
//! ```text
//! header (43 bytes, version char at index 32)
//! i32 layer_count
//!   i32 line_count                       (per layer)
//!     i32 pen, i32 color, i32 unknown,
//!     f32 brush_size,
//!     f32 unknown2                       (v5 only)
//!     i32 point_count
//!       f32 x, y, speed, direction, width, pressure   (per point)
//! ```
//!
//! We decode into the same [`Block::SceneLineItem`] values the v6 parser
//! emits, so rendering, ink detection, cutout segmentation and OCR all work
//! unchanged downstream — the rest of the pipeline never learns which
//! firmware wrote the page.
//!
//! Why this exists: until now `read_header` accepted only v6 and errored on
//! everything else. That error surfaced as an EMPTY page, so a user
//! triaging ~300 notebooks before a delete pass was told his 2022 drawings
//! were blank and nearly deleted them (REM-126). Reading the format is the
//! real fix; reporting unreadable-as-empty was the dangerous one.
//!
//! Format reference: the v3/v5 layout is documented at
//! <https://gist.github.com/felixr/3b766811f5b4c6692aa15561bc25db1c> and
//! cross-checked against the Go ports in rorycl/rm2pdf and akeil/rmtool.

use super::blocks::{Block, Line, Point, SceneLineItemBlock};
use super::stream::{CrdtId, Stream};
use crate::error::{Error, Result};

/// Which lines-format version a page was written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinesVersion {
    V3,
    V5,
    V6,
}

const HEADER_LEN: usize = 43;
const HEADER_PREFIX: &[u8] = b"reMarkable .lines file, version=";

/// Identify the format from the file header without consuming a reader.
///
/// Returns `Err` for anything that is not a lines file at all, so a genuinely
/// corrupt blob is still distinguishable from an old but valid one.
pub fn detect_version(bytes: &[u8]) -> Result<LinesVersion> {
    if bytes.len() < HEADER_LEN {
        return Err(Error::V6Format(format!(
            "file too short for a lines header: {} bytes",
            bytes.len()
        )));
    }
    if &bytes[..HEADER_PREFIX.len()] != HEADER_PREFIX {
        return Err(Error::V6Format(
            "not a reMarkable lines file (bad magic)".into(),
        ));
    }
    match bytes[HEADER_PREFIX.len()] {
        b'3' => Ok(LinesVersion::V3),
        b'5' => Ok(LinesVersion::V5),
        b'6' => Ok(LinesVersion::V6),
        other => Err(Error::V6Format(format!(
            "unsupported lines version byte {:?}",
            other as char
        ))),
    }
}

/// Parse a v3 or v5 page into v6-shaped blocks.
pub fn parse_legacy(bytes: &[u8], version: LinesVersion) -> Result<Vec<Block>> {
    debug_assert!(version != LinesVersion::V6);
    let mut r = Stream::new(&bytes[HEADER_LEN..]);

    let layer_count = read_count(&mut r, "layer count")?;
    let mut blocks = Vec::new();
    // item_id must be unique per stroke: downstream dedup and cutout
    // hashing key off scene identity, and every stroke sharing CrdtId::ZERO
    // would collapse them into one.
    let mut next_item: u64 = 1;

    for _ in 0..layer_count {
        let line_count = read_count(&mut r, "line count")?;
        for _ in 0..line_count {
            let tool = r.read_u32()?;
            let color = r.read_u32()?;
            let _unknown = r.read_u32()?;
            let brush_size = r.read_f32()?;
            // v5 carries one extra f32 the format notes call unknown; it
            // lines up with v6's starting_length, so we keep it there
            // rather than discarding it.
            let starting_length = if version == LinesVersion::V5 {
                r.read_f32()?
            } else {
                0.0
            };
            let point_count = read_count(&mut r, "point count")?;

            let mut points = Vec::with_capacity(point_count.min(4096));
            for _ in 0..point_count {
                points.push(Point {
                    x: r.read_f32()?,
                    y: r.read_f32()?,
                    speed: r.read_f32()?,
                    direction: r.read_f32()?,
                    width: r.read_f32()?,
                    pressure: r.read_f32()?,
                });
            }

            let item_id = CrdtId {
                part1: 1,
                part2: next_item,
            };
            next_item += 1;

            blocks.push(Block::SceneLineItem(SceneLineItemBlock {
                min_version: 1,
                current_version: 1,
                parent_id: CrdtId::ZERO,
                item_id,
                left_id: CrdtId::ZERO,
                right_id: CrdtId::ZERO,
                deleted_length: 0,
                // Legacy pages are read-only for us: we never re-encode a
                // v3/v5 page back to the tablet, so there is no original
                // payload to preserve for byte-identical round-trip.
                raw_payload: Vec::new(),
                extra_data: Vec::new(),
                line: Some(Line {
                    tool,
                    color,
                    thickness_scale: brush_size as f64,
                    starting_length,
                    points,
                    timestamp: CrdtId::ZERO,
                    move_id: None,
                    color_rgba: None,
                    extra_value_data: Vec::new(),
                }),
            }));
        }
    }

    Ok(blocks)
}

/// Read a length prefix, rejecting negatives and absurd values before they
/// become a huge allocation. A corrupt count must fail loudly rather than
/// try to reserve gigabytes.
fn read_count(r: &mut Stream<'_>, what: &str) -> Result<usize> {
    const MAX: u32 = 1_000_000;
    let raw = r.read_u32()?;
    if raw > MAX {
        return Err(Error::V6Format(format!(
            "implausible {what}: {raw} (max {MAX})"
        )));
    }
    Ok(raw as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page_has_ink;

    /// Build a minimal v3/v5 page: one layer, one stroke, `n` points.
    fn fixture(version: u8, points: &[(f32, f32)]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(HEADER_PREFIX);
        b.push(version);
        b.extend_from_slice(&[b' '; HEADER_LEN - 33]);
        assert_eq!(b.len(), HEADER_LEN, "header must be 43 bytes");
        b.extend_from_slice(&1u32.to_le_bytes()); // layer_count
        b.extend_from_slice(&1u32.to_le_bytes()); // line_count
        b.extend_from_slice(&2u32.to_le_bytes()); // pen
        b.extend_from_slice(&0u32.to_le_bytes()); // color
        b.extend_from_slice(&0u32.to_le_bytes()); // unknown
        b.extend_from_slice(&2.5f32.to_le_bytes()); // brush_size
        if version == b'5' {
            b.extend_from_slice(&1.0f32.to_le_bytes()); // v5 extra
        }
        b.extend_from_slice(&(points.len() as u32).to_le_bytes());
        for (x, y) in points {
            for v in [*x, *y, 0.0, 0.0, 2.0, 1.0] {
                b.extend_from_slice(&v.to_le_bytes());
            }
        }
        b
    }

    #[test]
    fn detects_each_version_from_the_header() {
        assert_eq!(detect_version(&fixture(b'3', &[])).unwrap(), LinesVersion::V3);
        assert_eq!(detect_version(&fixture(b'5', &[])).unwrap(), LinesVersion::V5);
        assert!(detect_version(b"not a lines file at all, padding padding..").is_err());
    }

    #[test]
    fn a_v5_drawing_reads_as_ink_not_empty() {
        // The whole point of REM-126: a 2022 drawing must come back with
        // strokes, so it is never reported as an empty page.
        let bytes = fixture(b'5', &[(10.0, 20.0), (11.0, 21.0), (12.0, 22.0)]);
        let blocks = crate::v6::parse(&bytes).expect("v5 page must parse");
        assert!(page_has_ink(&blocks), "a drawing must register as ink");

        let strokes: Vec<_> = blocks
            .iter()
            .filter_map(|b| match b {
                Block::SceneLineItem(s) => s.line.as_ref(),
                _ => None,
            })
            .collect();
        assert_eq!(strokes.len(), 1);
        assert_eq!(strokes[0].points.len(), 3);
        assert_eq!(strokes[0].points[0].x, 10.0);
        assert_eq!(strokes[0].points[2].y, 22.0);
    }

    #[test]
    fn a_v3_drawing_reads_as_ink_too() {
        // v3 has no extra f32 after brush_size; getting that wrong would
        // shift every subsequent field and silently produce garbage.
        let bytes = fixture(b'3', &[(1.0, 2.0), (3.0, 4.0)]);
        let blocks = crate::v6::parse(&bytes).expect("v3 page must parse");
        assert!(page_has_ink(&blocks));
        let s = blocks
            .iter()
            .find_map(|b| match b {
                Block::SceneLineItem(s) => s.line.as_ref(),
                _ => None,
            })
            .unwrap();
        assert_eq!(s.points.len(), 2);
        assert_eq!(s.points[1].x, 3.0);
    }

    #[test]
    fn strokes_get_distinct_ids() {
        // Every stroke sharing CrdtId::ZERO would collapse them downstream.
        let mut bytes = fixture(b'5', &[(0.0, 0.0)]);
        // second stroke in the same layer
        bytes[HEADER_LEN + 4..HEADER_LEN + 8].copy_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&2.5f32.to_le_bytes());
        bytes.extend_from_slice(&1.0f32.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        for v in [5.0f32, 6.0, 0.0, 0.0, 2.0, 1.0] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let blocks = crate::v6::parse(&bytes).unwrap();
        let ids: Vec<_> = blocks
            .iter()
            .filter_map(|b| match b {
                Block::SceneLineItem(s) => Some(s.item_id),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1], "strokes must be distinguishable");
    }

    #[test]
    fn a_corrupt_count_fails_loudly_rather_than_allocating() {
        let mut bytes = fixture(b'5', &[(0.0, 0.0)]);
        bytes[HEADER_LEN..HEADER_LEN + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(crate::v6::parse(&bytes).is_err());
    }
}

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
use crate::render::svg::RM2_WIDTH;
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

/// v3/v5 pages are 1404 units wide (the rM1/rM2 panel these firmwares
/// shipped on); v6 centres x on the page. Half the width converts one
/// origin to the other.
const X_ORIGIN_SHIFT: f32 = RM2_WIDTH / 2.0;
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
    let payload = bytes.get(HEADER_LEN..).ok_or_else(|| {
        Error::V6Format(format!(
            "file too short for a lines header: {} bytes (requires {HEADER_LEN})",
            bytes.len()
        ))
    })?;
    let mut r = Stream::new(payload);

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
                // Coordinate origin differs between the formats. v6 is
                // x-CENTERED — x ∈ [-W/2, +W/2] with y from 0 downward
                // (see render::svg::compute_viewport). v3/v5 store
                // absolute top-left coords, x ∈ [0, W]. Passing them
                // through untranslated shifts every stroke half a page
                // right, and the viewport then expands to cover the empty
                // left half — a rendered page ~1.5x too wide with all the
                // ink crammed on the right. Shift x into centred space; y
                // already matches.
                points.push(Point {
                    x: r.read_f32()? - X_ORIGIN_SHIFT,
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
        // x is translated into v6 centred space (see X_ORIGIN_SHIFT); y is not.
        assert_eq!(strokes[0].points[0].x, 10.0 - X_ORIGIN_SHIFT);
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
        assert_eq!(s.points[1].x, 3.0 - X_ORIGIN_SHIFT);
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
    #[ignore = "writes a PNG for eyeballing; run with --ignored"]
    fn dump_legacy_render_png() {
        // Draw something recognisable through the v5 path: the word "OK"
        // plus an underline, so the rendered output is obviously ink and
        // not noise. Same pipeline fetch_document uses.
        let mut strokes: Vec<Vec<(f32, f32)>> = Vec::new();
        // O
        let mut o = Vec::new();
        for i in 0..60 {
            let t = i as f32 / 59.0 * std::f32::consts::TAU;
            o.push((300.0 + 90.0 * t.cos(), 400.0 + 130.0 * t.sin()));
        }
        strokes.push(o);
        // K stem
        strokes.push((0..40).map(|i| (520.0, 270.0 + i as f32 * 6.5)).collect());
        // K upper arm
        strokes.push((0..25).map(|i| (520.0 + i as f32 * 4.0, 400.0 - i as f32 * 5.2)).collect());
        // K lower arm
        strokes.push((0..25).map(|i| (520.0 + i as f32 * 4.0, 400.0 + i as f32 * 5.2)).collect());
        // underline
        strokes.push((0..90).map(|i| (200.0 + i as f32 * 5.0, 600.0)).collect());

        let mut b = Vec::new();
        b.extend_from_slice(HEADER_PREFIX);
        b.push(b'5');
        b.extend_from_slice(&[b' '; HEADER_LEN - 33]);
        b.extend_from_slice(&1u32.to_le_bytes()); // one layer
        b.extend_from_slice(&(strokes.len() as u32).to_le_bytes());
        for pts in &strokes {
            b.extend_from_slice(&2u32.to_le_bytes()); // pen
            b.extend_from_slice(&0u32.to_le_bytes()); // colour: black
            b.extend_from_slice(&0u32.to_le_bytes()); // unknown
            b.extend_from_slice(&3.0f32.to_le_bytes()); // brush size
            b.extend_from_slice(&1.0f32.to_le_bytes()); // v5 extra
            b.extend_from_slice(&(pts.len() as u32).to_le_bytes());
            for (x, y) in pts {
                for v in [*x, *y, 0.0, 0.0, 6.0, 1.0] {
                    b.extend_from_slice(&v.to_le_bytes());
                }
            }
        }

        let blocks = crate::v6::parse(&b).expect("v5 page must parse");
        assert!(page_has_ink(&blocks), "must be ink");
        let pixmap = crate::render_page_pixmap(&blocks).expect("must render");
        let png = pixmap.encode_png().expect("must encode");
        let out = std::env::var("RR_RENDER_OUT")
            .unwrap_or_else(|_| "/tmp/legacy_page.png".to_string());
        std::fs::write(&out, &png).expect("write png");
        eprintln!(
            "wrote {out} ({}x{}, {} bytes, {} strokes)",
            pixmap.width(),
            pixmap.height(),
            png.len(),
            strokes.len()
        );
    }

    #[test]
    fn coordinates_are_translated_into_v6_centred_space() {
        // v3/v5 store absolute top-left coords; v6 (and therefore our
        // renderer) centres x on the page. Without the shift, a stroke at
        // the left margin (x=0) lands at the page centre and the viewport
        // grows to swallow an empty left half — the page renders ~1.5x too
        // wide with all the ink on the right.
        let bytes = fixture(b'5', &[(0.0, 100.0), (1404.0, 200.0)]);
        let blocks = crate::v6::parse(&bytes).unwrap();
        let line = blocks
            .iter()
            .find_map(|b| match b {
                Block::SceneLineItem(s) => s.line.as_ref(),
                _ => None,
            })
            .unwrap();
        // x=0 (left edge) -> -702, x=1404 (right edge) -> +702
        assert_eq!(line.points[0].x, -702.0, "left edge must map to -W/2");
        assert_eq!(line.points[1].x, 702.0, "right edge must map to +W/2");
        // y is unchanged: both formats run downward from 0.
        assert_eq!(line.points[0].y, 100.0);
    }

    #[test]
    fn a_full_width_legacy_page_renders_at_page_width_not_wider() {
        // Regression for the "two pages side by side" render: ink spanning
        // the full width must produce a page-width raster, not one padded
        // out by half a page of blank space.
        let pts: Vec<(f32, f32)> = (0..50)
            .map(|i| (20.0 + i as f32 * 27.0, 400.0 + (i % 4) as f32 * 10.0))
            .collect();
        let blocks = crate::v6::parse(&fixture(b'5', &pts)).unwrap();
        let pixmap = crate::render_page_pixmap(&blocks).unwrap();
        assert!(
            pixmap.width() <= 1700,
            "page rendered {}px wide — coordinates are not centred",
            pixmap.width()
        );
    }

    #[test]
    fn a_corrupt_count_fails_loudly_rather_than_allocating() {
        let mut bytes = fixture(b'5', &[(0.0, 0.0)]);
        bytes[HEADER_LEN..HEADER_LEN + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(crate::v6::parse(&bytes).is_err());
    }
}

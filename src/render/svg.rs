//! SVG output for a parsed `.rm` v6 page.
//!
//! Emits a stand-alone `<svg>` document. Strokes become `<polyline>`
//! elements, one per live stroke. Tombstoned strokes are silently
//! skipped — they're CRDT bookkeeping, not user-visible content.
//!
//! The pen-color palette is ported from rmscene/rmc's `RM_PALETTE` so
//! visual output is recognizable next to the canonical reference. Pen
//! width follows a small per-pen base table (matching rmscene's tools
//! enum); pressure-modulated widths and per-pen stylistic quirks
//! (highlighter translucency, brush bristle texture, etc.) are deferred
//! — flat-ink rendering is what an OCR vision model needs anyway.

use std::fmt::Write;

use super::bbox::Bbox;
use crate::v6::blocks::{Block, Line};

/// Tweakable knobs for SVG emission. The defaults give output that's
/// roughly recognizable next to a screenshot of the tablet.
#[derive(Debug, Clone, Copy)]
pub struct SvgOptions {
    /// Scene-unit padding around the content bounding box. Default `40`.
    pub padding: f32,
    /// Default stroke width in scene-units when the pen lookup doesn't
    /// know any better. Default `2.0`.
    pub default_stroke_width: f32,
    /// Background fill (`"white"`, `"none"`, `"#fafafa"` etc.). Default
    /// `"white"` so OCR vision models see normal page contrast.
    pub background: &'static str,
    /// Minimum viewport size in scene-units along each axis. Pages with
    /// only a few strokes can otherwise produce a tiny viewport that's
    /// hard to read on a screen. Default `300.0`.
    pub min_viewport: f32,
}

impl Default for SvgOptions {
    fn default() -> Self {
        Self {
            padding: 40.0,
            default_stroke_width: 2.0,
            background: "white",
            min_viewport: 300.0,
        }
    }
}

/// Render every live stroke in `blocks` to a stand-alone SVG document.
///
/// The viewBox is set from the strokes' bounding box plus
/// [`SvgOptions::padding`], so the resulting SVG fits content
/// regardless of where on rM's infinite canvas the user drew.
pub fn to_svg(blocks: &[Block], opts: &SvgOptions) -> String {
    let lines = live_lines(blocks);
    let mut bb = Bbox::from_blocks(blocks);
    if bb.is_empty() {
        // Blank page — render a 1×1 placeholder so callers don't fault
        // on empty input. Rare in practice.
        bb.expand_with(0.0, 0.0);
        bb.expand_with(1.0, 1.0);
    }
    bb.pad(opts.padding);

    // Enforce minimum viewport so a sparsely-drawn page doesn't zoom to
    // tiny illegible content.
    let cx = (bb.x_min + bb.x_max) * 0.5;
    let cy = (bb.y_min + bb.y_max) * 0.5;
    if bb.width() < opts.min_viewport {
        bb.x_min = cx - opts.min_viewport * 0.5;
        bb.x_max = cx + opts.min_viewport * 0.5;
    }
    if bb.height() < opts.min_viewport {
        bb.y_min = cy - opts.min_viewport * 0.5;
        bb.y_max = cy + opts.min_viewport * 0.5;
    }

    let width = bb.width();
    let height = bb.height();

    let mut out = String::with_capacity(estimate_capacity(&lines));
    let _ = writeln!(
        out,
        r#"<?xml version="1.0" encoding="UTF-8"?>"#
    );
    let _ = writeln!(
        out,
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="{:.3} {:.3} {:.3} {:.3}" width="{:.0}" height="{:.0}">"#,
        bb.x_min, bb.y_min, width, height, width, height,
    );
    if opts.background != "none" {
        let _ = writeln!(
            out,
            r#"  <rect x="{:.3}" y="{:.3}" width="{:.3}" height="{:.3}" fill="{}"/>"#,
            bb.x_min, bb.y_min, width, height, opts.background,
        );
    }
    let _ = writeln!(
        out,
        r#"  <g fill="none" stroke-linecap="round" stroke-linejoin="round">"#
    );

    for line in &lines {
        write_stroke(&mut out, line, opts);
    }

    let _ = writeln!(out, "  </g>");
    let _ = writeln!(out, "</svg>");
    out
}

fn live_lines(blocks: &[Block]) -> Vec<&Line> {
    blocks
        .iter()
        .filter_map(|b| match b {
            Block::SceneLineItem(s) => s.line.as_ref(),
            _ => None,
        })
        .collect()
}

fn write_stroke(out: &mut String, line: &Line, opts: &SvgOptions) {
    if line.points.is_empty() {
        return;
    }
    let color = pen_color_css(line);
    let width = pen_width(line, opts);
    let _ = write!(
        out,
        r#"    <polyline stroke="{color}" stroke-width="{width:.3}" points=""#
    );
    for (i, p) in line.points.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let _ = write!(out, "{:.3},{:.3}", p.x, p.y);
    }
    out.push_str(r#""/>"#);
    out.push('\n');
}

/// Map an rM color enum value (rmscene `PenColor`) to a CSS color string.
/// Falls back to black for unknown values rather than panicking — a
/// stroke we mis-color is still informative for OCR.
fn pen_color_css(line: &Line) -> &'static str {
    // If newer firmware shipped an explicit RGBA, use that. We accept
    // some imprecision (we don't honor the alpha here) because the
    // round-tripped colors all come from the standard palette today.
    if line.color_rgba.is_some() {
        // Highlighters historically use color_rgba; show them as yellow
        // for visibility in OCR contexts. Fancy color modeling can come
        // when we have a real use case for it.
        return "#fbf719";
    }
    match line.color {
        0 => "#000000",                  // BLACK
        1 => "#909090",                  // GRAY
        2 => "#ffffff",                  // WHITE — invisible on white bg; expected
        3 => "#fbf719",                  // YELLOW
        4 => "#00ff00",                  // GREEN
        5 => "#ffc0cb",                  // PINK
        6 => "#4e69c9",                  // BLUE
        7 => "#b33e39",                  // RED
        8 => "#7d7d7d",                  // GRAY_OVERLAP
        9 => "#fff200",                  // HIGHLIGHT (used as a stroke color in some fixtures)
        10 => "#a1d87d",                 // GREEN_2
        11 => "#8bd0e5",                 // CYAN
        12 => "#b782cd",                 // MAGENTA
        13 => "#f7e851",                 // YELLOW_2
        _ => "#000000",
    }
}

/// Pen-id → base stroke width in scene-units. Values eyeballed to match
/// rmc's reference SVG output on the rmscene fixtures; precision here
/// is cosmetic, not functional.
fn pen_width(line: &Line, opts: &SvgOptions) -> f32 {
    // Tool IDs follow rmscene's `Pen` enum. Numbers below cover the
    // common modern values (`*_2` variants from firmware ≥3); legacy
    // numbers map sensibly to their newer twin.
    let base = match line.tool {
        // BALLPOINT / BALLPOINT_2
        2 | 15 => 1.6,
        // MARKER / MARKER_2
        3 | 16 => 4.0,
        // FINELINER / FINELINER_2
        4 | 17 => 2.0,
        // HIGHLIGHTER / HIGHLIGHTER_2
        5 | 18 => 12.0,
        // ERASER (rendered as wide white if drawn — usually filtered out)
        6 => 6.0,
        // PENCIL / MECHANICAL_PENCIL / MECHANICAL_PENCIL_2 / PENCIL_2
        7 | 13 | 14 | 19 => 1.8,
        // PAINTBRUSH / PAINTBRUSH_2
        12 | 20 => 5.0,
        // CALIGRAPHY (the brush-pen seen on Airwallex)
        21 => 3.2,
        // SHADER (broad translucent overlay)
        23 => 8.0,
        _ => opts.default_stroke_width,
    } as f32;
    // `thickness_scale` is a per-stroke modifier (1.0 = nominal).
    base * line.thickness_scale.max(0.1) as f32
}

fn estimate_capacity(lines: &[&Line]) -> usize {
    // Rough — every point becomes ~16 chars in the polyline "x.xxx,y.yyy "
    // form, plus per-stroke wrapper ~80 chars, plus svg header overhead.
    256 + lines
        .iter()
        .map(|l| 80 + l.points.len() * 16)
        .sum::<usize>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v6::blocks::{Line, Point};
    use crate::v6::stream::CrdtId;

    fn line_at(tool: u32, color: u32, points: Vec<(f32, f32)>) -> Line {
        Line {
            tool,
            color,
            thickness_scale: 1.0,
            starting_length: 0.0,
            points: points
                .into_iter()
                .map(|(x, y)| Point {
                    x,
                    y,
                    speed: 0.0,
                    direction: 0.0,
                    width: 0.0,
                    pressure: 0.0,
                })
                .collect(),
            timestamp: CrdtId::ZERO,
            move_id: None,
            color_rgba: None,
            extra_value_data: Vec::new(),
        }
    }

    #[test]
    fn empty_blocks_yields_minimum_viewport_svg() {
        let svg = to_svg(&[], &SvgOptions::default());
        assert!(svg.starts_with("<?xml"));
        assert!(svg.contains("<svg"));
        assert!(svg.contains("viewBox"));
        // No <polyline> when there's nothing to draw.
        assert!(!svg.contains("<polyline"));
    }

    #[test]
    fn single_stroke_emits_one_polyline_with_all_points() {
        // Synthetic SceneLineItem block for testing.
        let block = Block::SceneLineItem(crate::v6::blocks::SceneLineItemBlock {
            min_version: 2,
            current_version: 2,
            parent_id: CrdtId::ZERO,
            item_id: CrdtId::ZERO,
            left_id: CrdtId::ZERO,
            right_id: CrdtId::ZERO,
            deleted_length: 0,
            line: Some(line_at(17, 0, vec![(0.0, 0.0), (10.0, 5.0), (20.0, 3.0)])),
            raw_payload: vec![],
            extra_data: vec![],
        });
        let svg = to_svg(std::slice::from_ref(&block), &SvgOptions::default());
        let polylines: Vec<_> = svg.matches("<polyline").collect();
        assert_eq!(polylines.len(), 1, "expected exactly one polyline");
        // Every point appears (truncated to 3 decimals).
        assert!(svg.contains("0.000,0.000"));
        assert!(svg.contains("10.000,5.000"));
        assert!(svg.contains("20.000,3.000"));
        // Black fineliner.
        assert!(svg.contains(r##"stroke="#000000""##));
    }

    #[test]
    fn tombstoned_strokes_are_skipped() {
        let alive = Block::SceneLineItem(crate::v6::blocks::SceneLineItemBlock {
            min_version: 2,
            current_version: 2,
            parent_id: CrdtId::ZERO,
            item_id: CrdtId::ZERO,
            left_id: CrdtId::ZERO,
            right_id: CrdtId::ZERO,
            deleted_length: 0,
            line: Some(line_at(17, 0, vec![(0.0, 0.0), (1.0, 1.0)])),
            raw_payload: vec![],
            extra_data: vec![],
        });
        let dead = Block::SceneLineItem(crate::v6::blocks::SceneLineItemBlock {
            min_version: 2,
            current_version: 2,
            parent_id: CrdtId::ZERO,
            item_id: CrdtId::ZERO,
            left_id: CrdtId::ZERO,
            right_id: CrdtId::ZERO,
            deleted_length: 1,
            line: None,
            raw_payload: vec![],
            extra_data: vec![],
        });
        let svg = to_svg(&[alive, dead], &SvgOptions::default());
        assert_eq!(svg.matches("<polyline").count(), 1, "tombstone should not render");
    }
}

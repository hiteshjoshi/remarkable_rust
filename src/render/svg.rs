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
use super::scene::SceneGraph;
use crate::v6::blocks::{latest_root_text, Block, Line, SceneLineItemBlock};

/// Tweakable knobs for SVG emission. The defaults give output that's
/// roughly recognizable next to a screenshot of the tablet.
/// rM2 native scene-unit dimensions. Coordinate origin in the file is
/// centered horizontally on x=0 (so `x` ranges `[-WIDTH/2, +WIDTH/2]`)
/// and vertical 0 at the top. These are the canonical numbers rmscene
/// and rmc use as their reference page.
pub const RM2_WIDTH: f32 = 1404.0;
pub const RM2_HEIGHT: f32 = 1872.0;

/// rM Paper Pro native dimensions (larger drawable area than rM2).
/// Strokes from a Paper Pro device still use centered-X coords, so the
/// only thing that changes vs rM2 is the page rectangle.
pub const PAPER_PRO_WIDTH: f32 = 1620.0;
pub const PAPER_PRO_HEIGHT: f32 = 2160.0;

/// How to size the SVG viewport relative to the page.
#[derive(Debug, Clone, Copy)]
pub enum Viewport {
    /// Render onto a full page rectangle at native rM scene-units.
    /// Stroke positions land at their true page coordinates — this is
    /// what makes a sparse annotation actually look sparse on the page,
    /// instead of being zoomed to fill the whole viewport. The (width,
    /// height) are the page dims in scene-units. Defaults to rM2.
    Page { width: f32, height: f32 },
    /// Crop the viewport tightly around the strokes' bounding box,
    /// plus `padding` scene-units of margin. Useful when feeding the
    /// SVG to OCR (no point shipping mostly-empty pixels) or when a
    /// single small annotation is all the user cares about.
    Tight { padding: f32 },
}

#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct SvgOptions {
    /// How big to make the viewport — full-page (default) or crop.
    pub viewport: Viewport,
    /// Default stroke width in scene-units when the pen lookup doesn't
    /// know any better. Default `2.0`.
    pub default_stroke_width: f32,
    /// Background fill (`"white"`, `"none"`, `"#fafafa"` etc.). Default
    /// `"white"` so OCR vision models see normal page contrast.
    pub background: &'static str,
}

impl Default for SvgOptions {
    fn default() -> Self {
        // Paper Pro is the current shipping default device — and its
        // 1620×2160 drawable area is a strict superset of rM2, so this
        // default is "render everything, clip nothing." Callers
        // explicitly targeting older rM2 docs should use
        // `SvgOptions::rm2()` instead.
        Self {
            viewport: Viewport::Page {
                width: PAPER_PRO_WIDTH,
                height: PAPER_PRO_HEIGHT,
            },
            default_stroke_width: 2.0,
            background: "white",
        }
    }
}

impl SvgOptions {
    /// Convenience: full rM2 page viewport (1404 × 1872).
    pub fn rm2() -> Self {
        Self {
            viewport: Viewport::Page {
                width: RM2_WIDTH,
                height: RM2_HEIGHT,
            },
            ..Self::default()
        }
    }

    /// Convenience: crop tightly around strokes.
    pub fn tight() -> Self {
        Self {
            viewport: Viewport::Tight { padding: 40.0 },
            ..Self::default()
        }
    }
}

/// Render every live stroke in `blocks` to a stand-alone SVG document.
///
/// The viewBox is set from the strokes' bounding box plus
/// [`SvgOptions::padding`], so the resulting SVG fits content
/// regardless of where on rM's infinite canvas the user drew.
/// Precomputed layout for a v6 page, ready to be encoded.
///
/// Sits between [`v6::parse`](crate::v6::parse) and the final SVG/PNG
/// emission. Holds the resolved [`SceneGraph`], the viewport rectangle
/// in scene-units, and references to the live stroke items.
///
/// Most callers want [`to_svg`] which builds and emits in one step.
/// Use `LayoutPlan` directly when you want to:
///   - Inspect the computed viewport before emission
///   - Reuse the layout across multiple output formats (SVG + PNG +
///     stats) without re-walking the scene graph
///   - Plug in a custom emitter
pub struct LayoutPlan<'a> {
    pub blocks: &'a [Block],
    pub scene: SceneGraph<'a>,
    /// Strokes that actually have geometry (line.is_some()), in file order.
    pub live: Vec<&'a SceneLineItemBlock>,
    /// Final viewBox in scene-unit coords: (x, y, width, height).
    pub viewport: (f32, f32, f32, f32),
    pub opts: SvgOptions,
}

impl<'a> LayoutPlan<'a> {
    /// Build the layout plan without emitting anything. Pure
    /// computation — no string formatting, no allocation beyond what's
    /// needed to walk the scene graph.
    pub fn new(blocks: &'a [Block], opts: SvgOptions) -> Self {
        let scene = SceneGraph::from_blocks(blocks);
        let live = live_line_items(blocks);
        let viewport = compute_viewport(blocks, &opts, scene.text_bottom());
        Self {
            blocks,
            scene,
            live,
            viewport,
            opts,
        }
    }

    /// Emit the layout as a stand-alone SVG document.
    pub fn to_svg(&self) -> String {
        emit_svg(self, None)
    }

    /// Emit the layout while including only strokes whose vertical extent
    /// intersects the requested pixel band.
    pub fn to_svg_band(&self, y0_px: u32, y1_px: u32) -> String {
        let vb_y = self.viewport.1;
        emit_svg(self, Some((vb_y + y0_px as f32, vb_y + y1_px as f32)))
    }
}

/// Compute the viewBox in scene-unit coords given the chosen viewport
/// mode. Split out so [`LayoutPlan`] can call it without emission.
fn compute_viewport(
    blocks: &[Block],
    opts: &SvgOptions,
    text_bottom: Option<f32>,
) -> (f32, f32, f32, f32) {
    match opts.viewport {
        Viewport::Page { width, height } => {
            // The .rm format uses x-centered coords (x ∈ [-W/2, +W/2])
            // with y starting at 0 going downward. Start from the page
            // rectangle, then expand if any stroke sits outside it —
            // rM lets you write right up to the edge and slightly past
            // (the anchor-based position model can land strokes just
            // outside the page boundary). Clipping those off looks like
            // the renderer "lost" the user's content.
            let mut x_min = -width * 0.5;
            let mut y_min = 0.0_f32;
            let mut x_max = width * 0.5;
            let mut y_max = height;
            let bb = Bbox::from_blocks(blocks);
            if !bb.is_empty() {
                x_min = x_min.min(bb.x_min - 8.0);
                y_min = y_min.min(bb.y_min - 8.0);
                x_max = x_max.max(bb.x_max + 8.0);
                y_max = y_max.max(bb.y_max + 8.0);
            }
            // Typed text can run past the nominal page height (a long
            // unpaginated push). Grow the page to the end of the text
            // layout so the bottom lines aren't clipped off the render.
            if let Some(bottom) = text_bottom {
                y_max = y_max.max(bottom + 24.0);
            }
            (x_min, y_min, x_max - x_min, y_max - y_min)
        }
        Viewport::Tight { padding } => {
            let mut bb = Bbox::from_blocks(blocks);
            if bb.is_empty() {
                bb.expand_with(0.0, 0.0);
                bb.expand_with(1.0, 1.0);
            }
            bb.pad(padding);
            (bb.x_min, bb.y_min, bb.width(), bb.height())
        }
    }
}

/// Render every live stroke in `blocks` to a stand-alone SVG document.
///
/// Thin wrapper over [`LayoutPlan::new`] + [`LayoutPlan::to_svg`].
/// Use [`LayoutPlan`] directly if you want to inspect the layout
/// before emission or share it across encodings.
pub fn to_svg(blocks: &[Block], opts: &SvgOptions) -> String {
    LayoutPlan::new(blocks, *opts).to_svg()
}

/// Emit a precomputed [`LayoutPlan`] as SVG. Pure string formatting —
/// no scene-graph computation happens here.
fn emit_svg(plan: &LayoutPlan<'_>, y_filter: Option<(f32, f32)>) -> String {
    let (vb_x, vb_y, vb_w, vb_h) = plan.viewport;
    let capacity = y_filter.map_or_else(|| estimate_capacity(&plan.live), |_| 256);
    let mut out = String::with_capacity(capacity);
    let _ = writeln!(out, r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    let _ = writeln!(
        out,
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="{:.3} {:.3} {:.3} {:.3}" width="{:.0}" height="{:.0}">"#,
        vb_x, vb_y, vb_w, vb_h, vb_w, vb_h,
    );
    if plan.opts.background != "none" {
        let _ = writeln!(
            out,
            r#"  <rect x="{:.3}" y="{:.3}" width="{:.3}" height="{:.3}" fill="{}"/>"#,
            vb_x, vb_y, vb_w, vb_h, plan.opts.background,
        );
    }
    // Typed-text layer comes first so strokes overpaint it (matches
    // how the device renders: ink sits on top of typed content).
    if let Some(root_text) = latest_root_text(plan.blocks) {
        out.push_str(&super::text::render_typed_text(root_text));
    }

    let _ = writeln!(
        out,
        r#"  <g fill="none" stroke-linecap="round" stroke-linejoin="round">"#
    );
    // Two passes so highlighter ink reads as a background wash instead of
    // a solid bar blanking out the writing: pass 1 lays down the
    // highlighter/shader strokes, pass 2 draws pen ink on top. Rendered in
    // plain document order a highlight drawn *after* a header lands over
    // the words and hides exactly the text an OCR/vision model needs. File
    // order is preserved within each pass.
    for highlighter_pass in [true, false] {
        for s in &plan.live {
            // `live_line_items` filters to `s.line.is_some()`, but rely on
            // an `if let` here rather than `.expect()` so any future
            // refactor that loosens that filter degrades to "skip stroke"
            // instead of panicking on real user data.
            let Some(line) = s.line.as_ref() else { continue };
            if is_highlighter(line) != highlighter_pass {
                continue;
            }
            let (dx, dy) = plan.scene.stroke_offset(s.parent_id);
            if let Some((band_y0, band_y1)) = y_filter {
                const PAD: f32 = 64.0;
                let bbox = Bbox::from_line(line);
                let stroke_y0 = bbox.y_min + dy - PAD;
                let stroke_y1 = bbox.y_max + dy + PAD;
                if stroke_y1 < band_y0 || stroke_y0 > band_y1 {
                    continue;
                }
            }
            write_stroke(&mut out, line, dx, dy, &plan.opts);
        }
    }
    let _ = writeln!(out, "  </g>");
    let _ = writeln!(out, "</svg>");
    out
}

fn live_line_items(blocks: &[Block]) -> Vec<&SceneLineItemBlock> {
    blocks
        .iter()
        .filter_map(|b| match b {
            Block::SceneLineItem(s) if s.line.is_some() => Some(s),
            _ => None,
        })
        .collect()
}

fn write_stroke(out: &mut String, line: &Line, dx: f32, dy: f32, opts: &SvgOptions) {
    if line.points.is_empty() {
        return;
    }
    let color = pen_color_css(line);
    let width = pen_width(line, opts);
    let _ = write!(
        out,
        r#"    <polyline stroke="{color}" stroke-width="{width:.3}""#
    );
    // Highlighter ink is drawn first (see `emit_svg`) and kept translucent
    // so the pen strokes painted over it in the second pass stay legible
    // even where the highlight overlaps them.
    if is_highlighter(line) {
        out.push_str(r#" stroke-opacity="0.4""#);
    }
    out.push_str(r#" points=""#);
    for (i, p) in line.points.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let _ = write!(out, "{:.3},{:.3}", p.x + dx, p.y + dy);
    }
    out.push_str(r#""/>"#);
    out.push('\n');
}

/// True for highlighter-class tools whose ink must be laid down *behind*
/// the pen strokes (as a translucent background wash) rather than on top.
///
/// Tool ids follow rmscene's `Pen` enum: `HIGHLIGHTER_1` = 5,
/// `HIGHLIGHTER_2` = 18 (the two highlighter variants), plus the broad
/// translucent `SHADER` = 23. Drawn opaque and in document order these
/// blot out any writing underneath — the exact text an OCR/vision model
/// is trying to read.
fn is_highlighter(line: &Line) -> bool {
    matches!(line.tool, 5 | 18 | 23)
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
    };
    // `thickness_scale` is a per-stroke modifier (1.0 = nominal).
    base * line.thickness_scale.max(0.1) as f32
}

fn estimate_capacity(items: &[&SceneLineItemBlock]) -> usize {
    // Rough — every point becomes ~16 chars in the polyline "x.xxx,y.yyy "
    // form, plus per-stroke wrapper ~80 chars, plus svg header overhead.
    256 + items
        .iter()
        .map(|s| 80 + s.line.as_ref().map_or(0, |l| l.points.len() * 16))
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
    fn to_svg_band_full_range_equals_to_svg() {
        let blocks = vec![
            line_item(17, 0, vec![(0.0, 100.0), (20.0, 120.0)]),
            line_item(18, 3, vec![(0.0, 900.0), (20.0, 920.0)]),
            line_item(17, 0, vec![(0.0, 1_800.0), (20.0, 1_820.0)]),
        ];
        let plan = LayoutPlan::new(&blocks, SvgOptions::default());
        let height = plan.viewport.3.round() as u32;

        assert_eq!(plan.to_svg_band(0, height), plan.to_svg());
    }

    #[test]
    fn to_svg_band_excludes_strokes_outside_range() {
        let blocks = vec![
            line_item(17, 0, vec![(0.0, 100.0), (20.0, 120.0)]),
            line_item(17, 0, vec![(0.0, 5_000.0), (20.0, 5_020.0)]),
        ];
        let plan = LayoutPlan::new(&blocks, SvgOptions::default());

        assert_eq!(plan.to_svg_band(0, 1_000).matches("<polyline").count(), 1);
        let lower = plan.to_svg_band(4_000, 6_000);
        assert_eq!(lower.matches("<polyline").count(), 1);
        assert!(lower.contains("5000.000"));
    }

    fn line_item(tool: u32, color: u32, pts: Vec<(f32, f32)>) -> Block {
        Block::SceneLineItem(crate::v6::blocks::SceneLineItemBlock {
            min_version: 2,
            current_version: 2,
            parent_id: CrdtId::ZERO,
            item_id: CrdtId::ZERO,
            left_id: CrdtId::ZERO,
            right_id: CrdtId::ZERO,
            deleted_length: 0,
            line: Some(line_at(tool, color, pts)),
            raw_payload: vec![],
            extra_data: vec![],
        })
    }

    #[test]
    fn highlighter_is_drawn_before_pen_regardless_of_doc_order() {
        // Bug repro: a black fineliner (tool 17) written FIRST, then a
        // yellow highlighter (tool 18) swiped over it. In document order
        // the highlighter comes last and — rendered naively — lands on top,
        // blanking out the writing. The two-pass emitter must flip that:
        // the highlighter polyline has to appear *before* the pen polyline
        // in the SVG so it composites behind the ink.
        let pen = line_item(17, 0, vec![(0.0, 0.0), (10.0, 0.0)]);
        let highlighter = line_item(18, 3, vec![(0.0, 0.0), (10.0, 0.0)]);
        let svg = to_svg(&[pen, highlighter], &SvgOptions::default());

        let hl_at = svg.find("stroke-opacity").expect("highlighter polyline present");
        let pen_at = svg
            .find(r##"stroke="#000000""##)
            .expect("pen polyline present");
        assert!(
            hl_at < pen_at,
            "highlighter must be emitted before pen so it renders behind the text"
        );
        // And the highlighter is translucent so overlapping ink stays legible.
        assert!(svg.contains(r#"stroke-opacity="0.4""#));
    }

    #[test]
    fn shader_and_both_highlighter_variants_count_as_background() {
        for tool in [5u32, 18, 23] {
            let hl = line_item(tool, 3, vec![(0.0, 0.0), (5.0, 0.0)]);
            let svg = to_svg(std::slice::from_ref(&hl), &SvgOptions::default());
            assert!(
                svg.contains("stroke-opacity"),
                "tool {tool} should render as translucent highlighter"
            );
        }
        // A normal fineliner must NOT be treated as a highlighter.
        let pen = line_item(17, 0, vec![(0.0, 0.0), (5.0, 0.0)]);
        let svg = to_svg(std::slice::from_ref(&pen), &SvgOptions::default());
        assert!(!svg.contains("stroke-opacity"), "pen must stay opaque");
    }

    #[test]
    fn tombstoned_typed_text_is_skipped() {
        // Newer firmware keeps the deleted string inside the tombstoned
        // TextItem (deleted_length > 0) — the renderer must drop the item,
        // not trust its value to be empty.
        use crate::v6::blocks::{TextItem, TextItemValue};
        use crate::v6::markdown::markdown_to_root_text;
        let mut rt = markdown_to_root_text("alive line");
        let base = rt.items.last().expect("run item").item_id;
        rt.items.push(TextItem {
            item_id: CrdtId { part1: base.part1, part2: base.part2 + 1000 },
            left_id: base,
            right_id: CrdtId::ZERO,
            deleted_length: 10,
            value: TextItemValue::Run("ghost text".to_string()),
        });
        let svg = to_svg(&[Block::RootText(rt)], &SvgOptions::default());
        assert!(svg.contains("alive line"));
        assert!(!svg.contains("ghost"), "deleted typed text must not render");
    }

    #[test]
    fn last_root_text_block_wins() {
        use crate::v6::markdown::markdown_to_root_text;
        let blocks = vec![
            Block::RootText(markdown_to_root_text("stale text")),
            Block::RootText(markdown_to_root_text("current text")),
        ];
        let svg = to_svg(&blocks, &SvgOptions::default());
        assert!(svg.contains("current text"));
        assert!(!svg.contains("stale text"));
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

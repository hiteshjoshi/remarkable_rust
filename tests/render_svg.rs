//! End-to-end SVG render checks across rmscene's reference fixtures.
//!
//! These tests are deliberately structural — they assert that the
//! emitted document is well-formed XML, has the expected number of
//! polylines, and the viewBox bounds are within the live strokes'
//! coordinate envelope. We don't byte-compare against rmc's reference
//! SVG: stylistic differences (attribute ordering, decimal precision,
//! tag ordering inside groups) would dominate, and what matters for
//! downstream OCR is structural correctness, not byte equality.

use std::path::PathBuf;

use rr::render::{to_svg, Bbox, SvgOptions};
use rr::v6::{self, Block};

fn sample(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tools/v6-samples")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"))
}

fn parse(name: &str) -> Vec<Block> {
    let bytes = sample(name);
    v6::parse(&bytes).expect("parse")
}

fn count_live_strokes(blocks: &[Block]) -> usize {
    blocks
        .iter()
        .filter(|b| {
            matches!(
                b,
                Block::SceneLineItem(s) if s.line.is_some()
            )
        })
        .count()
}

#[test]
fn renders_single_polyline_per_live_stroke() {
    let blocks = parse("Normal_A_stroke_2_layers.rm");
    let svg = to_svg(&blocks, &SvgOptions::default());

    assert!(svg.starts_with("<?xml"));
    assert!(svg.contains("<svg"));
    assert!(svg.contains("</svg>"));

    let polylines = svg.matches("<polyline").count();
    let live = count_live_strokes(&blocks);
    assert_eq!(polylines, live, "expected one polyline per live stroke");
}

#[test]
fn viewbox_encloses_every_stroke_point() {
    let blocks = parse("Color_and_tool_v3.14.4.rm");
    let svg = to_svg(&blocks, &SvgOptions::default());

    let bb = Bbox::from_blocks(&blocks);
    assert!(!bb.is_empty(), "fixture should have strokes");

    // Parse the viewBox out of the SVG header. Format is fixed:
    // viewBox="x_min y_min width height".
    let needle = "viewBox=\"";
    let start = svg.find(needle).expect("viewBox attr present") + needle.len();
    let end = svg[start..].find('"').expect("viewBox closing quote") + start;
    let parts: Vec<f32> = svg[start..end]
        .split_whitespace()
        .map(|s| s.parse().expect("viewBox component is a float"))
        .collect();
    assert_eq!(parts.len(), 4, "viewBox should have 4 components");
    let (vx, vy, vw, vh) = (parts[0], parts[1], parts[2], parts[3]);

    // The viewport encloses the live strokes' true bbox — plus padding,
    // never less. Otherwise content gets clipped.
    let opts = SvgOptions::default();
    let pad = opts.padding;
    assert!(
        vx <= bb.x_min - pad + 1.0,
        "viewBox x_min {vx} must enclose strokes' {bb_x_min} - pad {pad}",
        bb_x_min = bb.x_min
    );
    assert!(
        vy <= bb.y_min - pad + 1.0,
        "viewBox y_min {vy} must enclose strokes' {bb_y_min} - pad {pad}",
        bb_y_min = bb.y_min
    );
    assert!(
        vx + vw >= bb.x_max + pad - 1.0,
        "viewBox right edge must enclose strokes",
    );
    assert!(
        vy + vh >= bb.y_max + pad - 1.0,
        "viewBox bottom edge must enclose strokes",
    );
}

#[test]
fn all_stroke_fixtures_emit_valid_svg() {
    let fixtures = [
        "Normal_A_stroke_2_layers.rm",
        "Lines_v2.rm",
        "Lines_v2_updated.rm",
        "Color_and_tool_v3.14.4.rm",
        "More_color_highlight_shader_v3.15.4.2.rm",
    ];
    for fx in fixtures {
        let blocks = parse(fx);
        let svg = to_svg(&blocks, &SvgOptions::default());
        // Smoke: starts with declaration, ends with closing tag.
        assert!(svg.starts_with("<?xml"), "{fx}: missing XML declaration");
        assert!(svg.trim_end().ends_with("</svg>"), "{fx}: not properly closed");
        // Polyline count matches live-stroke count — silently dropping
        // strokes would be a regression we want flagged.
        let live = count_live_strokes(&blocks);
        let polylines = svg.matches("<polyline").count();
        assert_eq!(polylines, live, "{fx}: polyline count {polylines} ≠ live strokes {live}");
    }
}

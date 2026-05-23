//! Regression suite for decoding `SceneLineItemBlock` (0x05) — handwritten
//! strokes inside the scene CRDT.
//!
//! Each fixture's "golden" counts come from rmscene (Python, canonical
//! reference implementation). The numbers below are the SceneLineItemBlock
//! count at the *block* level — i.e., total line items including tombstoned
//! ones. Live-line count (after CRDT resolution) lands in a later test once
//! we expose tombstone semantics.
//!
//! Generated with:
//!   ```python
//!   from rmscene import read_blocks
//!   from collections import Counter
//!   with open(path, 'rb') as f:
//!       blocks = list(read_blocks(f))
//!   Counter(type(b).__name__ for b in blocks)
//!   ```

use std::path::PathBuf;

use rr::v6::{self, Block};

fn sample(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tools/v6-samples")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"))
}

fn count_scene_line_items(blocks: &[Block]) -> usize {
    blocks
        .iter()
        .filter(|b| matches!(b, Block::SceneLineItem(_)))
        .count()
}

#[test]
fn normal_a_stroke_2_layers_has_2_line_items() {
    // Smallest stroke-bearing fixture (2 SceneLineItemBlocks).
    let bytes = sample("Normal_A_stroke_2_layers.rm");
    let blocks = v6::parse(&bytes).expect("parse fixture");
    assert_eq!(
        count_scene_line_items(&blocks),
        2,
        "expected 2 SceneLineItemBlock; got {}",
        count_scene_line_items(&blocks),
    );
}

#[test]
fn lines_v2_has_11_line_items() {
    let bytes = sample("Lines_v2.rm");
    let blocks = v6::parse(&bytes).expect("parse fixture");
    assert_eq!(count_scene_line_items(&blocks), 11);
}

#[test]
fn color_and_tool_has_26_line_items() {
    let bytes = sample("Color_and_tool_v3.14.4.rm");
    let blocks = v6::parse(&bytes).expect("parse fixture");
    assert_eq!(count_scene_line_items(&blocks), 26);
}

#[test]
fn more_color_highlight_shader_has_30_line_items() {
    let bytes = sample("More_color_highlight_shader_v3.15.4.2.rm");
    let blocks = v6::parse(&bytes).expect("parse fixture");
    assert_eq!(count_scene_line_items(&blocks), 30);
}

/// Content assertion (not just block counting): for the smallest stroke
/// fixture, verify the decoded Line geometry against rmscene's golden
/// numbers. If this passes but a future change breaks point decoding,
/// `roundtrip_all_fixtures` would also catch it — but this gives a faster
/// signal about *which* field is wrong.
#[test]
fn normal_a_stroke_2_layers_line_contents() {
    let bytes = sample("Normal_A_stroke_2_layers.rm");
    let blocks = v6::parse(&bytes).expect("parse");
    let lines: Vec<_> = blocks
        .iter()
        .filter_map(|b| match b {
            Block::SceneLineItem(s) => s.line.as_ref(),
            _ => None,
        })
        .collect();
    assert_eq!(lines.len(), 2, "expected 2 lines with geometry");

    // From rmscene: both strokes are FINELINER_2 (tool id 17) in BLACK
    // (color id 0), 7 points each.
    for (i, line) in lines.iter().enumerate() {
        assert_eq!(line.tool, 17, "line {i} tool mismatch (FINELINER_2 expected)");
        assert_eq!(line.color, 0, "line {i} color mismatch (BLACK expected)");
        assert_eq!(line.points.len(), 7, "line {i} point count mismatch");
    }
}

/// Sanity sweep: every stroke-bearing fixture should decode at least one
/// Line with at least one Point. Catches regressions where line geometry
/// becomes empty after a refactor (would silently pass the count tests).
#[test]
fn all_stroke_fixtures_have_nonempty_lines() {
    let fixtures = [
        "Normal_A_stroke_2_layers.rm",
        "Lines_v2.rm",
        "Color_and_tool_v3.14.4.rm",
        "More_color_highlight_shader_v3.15.4.2.rm",
    ];
    for fx in fixtures {
        let bytes = sample(fx);
        let blocks = v6::parse(&bytes).expect("parse");
        let mut total_points = 0;
        let mut nonempty = 0;
        for b in &blocks {
            if let Block::SceneLineItem(s) = b {
                if let Some(line) = &s.line {
                    if !line.points.is_empty() {
                        nonempty += 1;
                    }
                    total_points += line.points.len();
                }
            }
        }
        assert!(
            nonempty > 0,
            "{fx}: every SceneLineItem had empty points — point parser broken"
        );
        assert!(
            total_points >= nonempty,
            "{fx}: point accounting impossible (nonempty={nonempty}, total={total_points})"
        );
    }
}

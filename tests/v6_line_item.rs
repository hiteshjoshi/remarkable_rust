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

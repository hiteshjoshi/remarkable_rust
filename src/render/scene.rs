//! Scene-graph index for v6 page rendering.
//!
//! A page isn't just a flat list of strokes — strokes live inside groups
//! whose anchor positions are derived from the typed-text root. To draw
//! a stroke correctly we need:
//!
//!   1. The group containing the stroke (looked up by its `parent_id`).
//!   2. That group's `anchor_id` — pointing to a paragraph start.
//!   3. The paragraph's Y position — derived from the cumulative line
//!      heights of every paragraph above it, plus the text block's
//!      `pos_y`.
//!   4. The group's `anchor_origin_x` for horizontal alignment.
//!
//! [`SceneGraph::from_blocks`] does that index-building pass once, then
//! [`SceneGraph::stroke_offset`] is a cheap O(1) lookup per stroke.
//!
//! Layout constants (`TEXT_TOP_Y`, line heights) and the special "top of
//! page" / "bottom of page" anchor sentinels are ported from rmscene/rmc
//! as the canonical reference for v6 typed-text layout.

use std::collections::HashMap;

use crate::v6::blocks::{Block, Group, ParagraphStyle, RootTextBlock, TextItemValue};
use crate::v6::stream::CrdtId;

/// Safety cap so a malformed scene-tree (e.g. a cycle from corrupted
/// CRDT data) can't lock the renderer into an infinite ancestor walk.
const MAX_GROUP_DEPTH: usize = 64;

/// Sentinel anchor: "top of the typed text block." Groups using this
/// anchor sit at the very top of the page, above any paragraph.
pub const ANCHOR_TOP_OF_PAGE: CrdtId = CrdtId {
    part1: 0,
    part2: 281_474_976_710_654,
};

/// Sentinel anchor: "bottom of the typed text block."
pub const ANCHOR_BOTTOM_OF_PAGE: CrdtId = CrdtId {
    part1: 0,
    part2: 281_474_976_710_655,
};

/// Vertical offset from `RootTextBlock.pos_y` to where the TOP_SENTINEL
/// anchor sits. Measured against rM web's served PNG (controlled test
/// notebook: one stroke anchored to the top sentinel with known raw Y;
/// the rendered Y minus the raw Y is the sentinel position, minus pos_y
/// gives this constant). rmscene's reference uses −88 but that's stale
/// for Paper Pro firmware — the actual offset is +63.
pub const TEXT_TOP_Y: f32 = 63.0;

/// Page-height fallback used when there's no typed text on the page;
/// matches rM2 native portrait height in scene-units.
const DEFAULT_PAGE_HEIGHT: f32 = 1872.0;

/// Indexed view of a parsed page, ready to answer "where should this
/// stroke be drawn?"
pub struct SceneGraph<'a> {
    /// All groups in the page, indexed by node_id.
    groups: HashMap<CrdtId, &'a Group>,
    /// Y position (in scene-units) of each named anchor — paragraph
    /// starts + the top/bottom sentinels.
    anchor_pos: HashMap<CrdtId, f32>,
    /// Scene-tree parent edges: `child_node_id → parent_node_id`. Walking
    /// these chains is what stacks anchor transforms across nested
    /// groups, which is how multi-line handwritten annotations end up
    /// vertically spread on the page.
    parents: HashMap<CrdtId, CrdtId>,
}

impl<'a> SceneGraph<'a> {
    pub fn from_blocks(blocks: &'a [Block]) -> Self {
        let mut groups = HashMap::new();
        let mut anchor_pos = HashMap::new();
        let mut parents: HashMap<CrdtId, CrdtId> = HashMap::new();

        for b in blocks {
            match b {
                Block::TreeNode(tn) => {
                    groups.insert(tn.group.node_id, &tn.group);
                }
                Block::SceneGroupItem(sgi) => {
                    // This block places `child_id` as a child of
                    // `parent_id`. Tombstoned entries (child_id = None)
                    // contribute no edge.
                    if let Some(child) = sgi.child_id {
                        parents.insert(child, sgi.parent_id);
                    }
                }
                _ => {}
            }
        }

        let root_text = blocks.iter().find_map(|b| match b {
            Block::RootText(rt) => Some(rt),
            _ => None,
        });

        if let Some(rt) = root_text {
            let (text_anchors, top, bottom) = anchor_positions_from_text(rt);
            anchor_pos.extend(text_anchors);
            anchor_pos.insert(ANCHOR_TOP_OF_PAGE, top);
            anchor_pos.insert(ANCHOR_BOTTOM_OF_PAGE, bottom);
        } else {
            // No typed text on the page — the sentinels collapse to the
            // page boundaries.
            anchor_pos.insert(ANCHOR_TOP_OF_PAGE, 0.0);
            anchor_pos.insert(ANCHOR_BOTTOM_OF_PAGE, DEFAULT_PAGE_HEIGHT);
        }

        Self {
            groups,
            anchor_pos,
            parents,
        }
    }

    /// `(translate_x, translate_y)` to apply to every point of any
    /// stroke whose `SceneLineItemBlock.parent_id == parent_id`.
    ///
    /// Walks the group's ancestor chain via the scene-tree edges. Every
    /// ancestor that carries an anchor contributes its `(origin_x,
    /// paragraph_y)` to the running sum — this is how a sub-group that
    /// itself sits inside an anchored parent inherits the parent's
    /// page position. The walk stops at the first group with no parent
    /// edge or after `MAX_GROUP_DEPTH` hops (a defensive cap against
    /// malformed-CRDT cycles).
    pub fn stroke_offset(&self, parent_id: CrdtId) -> (f32, f32) {
        let mut tx = 0.0;
        let mut ty = 0.0;
        let mut cursor = parent_id;
        for _ in 0..MAX_GROUP_DEPTH {
            if let Some(group) = self.groups.get(&cursor) {
                if let Some(anchor) = &group.anchor {
                    tx += anchor.origin_x.value;
                    ty += self
                        .anchor_pos
                        .get(&anchor.id.value)
                        .copied()
                        .unwrap_or(0.0);
                }
            }
            match self.parents.get(&cursor) {
                Some(parent) => cursor = *parent,
                None => break,
            }
        }
        (tx, ty)
    }
}

/// Vertical advance (scene-units) per visual line of typed text. Per
/// paragraph style. Tuned against rM web's server-rendered PNG so that
/// stroke anchors land at the correct on-page Y (the constants are
/// what align "We have to" and "to" — written above the title — onto
/// the same slanted line). rmscene's published numbers (150/70/35)
/// were close but slightly compressed for Paper Pro firmware.
fn line_height_for(style: ParagraphStyle) -> f32 {
    // Measured against rM web's controlled test notebook with 9 empty
    // paragraphs between TOP_SENTINEL (Y≈140) and BOTTOM_SENTINEL
    // (Y≈884). With paragraph 0 = Heading (advance 120) and 9 Plain
    // empty paragraphs, the working math is:
    //   start = pos_y + TEXT_TOP_Y = 297
    //   + Heading(120) + 9 × Plain(53) = 904
    // Plain at 53 reproduces the BOTTOM_SENTINEL position rM uses
    // for the controlled test doc. Heading/Bold/Bullet kept at
    // proportional values; will refine on more test docs.
    match style {
        ParagraphStyle::Heading => 120.0,
        ParagraphStyle::Bold => 75.0,
        ParagraphStyle::Bullet
        | ParagraphStyle::Bullet2
        | ParagraphStyle::Checkbox
        | ParagraphStyle::CheckboxChecked => 35.0,
        _ => 53.0,
    }
}

/// Build a `CrdtId → Y position` map for **every typed character** on
/// the page, plus the top/bottom-of-text bounds for the sentinel
/// anchors. Used so groups whose `anchor_id` lands inside a paragraph
/// (not just on its start_id) still translate to the right line.
///
/// Algorithm: walk text items in stored order, materializing each
/// character's CrdtId via `(item_id.part1, item_id.part2 + offset)`.
/// Track the running Y; advance by the current paragraph's
/// `line_height` whenever we cross a `\n`. The paragraph style of the
/// character that begins a paragraph is looked up from `rt.styles`.
fn anchor_positions_from_text(rt: &RootTextBlock) -> (HashMap<CrdtId, f32>, f32, f32) {
    let styles: HashMap<CrdtId, ParagraphStyle> = rt
        .styles
        .iter()
        .map(|(id, lww)| (*id, lww.value))
        .collect();

    let mut map = HashMap::new();
    let mut ypos = rt.pos_y as f32 + TEXT_TOP_Y;
    let top = ypos;

    // Items in the file are in CRDT *insertion* order — when the user
    // bolded a word later, the Format items received higher CRDT clocks
    // even though spatially they live between earlier-clocked runs.
    // Sorting by `item_id.part2` reconstructs the text order for the
    // single-edit-session case (the common one). Multi-session docs may
    // need a full left_id/right_id walk; we'll add that if we hit one
    // that fails to render right.
    let mut ordered: Vec<&_> = rt.items.iter().collect();
    ordered.sort_by_key(|item| (item.item_id.part1, item.item_id.part2));

    // First pass: walk every character in CRDT-clock order and record
    // (CrdtId, paragraph_index) so we know which paragraph each
    // character belongs to.
    let mut char_to_paragraph: Vec<(CrdtId, usize)> = Vec::new();
    // Each paragraph's (style, character count). The character count
    // drives word-wrap math in the next pass.
    let mut paragraphs: Vec<(ParagraphStyle, usize)> = Vec::new();

    // Each paragraph's style is looked up independently. The CRDT
    // sentinel (0, 0) keys paragraph 0; subsequent paragraphs key on
    // their first character's CrdtId. Paragraphs with no entry in the
    // map are Plain — rM's editor doesn't store a style row for
    // unstyled body text, so absence == Plain (NOT "inherit from the
    // previous paragraph", which would push every paragraph below a
    // heading to also be heading-sized).
    // Paragraph styles are keyed by the **`\n` CrdtId at the END of
    // the previous paragraph** — not the start_id of the next one.
    // Paragraph 0 uses the (0, 0) sentinel for the same reason: there's
    // no `\n` preceding it. This matches what we observed in real
    // .rmdoc files where the styles map's keys are all past the live
    // text's character range — they're the trailing-newline CRDT
    // identifiers from the corresponding paragraphs.
    let mut current_paragraph_style = styles
        .get(&CrdtId::ZERO)
        .copied()
        .unwrap_or(ParagraphStyle::Plain);
    let mut current_paragraph_chars = 0usize;

    for item in ordered {
        let text = match &item.value {
            TextItemValue::Run(s) => s,
            TextItemValue::Format(_) => continue,
        };
        for (offset, ch) in text.chars().enumerate() {
            let id = CrdtId {
                part1: item.item_id.part1,
                part2: item.item_id.part2 + offset as u64,
            };
            char_to_paragraph.push((id, paragraphs.len()));
            current_paragraph_chars += 1;
            if ch == '\n' {
                paragraphs.push((current_paragraph_style, current_paragraph_chars));
                current_paragraph_chars = 0;
                // The \n CrdtId is the style key for the NEXT
                // paragraph. Reset to Plain if not found so styles
                // don't bleed across unstyled paragraphs.
                current_paragraph_style = styles
                    .get(&id)
                    .copied()
                    .unwrap_or(ParagraphStyle::Plain);
            }
        }
    }
    // Trailing paragraph (no closing \n).
    if current_paragraph_chars > 0 {
        paragraphs.push((current_paragraph_style, current_paragraph_chars));
    }

    // Each paragraph contributes `line_height × wrap_lines` to ypos.
    // Empty paragraphs (n_chars=0 or 1 for trailing \n) count as 1
    // line. Long paragraphs wrap and contribute more.
    let width = if rt.width > 0.0 { rt.width } else { 740.0 };
    let mut paragraph_y: Vec<f32> = Vec::with_capacity(paragraphs.len());
    for &(style, n_chars) in &paragraphs {
        paragraph_y.push(ypos);
        let lines = visual_lines_for(style, n_chars, width);
        ypos += line_height_for(style) * lines as f32;
    }

    // Third pass: map each character's CrdtId to its paragraph's Y.
    for (id, p_idx) in char_to_paragraph {
        map.insert(id, paragraph_y[p_idx]);
    }

    let bottom = ypos;
    (map, top, bottom)
}

/// Approximate number of visual (wrapped) lines for a paragraph of
/// `n_chars` characters at the given typed-text width. Per-style char
/// widths are eyeballed from rM web's renderer; perfect kerning would
/// need the actual font metrics, but the integer line count is what
/// we care about and the rounding margin absorbs minor inaccuracy.
fn visual_lines_for(style: ParagraphStyle, n_chars: usize, width: f32) -> usize {
    if n_chars == 0 {
        return 1;
    }
    let avg_char_width = match style {
        ParagraphStyle::Heading => 32.0_f32,
        ParagraphStyle::Bold => 16.0,
        ParagraphStyle::Bullet | ParagraphStyle::Bullet2 => 15.0,
        ParagraphStyle::Checkbox | ParagraphStyle::CheckboxChecked => 15.0,
        ParagraphStyle::Plain | ParagraphStyle::Basic => 15.0,
    };
    let usable_width = match style {
        ParagraphStyle::Bullet | ParagraphStyle::Bullet2 => width - 24.0,
        ParagraphStyle::Checkbox | ParagraphStyle::CheckboxChecked => width - 24.0,
        _ => width,
    }
    .max(60.0);
    let chars_per_line = (usable_width / avg_char_width).floor().max(8.0) as usize;
    ((n_chars + chars_per_line - 1) / chars_per_line).max(1)
}

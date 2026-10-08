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

use crate::v6::blocks::{
    latest_root_text, Block, Group, ParagraphStyle, RootTextBlock, TextItem, TextItemValue,
};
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
    /// Bottom of the typed-text layout (the BOTTOM sentinel's Y) when the
    /// page has visible typed text. Lets a page viewport grow to show
    /// text that runs past the nominal page height.
    text_bottom: Option<f32>,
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

        let mut text_bottom = None;
        if let Some(rt) = latest_root_text(blocks) {
            let (text_anchors, top, bottom) = anchor_positions_from_text(rt);
            if has_visible_text(rt) {
                text_bottom = Some(bottom);
            }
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
            text_bottom,
        }
    }

    /// Y (scene units) where the typed-text layout ends, if the page has
    /// any visible typed text.
    pub fn text_bottom(&self) -> Option<f32> {
        self.text_bottom
    }

    /// `(translate_x, translate_y)` to apply to every point of any
    /// stroke whose `SceneLineItemBlock.parent_id == parent_id`.
    ///
    /// Walks the group's ancestor chain via the scene-tree edges. Every
    /// ancestor that carries an anchor contributes its `(origin_x,
    /// paragraph_y)` to the running sum — this is how a sub-group that
    /// itself sits inside an anchored parent inherits the parent's
    /// page position.
    ///
    /// Two layers of defense against malformed input:
    ///
    /// 1. **Visited set** — a `HashSet<CrdtId>` tracks every node
    ///    visited on this walk. If the parent chain ever loops back
    ///    to a node we've already seen (A→B→A), we stop. Without this
    ///    a cyclic CRDT could contribute the same offset multiple
    ///    times until the depth budget ran out, producing huge wrong
    ///    translations.
    ///
    /// 2. **Hop cap** — `MAX_GROUP_DEPTH` bounds the chain length even
    ///    if the visited check is bypassed somehow (e.g. a very deep
    ///    legitimate tree on a future firmware). Real on-device docs
    ///    have ≤4 nesting levels in the wild; 64 is generous.
    pub fn stroke_offset(&self, parent_id: CrdtId) -> (f32, f32) {
        let mut tx = 0.0;
        let mut ty = 0.0;
        let mut cursor = parent_id;
        let mut visited: std::collections::HashSet<CrdtId> = std::collections::HashSet::new();
        for _ in 0..MAX_GROUP_DEPTH {
            if !visited.insert(cursor) {
                // Cycle detected — A→B→A. Stop accumulating.
                break;
            }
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
pub(crate) fn line_height_for(style: ParagraphStyle) -> f32 {
    // Measured against rM web's controlled test notebook with 9 empty
    // paragraphs between TOP_SENTINEL (Y≈140) and BOTTOM_SENTINEL
    // (Y≈884). With paragraph 0 = Heading (advance 120) and 9 Plain
    // empty paragraphs, the working math is:
    //   start = pos_y + TEXT_TOP_Y = 297
    //   + Heading(120) + 9 × Plain(53) = 904
    // Plain at 53 reproduces the BOTTOM_SENTINEL position rM uses
    // for the controlled test doc. Heading/Bold/Bullet kept at
    // proportional values; will refine on more test docs.
    //
    // Re-validated 2026-10-08 against a pushed 54-item list with 20
    // hand-drawn marks (two `##` groups, eleven `###` sections): with
    // Plain 53 / Bold 75 / Heading 120, every mark sits 10 ± 5 units
    // above its line's anchor. render::text now lays the visible text
    // out with these same heights (see its alignment tests).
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

    // Sort items in CRDT *right-chain* order: each item's `right_id`
    // points to the item that comes after it in display. By
    // computing each item's hop-distance to the end sentinel (0, 0)
    // and sorting items with higher distance first, we approximate
    // the device's reading order even when items have orphan
    // `left_id` chains.
    //
    // Ties (same right_id) sort by clock ascending — multiple items
    // inserted before the same successor render in clock order.
    //
    // For the Hitesh doc this places the body text (right→item 13)
    // BEFORE the 18-newlines item (right→sentinel), so anchors
    // pointing into the 18-newlines run land below the typed body,
    // which is where rM web puts them.
    let ordered = order_items_for_anchors(&rt.items);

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
    let width = layout_width(rt);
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

fn has_visible_text(rt: &RootTextBlock) -> bool {
    rt.items.iter().any(|it| {
        it.deleted_length == 0
            && matches!(&it.value, TextItemValue::Run(s) if !s.trim().is_empty())
    })
}

/// Typed-text frame width used for wrap estimates. Shared with
/// [`super::text`] so the visible text and the stroke anchors wrap the
/// same paragraphs onto the same number of lines.
pub(crate) fn layout_width(rt: &RootTextBlock) -> f32 {
    if rt.width > 0.0 {
        rt.width
    } else {
        740.0
    }
}

/// Approximate number of visual (wrapped) lines for a paragraph of
/// `n_chars` characters at the given typed-text width. Per-style char
/// widths are eyeballed from rM web's renderer; perfect kerning would
/// need the actual font metrics, but the integer line count is what
/// we care about and the rounding margin absorbs minor inaccuracy.
// `div_ceil` would change the overflow behavior for extreme `usize` inputs.
#[allow(clippy::manual_div_ceil)]
pub(crate) fn visual_lines_for(style: ParagraphStyle, n_chars: usize, width: f32) -> usize {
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

/// Sort items for **anchor positioning** — every item gets a Y
/// position, in the order that best matches rM's display layout.
/// Uses right-chain depth (hops via `right_id` to reach the end
/// sentinel) as primary key, clock as secondary tiebreaker.
///
/// Higher hop-depth means "further from the end" = "earlier in
/// display". Items that all share `right_id == (0, 0)` are tails
/// (depth 1) and come last, ordered by clock among themselves.
///
/// This walker is separate from [`order_items_by_links`] because
/// they have different requirements:
///
/// - This one needs to visit **every** item (deleted/orphan included)
///   so that every CrdtId gets a Y coordinate. Strokes anchored to
///   tombstoned chars would otherwise fall back to anchor_y=0 (top
///   of page) and render in the wrong place.
///
/// - [`order_items_by_links`] is for **visible text** and follows the
///   character-level CRDT topology. Its callers skip tombstones, while this
///   anchor walk retains the established right-depth layout for all items.
fn order_items_for_anchors(items: &[TextItem]) -> Vec<&TextItem> {
    use std::collections::{HashMap, HashSet};
    if items.is_empty() {
        return Vec::new();
    }
    let by_id: HashMap<CrdtId, &TextItem> =
        items.iter().map(|it| (it.item_id, it)).collect();

    // Compute hop-distance to (0,0) iteratively (no recursion, so a
    // 100k-item doc with a long right-chain doesn't blow the stack).
    // Algorithm: for each item, walk forward via right_id, accumulate
    // the chain into a Vec, then assign decreasing depths back.
    // Cycle defense: a per-walk `seen` set; any revisit truncates the
    // chain and remaining nodes default to a tail-like depth.
    //
    // Depth semantics:
    //   - An item with `right_id == ZERO` (sentinel) has depth 1.
    //   - An item whose right neighbour has depth D has depth D + 1.
    //   - An item whose right neighbour is missing / cyclic / sentinel
    //     also has depth 1 — it's effectively a tail.
    let mut memo: HashMap<CrdtId, usize> = HashMap::new();
    for start in items {
        if memo.contains_key(&start.item_id) {
            continue;
        }
        // Walk the right-chain until we hit memoized data, sentinel,
        // missing neighbour, or cycle. Collect into `chain` then
        // back-fill depths in reverse.
        let mut chain: Vec<CrdtId> = Vec::new();
        let mut seen: HashSet<CrdtId> = HashSet::new();
        // tail_offset = depth of the entity right of chain[last].
        //   0 → chain[last] is itself a tail (sentinel/missing/cycle)
        //   D → chain[last]'s right has known depth D (memoized)
        // chain[last] depth = tail_offset + 1.
        let mut tail_offset: usize = 0;
        let mut cursor = start;
        loop {
            if !seen.insert(cursor.item_id) {
                // Cycle. The chain so far gets `tail_offset = 0`.
                break;
            }
            chain.push(cursor.item_id);
            if cursor.right_id == CrdtId::ZERO {
                // Sentinel right neighbour → chain[last] is tail (depth 1).
                break;
            }
            if let Some(&depth) = memo.get(&cursor.right_id) {
                // Memoized — chain[last] depth = depth + 1.
                tail_offset = depth;
                break;
            }
            match by_id.get(&cursor.right_id) {
                Some(next) => cursor = next,
                None => break, // right neighbour deleted → chain[last] is tail
            }
        }
        // Assign depths from chain tail (last pushed) back toward head.
        // chain[last] gets depth `tail_offset + 1`, then +1 per step back.
        for (i, id) in chain.iter().rev().enumerate() {
            memo.entry(*id).or_insert(tail_offset + 1 + i);
        }
    }
    // Sort: higher depth first, then by clock ascending.
    let mut out: Vec<&TextItem> = items.iter().collect();
    out.sort_by_key(|it| {
        (
            // Negate so higher depth comes first.
            std::cmp::Reverse(*memo.get(&it.item_id).unwrap_or(&0)),
            it.item_id.part1,
            it.item_id.part2,
        )
    });
    out
}

/// Return text items in the display order determined by their character-level
/// CRDT links. Links to purged spans act as sentinels; their surviving
/// fragments remain in rmscene-compatible topological order.
pub fn order_items_by_links(items: &[TextItem]) -> Vec<&TextItem> {
    order_items_by_links_inner(items)
}

/// Compatibility alias for [`order_items_by_links`].
///
/// A missing link is not enough to classify an item as edit-history noise:
/// firmware purges old tombstone spans, leaving legitimate live fragments
/// with dangling links. The resolver therefore keeps every surviving
/// fragment, matching rmscene's sequence semantics.
pub fn order_items_by_links_no_orphans(items: &[TextItem]) -> Vec<&TextItem> {
    order_items_by_links_inner(items)
}

#[derive(Clone, Copy)]
struct ExpandedTextChar {
    owner: usize,
    left_id: CrdtId,
    right_id: CrdtId,
}

fn text_item_span_len(item: &TextItem) -> usize {
    if item.deleted_length > 0 {
        item.deleted_length as usize
    } else {
        match &item.value {
            TextItemValue::Run(text) => text.chars().count(),
            TextItemValue::Format(_) => 1,
        }
    }
}

/// Expand text items to the character identities used by the CRDT links.
/// A live run owns one id per Unicode character, a tombstone owns
/// `deleted_length` ids even when its retained value is empty, and a format
/// item owns one id. Later entries win if malformed spans overlap, matching
/// the dictionary construction in rmscene's `CrdtSequence`.
fn expand_text_items(items: &[TextItem]) -> std::collections::BTreeMap<CrdtId, ExpandedTextChar> {
    use std::collections::BTreeMap;

    let mut chars = BTreeMap::new();
    for (owner, item) in items.iter().enumerate() {
        let span_len = text_item_span_len(item);
        for offset in 0..span_len {
            let Some(part2) = item.item_id.part2.checked_add(offset as u64) else {
                // A wrapped clock cannot be a valid character identity. Keep
                // the valid prefix and let the dangling-link policy handle it.
                break;
            };
            let id = CrdtId {
                part1: item.item_id.part1,
                part2,
            };
            let left_id = if offset == 0 {
                item.left_id
            } else {
                CrdtId {
                    part1: id.part1,
                    part2: id.part2 - 1,
                }
            };
            let right_id = if offset + 1 == span_len {
                item.right_id
            } else {
                CrdtId {
                    part1: id.part1,
                    part2: id.part2 + 1,
                }
            };
            chars.insert(
                id,
                ExpandedTextChar {
                    owner,
                    left_id,
                    right_id,
                },
            );
        }
    }
    chars
}

/// Resolve RootText sequence links at character granularity.
///
/// Text item links name character ids, not necessarily item heads. Following
/// rmscene, each item is expanded into its implicit character-id span and
/// both link directions become topological constraints: an item follows its
/// known `left_id`, and precedes its known `right_id`. Ready character ids are
/// emitted in sorted batches, which is rmscene's deterministic tie-break for
/// concurrent or disconnected fragments.
///
/// Deliberate dangling-link policy: a non-zero link whose character span was
/// purged is treated exactly like the corresponding start/end sentinel. It
/// contributes no dependency, but its fragment is not discarded. This keeps
/// legitimate live text after firmware tombstone compaction and orders all
/// surviving fragments with the same topological rules as connected text.
/// Cyclic malformed remnants are appended by character id rather than
/// panicking or losing their anchor owners.
fn order_items_by_links_inner(items: &[TextItem]) -> Vec<&TextItem> {
    use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

    if items.is_empty() {
        return Vec::new();
    }

    let chars = expand_text_items(items);
    if chars.is_empty() {
        return Vec::new();
    }

    let mut dependencies: BTreeMap<CrdtId, HashSet<CrdtId>> = chars
        .keys()
        .copied()
        .map(|id| (id, HashSet::new()))
        .collect();
    for (&id, ch) in &chars {
        if ch.left_id != id && chars.contains_key(&ch.left_id) {
            dependencies
                .get_mut(&id)
                .expect("expanded character has dependency row")
                .insert(ch.left_id);
        }
        if ch.right_id != id && chars.contains_key(&ch.right_id) {
            dependencies
                .get_mut(&ch.right_id)
                .expect("expanded right character has dependency row")
                .insert(id);
        }
    }

    let mut dependents: HashMap<CrdtId, Vec<CrdtId>> = HashMap::new();
    let mut indegree: HashMap<CrdtId, usize> = HashMap::new();
    let mut ready = BTreeSet::new();
    for (&id, deps) in &dependencies {
        indegree.insert(id, deps.len());
        if deps.is_empty() {
            ready.insert(id);
        }
        for &dependency in deps {
            dependents.entry(dependency).or_default().push(id);
        }
    }

    let mut emitted_chars = HashSet::with_capacity(chars.len());
    let mut emitted_owners = vec![false; items.len()];
    let mut out = Vec::with_capacity(items.len());

    while !ready.is_empty() {
        // rmscene removes all current sources as one batch before discovering
        // the next batch. Clearing here preserves that subtle tie-break.
        let batch: Vec<CrdtId> = ready.iter().copied().collect();
        ready.clear();
        for id in &batch {
            emitted_chars.insert(*id);
            let owner = chars[id].owner;
            if !emitted_owners[owner] {
                emitted_owners[owner] = true;
                out.push(&items[owner]);
            }
        }
        for id in batch {
            if let Some(next_ids) = dependents.get(&id) {
                for next_id in next_ids {
                    let degree = indegree
                        .get_mut(next_id)
                        .expect("expanded dependent has indegree");
                    *degree -= 1;
                    if *degree == 0 {
                        ready.insert(*next_id);
                    }
                }
            }
        }
    }

    // rmscene raises for cycles. Rendering user files should degrade instead
    // of failing the whole page, so retain each remaining owner in stable id
    // order. Dangling links never enter this path; they were ignored above.
    for (id, ch) in &chars {
        if !emitted_chars.contains(id) && !emitted_owners[ch.owner] {
            emitted_owners[ch.owner] = true;
            out.push(&items[ch.owner]);
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(part2: u64) -> CrdtId {
        CrdtId { part1: 2, part2 }
    }

    fn item(
        item_id: u64,
        left_id: u64,
        right_id: u64,
        deleted_length: u32,
        text: &str,
    ) -> TextItem {
        TextItem {
            item_id: id(item_id),
            left_id: if left_id == 0 {
                CrdtId::ZERO
            } else {
                id(left_id)
            },
            right_id: if right_id == 0 {
                CrdtId::ZERO
            } else {
                id(right_id)
            },
            deleted_length,
            value: TextItemValue::Run(text.to_owned()),
        }
    }

    #[test]
    fn root_text_links_resolve_through_char_spans_and_purged_tombstones() {
        // Exact live RootText table from REM-68. In particular, (2,127)
        // points to (2,126), the second character id owned by the two-char
        // tombstone headed at (2,125). The tombstone at (2,114) points left
        // to purged id (2,113), which is present in no item span.
        let items = vec![
            item(49, 0, 50, 1, ""),
            item(50, 49, 52, 0, "we"),
            item(52, 51, 53, 1, ""),
            item(53, 52, 114, 0, " need to have the investors meeting for "),
            item(114, 113, 115, 1, ""),
            item(115, 114, 125, 0, "fund raise"),
            item(125, 124, 127, 2, ""),
            item(127, 126, 0, 0, "r needs to be done asap. "),
        ];

        let expanded = expand_text_items(&items);
        assert_eq!(expanded[&id(126)].owner, 6, "(2,126) belongs to tombstone (2,125)");

        let ordered = order_items_by_links(&items);
        let ordered_ids: Vec<u64> = ordered.iter().map(|item| item.item_id.part2).collect();
        assert_eq!(ordered_ids, vec![49, 50, 52, 53, 114, 115, 125, 127]);
        let tombstone = ordered_ids.iter().position(|id| *id == 125).unwrap();
        let suffix = ordered_ids.iter().position(|id| *id == 127).unwrap();
        assert_eq!(suffix, tombstone + 1, "link through tombstone char (2,126)");

        let visible: String = ordered
            .iter()
            .filter(|item| item.deleted_length == 0)
            .filter_map(|item| match &item.value {
                TextItemValue::Run(text) => Some(text.as_str()),
                TextItemValue::Format(_) => None,
            })
            .collect();
        assert_eq!(
            visible,
            "we need to have the investors meeting for fund raiser needs to be done asap. "
        );
    }

    #[test]
    fn dangling_fragments_follow_rmscene_sorted_batch_order() {
        let items = vec![
            item(20, 19, 0, 0, "later"),
            item(10, 9, 0, 0, "earlier"),
        ];
        let ordered_ids: Vec<u64> = order_items_by_links(&items)
            .iter()
            .map(|item| item.item_id.part2)
            .collect();
        assert_eq!(ordered_ids, vec![10, 20]);
    }
}

//! Read-back helpers: turn a parsed v6 page into consumable output.
//!
//! Where [`crate::v6::markdown`] is the push direction (markdown → typed
//! text), this module is the pull direction. Three small entry points sit
//! on top of [`crate::v6`], [`crate::render`], and [`crate::raster`]:
//!
//! - [`page_to_markdown`] — typed text back to markdown, the inverse of
//!   [`markdown_to_root_text`](crate::v6::markdown::markdown_to_root_text).
//! - [`page_has_ink`] — does the page carry handwriting that a text
//!   extraction would miss (i.e. needs OCR)?
//! - [`render_page_png`] — rasterize the whole page (strokes + typed
//!   text) for a vision model to read.

use crate::error::Result;
use crate::render::scene::order_items_by_links_no_orphans;
use crate::sync_v3::PageContent;
use crate::v6::blocks::{Block, ParagraphStyle, RootTextBlock, TextItemValue};
use crate::v6::stream::CrdtId;

/// How a single page's content sorts. Folds the two per-page signals
/// [`page_has_ink`] (live strokes) and [`page_to_markdown`] (typed text):
/// a page can be one, the other, both, or neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PageKind {
    /// No typed text and no live strokes.
    Empty,
    /// Typed text only — pushed-from-markdown pages land here.
    Typed,
    /// Live strokes only — pure handwriting.
    Handwritten,
    /// Both typed text and strokes on the same page.
    Mixed,
}

/// Document-level content classification — the fold of every page's
/// [`PageKind`]. Fulfils the `notebook::classify` slot in
/// `docs/RR_CONTRACT.md §4` (implemented here in `reading` next to the
/// per-page helpers it folds, rather than in `notebook`, whose `Bundle`
/// is the *push* type; the read path speaks [`PageContent`]).
///
/// PDF/EPUB inputs are out of scope — the caller checks file type before
/// classifying — so this enum stays smaller than the contract's draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContentKind {
    /// Every content-bearing page is typed text.
    Typed,
    /// Every content-bearing page is handwriting.
    Handwritten,
    /// A mix — some typed, some handwritten, or pages that carry both.
    Mixed,
    /// No content-bearing pages at all.
    Unknown,
}

/// Classify one page from its blocks. Pure fold of [`page_has_ink`] and
/// [`page_to_markdown`] — the same two signals the cloud read path
/// already computes per page.
pub fn page_kind(blocks: &[Block]) -> PageKind {
    let ink = page_has_ink(blocks);
    let typed = page_to_markdown(blocks).is_some();
    match (typed, ink) {
        (true, true) => PageKind::Mixed,
        (true, false) => PageKind::Typed,
        (false, true) => PageKind::Handwritten,
        (false, false) => PageKind::Empty,
    }
}

/// Classify a whole document by folding [`page_kind`] over its pages.
/// `Empty` pages don't sway the result; a doc that mixes typed-only and
/// handwritten-only pages (or has any single `Mixed` page) is `Mixed`.
pub fn classify(pages: &[PageContent]) -> ContentKind {
    let mut has_typed = false;
    let mut has_ink = false;
    for p in pages {
        match page_kind(&p.blocks) {
            PageKind::Typed => has_typed = true,
            PageKind::Handwritten => has_ink = true,
            PageKind::Mixed => {
                has_typed = true;
                has_ink = true;
            }
            PageKind::Empty => {}
        }
    }
    match (has_typed, has_ink) {
        (true, true) => ContentKind::Mixed,
        (true, false) => ContentKind::Typed,
        (false, true) => ContentKind::Handwritten,
        (false, false) => ContentKind::Unknown,
    }
}

/// Typed-text extraction: walk a page's [`RootTextBlock`] back to
/// markdown. Returns `None` when the page has no typed text (no
/// `RootText` block, or one whose resolved text is blank).
///
/// Style mapping is the inverse of `markdown_to_root_text`:
/// `Heading` → `#`, `Bold` → `###` (the push path maps `#`/`##` to
/// `Heading` and `###`+ to `Bold`, so `##` round-trips to `#` — same
/// visual size on the device). Checkbox styles, which the push path
/// never emits but the device does, become task-list items.
pub fn page_to_markdown(blocks: &[Block]) -> Option<String> {
    let rt = blocks.iter().find_map(|b| match b {
        Block::RootText(rt) => Some(rt),
        _ => None,
    })?;

    let mut paras = extract_paragraphs(rt);
    // The push path drops empty paragraphs on the way in; drop them on
    // the way out too — the blank-line separators below already encode
    // the paragraph breaks.
    paras.retain(|(_, text)| !text.trim().is_empty());
    if paras.is_empty() {
        return None;
    }

    let mut out = String::new();
    for (i, (style, text)) in paras.iter().enumerate() {
        if i > 0 {
            // Adjacent list items stay adjacent (that's what makes them
            // one list); everything else gets a markdown paragraph break.
            let both_list = is_list_style(paras[i - 1].0) && is_list_style(*style);
            out.push_str(if both_list { "\n" } else { "\n\n" });
        }
        out.push_str(style_prefix(*style));
        out.push_str(text);
    }
    Some(out)
}

/// True if the page has live ink strokes ([`Block::SceneLineItem`] with
/// geometry) — i.e. content that needs OCR beyond whatever
/// [`page_to_markdown`] extracted. Tombstoned strokes don't count.
pub fn page_has_ink(blocks: &[Block]) -> bool {
    blocks.iter().any(|b| match b {
        Block::SceneLineItem(s) => s.line.as_ref().is_some_and(|l| !l.points.is_empty()),
        _ => false,
    })
}

/// Render a page (strokes + typed text) to a PNG for OCR. White
/// background, full Paper Pro page viewport (1620×2160 px — roughly a
/// 150 dpi scan of the physical page), via the existing SVG layout
/// pipeline + resvg rasterizer.
pub fn render_page_png(blocks: &[Block]) -> Result<Vec<u8>> {
    let svg = crate::render::to_svg(blocks, &crate::render::SvgOptions::default());
    crate::raster::svg_to_png(&svg)
}

// ─── Paragraph extraction ────────────────────────────────────────────

fn is_list_style(style: ParagraphStyle) -> bool {
    use ParagraphStyle::*;
    matches!(style, Bullet | Bullet2 | Checkbox | CheckboxChecked)
}

fn style_prefix(style: ParagraphStyle) -> &'static str {
    use ParagraphStyle::*;
    match style {
        Heading => "# ",
        Bold => "### ",
        Bullet => "- ",
        Bullet2 => "  - ",
        Checkbox => "- [ ] ",
        CheckboxChecked => "- [x] ",
        Plain | Basic => "",
    }
}

/// Resolve the text CRDT into display-ordered paragraphs with their
/// styles. Inline format codes become markdown emphasis markers in place.
fn extract_paragraphs(rt: &RootTextBlock) -> Vec<(ParagraphStyle, String)> {
    use std::collections::HashMap;

    let styles: HashMap<CrdtId, ParagraphStyle> =
        rt.styles.iter().map(|(id, lww)| (*id, lww.value)).collect();

    // Display order via the left/right CRDT links; orphans (edit-history
    // leftovers) would show up as phantom text, so skip them.
    let ordered = order_items_by_links_no_orphans(&rt.items);

    let mut paras: Vec<(ParagraphStyle, String)> = Vec::new();
    let mut text = String::new();
    // First paragraph keys at CrdtId::ZERO — there is no opening newline.
    // Same convention markdown_to_root_text writes.
    let mut style = styles
        .get(&CrdtId::ZERO)
        .copied()
        .unwrap_or(ParagraphStyle::Plain);
    // After a '\n' closes a paragraph, the next paragraph's style keys at
    // that newline's own CrdtId (the push-path convention). We also try
    // the id of the first char *after* the newline as a fallback — that's
    // the convention `render::text::build_paragraphs` reads, and checking
    // both costs nothing since the key spaces can't collide.
    let mut pending_key: Option<CrdtId> = None;

    for item in ordered {
        let run = match &item.value {
            TextItemValue::Run(s) => s,
            TextItemValue::Format(code) => {
                // 1=bold-on, 2=bold-off, 3=italic-on, 4=italic-off.
                match code {
                    1 | 2 => text.push_str("**"),
                    3 | 4 => text.push('*'),
                    _ => {}
                }
                continue;
            }
        };
        for (offset, ch) in run.chars().enumerate() {
            // Chars within a run have implicit sequential ids from the
            // item's base id.
            let id = CrdtId {
                part1: item.item_id.part1,
                part2: item.item_id.part2 + offset as u64,
            };
            if let Some(nl) = pending_key.take() {
                // Absent entry means Plain, not "inherit from above" —
                // same rule as the SVG text renderer.
                style = styles
                    .get(&nl)
                    .or_else(|| styles.get(&id))
                    .copied()
                    .unwrap_or(ParagraphStyle::Plain);
            }
            match ch {
                '\n' => {
                    paras.push((style, std::mem::take(&mut text)));
                    pending_key = Some(id);
                }
                // rM editors emit a U+2028 LINE SEPARATOR before some
                // newlines; it's a control artifact, not visible text.
                '\u{2028}' => {}
                _ => text.push(ch),
            }
        }
    }
    if !text.is_empty() {
        // Trailing paragraph with no closing '\n'. If nothing but format
        // markers landed after the last newline, the style lookup above
        // never ran — resolve it from the newline key now.
        if let Some(nl) = pending_key {
            style = styles.get(&nl).copied().unwrap_or(ParagraphStyle::Plain);
        }
        paras.push((style, text));
    }
    paras
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v6::blocks::{Line, Point, SceneLineItemBlock, TextItem};
    use crate::v6::markdown::markdown_to_root_text;
    use crate::v6::stream::LwwValue;

    fn text_block(rt: RootTextBlock) -> Vec<Block> {
        vec![Block::RootText(rt)]
    }

    fn stroke_block(points: Vec<(f32, f32)>) -> Block {
        let line = (!points.is_empty()).then(|| Line {
            tool: 17,
            color: 0,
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
        });
        Block::SceneLineItem(SceneLineItemBlock {
            min_version: 2,
            current_version: 2,
            parent_id: CrdtId::ZERO,
            item_id: CrdtId::ZERO,
            left_id: CrdtId::ZERO,
            right_id: CrdtId::ZERO,
            deleted_length: if line.is_none() { 1 } else { 0 },
            line,
            raw_payload: Vec::new(),
            extra_data: Vec::new(),
        })
    }

    #[test]
    fn round_trips_representative_markdown() {
        // Uses `#` and `###` (not `##`) so the heading tiers survive the
        // two-physical-sizes mapping exactly; see page_to_markdown docs.
        let md = "# Title\n\nIntro paragraph one.\n\n### Section\n\n- one\n- two\n  - nested item\n\nClosing thoughts.";
        let blocks = text_block(markdown_to_root_text(md));
        let got = page_to_markdown(&blocks).expect("typed text present");
        assert_eq!(got, md);
    }

    #[test]
    fn round_trips_single_paragraph() {
        let blocks = text_block(markdown_to_root_text("just a plain line"));
        assert_eq!(page_to_markdown(&blocks).as_deref(), Some("just a plain line"));
    }

    #[test]
    fn empty_page_and_empty_text_yield_none() {
        assert_eq!(page_to_markdown(&[]), None);
        let blocks = text_block(markdown_to_root_text(""));
        assert_eq!(page_to_markdown(&blocks), None);
    }

    #[test]
    fn checkbox_styles_become_task_list_items() {
        // The push path never writes Checkbox styles, so build the block
        // by hand: "task one\ntask two\n" with the second paragraph keyed
        // at the first newline's id, device-convention style.
        let text = "task one\ntask two\n";
        let first_char = CrdtId { part1: 1, part2: 16 };
        let nl_id = CrdtId {
            part1: 1,
            part2: first_char.part2 + 8, // '\n' after "task one"
        };
        let ts = CrdtId { part1: 1, part2: 99 };
        let rt = RootTextBlock {
            min_version: 1,
            current_version: 1,
            block_id: CrdtId::ZERO,
            items: vec![TextItem {
                item_id: first_char,
                left_id: CrdtId::ZERO,
                right_id: CrdtId::ZERO,
                deleted_length: 0,
                value: TextItemValue::Run(text.into()),
            }],
            styles: vec![
                (
                    CrdtId::ZERO,
                    LwwValue {
                        timestamp: ts,
                        value: ParagraphStyle::Checkbox,
                    },
                ),
                (
                    nl_id,
                    LwwValue {
                        timestamp: ts,
                        value: ParagraphStyle::CheckboxChecked,
                    },
                ),
            ],
            pos_x: 0.0,
            pos_y: 0.0,
            width: 936.0,
            extra_data: Vec::new(),
        };
        assert_eq!(
            page_to_markdown(&text_block(rt)).as_deref(),
            Some("- [ ] task one\n- [x] task two")
        );
    }

    #[test]
    fn inline_format_codes_become_emphasis_markers() {
        // Four chained items: Run("hello ") → bold-on → Run("bold") →
        // bold-off. left_id links each item to its predecessor; only the
        // last item's right_id is the end sentinel.
        let id = |p2: u64| CrdtId { part1: 1, part2: p2 };
        let item = |item_id: u64, left: u64, right: u64, value: TextItemValue| TextItem {
            item_id: id(item_id),
            left_id: if left == 0 { CrdtId::ZERO } else { id(left) },
            right_id: if right == 0 { CrdtId::ZERO } else { id(right) },
            deleted_length: 0,
            value,
        };
        let rt = RootTextBlock {
            min_version: 1,
            current_version: 1,
            block_id: CrdtId::ZERO,
            items: vec![
                item(16, 0, 22, TextItemValue::Run("hello ".into())),
                item(22, 16, 23, TextItemValue::Format(1)),
                item(23, 22, 27, TextItemValue::Run("bold".into())),
                item(27, 23, 0, TextItemValue::Format(2)),
            ],
            styles: Vec::new(),
            pos_x: 0.0,
            pos_y: 0.0,
            width: 936.0,
            extra_data: Vec::new(),
        };
        assert_eq!(
            page_to_markdown(&text_block(rt)).as_deref(),
            Some("hello **bold**")
        );
    }

    #[test]
    fn page_has_ink_classifies_blocks() {
        // Live stroke → ink.
        assert!(page_has_ink(&[stroke_block(vec![(0.0, 0.0), (1.0, 1.0)])]));
        // Tombstoned stroke (no geometry) → no ink.
        assert!(!page_has_ink(&[stroke_block(Vec::new())]));
        // Typed text only → no ink.
        assert!(!page_has_ink(&text_block(markdown_to_root_text("hi"))));
        // Mixed page → ink.
        let mut mixed = text_block(markdown_to_root_text("hi"));
        mixed.push(stroke_block(vec![(0.0, 0.0), (2.0, 2.0)]));
        assert!(page_has_ink(&mixed));
        assert!(!page_has_ink(&[]));
    }

    fn page(page_no: u32, blocks: Vec<Block>) -> PageContent {
        PageContent { page_no, hash: format!("h{page_no}"), blocks, parse_failed: false }
    }

    #[test]
    fn page_kind_sorts_the_four_cases() {
        let typed = text_block(markdown_to_root_text("hello"));
        let ink = vec![stroke_block(vec![(0.0, 0.0), (1.0, 1.0)])];
        let mut mixed = text_block(markdown_to_root_text("hello"));
        mixed.push(stroke_block(vec![(0.0, 0.0), (2.0, 2.0)]));

        assert_eq!(page_kind(&typed), PageKind::Typed);
        assert_eq!(page_kind(&ink), PageKind::Handwritten);
        assert_eq!(page_kind(&mixed), PageKind::Mixed);
        assert_eq!(page_kind(&[]), PageKind::Empty);
    }

    #[test]
    fn classify_folds_pages_to_content_kind() {
        let typed = || text_block(markdown_to_root_text("hello"));
        let ink = || vec![stroke_block(vec![(0.0, 0.0), (1.0, 1.0)])];

        // All typed → Typed.
        assert_eq!(
            classify(&[page(1, typed()), page(2, typed())]),
            ContentKind::Typed
        );
        // All ink → Handwritten.
        assert_eq!(
            classify(&[page(1, ink()), page(2, ink())]),
            ContentKind::Handwritten
        );
        // Typed page + handwritten page → Mixed.
        assert_eq!(
            classify(&[page(1, typed()), page(2, ink())]),
            ContentKind::Mixed
        );
        // A single both-on-one-page → Mixed.
        let mut both = text_block(markdown_to_root_text("hi"));
        both.push(stroke_block(vec![(0.0, 0.0), (2.0, 2.0)]));
        assert_eq!(classify(&[page(1, both)]), ContentKind::Mixed);
        // Empty pages don't sway; nothing content-bearing → Unknown.
        assert_eq!(
            classify(&[page(1, Vec::new()), page(2, Vec::new())]),
            ContentKind::Unknown
        );
        assert_eq!(classify(&[]), ContentKind::Unknown);
        // Empty page alongside a typed page → Typed (empty ignored).
        assert_eq!(
            classify(&[page(1, Vec::new()), page(2, typed())]),
            ContentKind::Typed
        );
    }

    #[test]
    fn render_page_png_emits_png_bytes() {
        let blocks = vec![stroke_block(vec![(0.0, 0.0), (50.0, 30.0), (80.0, 10.0)])];
        let png = render_page_png(&blocks).expect("render");
        assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n", "must be a PNG");
    }
}

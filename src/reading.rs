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
use crate::render::scene::order_items_by_links;
use crate::sync_v3::PageContent;
use crate::v6::blocks::{
    latest_root_text, Block, ParagraphStyle, RootTextBlock, TextItemValue,
};
use crate::v6::reader::TaggedReader;
use crate::v6::stream::{CrdtId, TagType};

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

/// Extractable text for a page, as markdown. Folds two on-page sources:
///
/// 1. **Typed text** — a [`RootTextBlock`], the inverse of
///    `markdown_to_root_text`. This is what the Type tool and remarkdown's
///    push path write.
/// 2. **Imported-document text** — [`SceneGlyphItem`](0x03) glyph ranges.
///    When you import a PDF/EPUB (or any doc the reMarkable renders in its
///    reader) the selectable/highlighted text lives in glyph-range blocks,
///    *not* in a `RootTextBlock`. Before this was folded in, imported docs
///    read back as text-less (`None`) even when they were full of text, so
///    the pipeline produced an image with zero extracted text.
///
/// Returns `None` only when the page has neither source (no typed text and
/// no glyph text). A page with both yields typed text first, then the
/// glyph text, separated by a blank line.
///
/// Style mapping for typed text is the inverse of `markdown_to_root_text`:
/// `Heading` → `#`, `Bold` → `###` (the push path maps `#`/`##` to
/// `Heading` and `###`+ to `Bold`, so `##` round-trips to `#` — same
/// visual size on the device). Checkbox styles, which the push path
/// never emits but the device does, become task-list items.
pub fn page_to_markdown(blocks: &[Block]) -> Option<String> {
    let typed = root_text_markdown(blocks);
    let glyphs = glyph_markdown(blocks);
    match (typed, glyphs) {
        (Some(t), Some(g)) => Some(format!("{t}\n\n{g}")),
        (Some(t), None) => Some(t),
        (None, Some(g)) => Some(g),
        (None, None) => None,
    }
}

/// Typed-text half of [`page_to_markdown`]: the page's [`RootTextBlock`]
/// back to markdown, or `None` when there's no `RootText` block or its
/// resolved text is blank.
fn root_text_markdown(blocks: &[Block]) -> Option<String> {
    let rt = latest_root_text(blocks)?;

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

/// Imported-document-text half of [`page_to_markdown`]: gather every
/// [`SceneGlyphItem`](0x03) glyph range's text in scene order, one markdown
/// paragraph per range. `None` when the page carries no (non-blank) glyph
/// text.
///
/// Glyph blocks are stashed as [`Block::Raw`] (we don't model the type for
/// the *write* path — imported docs are read-only for us), so we re-parse
/// the raw payload here on the read side. A single malformed glyph is
/// skipped rather than sinking the whole page's extraction.
fn glyph_markdown(blocks: &[Block]) -> Option<String> {
    let mut ranges: Vec<String> = Vec::new();
    for b in blocks {
        if let Block::Raw {
            block_type: 0x03,
            payload,
            ..
        } = b
        {
            if let Some(text) = glyph_text(payload) {
                if !text.trim().is_empty() {
                    ranges.push(text);
                }
            }
        }
    }
    if ranges.is_empty() {
        return None;
    }
    Some(ranges.join("\n\n"))
}

/// Decode the highlighted/selectable text out of one `SceneGlyphItem`
/// (0x03) raw payload. Layout (rmscene `scene_stream.py`, shared
/// SceneItemBlock framing + `glyph_range_from_stream`):
///
///   tag 1..4: parent/item/left/right CrdtIds
///   tag 5:    deleted_length int
///   tag 6:    value subblock — u8 item_type (0x01) then the glyph range:
///             tag 2 start (optional), tag 3 length (optional),
///             tag 4 color, **tag 5 the UTF-8 text**, …
///
/// We only need the text; everything after it (rectangles, rgba) is left
/// unread. `None` for a tombstoned glyph (no value subblock) or any decode
/// error.
fn glyph_text(payload: &[u8]) -> Option<String> {
    let mut r = TaggedReader::new(payload);
    r.read_id(1).ok()?; // parent_id
    r.read_id(2).ok()?; // item_id
    r.read_id(3).ok()?; // left_id
    r.read_id(4).ok()?; // right_id
    r.read_u32(5).ok()?; // deleted_length
    if !r.has_subblock(6) {
        return None; // tombstoned glyph — no geometry, no text
    }
    r.read_subblock(6, |sub| {
        let item_type = sub.stream.read_u8()?;
        if item_type != 0x01 {
            return Err(crate::error::Error::V6Format(format!(
                "SceneGlyphItem value subblock has item_type 0x{item_type:02X}, expected 0x01"
            )));
        }
        // start / length / color all precede the text and are all Byte4
        // ints; start and length are optional (dropped since fw 3.6).
        if sub.has_tag(2, TagType::Byte4) {
            sub.read_u32(2)?;
        }
        if sub.has_tag(3, TagType::Byte4) {
            sub.read_u32(3)?;
        }
        if sub.has_tag(4, TagType::Byte4) {
            sub.read_u32(4)?;
        }
        sub.read_string(5)
    })
    .ok()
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
    render_page_pixmap(blocks)?
        .encode_png()
        .map_err(|e| crate::error::Error::Convert(format!("png encode: {e}")))
}

/// Render a whole page (strokes + typed text) to the pixmap used by OCR helpers.
/// Oversized pages scale to fit the raster cap, preserving the whole canvas;
/// pages requiring a scale below 0.35 are refused.
pub fn render_page_pixmap(blocks: &[Block]) -> Result<tiny_skia::Pixmap> {
    let plan = crate::render::LayoutPlan::new(blocks, crate::render::SvgOptions::default());
    let (_, _, width, height) = plan.viewport;
    // Decide against the cheap layout viewport, not the parsed SVG: emitting
    // and parsing is what costs minutes on a page this tall. See
    // `reject_unfittable_viewport`.
    crate::raster::reject_unfittable_viewport(width, height)?;
    crate::raster::svg_to_pixmap_fit(&plan.to_svg())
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

    // Display order via character-level left/right CRDT links. Dangling
    // links can be legitimate after firmware purges old tombstone spans,
    // so the resolver retains and topologically orders those fragments.
    let ordered = order_items_by_links(&rt.items);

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
        // deleted_length > 0 = the item's whole span is deleted. Newer
        // firmware retains the deleted string in the item for undo, so an
        // un-skipped tombstone resurrects deleted text (seen live
        // 2026-07-16: deleted typed text reappearing in extraction AND
        // the rendered page image).
        if item.deleted_length > 0 {
            continue;
        }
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
            let id = text_char_id(item.item_id, offset);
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

/// At `part2 == u64::MAX`, saturation gives every char in the run the same CrdtId.
/// Downstream dedup and cutout hashing key off these ids, so collisions drop chars,
/// not reorder them. If observed in the wild, fail the parse rather than saturate.
fn text_char_id(base: CrdtId, offset: usize) -> CrdtId {
    CrdtId {
        part1: base.part1,
        part2: base.part2.saturating_add(offset as u64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v6::blocks::{Line, Point, SceneLineItemBlock, TextItem};
    use crate::v6::markdown::markdown_to_root_text;
    use crate::v6::stream::LwwValue;
    use crate::v6::writer::TaggedWriter;

    fn text_block(rt: RootTextBlock) -> Vec<Block> {
        vec![Block::RootText(rt)]
    }

    /// Build a `SceneGlyphItem` (0x03) block carrying `text`, stashed as
    /// `Block::Raw` exactly the way the v6 parser leaves it. Mirrors
    /// rmscene's `glyph_range_to_stream` for the fields we read.
    fn glyph_block(text: &str) -> Block {
        let mut w = TaggedWriter::new();
        w.write_id(1, CrdtId::ZERO); // parent_id
        w.write_id(2, CrdtId::ZERO); // item_id
        w.write_id(3, CrdtId::ZERO); // left_id
        w.write_id(4, CrdtId::ZERO); // right_id
        w.write_u32_tagged(5, 0); // deleted_length
        w.write_subblock(6, |w| {
            w.write_raw_u8(0x01); // item_type = glyph
            w.write_u32_tagged(4, 0); // color
            w.write_string(5, text)?; // the highlighted text
            Ok(())
        })
        .unwrap();
        Block::Raw {
            block_type: 0x03,
            min_version: 0,
            current_version: 0,
            payload: w.into_bytes(),
        }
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
    fn render_page_pixmap_fits_an_extended_canvas() {
        let blocks = vec![stroke_block(vec![(-700.0, 100.0), (700.0, 39500.0)])];
        let svg = crate::render::to_svg(&blocks, &crate::render::SvgOptions::default());
        assert!(crate::raster::svg_to_pixmap(&svg).is_err());
        let page = render_page_pixmap(&blocks).expect("fit a roughly 64M px real stroke page");
        assert!(page.width() < 1620 && page.height() < 39508);
        assert!(page.width() as u64 * page.height() as u64 <= 32_000_000);
        assert!(page.data().chunks_exact(4).any(|px| px[0] < 200));
    }

    #[test]
    fn render_page_pixmap_refuses_an_unfittable_text_page_without_emitting_it() {
        // REM-194: a page whose typed-text layout runs hundreds of pages past
        // the page height is past the 0.35 fit floor, so the raster cap always
        // refused it — but only after usvg had shaped every glyph, which took
        // ~49s for 200k characters on a dev machine and far longer on the
        // container's fraction of a vCPU. The refusal has to come off the
        // layout viewport instead. 4k paragraphs of 60 chars is ~250k px tall.
        let md = (0..4_000)
            .map(|_| "x".repeat(60))
            .collect::<Vec<_>>()
            .join("\n\n");
        let blocks = text_block(markdown_to_root_text(&md));
        let plan = crate::render::LayoutPlan::new(&blocks, crate::render::SvgOptions::default());
        assert!(plan.viewport.3 > 200_000.0, "height {}", plan.viewport.3);
        drop(plan);

        let started = std::time::Instant::now();
        let error = render_page_pixmap(&blocks).expect_err("past the 0.35 fit floor");
        let elapsed = started.elapsed();
        assert!(
            matches!(
                crate::classify_raster_error(&error),
                crate::RasterErrorClass::RasterTooLarge { .. }
            ),
            "{error}"
        );
        // Two orders of magnitude under the pre-fix cost, so this fails only
        // if the decision moves back behind SVG emission, never on load.
        assert!(elapsed.as_secs() < 5, "refused in {elapsed:?}");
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
    fn deleted_text_items_never_resurrect() {
        // Newer firmware keeps the deleted string in the tombstoned item
        // (deleted_length > 0) instead of blanking it. The dead item must
        // contribute nothing — with or without a residual value.
        let mut rt = markdown_to_root_text("alive text");
        let base = rt.items.last().expect("run item").item_id;
        rt.items.push(TextItem {
            item_id: CrdtId { part1: base.part1, part2: base.part2 + 1000 },
            left_id: base,
            right_id: CrdtId::ZERO,
            deleted_length: 10,
            value: TextItemValue::Run("ghost text".to_string()),
        });
        let got = page_to_markdown(&text_block(rt)).expect("typed text present");
        assert_eq!(got, "alive text");
        assert!(!got.contains("ghost"));
    }

    #[test]
    fn round_trips_single_paragraph() {
        let blocks = text_block(markdown_to_root_text("just a plain line"));
        assert_eq!(page_to_markdown(&blocks).as_deref(), Some("just a plain line"));
    }

    #[test]
    fn text_run_ids_saturate_at_u64_max() {
        let id = CrdtId { part1: 1, part2: u64::MAX };
        assert_eq!(text_char_id(id, 0), id);
        assert_eq!(text_char_id(id, 1), id);
        assert_eq!(text_char_id(id, 2), id);
        assert_eq!(
            text_char_id(CrdtId { part1: 1, part2: 10 }, 2),
            CrdtId { part1: 1, part2: 12 }
        );
    }

    #[test]
    fn last_root_text_block_wins() {
        let blocks = vec![
            Block::RootText(markdown_to_root_text("stale text")),
            Block::RootText(markdown_to_root_text("current text")),
        ];
        assert_eq!(page_to_markdown(&blocks).as_deref(), Some("current text"));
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
    fn glyph_text_extracts_imported_document_text() {
        // An imported PDF/EPUB page: text lives in glyph ranges, no
        // RootText, no strokes. Before glyph folding this read back as
        // None (text-less) even though the page is full of text.
        let page = vec![
            glyph_block("The reMarkable uses electronic paper"),
            glyph_block("Codex is based on Linux."),
        ];
        assert_eq!(
            page_to_markdown(&page).as_deref(),
            Some("The reMarkable uses electronic paper\n\nCodex is based on Linux.")
        );
        // Glyph text is not ink — it's extractable, so no PNG/OCR needed.
        assert!(!page_has_ink(&page));
        assert_eq!(page_kind(&page), PageKind::Typed);
    }

    #[test]
    fn glyph_text_folds_after_typed_text_when_both_present() {
        let mut page = text_block(markdown_to_root_text("typed body"));
        page.push(glyph_block("a highlight"));
        assert_eq!(
            page_to_markdown(&page).as_deref(),
            Some("typed body\n\na highlight")
        );
    }

    #[test]
    fn blank_and_tombstoned_glyphs_do_not_produce_text() {
        // Whitespace-only glyph → ignored.
        assert_eq!(page_to_markdown(&[glyph_block("   ")]), None);
        // Tombstoned glyph: framing present but no value subblock (tag 6).
        let mut w = TaggedWriter::new();
        w.write_id(1, CrdtId::ZERO);
        w.write_id(2, CrdtId::ZERO);
        w.write_id(3, CrdtId::ZERO);
        w.write_id(4, CrdtId::ZERO);
        w.write_u32_tagged(5, 1);
        let tombstone = Block::Raw {
            block_type: 0x03,
            min_version: 0,
            current_version: 0,
            payload: w.into_bytes(),
        };
        assert_eq!(page_to_markdown(&[tombstone]), None);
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
        PageContent { page_no, hash: format!("h{page_no}"), blocks, modified_ms: None, parse_failed: false }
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

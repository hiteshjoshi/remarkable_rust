//! SVG rendering for the typed-text layer of a v6 page.
//!
//! Emits native `<text>` elements (not `<foreignObject>`/HTML), so the
//! output rasterizes correctly under librsvg/resvg/Chromium alike. The
//! tradeoff is we do line wrapping ourselves rather than letting the
//! browser do it — but we control the metrics so the wrapped output is
//! deterministic and reproducible.
//!
//! Coordinate system: text is positioned at `RootTextBlock.pos_x` /
//! `pos_y` in the same scene-unit space as the strokes. By emitting it
//! alongside the polylines in [`super::svg::to_svg`] we get correct
//! relative positioning for free.
//!
//! What we model and what we don't:
//! - ✓ Per-paragraph styling (heading / plain / bold / bullet / checkbox)
//! - ✓ Soft-wrapping inside `RootTextBlock.width`
//! - ✓ Paragraph-level line breaks via `\n`
//! - ✗ Inline format codes (bold/italic *within* a paragraph) — skipped
//!   for v1; the format-item placement rules are non-trivial and
//!   unformatted paragraphs are still readable
//! - ✗ Sub-pixel glyph shaping — character widths are estimated from
//!   a per-style constant. Long lines may wrap a word earlier or
//!   later than rM web's renderer would; layout still reads as the
//!   same paragraph.

use std::fmt::Write;

use crate::v6::blocks::{ParagraphStyle, RootTextBlock, TextItemValue};

/// Emit the typed text as a sequence of SVG `<text>` elements.
///
/// Vertical layout is the SAME model the stroke anchors use
/// ([`super::scene`]): paragraph `j` owns the band starting at
/// `pos_y + TEXT_TOP_Y + Σ_{i<j} line_height_for(style_i) × lines_i`.
/// Sharing that model is what keeps typed text under the ink the user
/// drew on it; a separate, tighter text layout (52 px pitch, every
/// paragraph after the first forced to Plain) drifted the text up
/// relative to the ink by ~1 line per section header.
///
/// Within its band, a paragraph's first baseline sits at
/// `anchor + line_height - PLAIN_LINE_HEIGHT` (rmc's convention: the
/// space before a paragraph is its own line height, so Plain baselines
/// land on the anchor itself). Calibrated on a 54-item pushed list with
/// 20 hand-drawn marks: every mark's centre sits 10 ± 3 units above its
/// line's anchor, i.e. on the x-height of a Plain baseline at the anchor.
///
/// Returns an empty string when no real text content is present.
pub fn render_typed_text(rt: &RootTextBlock) -> String {
    let paragraphs = build_paragraphs(rt);
    if paragraphs.iter().all(|p| p.text.trim().is_empty()) {
        return String::new();
    }

    let x = rt.pos_x as f32;
    let mut anchor_y = rt.pos_y as f32 + super::scene::TEXT_TOP_Y;
    let width = rt.width.max(200.0);
    let layout_width = super::scene::layout_width(rt);

    let mut out = String::with_capacity(2048);
    let _ = writeln!(
        out,
        r##"  <g font-family="'Charter', 'Bookerly', 'Georgia', serif" fill="#111">"##
    );

    for p in &paragraphs {
        anchor_y = emit_paragraph(&mut out, p, x, anchor_y, width, layout_width);
    }

    out.push_str("  </g>\n");
    out
}

/// Plain-style line height: the baseline reference every other style's
/// first-baseline offset is measured against.
const PLAIN_LINE_HEIGHT: f32 = 53.0;

// ─── Per-paragraph emission ──────────────────────────────────────────

/// Emits one paragraph whose band starts at `anchor_y`; returns the
/// next paragraph's anchor.
fn emit_paragraph(
    out: &mut String,
    p: &Paragraph,
    x: f32,
    anchor_y: f32,
    width: f32,
    layout_width: f32,
) -> f32 {
    use ParagraphStyle::*;

    let line_height = super::scene::line_height_for(p.style);
    let estimated_lines = super::scene::visual_lines_for(p.style, p.n_chars, layout_width);

    // Blank paragraphs still occupy one line on the device.
    if p.text.trim().is_empty() {
        return anchor_y + line_height * estimated_lines as f32;
    }

    let m = metrics_for(p.style);

    // Bullet / checkbox prefix lives in a separate `<text>` slightly
    // left of the text body so the wrap math doesn't have to subtract
    // its width on every line.
    let (prefix, indent) = match p.style {
        Bullet => (Some("•"), 24.0),
        Bullet2 => (Some("•"), 56.0),
        Checkbox => (Some("☐"), 24.0),
        CheckboxChecked => (Some("☑"), 24.0),
        _ => (None, 0.0),
    };

    let body_x = x + indent;
    let body_width = width - indent;
    let lines = wrap_lines(&p.text, body_width, m.char_width);
    let first_baseline = anchor_y + line_height - PLAIN_LINE_HEIGHT;

    if let Some(glyph) = prefix {
        let _ = writeln!(
            out,
            r#"    <text x="{x:.0}" y="{by:.0}" font-size="{fs:.0}">{glyph}</text>"#,
            x = x + indent - 18.0,
            by = first_baseline,
            fs = m.font_size,
            glyph = escape_xml(glyph),
        );
    }

    let weight_attr = if m.bold { r#" font-weight="700""# } else { "" };
    for (i, line) in lines.iter().enumerate() {
        let _ = writeln!(
            out,
            r#"    <text x="{x:.0}" y="{by:.0}" font-size="{fs:.0}"{w}>{txt}</text>"#,
            x = body_x,
            by = first_baseline + line_height * i as f32,
            fs = m.font_size,
            w = weight_attr,
            txt = escape_xml(line),
        );
    }

    // Advance by the anchor model's line count so later paragraphs stay
    // on the same Y the stroke anchors use. If our word wrap needed more
    // lines than the estimate, take those too rather than overprint.
    anchor_y + line_height * estimated_lines.max(lines.len()) as f32
}

// ─── Style → metrics table ───────────────────────────────────────────

struct Metrics {
    font_size: f32,
    /// Average glyph width at the chosen font size. Approximation —
    /// good enough for wrap decisions but won't match exact shaping.
    char_width: f32,
    bold: bool,
}

fn metrics_for(style: ParagraphStyle) -> Metrics {
    use ParagraphStyle::*;
    match style {
        Heading => Metrics {
            font_size: 60.0,
            char_width: 32.0,
            bold: true,
        },
        Bold => Metrics {
            font_size: 32.0,
            char_width: 18.0,
            bold: true,
        },
        Bullet | Bullet2 | Checkbox | CheckboxChecked | Plain | Basic => Metrics {
            font_size: 28.0,
            char_width: 15.0,
            bold: false,
        },
    }
}

// ─── Line wrapping ───────────────────────────────────────────────────

/// Greedy word-wrap. Splits on whitespace; if a single token is longer
/// than the width budget we still emit it (better an overflowing line
/// than a dropped word).
fn wrap_lines(text: &str, width: f32, char_width: f32) -> Vec<String> {
    let max_chars = (width / char_width).floor().max(8.0) as usize;
    let mut out = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        if current.is_empty() {
            current.push_str(word);
        } else if current.len() + 1 + word.len() <= max_chars {
            current.push(' ');
            current.push_str(word);
        } else {
            out.push(std::mem::take(&mut current));
            current.push_str(word);
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    if out.is_empty() {
        // Whitespace-only paragraph — preserve a blank line.
        out.push(String::new());
    }
    out
}

// ─── Paragraph extraction ────────────────────────────────────────────

/// Owned-content paragraph. Earlier versions kept a `&'a str` slice
/// into a temporary `String`, dodging the borrow checker by leaking
/// the buffer via `Box::leak`. That worked but leaked the doc's full
/// typed-text length on every `to_svg` call — a server rendering N
/// docs over its lifetime accumulated N leaks. Owning the substring
/// per-paragraph is bounded and predictable.
struct Paragraph {
    style: ParagraphStyle,
    text: String,
    /// Live characters including the closing `\n` — the count the
    /// anchor model's wrap estimate uses.
    n_chars: usize,
}

fn build_paragraphs(rt: &RootTextBlock) -> Vec<Paragraph> {
    use crate::v6::stream::CrdtId;
    use std::collections::HashMap;

    let styles: HashMap<_, _> = rt
        .styles
        .iter()
        .map(|(id, lww)| (*id, lww.value))
        .collect();

    // Walk the CRDT sequence in text-display order via left/right
    // links — sort-by-clock scrambles text that's been edited in the
    // middle of a paragraph. The shared walker lives in
    // [`super::scene::order_items_by_links`]; only explicit tombstones
    // are skipped here (deleted_length > 0 marks the span deleted; newer
    // firmware may keep the original string, so never trust it).
    let ordered: Vec<_> = super::scene::order_items_by_links(&rt.items)
        .into_iter()
        .filter(|it| it.deleted_length == 0 && matches!(it.value, TextItemValue::Run(_)))
        .collect();

    // Paragraph styles are keyed by the CrdtId of the `\n` that CLOSES
    // the previous paragraph (paragraph 0 keys at (0, 0)). That's what
    // the device writes (see the Bold_Heading_Bullet_Normal fixture),
    // what markdown_to_root_text writes, and what render::scene reads.
    // Looking up the first character AFTER the newline instead (the old
    // behaviour here) missed every key, so every paragraph past the
    // first rendered as Plain while the tablet drew headers/bullets at
    // their real heights. The after-newline id is kept only as a
    // fallback; the two key spaces can't collide.
    let mut out: Vec<Paragraph> = Vec::new();
    let mut current = Paragraph {
        style: styles.get(&CrdtId::ZERO).copied().unwrap_or(ParagraphStyle::Plain),
        text: String::new(),
        n_chars: 0,
    };
    let mut pending_newline: Option<CrdtId> = None;

    for item in &ordered {
        let TextItemValue::Run(text) = &item.value else {
            continue;
        };
        for (offset, ch) in text.chars().enumerate() {
            let id = CrdtId {
                part1: item.item_id.part1,
                part2: item.item_id.part2 + offset as u64,
            };
            if let Some(nl) = pending_newline.take() {
                let style = styles
                    .get(&nl)
                    .or_else(|| styles.get(&id))
                    .copied()
                    .unwrap_or(ParagraphStyle::Plain);
                out.push(std::mem::replace(
                    &mut current,
                    Paragraph {
                        style,
                        text: String::new(),
                        n_chars: 0,
                    },
                ));
            }
            current.n_chars += 1;
            if ch == '\n' {
                pending_newline = Some(id);
            } else {
                current.text.push(ch);
            }
        }
    }
    // A trailing `\n` closes the last paragraph without opening a new
    // one (matches render::scene, which only counts non-empty tails).
    if current.n_chars > 0 {
        out.push(current);
    }
    for p in &mut out {
        // Some rM-editor outputs include a Unicode LINE-SEPARATOR
        // (U+2028) right before the `\n`. Strip it so the visible text
        // doesn't carry a phantom whitespace control character.
        if p.text.ends_with('\u{2028}') {
            p.text.truncate(p.text.len() - '\u{2028}'.len_utf8());
        }
    }
    out
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod alignment_tests {
    use crate::render::{to_svg, SvgOptions};
    use crate::v6::blocks::{Line, Point, SceneLineItemBlock};
    use crate::v6::{Block, CrdtId};

    /// Centres (scene Y) of the 20 hand-drawn X marks on a real pushed
    /// 54-item list (paginate:false), measured from the production render.
    /// Stroke positions don't depend on the text layer, so these are the
    /// tablet's positions; only the typed text moved with this fix.
    const MARK_Y: [f32; 20] = [
        960.5, 1166.5, 1399.5, 1636.0, 1688.0, 1978.5, 2030.5, 2133.0, 2292.0, 2915.5, 3695.5,
        3749.0, 3800.0, 3936.5, 4062.0, 4115.0, 4168.0, 4225.0, 4506.0, 4558.5,
    ];
    /// The numbered item each mark was drawn on.
    const MARKED_ITEMS: [u32; 20] = [
        1, 5, 8, 11, 12, 16, 17, 19, 22, 30, 42, 43, 44, 45, 46, 47, 48, 49, 53, 54,
    ];

    /// Same paragraph structure as the real page (placeholder text): a
    /// wrapping `#` title, two `##` groups, eleven `###` sections, three
    /// plain lines and 54 single-line numbered items.
    fn list_markdown() -> String {
        let groups = [0usize, 32];
        let sections = [1usize, 5, 11, 15, 20, 33, 45, 53, 57, 59, 64];
        let mut md = String::from("# Placeholder list - Weekday 8th xx\n\n");
        let mut item = 0;
        for j in 0..70 {
            if groups.contains(&j) {
                md += &format!("## Group {j}\n\n");
            } else if sections.contains(&j) {
                md += &format!("### Section {j}\n\n");
            } else if (2..=4).contains(&j) {
                md += &format!("Plain line {j}\n\n");
            } else {
                item += 1;
                md += &format!("○ {item}. Placeholder task {item}\n\n");
            }
        }
        md
    }

    fn mark(id: u64, y: f32) -> Block {
        let pt = |x: f32, y: f32| Point {
            x,
            y,
            speed: 0.0,
            direction: 0.0,
            width: 4.0,
            pressure: 0.0,
        };
        Block::SceneLineItem(SceneLineItemBlock {
            min_version: 2,
            current_version: 2,
            parent_id: CrdtId::ZERO,
            item_id: CrdtId { part1: 9, part2: id },
            left_id: CrdtId::ZERO,
            right_id: CrdtId::ZERO,
            deleted_length: 0,
            line: Some(Line {
                tool: 15,
                color: 0,
                thickness_scale: 2.0,
                starting_length: 0.0,
                points: vec![pt(-476.0, y - 20.0), pt(-440.0, y + 20.0)],
                timestamp: CrdtId::ZERO,
                move_id: None,
                color_rgba: None,
                extra_value_data: Vec::new(),
            }),
            raw_payload: Vec::new(),
            extra_data: Vec::new(),
        })
    }

    /// `(item number, baseline)` for every numbered item in the SVG.
    fn item_baselines(svg: &str) -> Vec<(u32, f32)> {
        svg.lines()
            .filter_map(|l| {
                let y: f32 = l.split(" y=\"").nth(1)?.split('"').next()?.parse().ok()?;
                let body = l.split('>').nth(1)?.split('<').next()?;
                let n = body.strip_prefix("○ ")?.split('.').next()?.parse().ok()?;
                Some((n, y))
            })
            .collect()
    }

    #[test]
    fn hand_marks_land_on_the_items_they_were_drawn_on() {
        let mut blocks =
            crate::v6::page::build_page(&list_markdown(), &crate::v6::page::PageOptions::default());
        for (i, y) in MARK_Y.iter().enumerate() {
            blocks.push(mark(100 + i as u64, *y));
        }
        let svg = to_svg(&blocks, &SvgOptions::default());
        let items = item_baselines(&svg);
        assert_eq!(items.len(), 54, "all 54 items rendered");

        // A mark drawn over a line's leading glyphs centres on its
        // x-height, ~10 units above the baseline.
        for (&y, &want) in MARK_Y.iter().zip(MARKED_ITEMS.iter()) {
            let &(got, baseline) = items
                .iter()
                .min_by(|a, b| (a.1 - 10.0 - y).abs().total_cmp(&(b.1 - 10.0 - y).abs()))
                .unwrap();
            assert_eq!(got, want, "mark at y={y} landed on item {got}, drawn on {want}");
            assert!(
                (baseline - 10.0 - y).abs() <= 20.0,
                "mark at y={y} is {:.0} units off item {want}'s line",
                baseline - 10.0 - y
            );
        }

        // The page must grow to keep the last line of text.
        let last = items.iter().map(|i| i.1).fold(0.0, f32::max);
        let height: f32 = svg
            .split("height=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .and_then(|s| s.parse().ok())
            .unwrap();
        assert!(height > last + 10.0, "page height {height} clips text ending at {last}");
    }

    #[test]
    fn paragraph_styles_key_on_the_closing_newline() {
        // Device-written notebook: styles keyed at each paragraph's
        // preceding `\n`. Bold / Heading / Bullet must survive into the
        // render rather than collapsing to Plain.
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tools/v6-samples/Bold_Heading_Bullet_Normal.rm");
        let blocks = crate::v6::parse(&std::fs::read(path).unwrap()).unwrap();
        let rt = crate::v6::blocks::latest_root_text(&blocks).unwrap();
        let styles: Vec<_> = super::build_paragraphs(rt).iter().map(|p| p.style).collect();
        use crate::v6::blocks::ParagraphStyle::*;
        assert_eq!(styles, vec![Bold, Heading, Bullet, Plain]);

        // Pushed markdown: `###` renders bold at 32, bullets get a glyph.
        let rt = crate::v6::markdown::markdown_to_root_text("# T\n\n### Section\n\nbody\n\n- item\n");
        let svg = super::render_typed_text(&rt);
        assert!(svg.contains(r#"font-size="32" font-weight="700">Section<"#), "{svg}");
        assert!(svg.contains(">•<"), "{svg}");
    }
}

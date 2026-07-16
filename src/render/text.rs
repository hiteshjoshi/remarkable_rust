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
//!     for v1; the format-item placement rules are non-trivial and
//!     unformatted paragraphs are still readable
//! - ✗ Sub-pixel glyph shaping — character widths are estimated from
//!     a per-style constant. Long lines may wrap a word earlier or
//!     later than rM web's renderer would; layout still reads as the
//!     same paragraph.

use std::fmt::Write;

use crate::v6::blocks::{ParagraphStyle, RootTextBlock, TextItemValue};

/// Emit the typed text as a sequence of SVG `<text>` elements,
/// positioned starting at `RootTextBlock.pos_x` / `pos_y + TEXT_TOP_Y`.
/// Returns an empty string when no real text content is present.
pub fn render_typed_text(rt: &RootTextBlock) -> String {
    let paragraphs = build_paragraphs(rt);
    if paragraphs.iter().all(|p| p.text.trim().is_empty()) {
        return String::new();
    }

    let x = rt.pos_x as f32;
    let mut y = rt.pos_y as f32 + super::scene::TEXT_TOP_Y;
    let width = rt.width.max(200.0);

    let mut out = String::with_capacity(2048);
    let _ = writeln!(
        out,
        r##"  <g font-family="'Charter', 'Bookerly', 'Georgia', serif" fill="#111">"##
    );

    for p in &paragraphs {
        y = emit_paragraph(&mut out, p, x, y, width);
    }

    out.push_str("  </g>\n");
    out
}

// ─── Per-paragraph emission ──────────────────────────────────────────

/// Returns the new running Y after the paragraph (and its trailing
/// spacing) is emitted.
fn emit_paragraph(
    out: &mut String,
    p: &Paragraph,
    x: f32,
    y: f32,
    width: f32,
) -> f32 {
    use ParagraphStyle::*;

    // Blank paragraphs become a vertical spacer.
    if p.text.trim().is_empty() {
        return y + 24.0;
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

    // Vertical advance before this paragraph — Headings get more
    // breathing room above, body paragraphs a little, bullets none.
    let mut cursor_y = y + m.space_before;

    let body_x = x + indent;
    let body_width = width - indent;
    let lines = wrap_lines(&p.text, body_width, m.char_width);

    if let (Some(glyph), Some(first_line)) = (prefix, lines.first()) {
        // First-line baseline. The prefix sits at the same baseline as
        // the first body line.
        let baseline = cursor_y + m.font_size;
        let _ = writeln!(
            out,
            r#"    <text x="{x:.0}" y="{by:.0}" font-size="{fs:.0}">{glyph}</text>"#,
            x = x + indent - 18.0,
            by = baseline,
            fs = m.font_size,
            glyph = escape_xml(glyph),
        );
        let _ = first_line; // unused beyond shape
    }

    for line in &lines {
        let baseline = cursor_y + m.font_size;
        let weight_attr = if m.bold { r#" font-weight="700""# } else { "" };
        let style_attr = if m.italic { r#" font-style="italic""# } else { "" };
        let _ = writeln!(
            out,
            r#"    <text x="{x:.0}" y="{by:.0}" font-size="{fs:.0}"{w}{s}>{txt}</text>"#,
            x = body_x,
            by = baseline,
            fs = m.font_size,
            w = weight_attr,
            s = style_attr,
            txt = escape_xml(line),
        );
        cursor_y += m.line_height;
    }

    cursor_y + m.space_after
}

// ─── Style → metrics table ───────────────────────────────────────────

struct Metrics {
    font_size: f32,
    line_height: f32,
    /// Average glyph width at the chosen font size. Approximation —
    /// good enough for wrap decisions but won't match exact shaping.
    char_width: f32,
    bold: bool,
    italic: bool,
    space_before: f32,
    space_after: f32,
}

fn metrics_for(style: ParagraphStyle) -> Metrics {
    use ParagraphStyle::*;
    match style {
        Heading => Metrics {
            font_size: 60.0,
            line_height: 68.0,
            char_width: 32.0,
            bold: true,
            italic: false,
            space_before: 30.0,
            space_after: 12.0,
        },
        Bold => Metrics {
            font_size: 32.0,
            line_height: 40.0,
            char_width: 18.0,
            bold: true,
            italic: false,
            space_before: 14.0,
            space_after: 6.0,
        },
        Bullet | Bullet2 | Checkbox | CheckboxChecked => Metrics {
            font_size: 28.0,
            line_height: 36.0,
            char_width: 15.0,
            bold: false,
            italic: false,
            space_before: 4.0,
            space_after: 4.0,
        },
        Plain | Basic => Metrics {
            font_size: 28.0,
            line_height: 36.0,
            char_width: 15.0,
            bold: false,
            italic: false,
            space_before: 10.0,
            space_after: 6.0,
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
}

fn build_paragraphs(rt: &RootTextBlock) -> Vec<Paragraph> {
    use std::collections::HashMap;

    let styles: HashMap<_, _> = rt
        .styles
        .iter()
        .map(|(id, lww)| (*id, lww.value))
        .collect();

    // Walk the CRDT sequence in text-display order via left/right
    // links — sort-by-clock scrambles text that's been edited in the
    // middle of a paragraph. The shared walker lives in
    // [`super::scene::order_items_by_links`].
    // NOTE (REM-68 follow-up): real files carry live-marked runs linked at
    // CHAR granularity (left ids pointing inside other items' id spans,
    // sometimes at fully purged spans). Until the walker resolves char-level
    // links, dropping "orphans" here can hide legitimate text, so display
    // keeps the with-orphans walk; only explicit tombstones are skipped.
    let ordered: Vec<_> = super::scene::order_items_by_links(&rt.items)
        .into_iter()
        // deleted_length > 0 marks the item's span deleted; newer firmware
        // may keep the original string in the item, so never trust it.
        .filter(|it| it.deleted_length == 0 && matches!(it.value, TextItemValue::Run(_)))
        .collect();

    // Concatenate every Run's text into one buffer while tracking
    // where each paragraph's style transition begins. Then slice the
    // buffer into per-paragraph owned strings.
    let mut flat = String::new();
    let mut style_ranges: Vec<(usize, ParagraphStyle)> = Vec::new();
    let mut current_style = styles
        .get(&crate::v6::stream::CrdtId::ZERO)
        .copied()
        .unwrap_or(ParagraphStyle::Plain);
    let mut new_paragraph = false; // first paragraph already initialized
    style_ranges.push((0, current_style));

    for item in &ordered {
        let text = match &item.value {
            TextItemValue::Run(s) => s,
            TextItemValue::Format(_) => continue,
        };
        for (offset, ch) in text.chars().enumerate() {
            if new_paragraph {
                let id = crate::v6::stream::CrdtId {
                    part1: item.item_id.part1,
                    part2: item.item_id.part2 + offset as u64,
                };
                // Reset to Plain and override only if styled — same
                // reasoning as in render::scene. Absent map entry
                // means Plain, not "inherit from above paragraph."
                current_style = styles
                    .get(&id)
                    .copied()
                    .unwrap_or(ParagraphStyle::Plain);
                style_ranges.push((flat.len(), current_style));
                new_paragraph = false;
            }
            if ch == '\n' {
                new_paragraph = true;
            }
            flat.push(ch);
        }
    }

    let mut out: Vec<Paragraph> = Vec::new();
    let mut idx = 0usize;
    let mut style_iter = style_ranges.into_iter().peekable();
    let mut current_para_style = ParagraphStyle::Plain;
    while idx < flat.len() {
        // Advance the style cursor to whichever range applies at idx.
        while let Some(&(next_start, s)) = style_iter.peek() {
            if next_start <= idx {
                current_para_style = s;
                style_iter.next();
            } else {
                break;
            }
        }
        let end = match flat[idx..].find('\n') {
            Some(rel) => idx + rel + 1,
            None => flat.len(),
        };
        let display_end = if end > idx && flat.as_bytes()[end - 1] == b'\n' {
            end - 1
        } else {
            end
        };
        let mut display_slice = &flat[idx..display_end];
        // Some rM-editor outputs include a Unicode LINE-SEPARATOR
        // (U+2028) right before the `\n`. Strip it so the visible
        // text doesn't carry a phantom whitespace control character.
        if display_slice.ends_with('\u{2028}') {
            display_slice = &display_slice[..display_slice.len() - "\u{2028}".len()];
        }
        out.push(Paragraph {
            style: current_para_style,
            text: display_slice.to_owned(),
        });
        idx = end;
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

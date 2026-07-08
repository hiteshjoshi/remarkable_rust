//! Read-path regression: imported-document text (SceneGlyphItem / 0x03
//! glyph ranges) must surface through `page_to_markdown`.
//!
//! `Wikipedia_highlighted_p*.rm` are real on-device captures of an imported
//! web/PDF page with highlighted text. The text lives in glyph-range blocks,
//! not a RootTextBlock — the exact shape that used to read back as text-less.

use std::path::PathBuf;

use rr::v6;

fn samples_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tools/v6-samples")
}

#[test]
fn glyph_ranges_surface_as_text_not_empty() {
    let bytes = std::fs::read(samples_dir().join("Wikipedia_highlighted_p1.rm")).unwrap();
    let blocks = v6::parse(&bytes).expect("decode");

    // The page has no RootText and no strokes — glyph ranges only.
    assert!(
        !rr::page_has_ink(&blocks),
        "glyph-only page must not be flagged as ink"
    );

    let md = rr::page_to_markdown(&blocks).expect("imported text must be extracted, not None");
    assert!(
        md.contains("electronic paper"),
        "expected highlighted text in extraction, got: {md:?}"
    );
    assert!(
        md.contains("Codex"),
        "expected all glyph ranges concatenated, got: {md:?}"
    );

    // Folds to a text-bearing page kind, not Empty.
    assert_eq!(rr::page_kind(&blocks), rr::PageKind::Typed);
}

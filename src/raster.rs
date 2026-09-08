//! SVG → PNG rasterization with system fonts.
//!
//! Used to convert structured visual elements (tables, diagrams) into PNGs
//! that the reMarkable EPUB→notebook converter actually renders. The
//! converter strips `<svg>` and flattens `<table>`/`<pre>`, but it does
//! pass embedded raster images through to the device unchanged.
//!
//! Implementation: `usvg` parses + lays out the SVG (including text using
//! the host's installed fonts), `resvg` rasterizes onto a `tiny-skia`
//! pixmap, which we encode to PNG. No system libraries — fully static.

use std::sync::{Arc, OnceLock};

use crate::error::{Error, Result};


// usvg re-exports its own `fontdb` so we route through it; otherwise we
// end up with two versions of the crate at link time and the types diverge.
type Fontdb = usvg::fontdb::Database;

static FONTDB: OnceLock<Arc<Fontdb>> = OnceLock::new();

fn fontdb() -> Arc<Fontdb> {
    FONTDB
        .get_or_init(|| {
            let mut db = Fontdb::new();
            db.load_system_fonts();
            // Generic-family resolution. We pick the FIRST font from each
            // list that the system actually has installed:
            //   - macOS / iOS dev machines: have Georgia / Helvetica / Menlo
            //   - Linux production containers: have DejaVu and/or Liberation
            //
            // Previously we set "serif" → "Georgia" unconditionally. On a
            // Linux container without Georgia, usvg would lay out zero
            // glyphs and tables rendered as empty cell grids on the tablet.
            //
            // `set_*_family` only accepts a single name, so we try a small
            // ordered list and use whichever the loaded fontdb knows about.
            set_first_available(
                &mut db,
                FamilyKind::Serif,
                &["Georgia", "Liberation Serif", "DejaVu Serif", "Times New Roman"],
            );
            set_first_available(
                &mut db,
                FamilyKind::SansSerif,
                &["Helvetica", "Liberation Sans", "DejaVu Sans", "Arial"],
            );
            set_first_available(
                &mut db,
                FamilyKind::Monospace,
                &["Menlo", "Liberation Mono", "DejaVu Sans Mono", "Courier New"],
            );
            Arc::new(db)
        })
        .clone()
}

enum FamilyKind {
    Serif,
    SansSerif,
    Monospace,
}

fn set_first_available(db: &mut Fontdb, kind: FamilyKind, candidates: &[&str]) {
    for name in candidates {
        let query = usvg::fontdb::Query {
            families: &[usvg::fontdb::Family::Name(name)],
            ..usvg::fontdb::Query::default()
        };
        if db.query(&query).is_some() {
            match kind {
                FamilyKind::Serif => db.set_serif_family(*name),
                FamilyKind::SansSerif => db.set_sans_serif_family(*name),
                FamilyKind::Monospace => db.set_monospace_family(*name),
            }
            return;
        }
    }
    // No candidate matched — leave usvg's default. Logs at warn level so
    // ops can see this on first request after a deploy.
    tracing::warn!(
        candidates = ?candidates,
        "no candidate font found for {}; usvg fallback will be used",
        match kind {
            FamilyKind::Serif => "serif",
            FamilyKind::SansSerif => "sans-serif",
            FamilyKind::Monospace => "monospace",
        }
    );
}

/// Rasterize an SVG string to a pixmap. Returns an error if the SVG fails
/// to parse or if pixmap allocation fails (e.g. zero-sized).
pub fn svg_to_pixmap(svg: &str) -> Result<tiny_skia::Pixmap> {
    let opt = usvg::Options {
        fontdb: fontdb(),
        ..usvg::Options::default()
    };

    let tree =
        usvg::Tree::from_str(svg, &opt).map_err(|e| Error::Convert(format!("svg parse: {e}")))?;

    let size = tree.size().to_int_size();
    let (w, h) = (size.width(), size.height());
    if w == 0 || h == 0 {
        return Err(Error::Convert("svg has zero dimension".into()));
    }
    // Refuse a pathological raster BEFORE allocating it. A pixmap costs
    // w*h*4 bytes and is then filled and rendered into; a page whose
    // geometry blows the bounding box out (extreme stroke coordinates, a
    // corrupt block) can ask for hundreds of MB and take the whole
    // container down mid-request — the caller sees "Container suddenly
    // disconnected", which is a crash, not a timeout, so it earns no
    // fetch strike and retries forever. Pixmap::new only returns None
    // when the allocation itself fails, which is far past the point the
    // container has already died. A reMarkable page is ~1404x1872 (2.6M
    // px); Paper Pro ~3.5M. 32M px (128 MB) is ~9x the largest real page
    // — comfortably clear of anything legitimate.
    const MAX_RASTER_PIXELS: u64 = 32_000_000;
    let pixels = w as u64 * h as u64;
    if pixels > MAX_RASTER_PIXELS {
        return Err(Error::Convert(format!(
            "raster too large: {w}x{h} = {pixels} px exceeds {MAX_RASTER_PIXELS}"
        )));
    }
    let mut pixmap = tiny_skia::Pixmap::new(w, h)
        .ok_or_else(|| Error::Convert(format!("pixmap alloc {w}×{h}")))?;
    pixmap.fill(tiny_skia::Color::WHITE);
    resvg::render(&tree, tiny_skia::Transform::default(), &mut pixmap.as_mut());
    Ok(pixmap)
}

/// Rasterize a vertically cropped view of an SVG without allocating the
/// SVG's full-height pixmap. `crop_y` is an integer pixel offset in the
/// already-scaled SVG viewport, which keeps overlapping band rows identical.
pub fn svg_to_pixmap_band(
    svg: &str,
    width: u32,
    height: u32,
    crop_y: u32,
) -> Result<tiny_skia::Pixmap> {
    if width == 0 || height == 0 {
        return Err(Error::Convert("band svg has zero dimension".into()));
    }
    let opt = usvg::Options {
        fontdb: fontdb(),
        ..usvg::Options::default()
    };
    let tree =
        usvg::Tree::from_str(svg, &opt).map_err(|e| Error::Convert(format!("svg parse: {e}")))?;
    let mut pixmap = tiny_skia::Pixmap::new(width, height)
        .ok_or_else(|| Error::Convert(format!("band pixmap alloc {width}×{height}")))?;
    pixmap.fill(tiny_skia::Color::WHITE);
    let translate_y = -(crop_y as f32);
    resvg::render(
        &tree,
        tiny_skia::Transform::from_translate(0.0, translate_y),
        &mut pixmap.as_mut(),
    );
    Ok(pixmap)
}

/// Copy a contiguous row range from a pixmap into a tightly packed RGBA buffer.
pub fn pixmap_rows(pixmap: &tiny_skia::Pixmap, first_row: u32, row_count: u32) -> Result<Vec<u8>> {
    let row_bytes = pixmap.width() as usize * 4;
    let start = first_row as usize * row_bytes;
    let len = row_count as usize * row_bytes;
    pixmap
        .data()
        .get(start..start.saturating_add(len))
        .map(ToOwned::to_owned)
        .ok_or_else(|| Error::Convert("pixmap row range out of bounds".into()))
}

/// Encode a tightly packed RGBA page buffer as PNG.
pub fn rgba_to_png(rgba: Vec<u8>, width: u32, height: u32) -> Result<Vec<u8>> {
    let size = tiny_skia::IntSize::from_wh(width, height)
        .ok_or_else(|| Error::Convert("rgba page has zero dimension".into()))?;
    tiny_skia::Pixmap::from_vec(rgba, size)
        .ok_or_else(|| Error::Convert("rgba page buffer has the wrong length".into()))?
        .encode_png()
        .map_err(|e| Error::Convert(format!("page png encode: {e}")))
}

/// Rasterize an SVG string to PNG bytes.
pub fn svg_to_png(svg: &str) -> Result<Vec<u8>> {
    svg_to_pixmap(svg)?
        .encode_png()
        .map_err(|e| Error::Convert(format!("png encode: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rasterizes_simple_rectangle() {
        // Pure shapes — no text, no fonts needed.
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10" viewBox="0 0 10 10">
            <rect x="0" y="0" width="10" height="10" fill="black"/>
        </svg>"#;
        let png = svg_to_png(svg).expect("rasterize");
        assert!(!png.is_empty());
        assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n", "must be a PNG");
    }

    /// Regression for the "empty table cells" bug: the SVG referenced
    /// a font (Georgia) that wasn't installed in the production Linux
    /// container, so usvg laid out zero glyphs and the rasterized
    /// table came back as a grid with no text. This test reproduces
    /// the path that breaks — rasterize an SVG with a `<text>`
    /// element and count non-white pixels in the output. If the text
    /// rendered, there will be many dark pixels; if it didn't, the
    /// output is solid white and we fail loudly.
    ///
    /// The test passes only if SOME serif-family font is resolvable.
    /// On a system with no fonts at all it would (correctly) fail.
    #[test]
    fn rasterizes_text_with_real_glyphs() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="60" viewBox="0 0 200 60" font-family="Georgia, 'Liberation Serif', 'DejaVu Serif', serif" font-size="28">
            <rect x="0" y="0" width="200" height="60" fill="white"/>
            <text x="10" y="40" fill="black">Hello</text>
        </svg>"#;
        let png = svg_to_png(svg).expect("rasterize text");

        // Decode the PNG back via tiny_skia (already in scope; saves us
        // pulling the `png` crate in as a direct dep for one test).
        let pixmap = tiny_skia::Pixmap::decode_png(&png).expect("decode png");
        let data = pixmap.data();
        let mut dark_pixels = 0usize;
        // Pixmap data is RGBA, 4 bytes per pixel. A "dark" pixel is any
        // whose red channel is meaningfully below 255 (white). 240
        // leaves room for anti-aliasing on the glyph edges.
        for px in data.chunks_exact(4) {
            if px[0] < 240 {
                dark_pixels += 1;
            }
        }

        // A 5-letter word at 28pt covers hundreds of dark pixels in a
        // 200×60 canvas. Anything under 50 means the text didn't draw.
        assert!(
            dark_pixels >= 50,
            "text rasterization produced {dark_pixels} dark pixels; \
             font fallback chain failed (no serif-family font resolvable). \
             Check raster::fontdb() and your system's installed fonts."
        );
    }

    #[test]
    fn an_extended_canvas_page_is_rejected_before_allocating() {
        // Real case: a user's daily log on reMarkable's extended canvas came
        // back 1822x69862 = 127M px, a 509 MB pixmap. Allocating and
        // rendering that killed the container mid-request, which reads as
        // "Container suddenly disconnected" — a crash, not a timeout, so it
        // earned no fetch strike and retried forever.
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="1822" height="69862" viewBox="0 0 1822 69862"></svg>"#;
        let err = svg_to_pixmap(svg).expect_err("a 127M px raster must be refused");
        let msg = format!("{err}");
        assert!(msg.contains("raster too large"), "got: {msg}");
    }

    #[test]
    fn an_ordinary_page_still_rasterizes() {
        // A standard reMarkable page (~2.6M px) must be unaffected.
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="1404" height="1872" viewBox="0 0 1404 1872"></svg>"#;
        let pixmap = svg_to_pixmap(svg).expect("a normal page must still render");
        assert_eq!((pixmap.width(), pixmap.height()), (1404, 1872));
    }
}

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


// Refuse a pathological raster BEFORE allocating it: a pixmap costs w*h*4 bytes
// and is then filled and rendered into. Page geometry that blows the bounding
// box out (extreme stroke coordinates, a corrupt block, an extended-canvas page)
// can ask for hundreds of MB and take the whole container down mid-request.
// The caller sees "Container suddenly disconnected": a crash, not a timeout,
// so it earns no fetch strike and retries forever. Pixmap::new only returns None
// when the allocation itself fails, far past the point the container has died.
// A reMarkable page is ~1404x1872 (2.6M px), Paper Pro ~3.5M; 32M px (128 MB)
// is ~9x the largest real page.
const MAX_RASTER_PIXELS: u64 = 32_000_000;
// Oversized v1 pages are scaled down to fit the cap rather than refused, but below
// 0.35x handwriting is too small for OCR to read, so those still fail as raster_too_large.
const MIN_FIT_SCALE: f64 = 0.35;
const RASTER_ERR_SVG_PARSE: &str = "svg parse: ";
const RASTER_ERR_ZERO_DIMENSION: &str = "svg has zero dimension";
const RASTER_ERR_TOO_LARGE: &str = "raster too large: ";
const RASTER_ERR_PIXMAP_ALLOC: &str = "pixmap alloc ";

/// Safe, bounded classification of raster failures for downstream diagnostics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RasterErrorClass {
    SvgParse,
    ZeroDimension,
    RasterTooLarge { width: u32, height: u32 },
    PixmapAlloc,
    Other,
}

impl RasterErrorClass {
    pub fn detail_suffix(&self) -> String {
        match self {
            Self::SvgParse => "svg_parse".into(),
            Self::ZeroDimension => "zero_dimension".into(),
            Self::RasterTooLarge { width, height } => format!("raster_too_large:{width}x{height}"),
            Self::PixmapAlloc => "pixmap_alloc".into(),
            Self::Other => "other".into(),
        }
    }
}

/// Classify only rr raster errors; never expose their potentially sensitive text.
pub fn classify_raster_error(e: &crate::Error) -> RasterErrorClass {
    let Error::Convert(message) = e else {
        return RasterErrorClass::Other;
    };
    if let Some(reason) = message.strip_prefix(RASTER_ERR_SVG_PARSE) {
        // usvg rejects zero dimensions before a tree can reach our size check.
        return if reason == usvg::Error::InvalidSize.to_string() {
            RasterErrorClass::ZeroDimension
        } else {
            RasterErrorClass::SvgParse
        };
    }
    if message == RASTER_ERR_ZERO_DIMENSION {
        return RasterErrorClass::ZeroDimension;
    }
    if let Some(rest) = message.strip_prefix(RASTER_ERR_TOO_LARGE) {
        let dimensions = rest
            .split_whitespace()
            .next()
            .and_then(|dims| dims.split_once('x'))
            .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)));
        let (width, height) = dimensions.unwrap_or((0, 0));
        return RasterErrorClass::RasterTooLarge { width, height };
    }
    if message.starts_with(RASTER_ERR_PIXMAP_ALLOC) {
        return RasterErrorClass::PixmapAlloc;
    }
    RasterErrorClass::Other
}

/// Refuse a page layout the raster cap can never accept, before the SVG is
/// emitted and parsed. usvg shapes and outlines every glyph of the typed-text
/// layer while *parsing*, so a page whose text layout runs hundreds of times
/// past the page height spends minutes and hundreds of MB reaching a size check
/// that was always going to refuse it — long enough that the Worker's /fetch
/// call times out with no page emitted and the document never syncs (REM-194).
/// `width`/`height` are the [`crate::render::LayoutPlan`] viewport in
/// scene-units, which [`crate::render::to_svg`] writes as the SVG's integer
/// `width`/`height`, so this sees exactly the dimensions `raster_dimensions`
/// would. Anything it can't size is passed through for the parse-time checks.
pub fn reject_unfittable_viewport(width: f32, height: f32) -> Result<()> {
    let Some((w, h)) = viewport_int_size(width, height) else {
        return Ok(());
    };
    let pixels = w as u64 * h as u64;
    if pixels <= MAX_RASTER_PIXELS {
        return Ok(());
    }
    if (MAX_RASTER_PIXELS as f64 / pixels as f64).sqrt() < MIN_FIT_SCALE {
        return Err(raster_too_large(w, h));
    }
    Ok(())
}

/// The integer size usvg derives from the `width="{:.0}"` / `height="{:.0}"`
/// attributes `emit_svg` writes. `None` for anything not expressible that way.
fn viewport_int_size(width: f32, height: f32) -> Option<(u32, u32)> {
    let rounded = |value: f32| -> Option<u32> {
        if !value.is_finite() || value <= 0.0 {
            return None;
        }
        format!("{value:.0}").parse().ok()
    };
    Some((rounded(width)?, rounded(height)?))
}

fn raster_too_large(w: u32, h: u32) -> Error {
    let pixels = w as u64 * h as u64;
    Error::Convert(format!(
        "{RASTER_ERR_TOO_LARGE}{w}x{h} = {pixels} px exceeds {MAX_RASTER_PIXELS}"
    ))
}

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
    let tree = parse_svg(svg)?;
    let (w, h) = raster_dimensions(&tree)?;
    if w as u64 * h as u64 > MAX_RASTER_PIXELS {
        return Err(raster_too_large(w, h));
    }
    render_pixmap(&tree, w, h, tiny_skia::Transform::default())
}

/// Rasterize the whole SVG within the pixel cap, refusing scales below 0.35 for OCR fidelity.
pub fn svg_to_pixmap_fit(svg: &str) -> Result<tiny_skia::Pixmap> {
    let tree = parse_svg(svg)?;
    let (w, h) = raster_dimensions(&tree)?;
    let pixels = w as u64 * h as u64;
    if pixels <= MAX_RASTER_PIXELS {
        return render_pixmap(&tree, w, h, tiny_skia::Transform::default());
    }
    let scale = (MAX_RASTER_PIXELS as f64 / pixels as f64).sqrt();
    if scale < MIN_FIT_SCALE {
        return Err(raster_too_large(w, h));
    }
    let mut sw = ((w as f64 * scale).floor() as u32).max(1);
    let mut sh = ((h as f64 * scale).floor() as u32).max(1);
    while sw as u64 * sh as u64 > MAX_RASTER_PIXELS {
        if sw >= sh {
            sw -= 1;
        } else {
            sh -= 1;
        }
    }
    tracing::warn!(
        width = w,
        height = h,
        scaled_width = sw,
        scaled_height = sh,
        scale,
        "scaling oversized SVG raster"
    );
    render_pixmap(
        &tree,
        sw,
        sh,
        tiny_skia::Transform::from_scale(sw as f32 / w as f32, sh as f32 / h as f32),
    )
}

fn parse_svg(svg: &str) -> Result<usvg::Tree> {
    let opt = usvg::Options {
        fontdb: fontdb(),
        ..usvg::Options::default()
    };
    usvg::Tree::from_str(svg, &opt).map_err(|e| Error::Convert(format!("{RASTER_ERR_SVG_PARSE}{e}")))
}

fn raster_dimensions(tree: &usvg::Tree) -> Result<(u32, u32)> {
    let size = tree.size().to_int_size();
    let (w, h) = (size.width(), size.height());
    if w == 0 || h == 0 {
        return Err(Error::Convert(RASTER_ERR_ZERO_DIMENSION.into()));
    }
    Ok((w, h))
}

fn render_pixmap(
    tree: &usvg::Tree,
    w: u32,
    h: u32,
    transform: tiny_skia::Transform,
) -> Result<tiny_skia::Pixmap> {
    let mut pixmap = tiny_skia::Pixmap::new(w, h)
        .ok_or_else(|| Error::Convert(format!("{RASTER_ERR_PIXMAP_ALLOC}{w}×{h}")))?;
    pixmap.fill(tiny_skia::Color::WHITE);
    resvg::render(tree, transform, &mut pixmap.as_mut());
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
    let tree = usvg::Tree::from_str(svg, &opt)
        .map_err(|e| Error::Convert(format!("{RASTER_ERR_SVG_PARSE}{e}")))?;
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
mod tests;

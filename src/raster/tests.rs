use super::{
    classify_raster_error, svg_to_pixmap, svg_to_pixmap_fit, svg_to_png,
    RasterErrorClass, MAX_RASTER_PIXELS, RASTER_ERR_PIXMAP_ALLOC, RASTER_ERR_TOO_LARGE,
    RASTER_ERR_ZERO_DIMENSION,
};
use crate::Error;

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

fn tall_svg(height: u32) -> String {
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="2000" height="{height}">
        <rect x="200" y="100" width="1500" height="80" fill="black"/>
        <rect x="300" y="15000" width="1400" height="80" fill="black"/>
        <rect x="200" y="31000" width="1500" height="80" fill="black"/>
    </svg>"#
    )
}

#[test]
fn fit_refuses_extreme_canvases_with_natural_dimensions() {
    let error = svg_to_pixmap_fit(&tall_svg(320000)).expect_err("20x cap must be refused");
    let class = classify_raster_error(&error);
    assert_eq!(
        class,
        RasterErrorClass::RasterTooLarge {
            width: 2000,
            height: 320000
        }
    );
    assert_eq!(class.detail_suffix(), "raster_too_large:2000x320000");
    assert_eq!(
        error.to_string(),
        "conversion error: raster too large: 2000x320000 = 640000000 px exceeds 32000000"
    );
}

#[test]
fn fit_under_cap_is_byte_identical() {
    let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="200">
        <path d="M10 10 L80 180" stroke="black" stroke-width="3"/>
    </svg>"#;
    let original = svg_to_pixmap(svg).expect("original");
    let fit = svg_to_pixmap_fit(svg).expect("fit");
    assert_eq!(
        (fit.width(), fit.height()),
        (original.width(), original.height())
    );
    assert_eq!(fit.data(), original.data());
}

#[test]
fn raster_classes_preserve_error_text_and_never_include_it_in_suffixes() {
    let invalid = svg_to_pixmap("not an SVG").expect_err("invalid SVG");
    assert_eq!(classify_raster_error(&invalid), RasterErrorClass::SvgParse);
    assert_eq!(classify_raster_error(&invalid).detail_suffix(), "svg_parse");
    let options = usvg::Options::default();
    let parser_error = usvg::Tree::from_str("not an SVG", &options).expect_err("invalid SVG");
    assert_eq!(
        invalid.to_string(),
        format!("conversion error: svg parse: {parser_error}")
    );

    let zero = svg_to_pixmap(r#"<svg xmlns="http://www.w3.org/2000/svg" width="0" height="10"/>"#)
        .expect_err("zero width");
    assert_eq!(
        classify_raster_error(&zero),
        RasterErrorClass::ZeroDimension
    );
    assert_eq!(
        zero.to_string(),
        "conversion error: svg parse: SVG has an invalid size"
    );
    let explicit_zero = Error::Convert(RASTER_ERR_ZERO_DIMENSION.into());
    assert_eq!(
        classify_raster_error(&explicit_zero).detail_suffix(),
        "zero_dimension"
    );
    assert_eq!(
        explicit_zero.to_string(),
        "conversion error: svg has zero dimension"
    );

    let alloc = Error::Convert(format!("{RASTER_ERR_PIXMAP_ALLOC}12×34"));
    assert_eq!(classify_raster_error(&alloc), RasterErrorClass::PixmapAlloc);
    assert_eq!(
        classify_raster_error(&alloc).detail_suffix(),
        "pixmap_alloc"
    );
    assert_eq!(alloc.to_string(), "conversion error: pixmap alloc 12×34");
    for error in [
        Error::Convert("png encode: x".into()),
        Error::NotAuthenticated,
        Error::Other("svg parse: x".into()),
    ] {
        assert_eq!(classify_raster_error(&error), RasterErrorClass::Other);
        assert_eq!(classify_raster_error(&error).detail_suffix(), "other");
    }
    for dims in ["garbage", "2000xgarbage", "4294967296x1"] {
        let error = Error::Convert(format!("{RASTER_ERR_TOO_LARGE}{dims} = bad"));
        assert_eq!(
            classify_raster_error(&error),
            RasterErrorClass::RasterTooLarge {
                width: 0,
                height: 0
            }
        );
    }
    let original = svg_to_pixmap(&tall_svg(32000)).expect_err("original remains capped");
    assert_eq!(
        original.to_string(),
        "conversion error: raster too large: 2000x32000 = 64000000 px exceeds 32000000"
    );
}

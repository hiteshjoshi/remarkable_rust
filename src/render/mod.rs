//! Render parsed `.rm` v6 blocks to images and vector formats.
//!
//! This is the "read-back" half of `rr`: where [`v6`](super::v6) decodes the
//! binary format into typed blocks, `render` walks those blocks and emits
//! something a human (or a vision model) can look at.
//!
//! Today: SVG. PNG comes via any standard SVG rasterizer (`resvg`,
//! `rsvg-convert`, headless Chromium). The library doesn't depend on a
//! rasterizer — one canonical layout pipeline, callers pick the encoding.
//!
//! # The v6 rendering model
//!
//! rM's `.rm` files use an **infinite-canvas** coordinate system. Every
//! stroke point is in absolute scene units measured from a fixed origin
//! at the top of the document. The page-size box on screen is just a
//! viewport — strokes can land anywhere, including outside the nominal
//! page rectangle, and a long doc just keeps extending the canvas
//! downward.
//!
//! ## Coordinate system
//!
//! Stroke points (`Point.x`, `Point.y`) live in rM's native scene-unit
//! coordinates:
//! - Float-valued (not pixel-snapped)
//! - Y-down convention (matches SVG / PNG natural ordering)
//! - **X centered on `x = 0`** — the rM screen origin sits at the middle
//!   of the left↔right axis. A blank Paper Pro page has its natural
//!   bbox at `x ∈ [-810, +810]`.
//! - **Y starts at the doc top** — the typed-text region begins at
//!   `RootTextBlock.pos_y + TEXT_TOP_Y` (= 297 on standard Paper Pro
//!   layout). The "TOP_SENTINEL" page anchor lives here.
//!
//! ## Stroke positioning: two paths
//!
//! Each stroke belongs to a `Group` via `SceneLineItemBlock.parent_id`.
//! Where the stroke renders depends on the group's anchor:
//!
//! 1. **Unanchored group** — stroke's raw `(x, y)` IS the absolute page
//!    position. No translation applied. Used for free-floating drawings
//!    that aren't tied to any typed paragraph.
//!
//! 2. **Anchored group** — the anchor points to a CrdtId (either a
//!    typed-text character or one of the two page sentinels:
//!    `(0, 281474976710654)` for TOP, `(0, 281474976710655)` for BOTTOM).
//!    The stroke's final page Y = anchor character's accumulated Y +
//!    stroke's raw Y. The anchor's `origin_x` adds to X similarly.
//!
//! ## Building anchor Y positions
//!
//! [`SceneGraph::from_blocks`] does this in two passes:
//!
//! 1. Walk text items in **right-chain depth order** (each item's
//!    `right_id` points to the next; depth = hops to end-sentinel).
//!    This puts the trailing-newlines item (which encodes a vertical
//!    gap) AFTER body text in display order — without this, anchors
//!    in the trailing newlines land at the wrong Y.
//!
//! 2. For each character in walked order, accumulate `paragraph_Y =
//!    Σ line_height_for(style) × wrap_lines(style, paragraph_chars)`.
//!    Each character maps to its paragraph's top-Y, which is what the
//!    anchor lookup returns.
//!
//! Per-style line heights are calibrated against rM web's served PNG
//! using a controlled test notebook — see [`scene`] for the constants
//! and `tests/v6_robustness.rs` for the regression guard.
//!
//! ## Paragraph styles
//!
//! Style is determined by **which key in `RootTextBlock.styles` matches
//! the previous paragraph's trailing `\n` CrdtId** — NOT the start_id of
//! the next paragraph as you'd guess. Paragraph 0 uses the sentinel
//! `(0, 0)` key. Paragraphs with no entry default to `Plain` (not
//! inherited from the prior paragraph).
//!
//! ## Pens
//!
//! We don't (yet) reproduce per-pen visual character (ballpoint thin vs.
//! marker thick-and-pressure-modulated vs. highlighter translucent). For
//! the OCR / "read your tablet back" use case, flat strokes at the pen's
//! base width are accurate enough that handwriting recognition models
//! work well on the output. Pen-accurate styling is a follow-up if and
//! when the use case demands it.
//!
//! ## Resilience
//!
//! The parser refuses to allocate for declared block sizes exceeding
//! `v6::reader::MAX_BLOCK_PAYLOAD_BYTES` (16 MB) — a malicious file
//! claiming a multi-GB block hits a `V6Format` error instead. Cycle
//! detection on the scene-tree walk prevents quadratic offset
//! accumulation. `tests/v6_robustness.rs` and `tests/v6_fuzz_smoke.rs`
//! exercise the parser against truncated / bit-flipped / random input
//! and guarantee no panic, no hang, no allocation blowup.

pub mod bbox;
pub mod scene;
pub mod svg;
pub mod text;
#[cfg(feature = "test-support")]
pub mod test_support;

pub use bbox::Bbox;
pub use scene::SceneGraph;
pub use svg::{to_svg, LayoutPlan, SvgOptions, Viewport};

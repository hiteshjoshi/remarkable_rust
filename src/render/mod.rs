//! Render parsed `.rm` v6 blocks to images and vector formats.
//!
//! This is the "read-back" half of `rr`: where [`v6`](super::v6) decodes the
//! binary format into typed blocks, `render` walks those blocks and emits
//! something a human (or a vision model) can look at.
//!
//! Today: SVG. PNG comes once we wire `resvg` on top of the SVG output —
//! one canonical layout pipeline, two output encodings.
//!
//! ## Coordinate system
//!
//! Stroke points (`Point.x`, `Point.y`) live in rM's native scene-unit
//! coordinates, which:
//! - Are float-valued (not pixel-snapped)
//! - Use a Y-down convention (matches SVG / PNG natural ordering)
//! - **Are centered on `x = 0`** — the rM screen origin sits at the middle
//!   of the left↔right axis, not the corner. A blank page has its natural
//!   bbox at `x ∈ [-SCREEN_WIDTH/2, +SCREEN_WIDTH/2]`. Stroke coords past
//!   those limits are valid — rM's canvas is "infinite" in practice — and
//!   we honor them via [`Bbox::from_blocks`].
//!
//! ## Pens
//!
//! We don't (yet) reproduce per-pen visual character (ballpoint thin vs.
//! marker thick-and-pressure-modulated vs. highlighter translucent). For
//! the OCR / "read your tablet back" use case, flat strokes at the pen's
//! base width are accurate enough that handwriting recognition models
//! work well on the output. Pen-accurate styling is a follow-up if and
//! when the use case demands it.

pub mod bbox;
pub mod scene;
pub mod svg;
pub mod text;

pub use bbox::Bbox;
pub use scene::SceneGraph;
pub use svg::{to_svg, SvgOptions};

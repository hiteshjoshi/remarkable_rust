//! Axis-aligned bounding boxes over stroke geometry.
//!
//! rM's canvas is unbounded in practice — strokes can sit anywhere in 2D
//! scene-space, well outside the nominal screen rectangle. To render a
//! page faithfully we have to compute the actual extent of content per
//! page rather than assuming a fixed page size.

use crate::v6::blocks::{Block, Line};

use super::scene::SceneGraph;

/// Axis-aligned bounding box in rM scene-unit coordinates.
///
/// Y-down (so `y_max > y_min` means "lower on the page is larger Y" —
/// matches SVG / PNG natural ordering).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bbox {
    pub x_min: f32,
    pub x_max: f32,
    pub y_min: f32,
    pub y_max: f32,
}

impl Bbox {
    /// The "no content yet" sentinel — `f32::INFINITY` extrema so any
    /// real point widens it. Useful as a starting accumulator. The
    /// `is_empty` check before exporting catches the case where no
    /// content ever showed up.
    pub fn empty() -> Self {
        Self {
            x_min: f32::INFINITY,
            x_max: f32::NEG_INFINITY,
            y_min: f32::INFINITY,
            y_max: f32::NEG_INFINITY,
        }
    }

    /// True when no point has expanded this bbox yet.
    pub fn is_empty(&self) -> bool {
        self.x_min > self.x_max || self.y_min > self.y_max
    }

    pub fn width(&self) -> f32 {
        (self.x_max - self.x_min).max(0.0)
    }

    pub fn height(&self) -> f32 {
        (self.y_max - self.y_min).max(0.0)
    }

    /// Widen to include `(x, y)`. Cheap — used in the hot loop over points.
    pub fn expand_with(&mut self, x: f32, y: f32) {
        if x < self.x_min {
            self.x_min = x;
        }
        if x > self.x_max {
            self.x_max = x;
        }
        if y < self.y_min {
            self.y_min = y;
        }
        if y > self.y_max {
            self.y_max = y;
        }
    }

    /// Merge another bbox into this one.
    pub fn merge(&mut self, other: &Bbox) {
        if other.is_empty() {
            return;
        }
        self.expand_with(other.x_min, other.y_min);
        self.expand_with(other.x_max, other.y_max);
    }

    /// Grow the bbox uniformly by `padding` scene-units on each side. Used
    /// to leave whitespace around content so strokes don't kiss the edge.
    pub fn pad(&mut self, padding: f32) {
        if self.is_empty() {
            return;
        }
        self.x_min -= padding;
        self.x_max += padding;
        self.y_min -= padding;
        self.y_max += padding;
    }

    /// Compute the bbox of every live (non-tombstoned) line in `blocks`,
    /// taking each stroke's group anchor offset into account so the box
    /// reflects on-page geometry, not raw scene-unit deltas.
    pub fn from_blocks(blocks: &[Block]) -> Self {
        let scene = SceneGraph::from_blocks(blocks);
        let mut bb = Self::empty();
        for b in blocks {
            if let Block::SceneLineItem(s) = b {
                if let Some(line) = &s.line {
                    let (dx, dy) = scene.stroke_offset(s.parent_id);
                    for p in &line.points {
                        bb.expand_with(p.x + dx, p.y + dy);
                    }
                }
            }
        }
        bb
    }

    /// Compute the bbox of one line in isolation. Used for per-stroke
    /// hit-testing and unit tests.
    pub fn from_line(line: &Line) -> Self {
        let mut bb = Self::empty();
        for p in &line.points {
            bb.expand_with(p.x, p.y);
        }
        bb
    }
}

impl Default for Bbox {
    fn default() -> Self {
        Self::empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(x: f32, y: f32) -> crate::v6::blocks::Point {
        crate::v6::blocks::Point {
            x,
            y,
            speed: 0.0,
            direction: 0.0,
            width: 0.0,
            pressure: 0.0,
        }
    }

    fn line_at(points: Vec<(f32, f32)>) -> Line {
        Line {
            tool: 0,
            color: 0,
            thickness_scale: 1.0,
            starting_length: 0.0,
            points: points.into_iter().map(|(x, y)| pt(x, y)).collect(),
            timestamp: crate::v6::stream::CrdtId::ZERO,
            move_id: None,
            color_rgba: None,
            extra_value_data: Vec::new(),
        }
    }

    #[test]
    fn empty_bbox_has_no_extent() {
        let bb = Bbox::empty();
        assert!(bb.is_empty());
        assert_eq!(bb.width(), 0.0);
        assert_eq!(bb.height(), 0.0);
    }

    #[test]
    fn expand_with_grows_extents() {
        let mut bb = Bbox::empty();
        bb.expand_with(10.0, 20.0);
        assert_eq!((bb.x_min, bb.x_max, bb.y_min, bb.y_max), (10.0, 10.0, 20.0, 20.0));
        bb.expand_with(-5.0, 30.0);
        assert_eq!((bb.x_min, bb.x_max, bb.y_min, bb.y_max), (-5.0, 10.0, 20.0, 30.0));
        assert_eq!(bb.width(), 15.0);
        assert_eq!(bb.height(), 10.0);
    }

    #[test]
    fn padding_grows_each_side() {
        let mut bb = Bbox::empty();
        bb.expand_with(0.0, 0.0);
        bb.expand_with(10.0, 20.0);
        bb.pad(5.0);
        assert_eq!((bb.x_min, bb.x_max, bb.y_min, bb.y_max), (-5.0, 15.0, -5.0, 25.0));
    }

    #[test]
    fn padding_a_blank_bbox_is_a_noop() {
        let mut bb = Bbox::empty();
        bb.pad(5.0);
        assert!(bb.is_empty());
    }

    #[test]
    fn from_line_collects_all_points() {
        let line = line_at(vec![(0.0, 0.0), (10.0, -5.0), (-3.0, 12.0)]);
        let bb = Bbox::from_line(&line);
        assert_eq!((bb.x_min, bb.x_max, bb.y_min, bb.y_max), (-3.0, 10.0, -5.0, 12.0));
    }
}

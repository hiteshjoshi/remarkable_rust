use crate::v6::{
    blocks::{Line, Point, SceneLineItemBlock},
    Block, CrdtId,
};

pub fn point(x: f32, y: f32) -> Point {
    Point {
        x,
        y,
        speed: 0.0,
        direction: 0.0,
        width: 2.0,
        pressure: 0.0,
    }
}

pub fn stroke_block(id: u64, points: Vec<Point>) -> Block {
    Block::SceneLineItem(SceneLineItemBlock {
        min_version: 2,
        current_version: 2,
        parent_id: CrdtId::ZERO,
        item_id: CrdtId { part1: 1, part2: id },
        left_id: CrdtId::ZERO,
        right_id: CrdtId::ZERO,
        deleted_length: 0,
        line: Some(Line {
            tool: 17,
            color: 0,
            thickness_scale: 1.0,
            starting_length: 0.0,
            points,
            timestamp: CrdtId::ZERO,
            move_id: None,
            color_rgba: None,
            extra_value_data: Vec::new(),
        }),
        raw_payload: Vec::new(),
        extra_data: Vec::new(),
    })
}

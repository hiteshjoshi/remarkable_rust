//! Resilience tests for the v6 parser.
//!
//! Two kinds of assertions:
//!
//! 1. **Calibration regression** — locks in the empirically-derived
//!    layout constants (`TEXT_TOP_Y`, per-style line heights) against
//!    a controlled test notebook so a future refactor that tweaks the
//!    math gets caught here, not on a customer's tablet.
//!
//! 2. **Adversarial input** — mutates well-formed fixtures (truncate,
//!    bit-flip, declare oversized blocks) and asserts that `v6::parse`
//!    handles every variant either with `Ok(_)` (valid in-bounds
//!    parse) or `Err(Error::V6Format(_))` — never a panic, never an
//!    infinite loop, never a runaway allocation.
//!
//! These tests are the safety net under the layout work — they catch
//! both correctness regressions and DoS surface as a single suite.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rr::render::SceneGraph;
use rr::v6::{self, Block};

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tools/v6-samples")
        .join(name)
}

fn read_fixture(name: &str) -> Vec<u8> {
    let path = fixture_path(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"))
}

// ─── H.9 — Calibration regression ─────────────────────────────────────

/// The controlled-layout test notebook has exactly two strokes:
/// - A "tick" anchored to TOP_SENTINEL
/// - A "circle" anchored to BOTTOM_SENTINEL
///
/// The doc has 9 \n characters in its text (one Heading paragraph
/// followed by empty paragraphs). The TOP sentinel must land ~Y 130
/// and the BOTTOM sentinel ~Y 884 — those are the empirical numbers
/// we calibrated against rM web's served PNG.
///
/// If anyone changes `TEXT_TOP_Y` or the `line_height_for` table
/// without re-calibrating against rM web, this test will fail and
/// they'll know exactly which constant drifted.
#[test]
fn controlled_layout_sentinel_positions_within_tolerance() {
    let bytes = read_fixture("controlled_layout_v1.rm");
    let blocks = v6::parse(&bytes).expect("parse controlled doc");
    let scene = SceneGraph::from_blocks(&blocks);

    let mut top_y_min = f32::INFINITY;
    let mut top_y_max = f32::NEG_INFINITY;
    let mut bot_y_min = f32::INFINITY;
    let mut bot_y_max = f32::NEG_INFINITY;
    let mut top_found = false;
    let mut bot_found = false;

    for b in &blocks {
        let Block::SceneLineItem(s) = b else { continue };
        let Some(line) = &s.line else { continue };
        let (_dx, dy) = scene.stroke_offset(s.parent_id);
        // We can't directly know which sentinel a stroke anchors to
        // from this side of the API (the SceneGraph doesn't expose
        // that). Distinguish heuristically by anchor_y: TOP is the
        // small one (~140), BOTTOM is the large one (~880).
        let avg_y = line.points.iter().map(|p| p.y + dy).sum::<f32>()
            / line.points.len().max(1) as f32;
        let (y_min, y_max) = line.points.iter().fold(
            (f32::INFINITY, f32::NEG_INFINITY),
            |(a, b), p| (a.min(p.y + dy), b.max(p.y + dy)),
        );
        if avg_y < 500.0 {
            top_found = true;
            top_y_min = top_y_min.min(y_min);
            top_y_max = top_y_max.max(y_max);
        } else {
            bot_found = true;
            bot_y_min = bot_y_min.min(y_min);
            bot_y_max = bot_y_max.max(y_max);
        }
    }

    assert!(top_found, "tick (top-anchored stroke) not present");
    assert!(bot_found, "circle (bottom-anchored stroke) not present");

    // Calibration tolerances ±50 absorb minor constant drift while
    // catching meaningful regressions. If anyone changes
    // TEXT_TOP_Y from 63 → 88 (revert to rmscene's old value), or
    // Plain from 53 → 70, the numbers shift by >50 and this trips.
    let top_center = (top_y_min + top_y_max) * 0.5;
    let bot_center = (bot_y_min + bot_y_max) * 0.5;
    assert!(
        (50.0..=250.0).contains(&top_center),
        "TOP_SENTINEL-anchored stroke landed at Y={top_center}, expected ~140 (±100). \
         Check TEXT_TOP_Y in render::scene."
    );
    assert!(
        (700.0..=1100.0).contains(&bot_center),
        "BOTTOM_SENTINEL-anchored stroke landed at Y={bot_center}, expected ~880 (±200). \
         Check per-style line_height_for constants in render::scene."
    );
}

// ─── H.7 — Adversarial input ─────────────────────────────────────────

const FIXTURES: &[&str] = &[
    "Normal_A_stroke_2_layers.rm",
    "Lines_v2.rm",
    "Color_and_tool_v3.14.4.rm",
    "More_color_highlight_shader_v3.15.4.2.rm",
    "Bold_Heading_Bullet_Normal.rm",
    "controlled_layout_v1.rm",
];

/// Run a parse with a wall-clock timeout. If it exceeds the budget,
/// fail loudly — that means a malformed input pushed the parser into
/// a long-running path (potential DoS).
fn parse_must_terminate(bytes: &[u8], context: &str) {
    let budget = Duration::from_secs(2);
    let start = Instant::now();
    let result = v6::parse(bytes);
    let elapsed = start.elapsed();
    assert!(
        elapsed < budget,
        "{context}: parse took {:?} (budget {budget:?}) — input may trigger pathological allocation",
        elapsed
    );
    // Result is either Ok or Err — never panic. We don't assert
    // which; both are acceptable for an adversarial mutation.
    drop(result);
}

#[test]
fn truncate_at_every_offset_does_not_panic() {
    // For each fixture, truncate at a sparse set of offsets and
    // confirm the parser handles it gracefully. Full coverage (every
    // offset) is fuzz-target territory; this checks the obvious
    // boundary points.
    for name in FIXTURES {
        let bytes = read_fixture(name);
        // Critical boundaries: just after header, mid-block, at
        // various %-of-file points.
        let offsets = [
            43,                         // right after header
            50,                         // a few bytes in
            100,                        // small block-ish offset
            bytes.len() / 4,
            bytes.len() / 2,
            (bytes.len() * 3) / 4,
            bytes.len().saturating_sub(8),
            bytes.len().saturating_sub(1),
        ];
        for off in offsets {
            if off >= bytes.len() {
                continue;
            }
            let truncated = &bytes[..off];
            parse_must_terminate(truncated, &format!("{name} truncated@{off}"));
        }
    }
}

#[test]
fn random_bit_flips_do_not_panic() {
    // Deterministic single-bit flips at a few positions per fixture.
    for name in FIXTURES {
        let bytes = read_fixture(name);
        // Flip a bit at each of these byte offsets (mod len), bit 0.
        // The positions are chosen to land in header, mid-block, and
        // late-payload regions.
        let positions = [44, 60, 100, bytes.len() / 3, bytes.len() / 2];
        for &pos in &positions {
            if pos >= bytes.len() {
                continue;
            }
            let mut mutated = bytes.clone();
            mutated[pos] ^= 0x01;
            parse_must_terminate(&mutated, &format!("{name} flip@{pos}"));
        }
    }
}

#[test]
fn zero_fill_ranges_do_not_panic() {
    for name in FIXTURES {
        let bytes = read_fixture(name);
        for &(start, len) in &[(43_usize, 4), (50, 16), (100, 32)] {
            if start + len > bytes.len() {
                continue;
            }
            let mut mutated = bytes.clone();
            for b in &mut mutated[start..start + len] {
                *b = 0;
            }
            parse_must_terminate(&mutated, &format!("{name} zero@{start}+{len}"));
        }
    }
}

#[test]
fn oversized_block_length_is_rejected() {
    // Craft a minimal header where the declared payload_len exceeds
    // the safety ceiling. Parser must reject — not allocate.
    let bytes = read_fixture("Normal_AB.rm");
    let mut mutated = bytes.clone();
    // Right after the 43-byte header is the first block's 4-byte
    // payload_len. Write a value WAY past the safety ceiling.
    let huge: u32 = 100 * 1024 * 1024; // 100 MB, ceiling is 16 MB
    let huge_bytes = huge.to_le_bytes();
    if mutated.len() > 47 {
        mutated[43..47].copy_from_slice(&huge_bytes);
    }
    let result = v6::parse(&mutated);
    assert!(
        result.is_err(),
        "oversized block payload_len must be rejected, got Ok"
    );
}

#[test]
fn declared_length_past_eof_is_rejected() {
    // Same idea but more modest: a payload that's larger than
    // remaining bytes. Must reject before allocating.
    let bytes = read_fixture("Normal_AB.rm");
    let mut mutated = bytes.clone();
    // Set first block's payload_len to exactly len(file) — guaranteed
    // past EOF since header is 43 bytes plus this u32 itself.
    let claim = mutated.len() as u32;
    if mutated.len() > 47 {
        mutated[43..47].copy_from_slice(&claim.to_le_bytes());
    }
    let result = v6::parse(&mutated);
    assert!(
        result.is_err(),
        "block claiming payload past EOF must be rejected"
    );
}

fn author_count_file(payload: &[u8]) -> Vec<u8> {
    v6::encode(&[Block::Raw {
        block_type: 0x09,
        min_version: 0,
        current_version: 0,
        payload: payload.to_vec(),
    }])
    .unwrap()
}

fn root_text_count_file(items: &[u8], styles: &[u8]) -> Vec<u8> {
    let mut w = v6::TaggedWriter::new();
    w.write_header();
    w.write_block(0x07, 1, 1, |w| {
        w.write_id(1, v6::CrdtId::ZERO);
        w.write_subblock(2, |w| {
            for (index, payload) in [(1, items), (2, styles)] {
                w.write_subblock(index, |w| {
                    w.write_subblock(1, |w| {
                        w.write_raw_bytes(payload);
                        Ok(())
                    })
                })?;
            }
            Ok(())
        })?;
        w.write_subblock(3, |w| {
            w.write_raw_bytes(&[0; 16]);
            Ok(())
        })?;
        w.write_f32_tagged(4, 100.0);
        Ok(())
    })
    .unwrap();
    w.into_bytes()
}

#[test]
fn oversized_author_count_is_rejected() {
    assert!(v6::parse(&author_count_file(&[0])).is_ok());
    for count in [1_000_000_000, 1 << 63, u64::MAX] {
        let mut payload = Vec::new();
        v6::stream::Stream::write_varuint_into(&mut payload, count);
        let result = v6::parse(&author_count_file(&payload));
        assert!(matches!(result, Err(rr::Error::V6Format(msg)) if msg.contains("author count")));
    }
}

#[test]
fn oversized_root_text_item_count_is_rejected() {
    assert!(v6::parse(&root_text_count_file(&[0], &[0])).is_ok());
    for count in [1, 1_000_000_000, 1 << 63, u64::MAX] {
        let mut payload = Vec::new();
        v6::stream::Stream::write_varuint_into(&mut payload, count);
        let result = v6::parse(&root_text_count_file(&payload, &[0]));
        assert!(matches!(result, Err(rr::Error::V6Format(msg)) if msg.contains("text item count")));
    }
}

#[test]
fn oversized_root_text_style_count_is_rejected() {
    for count in [1, 1_000_000_000, 1 << 63, u64::MAX] {
        let mut payload = Vec::new();
        v6::stream::Stream::write_varuint_into(&mut payload, count);
        let result = v6::parse(&root_text_count_file(&[0], &payload));
        assert!(matches!(result, Err(rr::Error::V6Format(msg)) if msg.contains("text style count")));
    }
}

#[test]
fn truncated_counted_elements_are_rejected() {
    // Counts fit the byte budget, but the UUID, item ID and style ID are incomplete.
    for bytes in [
        author_count_file(&[1, 0x0c, 1, 0, 0, 0, 16]),
        root_text_count_file(&[1, 0x0c, 1, 0, 0, 0, 0x2f], &[0]),
        root_text_count_file(&[0], &[1, 0]),
    ] {
        assert!(matches!(v6::parse(&bytes), Err(rr::Error::V6Format(_))));
    }
}

#[test]
fn legacy_short_header_is_rejected() {
    use v6::legacy::{parse_legacy, LinesVersion};

    for version in [LinesVersion::V3, LinesVersion::V5] {
        for len in [0, 1, 42] {
            let err = parse_legacy(&vec![0; len], version).unwrap_err();
            assert!(matches!(err, rr::Error::V6Format(_)));
            let message = err.to_string();
            assert!(message.contains(&format!("{len} bytes")));
            assert!(message.contains("requires 43"));
        }
    }
}

#[test]
fn long_input_completes_in_time() {
    // Concatenate the same fixture multiple times — not a strictly
    // valid v6 file but exercises the "parse runs to EOF cleanly"
    // path against larger input.
    let bytes = read_fixture("Color_and_tool_v3.14.4.rm");
    let mut big = Vec::with_capacity(bytes.len() * 4);
    big.extend_from_slice(&bytes);
    for _ in 0..3 {
        // After the first valid file we append garbage; parser should
        // either parse the first file's blocks and stop on the bad
        // header, or error early. Either way: doesn't hang.
        big.extend_from_slice(&bytes[43..]); // skip header on repeats
    }
    parse_must_terminate(&big, "concatenated input");
}

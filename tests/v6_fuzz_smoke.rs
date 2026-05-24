//! Deterministic fuzz-style smoke test for the v6 parser.
//!
//! Generates pseudo-random byte buffers from a fixed seed and feeds
//! them to [`v6::parse`]. Goal: no panic, no infinite loop, no
//! pathological allocation. Result (Ok/Err) doesn't matter — only
//! that the call returns within the wall-clock budget.
//!
//! Not a replacement for proper `cargo fuzz` coverage; that would
//! involve a real coverage-guided fuzzer (libFuzzer / AFL) and a
//! dedicated `fuzz/` directory. This test is the cheap, in-tree,
//! deterministic version that catches the obvious DoS surfaces and
//! runs in CI on every push.

use std::time::{Duration, Instant};

use rr::v6;

/// Linear-congruential generator. Deterministic and seedable so the
/// test output is reproducible — if it fails, the exact bytes are
/// reconstructible by re-running with the same seed.
struct Lcg {
    state: u64,
}

impl Lcg {
    fn new(seed: u64) -> Self {
        Self { state: seed.wrapping_add(0x9E37_79B9_7F4A_7C15) }
    }

    fn next_u8(&mut self) -> u8 {
        // Numerical Recipes constants — small, fast, fine for fuzz.
        self.state = self.state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.state >> 56) as u8
    }

    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf.iter_mut() {
            *b = self.next_u8();
        }
    }
}

#[test]
fn random_buffers_no_panic_no_hang() {
    let budget_per_call = Duration::from_secs(2);
    let total_budget = Duration::from_secs(30);
    let start = Instant::now();
    let mut rng = Lcg::new(0xDEAD_BEEF_CAFE_BABE);
    let mut count = 0;

    // Sweep a variety of sizes — empty, tiny, header-sized, small,
    // medium. Larger sizes are covered by the calibration tests on
    // real fixtures.
    let sizes = [0_usize, 1, 8, 43, 44, 100, 256, 1024, 8192];
    for &size in &sizes {
        // 50 iterations per size keeps total runtime under a minute
        // even on slow CI runners.
        for _ in 0..50 {
            if start.elapsed() > total_budget {
                eprintln!("hit total time budget after {count} iterations");
                return;
            }
            let mut buf = vec![0u8; size];
            rng.fill(&mut buf);
            let iter_start = Instant::now();
            let _ = v6::parse(&buf);
            let iter_elapsed = iter_start.elapsed();
            assert!(
                iter_elapsed < budget_per_call,
                "v6::parse took {iter_elapsed:?} on a {size}-byte random buffer \
                 (budget {budget_per_call:?}) — potential DoS"
            );
            count += 1;
        }
    }
    eprintln!("v6::parse fuzz smoke: {count} random inputs all terminated in time");
}

#[test]
fn header_prefixed_garbage_no_panic() {
    // Sometimes a malicious input has a valid 43-byte header
    // followed by garbage. Force this case so the parser's
    // "well-formed prefix, malformed body" path gets exercised.
    let header = b"reMarkable .lines file, version=6          ";
    assert_eq!(header.len(), 43);
    let mut rng = Lcg::new(0xCAFE_F00D_DEAD_BEEF);

    for size in [44_usize, 100, 1024, 8192] {
        for _ in 0..30 {
            let mut buf = Vec::with_capacity(size);
            buf.extend_from_slice(header);
            buf.resize(size, 0);
            rng.fill(&mut buf[43..]);
            let start = Instant::now();
            let _ = v6::parse(&buf);
            let elapsed = start.elapsed();
            assert!(
                elapsed < Duration::from_secs(2),
                "header-prefixed garbage at {size} bytes took {elapsed:?}"
            );
        }
    }
}

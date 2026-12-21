//! Pure helpers small enough to carry machine-checked contracts.
//!
//! Each function carries `#[cfg_attr(antt, antt::<...>` contracts: erased
//! in normal builds, checked by the Verify workflow's `cargo antt` run
//! (Charon → Aeneas → AnTT kernel; see `.github/workflows/verify.yml`).
//! Keep this crate dependency-free and inside the translatable subset:
//! no unsafe, no FFI, no floats — the scan must stay faster than a build.
//!
//! The pinned toolchain's Pure decoder accepts unsigned widths only
//! (`u8|u16|u32|u64|usize`; signed types are refused fail-closed), so
//! the pilot contracts are over `u64`. A signed clamp for the engine's
//! Int32 conversion waits until the subset grows or it is rephrased
//! over biased unsigned values.
//!
//! The scan is green in CI. `clamp_u64` is slated to back an engine
//! conversion (folding this crate into the workspace needs a Cargo.lock
//! update from a real cargo run; mainline builds with --locked), and
//! `tick` stays the pipeline canary: a checked increment whose contract
//! a one-character mutation (`<` → `<=`) must make the kernel reject.
//! Real code is covered where it lives now: the Verify workflow scans
//! every crate on its list (this pilot and rustudio-core's memory-tier
//! classifier so far; see the workflow header for the subset limits).

/// Clamp `x` into the inclusive range `[lo, hi]`; callers pass `lo <= hi`.
#[cfg_attr(antt, antt::verify)]
#[cfg_attr(antt, antt::requires(lo <= hi))]
#[cfg_attr(antt, antt::ensures(result >= lo && result <= hi))]
pub fn clamp_u64(x: u64, lo: u64, hi: u64) -> u64 {
    if x < lo {
        lo
    } else if x > hi {
        hi
    } else {
        x
    }
}

/// Checked increment: one past `a`, for a counter that never sits at the top.
#[cfg_attr(antt, antt::verify)]
#[cfg_attr(antt, antt::requires(a < u64::MAX))]
#[cfg_attr(antt, antt::ensures(result == a + 1))]
pub fn tick(a: u64) -> u64 {
    a + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_cases() {
        assert_eq!(clamp_u64(5, 1, 10), 5);
        assert_eq!(clamp_u64(0, 1, 10), 1);
        assert_eq!(clamp_u64(11, 1, 10), 10);
        assert_eq!(clamp_u64(1, 1, 10), 1);
        assert_eq!(clamp_u64(10, 1, 10), 10);
        assert_eq!(clamp_u64(7, 3, 3), 3);
        assert_eq!(clamp_u64(0, 0, u64::MAX), 0);
        assert_eq!(clamp_u64(u64::MAX, 0, u64::MAX), u64::MAX);
        assert_eq!(clamp_u64(u64::MAX, 0, 42), 42);
    }

    #[test]
    fn tick_cases() {
        assert_eq!(tick(0), 1);
        assert_eq!(tick(41), 42);
        assert_eq!(tick(u64::MAX - 1), u64::MAX);
    }
}

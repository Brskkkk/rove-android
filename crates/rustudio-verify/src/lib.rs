//! Pure helpers small enough to carry machine-checked contracts.
//!
//! Each function carries `#[cfg_attr(antt, antt::<...>` contracts: erased
//! in normal builds, checked by the Verify workflow's `cargo antt` run
//! (Charon → Aeneas → AnTT kernel; see `.github/workflows/verify.yml`).
//! Keep this crate dependency-free and inside the translatable subset:
//! no unsafe, no FFI, no floats — the scan must stay faster than a build.
//!
//! Pilot scope: `clamp_i64` is slated to back the engine's Int32 property
//! conversion once the scan is green in CI (folding this crate into the
//! workspace needs a Cargo.lock update from a real cargo run; mainline
//! builds with --locked). `tick` is the pipeline canary: a checked
//! increment whose contract a one-character mutation (`<` → `<=`) must
//! make the kernel reject.

/// Clamp `x` into the inclusive range `[lo, hi]`; callers pass `lo <= hi`.
#[cfg_attr(antt, antt::verify)]
#[cfg_attr(antt, antt::requires(lo <= hi))]
#[cfg_attr(antt, antt::ensures(result >= lo && result <= hi))]
pub fn clamp_i64(x: i64, lo: i64, hi: i64) -> i64 {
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
        assert_eq!(clamp_i64(5, 1, 10), 5);
        assert_eq!(clamp_i64(0, 1, 10), 1);
        assert_eq!(clamp_i64(11, 1, 10), 10);
        assert_eq!(clamp_i64(1, 1, 10), 1);
        assert_eq!(clamp_i64(10, 1, 10), 10);
        assert_eq!(clamp_i64(-7, -3, -3), -3);
        assert_eq!(
            clamp_i64(i64::MIN, i32::MIN as i64, i32::MAX as i64),
            i32::MIN as i64
        );
        assert_eq!(
            clamp_i64(i64::MAX, i32::MIN as i64, i32::MAX as i64),
            i32::MAX as i64
        );
    }

    #[test]
    fn tick_cases() {
        assert_eq!(tick(0), 1);
        assert_eq!(tick(41), 42);
        assert_eq!(tick(u64::MAX - 1), u64::MAX);
    }
}

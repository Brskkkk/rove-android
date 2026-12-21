//! Giving freed memory back to the system, device memory-tier budgets, and
//! cross-subsystem memory-pressure signaling.
//!
//! glibc keeps what a program frees: after a place load the thousands of
//! small blocks behind it (the file's property tables before they are shared,
//! decoded images, asset bytes) stayed in the process for good. On Linux the
//! editor held the same 1.8 GB with the compact property store as without
//! it, where Windows fell by 1 GB. `malloc_trim` returns the free pages; it
//! is called at the two moments a lot was just freed.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

/// Coarse RAM / virtual-address-space budget tier for sizing texture caps,
/// GPU slabs, decoded pixel/asset caches, and Luau GC aggressiveness without
/// altering physics or gameplay semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemoryTier {
    /// 32-bit address space (<= 3 GB VA) or Android devices with <= 3.5 GB RAM
    /// (e.g. 3 GB Galaxy Tab S2). Tightest texture/cache/GC budgets.
    UltraLow,
    /// Mid/entry Android devices with <= 6.25 GB RAM (4–6 GB phones/tablets).
    Low,
    /// High-RAM Android (>= 8 GB) or <= 8 GB desktop machines.
    Standard,
    /// Desktop machines with > 8 GB RAM (or unknown non-Android 64-bit hosts).
    High,
}

impl MemoryTier {
    /// Pure classification helper for deterministic testing.
    pub fn classify(
        android: bool,
        ptr_width_32: bool,
        total_ram_mb: Option<u64>,
        env_override: Option<&str>,
        low_ram_flag: bool,
    ) -> Self {
        if let Some(raw) = env_override {
            match raw.trim().to_ascii_lowercase().as_str() {
                "ultra_low" | "ultralow" | "ultra" | "minimal" => return Self::UltraLow,
                "low" => return Self::Low,
                "standard" | "normal" | "medium" => return Self::Standard,
                "high" | "desktop" => return Self::High,
                _ => {}
            }
        }
        Self::classify_signals(android, ptr_width_32, total_ram_mb, low_ram_flag)
    }

    /// The threshold decision under the env override (which is text
    /// handling, above): pure, and verified by the cargo-antt scan
    /// (`.github/workflows/verify.yml`, ghost model in
    /// `src/verification/model.rs`). Erased in normal builds.
    #[cfg_attr(antt, antt::verify)]
    #[cfg_attr(antt, antt::ensures(result == tier_of(android, ptr_width_32, total_ram_mb, low_ram_flag)))]
    fn classify_signals(
        android: bool,
        ptr_width_32: bool,
        total_ram_mb: Option<u64>,
        low_ram_flag: bool,
    ) -> Self {
        if low_ram_flag || ptr_width_32 {
            return Self::UltraLow;
        }
        if android {
            return match total_ram_mb {
                Some(mb) if mb <= 3600 => Self::UltraLow,
                Some(mb) if mb <= 6400 => Self::Low,
                _ => Self::Standard,
            };
        }
        match total_ram_mb {
            Some(mb) if mb <= 4096 => Self::Low,
            Some(mb) if mb <= 8192 => Self::Standard,
            _ => Self::High,
        }
    }

    #[cfg_attr(antt, antt::verify)]
    #[cfg_attr(antt, antt::ensures(result == constrained(self)))]
    pub fn is_constrained(self) -> bool {
        matches!(self, Self::UltraLow | Self::Low)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::UltraLow => "ultra_low",
            Self::Low => "low",
            Self::Standard => "standard",
            Self::High => "high",
        }
    }
}

/// Cached device memory tier for this process.
/// Overridable via `RUSTUDIO_MEMORY_TIER=ultra_low|low|standard|high` or `RUSTUDIO_LOW_RAM=1`.
pub fn memory_tier() -> MemoryTier {
    static TIER: OnceLock<MemoryTier> = OnceLock::new();
    *TIER.get_or_init(|| {
        let env_override = std::env::var("RUSTUDIO_MEMORY_TIER").ok();
        let low_ram = std::env::var("RUSTUDIO_LOW_RAM")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"));
        MemoryTier::classify(
            cfg!(target_os = "android"),
            cfg!(target_pointer_width = "32"),
            crate::platform::total_ram_mb(),
            env_override.as_deref(),
            low_ram,
        )
    })
}

static MEMORY_PRESSURE_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Signals all subsystems (renderer, caches, Play worker Luau VMs) that the OS
/// reported low memory or physical RAM fell below the safety floor.
pub fn signal_memory_pressure() -> u64 {
    MEMORY_PRESSURE_EPOCH.fetch_add(1, Ordering::AcqRel) + 1
}

/// Monotonic counter incremented by [`signal_memory_pressure`]. Subsystems
/// compare against their last observed value to run one-shot emergency trims.
pub fn memory_pressure_epoch() -> u64 {
    MEMORY_PRESSURE_EPOCH.load(Ordering::Acquire)
}

/// Returns free heap pages to the system (glibc, and bionic on Android;
/// nothing elsewhere, where the allocator does it by itself).
pub fn trim() {
    #[cfg(all(target_os = "linux", target_env = "gnu", not(antt)))]
    {
        // SAFETY: malloc_trim only releases memory the allocator holds free.
        unsafe {
            libc::malloc_trim(0);
        }
    }
    #[cfg(all(target_os = "android", not(antt)))]
    {
        // bionic's allocators (scudo, jemalloc) keep freed pages for a
        // while too; `mallopt(M_PURGE, 0)` (malloc.h, API 28+) returns
        // them now, as malloc_trim does on glibc. What the process holds
        // is what `lmkd` judges it by, so a place closed or a Play session
        // ended should show in the resident size at once.
        const M_PURGE: libc::c_int = -101;
        extern "C" {
            // (bionic's; the libc crate doesn't declare it for Android)
            fn mallopt(param: libc::c_int, value: libc::c_int) -> libc::c_int;
        }
        // SAFETY: mallopt with M_PURGE only releases memory the allocator
        // holds free; an unknown option (an older bionic) returns 0.
        unsafe {
            mallopt(M_PURGE, 0);
        }
    }
}

/// Called every frame with whether assets are still loading: trims once,
/// a second after a burst of loading ends.
pub fn settle(busy: bool) {
    use std::sync::Mutex;
    use std::time::Instant;
    static STATE: Mutex<(bool, Option<Instant>)> = Mutex::new((false, None));
    let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if busy {
        *s = (true, None);
    } else if s.0 {
        match s.1 {
            None => s.1 = Some(Instant::now()),
            Some(t) if t.elapsed().as_secs_f32() >= 1.0 => {
                *s = (false, None);
                drop(s);
                trim();
            }
            Some(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_tier_classifies_arm32_and_ram_ranges() {
        assert_eq!(MemoryTier::classify(true, true, Some(3072), None, false), MemoryTier::UltraLow);
        assert_eq!(MemoryTier::classify(true, false, Some(2850), None, false), MemoryTier::UltraLow);
        assert_eq!(MemoryTier::classify(true, false, Some(4096), None, false), MemoryTier::Low);
        assert_eq!(MemoryTier::classify(true, false, Some(6000), None, false), MemoryTier::Low);
        assert_eq!(MemoryTier::classify(true, false, Some(8192), None, false), MemoryTier::Standard);
        assert_eq!(MemoryTier::classify(false, false, Some(16384), None, false), MemoryTier::High);
        assert_eq!(MemoryTier::classify(false, false, Some(16384), Some("ultra_low"), false), MemoryTier::UltraLow);
        assert_eq!(MemoryTier::classify(false, false, Some(16384), None, true), MemoryTier::UltraLow);
    }

    #[test]
    fn memory_pressure_epoch_is_monotonic() {
        let before = memory_pressure_epoch();
        let after = signal_memory_pressure();
        assert!(after > before);
        assert!(memory_pressure_epoch() >= after);
    }
}

// Ghost model for the verification scan (`.github/workflows/verify.yml`).
// cargo-antt's driver reads this file as text and compiles the specs with
// its own frontend; cargo never sees it (no `mod` declares this directory).
// The model restates `MemoryTier::classify_signals`' threshold decision
// independently, so the kernel checks the implementation against it
// rather than against itself. (Frontend subset: one top-level match on
// the parameters generates the clauses; no `||`, no nested matches, no
// guards; ghost numbers are Nat, matching the exec u64s' AnTT type.)

#[spec]
fn tier_of(android: bool, ptr32: bool, ram: Option<Nat>, low: bool) -> rust::MemoryTier {
    match (low, ptr32, android, ram) {
        (true, _, _, _) => rust::MemoryTier::UltraLow,
        (false, true, _, _) => rust::MemoryTier::UltraLow,
        (false, false, true, Some(mb)) => {
            if mb <= 3600 {
                rust::MemoryTier::UltraLow
            } else if mb <= 6400 {
                rust::MemoryTier::Low
            } else {
                rust::MemoryTier::Standard
            }
        }
        (false, false, true, None) => rust::MemoryTier::Standard,
        (false, false, false, Some(mb)) => {
            if mb <= 4096 {
                rust::MemoryTier::Low
            } else if mb <= 8192 {
                rust::MemoryTier::Standard
            } else {
                rust::MemoryTier::High
            }
        }
        (false, false, false, None) => rust::MemoryTier::High,
    }
}

#[spec]
fn constrained(t: rust::MemoryTier) -> bool {
    match t {
        rust::MemoryTier::UltraLow => true,
        rust::MemoryTier::Low => true,
        rust::MemoryTier::Standard => false,
        rust::MemoryTier::High => false,
    }
}

// Ghost model for the verification scan (`.github/workflows/verify.yml`).
// cargo-antt's driver reads this file as text and compiles the specs with
// its own frontend; cargo never sees it (no `mod` declares this directory).
// The model restates `MemoryTier::classify_signals`' threshold decision
// independently, so the kernel checks the implementation against it
// rather than against itself. (Frontend subset: one top-level match on
// the parameters generates the clauses; no `||`, no nested matches, no
// guards; ghost numbers are Nat, matching the exec u64s' AnTT type.
// Specs live in their own module and cannot name exec types — the exec
// MemoryTier reaches the model through `tier_view` in views.rs.)

enum Tier {
    UltraLow,
    Low,
    Standard,
    High,
}

#[spec]
fn tier_of(android: bool, ptr32: bool, ram: Option<Nat>, lowram: bool) -> Tier {
    match (lowram, ptr32, android, ram) {
        (true, _, _, _) => UltraLow,
        (false, true, _, _) => UltraLow,
        (false, false, true, Some(mb)) => {
            if mb <= 3600 {
                UltraLow
            } else if mb <= 6400 {
                Low
            } else {
                Standard
            }
        }
        (false, false, true, None) => Standard,
        (false, false, false, Some(mb)) => {
            if mb <= 4096 {
                Low
            } else if mb <= 8192 {
                Standard
            } else {
                High
            }
        }
        (false, false, false, None) => High,
    }
}

#[spec]
fn constrained(t: Tier) -> bool {
    match t {
        UltraLow => true,
        Low => true,
        Standard => false,
        High => false,
    }
}

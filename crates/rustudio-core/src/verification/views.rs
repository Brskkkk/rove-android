// Views for the verification scan: exec values seen from the model
// (compiled into the Lib module, where the exec types are in scope).

#[spec]
fn tier_view(t: rust::MemoryTier) -> Tier {
    match t {
        rust::MemoryTier::UltraLow => UltraLow,
        rust::MemoryTier::Low => Low,
        rust::MemoryTier::Standard => Standard,
        rust::MemoryTier::High => High,
    }
}

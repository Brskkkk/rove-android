#pragma once
// Ordered replication deltas applied to the live World, once per frame
// under a wall-time budget.
// Behaviour spec: live_remote::apply_ordered (ordered document writes) and
// the player's frame driver in live_join.rs (drain budget grows with queue
// depth and head-of-line age instead of replaying per chunk). This module
// owns only the ordered apply + budget accounting; packet decoding (Rove
// wire) feeds it Batches.
#include "roveplayer/instance.hpp"
#include <chrono>
#include <deque>

namespace rove {
enum class OpKind { CreateInstance, DestroyInstance, SetProperty, SetAttribute, SetName, AddTag, RemoveTag, Reparent };
struct Op {
    OpKind kind = OpKind::SetProperty;
    InstanceId target = 0;        // instance the op acts on
    InstanceId parent = 0;        // CreateInstance / Reparent
    std::string className;        // CreateInstance
    std::string name;             // CreateInstance / SetName
    std::string key;              // SetProperty / SetAttribute
    Value value;                  // SetProperty / SetAttribute
    std::string tag;              // AddTag / RemoveTag
};
struct Batch {
    uint64_t seq = 0;
    std::vector<Op> ops;
    // Wire tag 13 followed this (chunk of a) batch: end of initial JoinData.
    bool initialWorldTag = false;
    bool completedChunk = true;  // false for a budgeted prefix of a wire batch
};

class ReplicationApplier {
public:
    explicit ReplicationApplier(World& world) : world_(world) {}
    bool applyBatch(const Batch& batch);            // false = dropped stale
    struct DrainResult { size_t batches = 0, ops = 0, remaining = 0; };
    // Apply queued batches until the budget (microseconds) runs out.
    // A started batch always finishes; the budget is checked between batches.
    DrainResult drain(std::deque<Batch>& queue, long budgetMicros);
    struct Counters { uint64_t appliedBatches = 0, appliedOps = 0, droppedStale = 0, failedOps = 0; };
    const Counters& counters() const { return counters_; }
    uint64_t lastSeq() const { return lastSeq_; }
    void resetSeq() { lastSeq_ = 0; }
private:
    bool applyOp(const Op& op);
    World& world_;
    uint64_t lastSeq_ = 0;
    Counters counters_;
};
} // namespace rove

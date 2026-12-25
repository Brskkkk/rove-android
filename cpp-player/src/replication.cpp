#include "roveplayer/replication.hpp"

namespace rove {
bool ReplicationApplier::applyOp(const Op& op) {
    bool ok = false;
    switch (op.kind) {
        case OpKind::CreateInstance:
            world_.createWithId(op.target, op.className, op.name, op.parent); ok = true; break;
        case OpKind::DestroyInstance: ok = world_.destroy(op.target); break;
        case OpKind::SetProperty: ok = world_.setProperty(op.target, op.key, op.value); break;
        case OpKind::SetAttribute: ok = world_.setAttribute(op.target, op.key, op.value); break;
        case OpKind::SetName: ok = world_.setName(op.target, op.name); break;
        case OpKind::AddTag: ok = world_.addTag(op.target, op.tag); break;
        case OpKind::RemoveTag: ok = world_.removeTag(op.target, op.tag); break;
        case OpKind::Reparent: ok = world_.reparent(op.target, op.parent); break;
    }
    if (!ok) ++counters_.failedOps;
    return ok;
}
bool ReplicationApplier::applyBatch(const Batch& batch) {
    if (batch.seq != 0 && batch.seq <= lastSeq_) { ++counters_.droppedStale; return false; }
    for (const Op& op : batch.ops) { applyOp(op); ++counters_.appliedOps; }
    if (batch.seq > lastSeq_) lastSeq_ = batch.seq;
    ++counters_.appliedBatches;
    return true;
}
ReplicationApplier::DrainResult ReplicationApplier::drain(std::deque<Batch>& queue, long budgetMicros) {
    using namespace std::chrono;
    auto deadline = steady_clock::now() + microseconds(budgetMicros);
    DrainResult r;
    while (!queue.empty()) {
        if (r.batches > 0 && steady_clock::now() >= deadline) break;
        const Batch& b = queue.front();
        size_t ops = b.ops.size();
        if (applyBatch(b)) { ++r.batches; r.ops += ops; }
        queue.pop_front();
    }
    r.remaining = queue.size();
    return r;
}
} // namespace rove

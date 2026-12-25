#pragma once
// Converts replication action batches (JSON over the Rust bridge) into the
// typed C++ Ops the live World applies. Behaviour spec is the v9 Rust
// player's Live::apply (crates/rustudio-live/src/live.rs) over the same
// {"kind":"create"|"set"|"remove"|"attribute"|"event", ...} actions:
//  - create: node id/class/name/parent + node.properties, waiting-parent
//    children reparent when their parent finally arrives
//  - set: fields (Name and Parent are structural), plus attribute_snapshot
//  - remove / attribute: destroy / attribute write
//  - event: counted and skipped here; script-visible dispatch belongs to
//    the Luau milestone, exactly as events are world-invisible in Live::apply
// Wire ids are strings ("9:1"); they are mapped to stable World ids for the
// life of one join. reset() drops the map (teleport/leave) so a fresh place
// starts clean. Value shapes not converted yet are counted, never invented.
#include "roveplayer/json.hpp"
#include "roveplayer/replication.hpp"
#include <map>
#include <optional>
#include <set>
#include <string>
#include <vector>

namespace rove {
class ReplicationJsonConverter {
public:
    struct Stats {
        uint64_t creates = 0, sets = 0, removes = 0, attributes = 0;
        uint64_t eventsSkipped = 0, unknownActions = 0, unconvertedValues = 0;
        uint64_t waitingReparents = 0, attributeDeletesSkipped = 0;
        uint64_t batches = 0, ops = 0;
    };
    // One bridge chunk: {"actions":[...], "initial_world_tag":bool,
    // "completed":bool}. Returns false (with error) on malformed JSON;
    // a well-formed chunk with no actions yields one empty Batch.
    bool convertChunk(const std::string& chunkJson, Batch& out, std::string& error);
    void reset();
    const Stats& stats() const { return stats_; }
    uint64_t mappedId(const std::string& wireId) const;  // 0 if unseen
    std::optional<std::string> wireIdFor(InstanceId id) const;
    // (scope << 32) | index for a wire id "scope:index" — the physics
    // uplink's root key, parsed exactly as v9's parse_wire_id does
    // (both halves u32, scope 0 rejected). nullopt when unusable.
    std::optional<uint64_t> poseRootKey(InstanceId id) const;
private:
    InstanceId idFor(const std::string& wireId);
    std::optional<Value> convertValue(const Json& v);
    std::optional<std::string> nameOf(const Json* v) const;
    // Parent wire id from a node.parent / fields.Parent value. nullopt with
    // present=true means explicit null/clear; present=false means absent.
    bool parentWire(const Json* v, std::string& wireId, bool& present) const;
    void applyAttributesSnapshot(InstanceId target, const Json* snapshot, Batch& batch);
    void convertAction(const Json& action, Batch& batch);

    std::map<std::string, InstanceId> ids_;
    std::map<InstanceId, std::string> revIds_;
    std::map<std::string, std::vector<std::string>> waitingChildren_;  // parent wire -> child wires
    std::map<InstanceId, std::set<std::string>> attributeNames_;       // for snapshot deletions
    uint64_t nextId_ = 1;
    uint64_t nextSeq_ = 1;
    Stats stats_;
};
} // namespace rove

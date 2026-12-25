#pragma once
// Player session driver: join, per-frame replication drain, and in-game
// teleport/redirect (the Blox Fruits sea-switch case). Behaviour mirror of
// v9's LiveJoin Phase E: a server redirect is validated, the old place is
// torn down (world, replication sequence, GPU buffers), auth/settings and
// the teleport code are preserved, and a fresh teleport join is issued —
// all in-app, never via Studio, bounded to 3 rejoins per manual join.
#include "roveplayer/replication.hpp"
#include "roveplayer/transport.hpp"
#include <deque>

namespace rove {
struct SessionSettings {
    std::string cookieRef;   // opaque auth reference, preserved across teleport
    double graphicsQuality = 0.5;
    bool fullscreen = false;
    int resolutionScalePercent = 100;
};

class PlayerSession {
public:
    enum class State { Idle, Joining, Playing, Teleporting, Failed };
    static constexpr int kMaxTeleportRejoins = 3;

    explicit PlayerSession(Transport& transport) : transport_(transport), applier_(world_) {}

    bool joinPlace(uint64_t placeId, std::string& error);
    void frame(long budgetMicros = 4000);
    bool handleTeleport(const Redirect& redirect, std::string& error);
    void leave();

    State state() const { return state_; }
    uint64_t currentPlace() const { return currentPlace_; }
    int teleportRejoins() const { return teleportRejoins_; }
    uint64_t ignoredRedirects() const { return ignoredRedirects_; }
    uint64_t teardowns() const { return teardowns_; }
    uint64_t gpuGeneration() const { return gpuGeneration_; }
    const World& world() const { return world_; }
    World& world() { return world_; }  // character controller writes root CFrame
    Transport& transport() { return transport_; }
    // Reverse wire-id lookup forwarded to the transport (m8c).
    std::optional<uint64_t> poseRootKey(InstanceId id) const { return transport_.poseRootKey(id); }
    std::optional<std::string> wireIdFor(InstanceId id) const { return transport_.wireIdFor(id); }
    // Asset fetch for the cache worker: forwards with the current place
    // so place-scoped delivery resolves like the Rust session does.
    bool fetchAssetBytes(uint64_t assetId, std::optional<uint64_t> version,
                         std::vector<uint8_t>& out) {
        return transport_.fetchAssetBytes(assetId, version, currentPlace_, out);
    }
    const ReplicationApplier& applier() const { return applier_; }
    SessionSettings& settings() { return settings_; }
    const std::string& lastError() const { return lastError_; }
    std::string statusLine() const;

private:
    bool connectTarget(const JoinTarget& target, std::string& error);
    void teardownPlace();

    Transport& transport_;
    World world_;
    ReplicationApplier applier_;
    std::deque<Batch> queue_;
    SessionSettings settings_;
    State state_ = State::Idle;
    uint64_t currentPlace_ = 0;
    int teleportRejoins_ = 0;
    uint64_t ignoredRedirects_ = 0;
    uint64_t teardowns_ = 0;
    uint64_t gpuGeneration_ = 0;   // bumped on teardown: Vulkan buffers die with the old place
    std::string lastError_;
};
} // namespace rove

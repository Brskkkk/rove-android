#pragma once
// Network boundary between the client and a joined server.
// Behaviour spec: crates/rustudio-join session/live_world plus
// rove/client-core session/wire — allocation -> login packets ->
// WebTransport session -> ordered replication batches, with server
// teleport/redirect surfacing as a rejoin target instead of a hang.
// This milestone defines the boundary the frame loop drives; the wire
// implementation (TLS/WebTransport + packet decode) ports the Rove
// behaviour as its own milestone and is NOT stubbed as working here.
#include "roveplayer/join_target.hpp"
#include "roveplayer/replication.hpp"
#include <cstdint>
#include <functional>
#include <optional>

namespace rove {
struct Redirect {
    uint64_t placeId = 0;
    std::optional<std::string> reservedServerAccessCode;  // secret, redacted in logs
    JoinTarget toJoinTarget() const { return JoinTarget::teleport(placeId, reservedServerAccessCode); }
};
struct TransportEvents {
    std::vector<Batch> batches;              // ordered replication, ready to drain
    std::optional<Redirect> redirect;        // server teleport: rejoin, don't freeze
};
// One stepped character pose for the physics uplink, exactly what v9's
// frame driver publishes via LiveWorld::set_character_pose_with_state_at:
// rootKey is (scope << 32) | index of the character root's wire id,
// humanoidState is the Enum.HumanoidStateType byte (8 Running, 5
// Freefall, 3 Jumping, ...). Velocity is carried, never omitted: it is
// what everyone else's interpolation propagates.
struct CharacterPoseInput {
    uint64_t rootKey = 0;
    Vec3 position{};
    double rotation[9] = {1,0,0,0,1,0,0,0,1};
    Vec3 velocity{};
    bool grounded = false;
    uint8_t humanoidState = 8;
};
class Transport {
public:
    virtual ~Transport() = default;
    // cookieRef is an opaque handle to the signed-in cookie (Wallet/secure
    // store on device); the raw cookie never enters this layer's logs.
    virtual bool connect(const JoinTarget& target, const std::string& cookieRef, std::string& error) = 0;
    virtual std::optional<TransportEvents> poll() = 0;
    virtual void sendInput(const Vec3& moveDirection, bool jumpHeld) = 0;
    // Structured uplink (m4). Defaults: unsupported (false / no-op), so
    // transports without a session behind them fail honestly.
    virtual bool sendCharacterPose(const CharacterPoseInput&) { return false; }
    virtual void clearCharacterPose() {}
    virtual bool queueHumanoidState(const std::string& humanoidWireId,
                                    const std::string& rootWireId, uint32_t state) {
        (void)humanoidWireId; (void)rootWireId; (void)state;
        return false;
    }
    // Wire-id reverse lookup (m8c): the character controller needs the
    // root's pose key and both wire strings. Defaults: unknown, so
    // transports without a replication converter fail honestly.
    // Asset bytes for rbxassetid content (meshes/textures). Default:
    // unsupported, cache falls back to procedural shapes honestly.
    virtual bool fetchAssetBytes(uint64_t /*assetId*/, std::optional<uint64_t> /*version*/,
                                 uint64_t /*placeId*/, std::vector<uint8_t>& /*out*/) { return false; }
    virtual std::optional<uint64_t> poseRootKey(InstanceId) const { return std::nullopt; }
    virtual std::optional<std::string> wireIdFor(InstanceId) const { return std::nullopt; }
    virtual void disconnect() = 0;
};
class NullTransport : public Transport {
public:
    bool connect(const JoinTarget&, const std::string&, std::string& error) override {
        error = "network transport not implemented yet (wire milestone next)";
        return false;
    }
    std::optional<TransportEvents> poll() override { return std::nullopt; }
    void sendInput(const Vec3&, bool) override {}
    void disconnect() override {}
};
} // namespace rove

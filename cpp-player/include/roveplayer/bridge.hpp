#pragma once
// Transport over Rove's existing Rust networking, used AS-IS.
// The Rust side (crates/rustudio-join/src/bridge.rs) wraps the same
// start_live / start_live_teleport + LiveWorld path player v9 uses:
// allocation, sign-in, WebTransport session and redirect publishing all
// stay in Rust. This header is only the C++ frontend binding to that C ABI.
// cookieRef is an opaque reference the platform layer resolves to the
// signed-in cookie at connect time; the value is never logged here.
#include "roveplayer/replication_json.hpp"
#include "roveplayer/transport.hpp"
#include <cstdint>
#include <functional>
#include <mutex>

namespace rove {
// The C ABI surface (all optional in host tests, which inject a fake).
struct BridgeApi {
    std::function<void*()> create;
    std::function<int(void*, uint64_t, int, const char*, const char*)> join;
    std::function<int(void*)> running;
    // 1 redirect taken, 0 none, <0 error. Code string freed via freeString.
    std::function<int(void*, uint64_t*, int*, char**)> takeRedirect;
    std::function<void(char*)> freeString;
    std::function<void(void*)> requestStop;
    std::function<void(void*)> destroy;
    // Optional (m3): one budgeted replication chunk as a JSON string the
    // caller frees via freeString; null when nothing is pending. Absent on
    // the m2 ABI, in which case poll() simply carries no batches yet.
    std::function<char*(void*, int)> takeChunkJson;
    // Optional (m4): input uplink over the same session. 1 = accepted.
    std::function<int(void*, uint64_t, const float*, const double*, const double*, int, int)> setCharacterPose;
    std::function<void(void*)> clearCharacterPose;
    std::function<int(void*, const char*, const char*, uint32_t)> queueHumanoidState;
    // Optional (asset slice): authenticated asset download over the same
    // session. 1 = ok, out buffer freed via freeAssetBytes.
    std::function<int(void*, uint64_t, uint64_t, uint64_t, uint8_t**, uint64_t*)> fetchAsset;
    std::function<void(uint8_t*, uint64_t)> freeAssetBytes;
    bool complete() const {
        return create && join && running && takeRedirect && freeString && requestStop && destroy;
    }
};
// Binds to the real Rust bridge when linked (Android); the weak-symbol
// resolver lives in the Android shell. Empty until librove_bridge is linked.
BridgeApi nativeBridgeApi();

class RoveBridgeTransport : public Transport {
public:
    explicit RoveBridgeTransport(BridgeApi api) : api_(std::move(api)) {}
    ~RoveBridgeTransport() override { disconnect(); }
    bool connect(const JoinTarget& target, const std::string& cookieRef, std::string& error) override;
    std::optional<TransportEvents> poll() override;
    void sendInput(const Vec3&, bool) override;  // legacy thin seam; real uplink is below
    bool sendCharacterPose(const CharacterPoseInput& pose) override;
    void clearCharacterPose() override;
    bool queueHumanoidState(const std::string& humanoidWireId,
                            const std::string& rootWireId, uint32_t state) override;
    bool fetchAssetBytes(uint64_t assetId, std::optional<uint64_t> version,
                         uint64_t placeId, std::vector<uint8_t>& out) override;
    std::optional<uint64_t> poseRootKey(InstanceId id) const override { return converter_.poseRootKey(id); }
    std::optional<std::string> wireIdFor(InstanceId id) const override { return converter_.wireIdFor(id); }
    void disconnect() override;
    bool connected() const { return handle_ != nullptr; }
    uint64_t lastPlace() const { return lastPlace_; }
    const ReplicationJsonConverter::Stats& replicationStats() const { return converter_.stats(); }
private:
    BridgeApi api_;
    void* handle_ = nullptr;
    uint64_t lastPlace_ = 0;
    ReplicationJsonConverter converter_;
    // Held across a whole fetch and around connect/disconnect so the
    // asset worker thread can never call into a destroyed bridge handle.
    std::recursive_mutex fetchMutex_;
};
} // namespace rove

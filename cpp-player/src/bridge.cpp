#include "roveplayer/bridge.hpp"
#include <cstdlib>

namespace rove {
// Host build (and tests) have no Rust bridge linked: an empty API whose
// connect fails honestly. The Android shell overrides nativeBridgeApi()
// with weak-symbol bindings to librove_bridge when it is linked in.
__attribute__((weak)) BridgeApi nativeBridgeApi() { return BridgeApi{}; }

bool RoveBridgeTransport::fetchAssetBytes(uint64_t assetId, std::optional<uint64_t> version,
                                          uint64_t placeId, std::vector<uint8_t>& out) {
    std::lock_guard<std::recursive_mutex> lk(fetchMutex_);
    if (!handle_ || !api_.complete() || !api_.fetchAsset || !api_.freeAssetBytes || assetId == 0) return false;
    uint8_t* ptr = nullptr;
    uint64_t len = 0;
    int rc = api_.fetchAsset(handle_, assetId, version.value_or(0), placeId, &ptr, &len);
    if (rc != 1 || !ptr) {
        if (ptr) api_.freeAssetBytes(ptr, len);
        return false;
    }
    out.assign(ptr, ptr + len);
    api_.freeAssetBytes(ptr, len);
    return true;
}

bool RoveBridgeTransport::connect(const JoinTarget& target, const std::string& cookieRef,
                                  std::string& error) {
    std::lock_guard<std::recursive_mutex> lk(fetchMutex_);
    if (!api_.complete()) {
        error = "rove bridge not linked in this build (librove_bridge missing)";
        return false;
    }
    if (target.placeId == 0) { error = "place id is 0"; return false; }
    disconnect();
    handle_ = api_.create();
    if (!handle_) { error = "rove bridge create failed"; return false; }
    const std::string code = target.reservedServerAccessCode.value_or("");
    int rc = api_.join(handle_, target.placeId, target.isTeleport ? 1 : 0,
                       target.isTeleport && target.reservedServerAccessCode ? code.c_str() : nullptr,
                       cookieRef.c_str());
    if (rc != 0) {
        error = "rove bridge join failed rc=" + std::to_string(rc);
        api_.destroy(handle_); handle_ = nullptr;
        return false;
    }
    lastPlace_ = target.placeId;
    converter_.reset();
    return true;
}

std::optional<TransportEvents> RoveBridgeTransport::poll() {
    if (!handle_ || !api_.complete()) return std::nullopt;
    TransportEvents ev;
    bool any = false;
    uint64_t place = 0; int hasPlace = 0; char* code = nullptr;
    int rc = api_.takeRedirect(handle_, &place, &hasPlace, &code);
    if (code) {
        std::string reserved = code;
        api_.freeString(code);
        if (rc == 1) {
            Redirect r;
            r.placeId = hasPlace ? place : 0;
            r.reservedServerAccessCode = reserved;
            ev.redirect = r;
            any = true;
        }
    } else if (rc == 1) {
        Redirect r;
        r.placeId = hasPlace ? place : 0;
        ev.redirect = r;
        any = true;
    }
    if (api_.takeChunkJson) {
        // One budgeted chunk per poll; the frame loop polls again next frame.
        char* json = api_.takeChunkJson(handle_, 512);
        if (json) {
            std::string err;
            Batch batch;
            if (converter_.convertChunk(json, batch, err)) {
                ev.batches.push_back(std::move(batch));
                any = true;
            }
            if (api_.freeString) api_.freeString(json);
        }
    }
    if (any) return ev;
    if (api_.running(handle_)) return TransportEvents{};
    return std::nullopt;
}

void RoveBridgeTransport::sendInput(const Vec3&, bool) {}

bool RoveBridgeTransport::sendCharacterPose(const CharacterPoseInput& pose) {
    if (!handle_ || !api_.complete() || !api_.setCharacterPose || pose.rootKey == 0) return false;
    const float pos[3] = {static_cast<float>(pose.position.x),
                          static_cast<float>(pose.position.y),
                          static_cast<float>(pose.position.z)};
    const double vel[3] = {pose.velocity.x, pose.velocity.y, pose.velocity.z};
    return api_.setCharacterPose(handle_, pose.rootKey, pos, pose.rotation, vel,
                                 pose.grounded ? 1 : 0, pose.humanoidState) == 1;
}

void RoveBridgeTransport::clearCharacterPose() {
    if (handle_ && api_.complete() && api_.clearCharacterPose) api_.clearCharacterPose(handle_);
}

bool RoveBridgeTransport::queueHumanoidState(const std::string& humanoidWireId,
                                             const std::string& rootWireId, uint32_t state) {
    if (!handle_ || !api_.complete() || !api_.queueHumanoidState) return false;
    return api_.queueHumanoidState(handle_, humanoidWireId.c_str(), rootWireId.c_str(), state) == 0;
}

void RoveBridgeTransport::disconnect() {
    std::lock_guard<std::recursive_mutex> lk(fetchMutex_);
    if (handle_ && api_.complete()) {
        api_.requestStop(handle_);
        api_.destroy(handle_);
    }
    handle_ = nullptr;
    converter_.reset();
}
} // namespace rove

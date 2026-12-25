#include "roveplayer/bridge.hpp"
#include <cstdlib>

namespace rove {
// Host build (and tests) have no Rust bridge linked: an empty API whose
// connect fails honestly. The Android shell overrides nativeBridgeApi()
// with weak-symbol bindings to librove_bridge when it is linked in.
__attribute__((weak)) BridgeApi nativeBridgeApi() { return BridgeApi{}; }

bool RoveBridgeTransport::connect(const JoinTarget& target, const std::string& cookieRef,
                                  std::string& error) {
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
    return true;
}

std::optional<TransportEvents> RoveBridgeTransport::poll() {
    if (!handle_ || !api_.complete()) return std::nullopt;
    uint64_t place = 0; int hasPlace = 0; char* code = nullptr;
    int rc = api_.takeRedirect(handle_, &place, &hasPlace, &code);
    std::optional<std::string> reserved;
    if (code) {
        reserved = std::string(code);
        api_.freeString(code);
    }
    if (rc == 1) {
        TransportEvents ev;
        Redirect r;
        r.placeId = hasPlace ? place : 0;
        r.reservedServerAccessCode = reserved;
        ev.redirect = r;
        return ev;
    }
    if (rc == 0 && api_.running(handle_)) return TransportEvents{};
    return std::nullopt;
}

void RoveBridgeTransport::sendInput(const Vec3&, bool) {}

void RoveBridgeTransport::disconnect() {
    if (handle_ && api_.complete()) {
        api_.requestStop(handle_);
        api_.destroy(handle_);
    }
    handle_ = nullptr;
}
} // namespace rove

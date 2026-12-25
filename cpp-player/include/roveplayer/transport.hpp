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
class Transport {
public:
    virtual ~Transport() = default;
    // cookieRef is an opaque handle to the signed-in cookie (Wallet/secure
    // store on device); the raw cookie never enters this layer's logs.
    virtual bool connect(const JoinTarget& target, const std::string& cookieRef, std::string& error) = 0;
    virtual std::optional<TransportEvents> poll() = 0;
    virtual void sendInput(const Vec3& moveDirection, bool jumpHeld) = 0;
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

#include "roveplayer/join_target.hpp"
#include <cctype>

namespace rove {
bool isCanonicalUuid(const std::string& s) {
    if (s.size() != 36) return false;
    for (size_t i = 0; i < s.size(); ++i) {
        if (i == 8 || i == 13 || i == 18 || i == 23) { if (s[i] != '-') return false; }
        else if (!std::isxdigit(static_cast<unsigned char>(s[i]))) return false;
    }
    return true;
}
JoinTarget JoinTarget::place(uint64_t id) { JoinTarget t; t.placeId = id; return t; }
JoinTarget JoinTarget::server(uint64_t id, std::string job) {
    JoinTarget t = place(id); t.jobId = std::move(job); return t;
}
JoinTarget JoinTarget::teleport(uint64_t id, std::optional<std::string> code) {
    JoinTarget t = place(id); t.isTeleport = true;
    if (code && !code->empty()) t.reservedServerAccessCode = std::move(code);
    return t;
}
JoinTarget JoinTarget::privateServer(uint64_t id, std::string cred, InviteKind kind) {
    JoinTarget t = place(id);
    t.selection = Selection::UserSelectedPrivateServer;
    t.privateCredential = std::move(cred); t.privateKind = kind; return t;
}
std::optional<JoinTarget::RequestShape> JoinTarget::requestShape(std::string& error) const {
    error.clear();
    if (!isPlayable) { error = "Target is not verified playable"; return std::nullopt; }
    bool priv = selection == Selection::UserSelectedPrivateServer;
    if (priv && (!privateCredential || privateCredential->empty())) {
        error = "Private server selection needs its invite credential"; return std::nullopt;
    }
    if (!priv && privateCredential) { error = "Unexpected private invite"; return std::nullopt; }
    RequestShape shape;
    shape.isTeleport = isTeleport;
    shape.path = priv ? "/v1/join-private-game" : "/v1/join-game";
    shape.fields["placeId"] = std::to_string(placeId);
    shape.fields["isTeleport"] = isTeleport ? "true" : "false";
    if (priv) {
        shape.fields[privateKind == InviteKind::LinkCode ? "linkCode" : "accessCode"] = *privateCredential;
    }
    if (jobId) {
        if (priv || !isCanonicalUuid(*jobId)) { error = "Invalid public server selection"; return std::nullopt; }
        shape.fields["gameId"] = *jobId;
        shape.path = "/v1/join-game-instance";
    }
    return shape;
}
std::string JoinTarget::describe() const {
    std::string out = "place=" + std::to_string(placeId);
    if (jobId) out += " server";
    if (selection == Selection::UserSelectedPrivateServer) out += " private";
    if (isTeleport) out += " teleport";
    if (reservedServerAccessCode) out += " reserved=[REDACTED]";
    if (privateCredential) out += " credential=[REDACTED]";
    return out;
}
} // namespace rove

#pragma once
// What to join, and the allocation request shape it produces.
// Behaviour spec: JoinTarget/PrivateInvite/request_shape in
// crates/rustudio-join/src/allocation.rs — public place (matchmaker),
// a specific server (gameId), private server (linkCode/accessCode), and
// teleport continues (isTeleport). Place-ID join is the home entry;
// teleport targets are what a server redirect hands back.
#include <cstdint>
#include <map>
#include <optional>
#include <string>

namespace rove {
enum class Selection { OwnedPublicPlace, UserSelectedPlace, UserSelectedPrivateServer };
enum class InviteKind { LinkCode, OwnedAccessCode };

struct JoinTarget {
    uint64_t placeId = 0;
    bool isPlayable = true;
    Selection selection = Selection::UserSelectedPlace;
    std::optional<std::string> jobId;          // gameId for a specific server
    bool isTeleport = false;
    // Reserved-server code for a teleport join. A secret: never printed
    // whole (describe() redacts it), never sent as a gamejoin field
    // without device proof, exactly as in the Rust allocation layer.
    std::optional<std::string> reservedServerAccessCode;
    std::optional<std::string> privateCredential;   // linkCode/accessCode value
    InviteKind privateKind = InviteKind::LinkCode;

    static JoinTarget place(uint64_t placeId);
    static JoinTarget server(uint64_t placeId, std::string jobId);
    static JoinTarget teleport(uint64_t placeId, std::optional<std::string> reservedCode);
    static JoinTarget privateServer(uint64_t placeId, std::string credential, InviteKind kind);

    struct RequestShape { std::string path; std::map<std::string, std::string> fields; bool isTeleport = false; };
    // Errors via `error` (empty on success). Mirrors request_shape's rules:
    // playable only, private needs a matching credential, job ids are UUIDs.
    std::optional<RequestShape> requestShape(std::string& error) const;
    std::string describe() const;              // credential-safe, for status lines
};
bool isCanonicalUuid(const std::string& s);
} // namespace rove

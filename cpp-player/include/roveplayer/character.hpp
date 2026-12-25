#pragma once
// Local character controller (m8c): the piece that was dead through v9.
// Resolves the local character like v9's character_root_frame
// (crates/rustudio-player/src/live_join.rs): Players service under the
// DataModel root -> LocalPlayer $ref -> Character $ref -> PrimaryPart
// $ref, falling back to Humanoid.RootPart, then a HumanoidRootPart /
// Torso child. Integrates camera-relative movement (or a game-set
// Humanoid.MoveDirection), WalkSpeed/JumpHeight/JumpPower and workspace
// Gravity (rustudio mech constants), writes the root CFrame back into
// the World, publishes one CharacterPose per step, and queues a
// humanoid-state change only on change (3 Jumping, 5 Freefall, 8 Running).
// Grounding is an axis-aligned scan over renderable collidable parts;
// rotated parts are ignored by the scan (stated limitation).
#include "roveplayer/instance.hpp"
#include "roveplayer/transport.hpp"
#include <cstdint>
#include <optional>
namespace rove {
class PlayerSession;
struct ResolvedCharacter {
    InstanceId character = 0, root = 0, humanoid = 0;  // humanoid may be 0
    double walkSpeed = 16.0, jumpHeight = 7.2, jumpPower = 50.0;
    bool useJumpPower = false, autoRotate = true;
    double gravity = 196.2;
};
std::optional<ResolvedCharacter> resolveLocalCharacter(const World& world);
class CharacterController {
public:
    struct Result {
        bool resolved = false, poseSent = false, stateQueued = false;
        bool grounded = false;
        uint8_t state = 8;  // Enum.HumanoidStateType byte
        Vec3 position{}, velocity{};
        InstanceId character = 0, root = 0, humanoid = 0;
    };
    Result step(PlayerSession& session, const Vec3& moveDirection, bool jumpPressed, double dt);
    Result step(World& world, Transport& transport, const Vec3& moveDirection, bool jumpPressed, double dt);
    void reset();
    bool resolved() const { return resolved_; }
    bool grounded() const { return grounded_; }
    uint8_t state() const { return state_; }
    InstanceId rootId() const { return rootId_; }
    // Camera focus: root position raised to head height (root + 2 studs).
    Vec3 focusPosition() const { return hasFocus_ ? Vec3{focus_.x, focus_.y + 2.0, focus_.z} : Vec3{0, 5, 0}; }
private:
    InstanceId rootId_ = 0;
    double vy_ = 0.0;
    bool grounded_ = false, hasGroundedInit_ = false;
    bool hasLastState_ = false;
    uint8_t lastState_ = 8, state_ = 8;
    bool hasLastWritten_ = false;
    Vec3 lastWritten_{};
    bool resolved_ = false, hasFocus_ = false;
    Vec3 focus_{};
};
} // namespace rove

#include "roveplayer/character.hpp"
#include "roveplayer/render_list.hpp"
#include "roveplayer/session.hpp"
#include <algorithm>
#include <cmath>
namespace rove {
namespace {
constexpr double kDefaultGravity = 196.2;   // mech::GRAVITY
constexpr double kDefaultWalkSpeed = 16.0;  // mech::WALK_SPEED
constexpr double kDefaultJumpHeight = 7.2;  // mech::JUMP_HEIGHT
constexpr double kDefaultJumpPower = 50.0;  // mech::JUMP_POWER
constexpr double kJumpTakeoffFactor = 1.06; // mech::JUMP_TAKEOFF_FACTOR
constexpr double kJumpSpeedMax = 1000.0;    // mech::JUMP_SPEED_MAX
constexpr double kStepTolerance = 0.55;     // studs of step-up/step-down while grounded
constexpr double kTeleportAdoptDistance = 2.0;

std::optional<double> numProp(const World& w, InstanceId id, const char* key) {
    const Value* v = w.getProperty(id, key);
    if (!v) return std::nullopt;
    if (const double* d = v->as<double>()) return *d;
    if (const int64_t* i = v->as<int64_t>()) return static_cast<double>(*i);
    return std::nullopt;
}
bool boolProp(const World& w, InstanceId id, const char* key, bool dflt) {
    const Value* v = w.getProperty(id, key);
    if (!v) return dflt;
    if (const bool* b = v->as<bool>()) return *b;
    return dflt;
}
InstanceId refProp(const World& w, InstanceId id, const char* key) {
    const Value* v = w.getProperty(id, key);
    if (!v) return 0;
    if (const RefValue* r = v->as<RefValue>()) return r->id;
    return 0;
}
std::optional<Vec3> vecProp(const World& w, InstanceId id, const char* key) {
    const Value* v = w.getProperty(id, key);
    if (!v) return std::nullopt;
    if (const Vec3* p = v->as<Vec3>()) return *p;
    return std::nullopt;
}
std::optional<CFrame> frameOf(const World& w, InstanceId id) {
    if (const Value* v = w.getProperty(id, "CFrame")) {
        if (const CFrame* c = v->as<CFrame>()) return *c;
    }
    if (auto p = vecProp(w, id, "Position")) return CFrame::identity(*p);
    return std::nullopt;
}
Vec3 sizeOf(const World& w, InstanceId id, const Vec3& dflt) {
    if (auto s = vecProp(w, id, "Size")) return *s;
    return dflt;
}
bool isDescendantOrSelf(const World& w, InstanceId id, InstanceId ancestor) {
    InstanceId cur = id;
    for (int i = 0; i < 128 && cur != 0; ++i) {
        if (cur == ancestor) return true;
        const Instance* n = w.find(cur);
        if (!n) return false;
        cur = n->parent;
    }
    return false;
}
InstanceId childByName(const World& w, InstanceId parent, const char* name) {
    const Instance* p = w.find(parent);
    if (!p) return 0;
    for (InstanceId c : p->children) {
        const Instance* n = w.find(c);
        if (n && n->name == name) return c;
    }
    return 0;
}
double standOffsetFor(const World& w, InstanceId root) {
    Vec3 s = sizeOf(w, root, Vec3{2, 2, 1});
    double off = s.y * 1.5;  // HRP centre sits 1.5x its height over the feet
    return std::min(10.0, std::max(0.25, std::fabs(off)));
}
// Highest collidable top face at (x,z) whose top is <= maxTop, over
// axis-aligned renderable parts outside the character subtree.
std::optional<double> supportTop(const World& w, InstanceId character, double x, double z, double maxTop) {
    std::optional<double> best;
    for (const Instance* n : w.all()) {
        if (!isRenderableClass(n->className)) continue;
        if (character != 0 && isDescendantOrSelf(w, n->id, character)) continue;
        if (!boolProp(w, n->id, "CanCollide", true)) continue;
        auto f = frameOf(w, n->id);
        if (!f) continue;
        const Vec3 axes[3] = {f->right, f->up, f->look * -1.0};
        bool aligned = true;
        for (const Vec3& a : axes) {
            double m = std::max({std::fabs(a.x), std::fabs(a.y), std::fabs(a.z)});
            if (m < 0.99) { aligned = false; break; }
        }
        if (!aligned) continue;
        Vec3 s = sizeOf(w, n->id, Vec3{1, 1, 1});
        double hx = (std::fabs(axes[0].x) * s.x + std::fabs(axes[1].x) * s.y + std::fabs(axes[2].x) * s.z) * 0.5;
        double hy = (std::fabs(axes[0].y) * s.x + std::fabs(axes[1].y) * s.y + std::fabs(axes[2].y) * s.z) * 0.5;
        double hz = (std::fabs(axes[0].z) * s.x + std::fabs(axes[1].z) * s.y + std::fabs(axes[2].z) * s.z) * 0.5;
        if (std::fabs(x - f->position.x) > hx || std::fabs(z - f->position.z) > hz) continue;
        double top = f->position.y + hy;
        if (top <= maxTop && (!best || top > *best)) best = top;
    }
    return best;
}
} // namespace

std::optional<ResolvedCharacter> resolveLocalCharacter(const World& world) {
    InstanceId players = 0;
    for (const Instance* n : world.all()) {
        if (n->className == "Players") { players = n->id; break; }
    }
    if (!players) return std::nullopt;
    InstanceId player = refProp(world, players, "LocalPlayer");
    if (!player || !world.find(player)) return std::nullopt;
    InstanceId character = refProp(world, player, "Character");
    if (!character || !world.find(character)) {
        // Fallback: a HumanoidRootPart anywhere under this Player; its
        // parent is the character model.
        character = 0;
        for (const Instance* n : world.all()) {
            if (n->name == "HumanoidRootPart" && n->parent != 0 &&
                isDescendantOrSelf(world, n->id, player)) { character = n->parent; break; }
        }
        if (!character || !world.find(character)) return std::nullopt;
    }
    InstanceId humanoid = 0;
    if (const Instance* ch = world.find(character)) {
        for (InstanceId c : ch->children) {
            const Instance* n = world.find(c);
            if (n && (n->className == "Humanoid" || n->name == "Humanoid")) { humanoid = c; break; }
        }
    }
    InstanceId root = refProp(world, character, "PrimaryPart");
    if (!root || !world.find(root)) root = 0;
    if (!root && humanoid) {
        InstanceId rp = refProp(world, humanoid, "RootPart");
        if (rp && world.find(rp)) root = rp;
    }
    if (!root) root = childByName(world, character, "HumanoidRootPart");
    if (!root) root = childByName(world, character, "Torso");
    if (!root) {
        if (const Instance* ch = world.find(character)) {
            for (InstanceId c : ch->children) {
                if (frameOf(world, c)) { root = c; break; }
            }
        }
    }
    if (!root) return std::nullopt;
    ResolvedCharacter rc;
    rc.character = character;
    rc.root = root;
    rc.humanoid = humanoid;
    if (humanoid) {
        rc.walkSpeed = std::max(0.0, numProp(world, humanoid, "WalkSpeed").value_or(kDefaultWalkSpeed));
        rc.jumpHeight = numProp(world, humanoid, "JumpHeight").value_or(kDefaultJumpHeight);
        rc.jumpPower = numProp(world, humanoid, "JumpPower").value_or(kDefaultJumpPower);
        rc.useJumpPower = boolProp(world, humanoid, "UseJumpPower", false);
        rc.autoRotate = boolProp(world, humanoid, "AutoRotate", true);
    }
    for (const Instance* n : world.all()) {
        if (n->className == "Workspace") {
            double g = numProp(world, n->id, "Gravity").value_or(kDefaultGravity);
            rc.gravity = g > 0.0 ? g : kDefaultGravity;
            break;
        }
    }
    return rc;
}

void CharacterController::reset() {
    rootId_ = 0;
    vy_ = 0.0;
    grounded_ = false;
    hasGroundedInit_ = false;
    hasLastState_ = false;
    lastState_ = 8;
    state_ = 8;
    hasLastWritten_ = false;
    resolved_ = false;
    hasFocus_ = false;
}

CharacterController::Result CharacterController::step(World& world, Transport& transport,
                                                      const Vec3& moveDirection, bool jumpPressed, double dt) {
    Result r;
    auto rc = resolveLocalCharacter(world);
    if (!rc) { resolved_ = false; rootId_ = 0; return r; }
    resolved_ = true;
    r.resolved = true;
    r.character = rc->character;
    r.root = rc->root;
    r.humanoid = rc->humanoid;
    if (!std::isfinite(dt)) dt = 1.0 / 60.0;
    dt = std::min(0.1, std::max(0.0, dt));
    const double stand = standOffsetFor(world, rc->root);
    CFrame frame = frameOf(world, rc->root).value_or(CFrame::identity({0, stand, 0}));
    Vec3 pos = frame.position;
    if (rootId_ != rc->root) {
        rootId_ = rc->root;
        vy_ = 0.0;
        hasLastWritten_ = false;
        hasLastState_ = false;
        hasGroundedInit_ = false;
    }
    if (hasLastWritten_) {
        // Our own published pose may echo back through replication; a
        // far-away CFrame is a server teleport/game set, adopt it.
        if ((pos - lastWritten_).length() > kTeleportAdoptDistance) {
            vy_ = 0.0;
            hasGroundedInit_ = false;
        } else {
            pos = lastWritten_;
        }
    }
    if (!hasGroundedInit_) {
        double feet = pos.y - stand;
        auto sup = supportTop(world, rc->character, pos.x, pos.z, feet + kStepTolerance);
        grounded_ = sup.has_value() && *sup >= feet - kStepTolerance;
        if (grounded_) { pos.y = *sup + stand; vy_ = 0.0; }
        hasGroundedInit_ = true;
    }
    // Move input: a nonzero Humanoid.MoveDirection set by the game wins
    // over the router-supplied direction (v9's fill-if-zero rule).
    Vec3 move = moveDirection;
    move.y = 0.0;
    if (rc->humanoid) {
        if (auto md = vecProp(world, rc->humanoid, "MoveDirection")) {
            Vec3 m{md->x, 0.0, md->z};
            if (m.length() > 0.01) move = m;
        }
    }
    double moveLen = move.length();
    if (moveLen > 1.0) move = move * (1.0 / moveLen);
    Vec3 moveN = moveLen > 1e-9 ? move * (1.0 / move.length()) : Vec3{};
    Vec3 hvel = move * rc->walkSpeed;
    pos.x += hvel.x * dt;
    pos.z += hvel.z * dt;
    if (rc->autoRotate && move.length() > 0.01) {
        CFrame f = CFrame::lookAt(pos, pos + moveN);
        frame.right = f.right;
        frame.up = f.up;
        frame.look = f.look;
    }
    double velY = 0.0;
    bool landed = false;
    if (jumpPressed && grounded_) {
        double commanded = rc->useJumpPower
            ? rc->jumpPower
            : std::sqrt(std::max(0.0, 2.0 * rc->gravity * rc->jumpHeight)) / kJumpTakeoffFactor;
        commanded = std::min(kJumpSpeedMax, std::max(0.0, commanded));
        vy_ = commanded * kJumpTakeoffFactor;
        grounded_ = false;
    }
    if (!grounded_) {
        velY = vy_;
        double feetBefore = pos.y - stand;
        pos.y += vy_ * dt;
        vy_ -= rc->gravity * dt;
        if (vy_ <= 0.0) {
            auto sup = supportTop(world, rc->character, pos.x, pos.z, feetBefore + kStepTolerance);
            if (sup && pos.y - stand <= *sup) {
                pos.y = *sup + stand;
                vy_ = 0.0;
                grounded_ = true;
                landed = true;
            }
        }
    } else {
        double feet = pos.y - stand;
        auto sup = supportTop(world, rc->character, pos.x, pos.z, feet + kStepTolerance);
        if (!sup || *sup < feet - kStepTolerance) {
            grounded_ = false;  // walked off a ledge; falls from next step
            vy_ = 0.0;
        } else {
            pos.y = *sup + stand;
        }
    }
    if (landed) velY = 0.0;
    uint8_t st = grounded_ ? 8 : (vy_ > 1.0 ? 3 : 5);
    frame.position = pos;
    world.setProperty(rc->root, "CFrame", Value(frame));
    lastWritten_ = pos;
    hasLastWritten_ = true;
    focus_ = pos;
    hasFocus_ = true;
    state_ = st;
    r.state = st;
    r.grounded = grounded_;
    r.position = pos;
    r.velocity = Vec3{hvel.x, velY, hvel.z};
    if (rc->humanoid != 0 && (!hasLastState_ || st != lastState_)) {
        auto humWire = transport.wireIdFor(rc->humanoid);
        auto rootWire = transport.wireIdFor(rc->root);
        if (humWire && rootWire) {
            r.stateQueued = transport.queueHumanoidState(*humWire, *rootWire, st);
            if (r.stateQueued) { lastState_ = st; hasLastState_ = true; }
        }
    }
    if (auto key = transport.poseRootKey(rc->root)) {
        if (*key != 0) {
            CharacterPoseInput pose;
            pose.rootKey = *key;
            pose.position = pos;
            pose.velocity = r.velocity;
            pose.grounded = grounded_;
            pose.humanoidState = st;
            Vec3 back = frame.look * -1.0;
            // Row-major right/up/back: play.rs pose rotation order
            // [x_axis.x y_axis.x z_axis.x / x_axis.y ... z_axis.z].
            pose.rotation[0] = frame.right.x; pose.rotation[1] = frame.up.x; pose.rotation[2] = back.x;
            pose.rotation[3] = frame.right.y; pose.rotation[4] = frame.up.y; pose.rotation[5] = back.y;
            pose.rotation[6] = frame.right.z; pose.rotation[7] = frame.up.z; pose.rotation[8] = back.z;
            r.poseSent = transport.sendCharacterPose(pose);
        }
    }
    return r;
}

CharacterController::Result CharacterController::step(PlayerSession& session, const Vec3& moveDirection,
                                                      bool jumpPressed, double dt) {
    return step(session.world(), session.transport(), moveDirection, jumpPressed, dt);
}
} // namespace rove

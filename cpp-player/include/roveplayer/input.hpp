#pragma once
// Touch routing: one finger stream, three destinations, decided on Down:
//   1. GUI tap   — topmost Active GuiButton wins and consumes the touch
//                  (game UI taps dead in v9 because nothing consumed here)
//   2. Joystick  — left region drag becomes a clamped deflection vector
//   3. Camera    — right region drag orbits (see camera.hpp invariants)
// Movement input is camera-relative; jump is an edge + held state the
// Humanoid stand-in reads. Spec refs: engine touch_input Zones/filter and
// the player raw_input_hook zone gating in the Rust tree.
#include "roveplayer/camera.hpp"
#include "roveplayer/gui.hpp"
#include <optional>

namespace rove {
struct Vec2 { double x = 0, y = 0; };
struct TouchEvent {
    enum class Type { Down, Move, Up } type;
    int pointerId = 0;
    double x = 0, y = 0;   // viewport pixels
};

class InputRouter {
public:
    InputRouter(OrbitCamera& camera, const GuiScreen* gui, double viewportW, double viewportH)
        : camera_(camera), gui_(gui), vw_(viewportW), vh_(viewportH) {}

    void onTouch(const TouchEvent& ev);
    void setViewport(double w, double h) { vw_ = w; vh_ = h; }

    // Joystick state (screen space: +y is down/stick pulled toward player)
    bool joystickActive = false;
    Vec2 stickDeflection{};              // clamped unit circle, deadzoned
    // Camera look state
    bool looking = false;
    // Jump
    bool jumpHeld = false;
    bool consumeJumpPressed() { bool j = jumpPressed_; jumpPressed_ = false; return j; }
    void pressJump() { if (!jumpHeld) jumpPressed_ = true; jumpHeld = true; }
    void releaseJump() { jumpHeld = false; }
    // GUI taps
    std::optional<uint64_t> lastGuiTap;
    uint64_t guiTapCount = 0;
    uint64_t cameraDragSamples = 0;      // diagnostics: look deltas applied

    // Camera-relative move input in XZ: stick up = away from camera.
    Vec3 moveDirection() const;
private:
    OrbitCamera& camera_;
    const GuiScreen* gui_;
    double vw_, vh_;
    int joyPointer_ = -1, lookPointer_ = -1;
    double joyOriginX_ = 0, joyOriginY_ = 0, lastLookX_ = 0, lastLookY_ = 0;
    bool jumpPressed_ = false;
    static constexpr double kStickRadius = 60.0;   // px to full deflection
    static constexpr double kDeadzone = 0.12;
};
} // namespace rove

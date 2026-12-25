#include "roveplayer/input.hpp"
#include <algorithm>
#include <cmath>

namespace rove {
void InputRouter::onTouch(const TouchEvent& ev) {
    switch (ev.type) {
    case TouchEvent::Type::Down: {
        // 1) GUI first: a tap on an active button is consumed here and
        //    never starts a camera drag or the joystick.
        if (gui_) {
            if (const GuiElement* hit = gui_->hitTest(ev.x, ev.y)) {
                lastGuiTap = hit->id; ++guiTapCount; return;
            }
        }
        // 2) Left region = joystick, right region = camera look.
        // Multi-touch (m9): a Down never steals a slot that is already
        // held; it falls through to the free destination instead, so
        // joystick + look can be held at the same time.
        bool wantJoy = ev.x < vw_ * 0.45;
        if (wantJoy && joyPointer_ >= 0 && ev.pointerId != joyPointer_) wantJoy = false;
        if (!wantJoy && lookPointer_ >= 0 && ev.pointerId != lookPointer_) wantJoy = true;
        if (wantJoy) {
            if (joyPointer_ >= 0 && ev.pointerId != joyPointer_) { /* both held: ignore */ }
            else {
                joyPointer_ = ev.pointerId; joystickActive = true;
                joyOriginX_ = ev.x; joyOriginY_ = ev.y; stickDeflection = {};
            }
        } else {
            if (lookPointer_ >= 0 && ev.pointerId != lookPointer_) { /* both held: ignore */ }
            else {
                lookPointer_ = ev.pointerId; looking = true;
                lastLookX_ = ev.x; lastLookY_ = ev.y;
            }
        }
        break;
    }
    case TouchEvent::Type::Move: {
        if (ev.pointerId == joyPointer_ && joystickActive) {
            double dx = (ev.x - joyOriginX_) / kStickRadius;
            double dy = (ev.y - joyOriginY_) / kStickRadius;
            double len = std::sqrt(dx * dx + dy * dy);
            if (len > 1.0) { dx /= len; dy /= len; len = 1.0; }
            if (len < kDeadzone) { stickDeflection = {}; }
            else {
                double shaped = (len - kDeadzone) / (1.0 - kDeadzone);
                double s = len > 1e-9 ? shaped / len : 0.0;
                stickDeflection = {dx * s, dy * s};
            }
        } else if (ev.pointerId == lookPointer_ && looking) {
            camera_.applyLookDelta(ev.x - lastLookX_, ev.y - lastLookY_);
            ++cameraDragSamples;
            lastLookX_ = ev.x; lastLookY_ = ev.y;
        }
        break;
    }
    case TouchEvent::Type::Up: {
        if (ev.pointerId == joyPointer_) { joyPointer_ = -1; joystickActive = false; stickDeflection = {}; }
        if (ev.pointerId == lookPointer_) { lookPointer_ = -1; looking = false; }
        break;
    }
    }
}
Vec3 InputRouter::moveDirection() const {
    if (!joystickActive) return {};
    Vec3 heading = camera_.viewHeading();              // away from camera
    Vec3 right{-heading.z, 0.0, heading.x};            // heading rotated -90deg
    Vec3 dir = heading * (-stickDeflection.y) + right * stickDeflection.x;
    dir.y = 0.0;
    double len = dir.length();
    return len > 1.0 ? dir * (1.0 / len) : dir;
}
} // namespace rove

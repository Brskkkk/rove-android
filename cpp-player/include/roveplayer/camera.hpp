#pragma once
// Orbit camera (Roblox Custom camera bound to the local character's
// Humanoid) — the piece that stayed dead on device through v9.
// Behaviour contract, stated as invariants this class guarantees:
//  - a look drag ALWAYS rotates the camera (yaw/pitch change by delta),
//    regardless of what replication rebuilt this frame;
//  - pitch is clamped so the camera cannot flip;
//  - frame() is focus-following: move the focus (character head/root)
//    and the eye-frame follows without touching yaw/pitch.
// Spec refs: play_humanoid camera subject binding + engine camera in the
// Rust tree. Written fresh; the swing/zoom feel numbers are where the
// original player scripts take over once Luau core scripts run.
#include "roveplayer/types.hpp"

namespace rove {
struct OrbitCamera {
    double yaw = 0.0;        // radians around Y
    double pitch = 0.35;     // radians above horizon
    double distance = 16.0;  // studs from focus
    Vec3 focus{0, 5, 0};     // character head/root position (CameraSubject)
    double minPitch = -1.35, maxPitch = 1.45;
    double minDistance = 4.0, maxDistance = 64.0;
    double sensitivity = 0.005;  // radians per pixel

    void applyLookDelta(double dxPixels, double dyPixels, double sens = -1.0);
    void zoomBy(double scaleSteps);            // pinch/wheel steps, >0 = closer feel via caller sign
    Vec3 eyePosition() const;
    CFrame frame() const;
    void followTarget(const Vec3& subjectPosition) { focus = subjectPosition; }
    // Heading the character should face from the current camera (for
    // strafe-relative movement): unit XZ vector the camera looks toward.
    Vec3 viewHeading() const;
};
} // namespace rove

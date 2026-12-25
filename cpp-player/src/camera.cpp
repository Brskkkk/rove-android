#include "roveplayer/camera.hpp"
#include <algorithm>
#include <cmath>

namespace rove {
void OrbitCamera::applyLookDelta(double dx, double dy, double sens) {
    double s = sens >= 0.0 ? sens : sensitivity;
    yaw += dx * s;
    pitch -= dy * s;   // drag up (negative dy) raises the camera pitch feel
    pitch = std::clamp(pitch, minPitch, maxPitch);
    // wrap yaw to [-pi, pi] so long sessions do not grow unbounded
    while (yaw > M_PI) yaw -= 2.0 * M_PI;
    while (yaw < -M_PI) yaw += 2.0 * M_PI;
}
void OrbitCamera::zoomBy(double steps) {
    distance = std::clamp(distance * std::pow(0.9, steps), minDistance, maxDistance);
}
Vec3 OrbitCamera::eyePosition() const {
    double cp = std::cos(pitch);
    Vec3 offset{std::sin(yaw) * cp, std::sin(pitch), std::cos(yaw) * cp};
    return focus + offset * distance;
}
CFrame OrbitCamera::frame() const { return CFrame::lookAt(eyePosition(), focus); }
Vec3 OrbitCamera::viewHeading() const {
    Vec3 e = eyePosition();
    Vec3 h = focus - e; h.y = 0.0;
    return h.normalized();
}
} // namespace rove

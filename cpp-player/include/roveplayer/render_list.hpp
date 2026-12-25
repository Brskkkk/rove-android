#pragma once
// Draw-list construction from the live World (the host-testable half of
// rendering): pick renderable parts, cull by distance, sort far-to-near.
// The GPU half (system Vulkan on Android — no custom Turnip/PanVK/Mesa
// drivers, per scope) consumes this list; it is an Android milestone,
// not faked here. Spec refs: rustudio-render scene collection.
#include "roveplayer/instance.hpp"
#include <string>
#include <vector>

namespace rove {
struct DrawCommand {
    InstanceId instance = 0;
    std::string className;
    Vec3 position{};
    Vec3 size{1, 1, 1};
    double distance = 0.0;
};
std::vector<DrawCommand> buildRenderList(const World& world, const Vec3& cameraPos,
                                         double maxDistance = 512.0);
bool isRenderableClass(const std::string& className);
} // namespace rove

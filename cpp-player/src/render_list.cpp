#include "roveplayer/render_list.hpp"
#include <algorithm>

namespace rove {
bool isRenderableClass(const std::string& c) {
    return c == "Part" || c == "MeshPart" || c == "WedgePart" || c == "CornerWedgePart" ||
           c == "TruncatedPart" || c == "UnionOperation" || c == "NegateOperation" ||
           c == "SpawnLocation";
}
std::vector<DrawCommand> buildRenderList(const World& world, const Vec3& cameraPos, double maxDistance) {
    std::vector<DrawCommand> out;
    for (const Instance* n : world.all()) {
        if (!isRenderableClass(n->className)) continue;
        DrawCommand cmd; cmd.instance = n->id; cmd.className = n->className;
        if (const Value* cf = world.getProperty(n->id, "CFrame")) {
            if (const CFrame* c = cf->as<CFrame>()) cmd.position = c->position;
        }
        if (cmd.position.length() == 0.0) {
            if (const Value* p = world.getProperty(n->id, "Position")) {
                if (const Vec3* v = p->as<Vec3>()) cmd.position = *v;
            }
        }
        if (const Value* s = world.getProperty(n->id, "Size")) {
            if (const Vec3* v = s->as<Vec3>()) cmd.size = *v;
        }
        cmd.distance = (cmd.position - cameraPos).length();
        if (cmd.distance <= maxDistance) out.push_back(cmd);
    }
    // far-to-near (transparency-friendly painter order; batching by class
    // is the Vulkan backend's job and re-sorts within opaque runs)
    std::sort(out.begin(), out.end(),
              [](const DrawCommand& a, const DrawCommand& b) { return a.distance > b.distance; });
    return out;
}
} // namespace rove

#include "roveplayer/render_list.hpp"
#include <algorithm>
#include <cmath>

namespace rove {
bool isRenderableClass(const std::string& c) {
    return c == "Part" || c == "MeshPart" || c == "WedgePart" || c == "CornerWedgePart" ||
           c == "TruncatedPart" || c == "UnionOperation" || c == "NegateOperation" ||
           c == "SpawnLocation";
}
Mat4 matMul(const Mat4& a, const Mat4& b) {
    Mat4 r;
    for (int i = 0; i < 16; ++i) r.m[i] = 0.0f;
    for (int col = 0; col < 4; ++col)
        for (int row = 0; row < 4; ++row) {
            float s = 0.0f;
            for (int k = 0; k < 4; ++k) s += a.at(k, row) * b.at(col, k);
            r.m[col * 4 + row] = s;
        }
    return r;
}
Mat4 perspectiveMatrix(double fovY, double aspect, double nearZ, double farZ) {
    Mat4 r; for (int i = 0; i < 16; ++i) r.m[i] = 0.0f;
    double f = 1.0 / std::tan(fovY * 0.5);
    double a = aspect > 1e-9 ? aspect : 1.0;
    r.m[0] = static_cast<float>(f / a);          // col0 row0
    r.m[5] = static_cast<float>(-f);             // col1 row1 (Vulkan y-flip)
    r.m[10] = static_cast<float>(farZ / (nearZ - farZ));   // col2 row2
    r.m[11] = -1.0f;                             // col2 row3
    r.m[14] = static_cast<float>(nearZ * farZ / (nearZ - farZ)); // col3 row2
    return r;
}
Mat4 viewMatrix(const CFrame& cam) {
    Mat4 r; for (int i = 0; i < 16; ++i) r.m[i] = 0.0f;
    Vec3 back = cam.look * -1.0;
    // Row 0 = right, row 1 = up, row 2 = back (view looks down -Z).
    r.m[0] = static_cast<float>(cam.right.x); r.m[4] = static_cast<float>(cam.right.y); r.m[8] = static_cast<float>(cam.right.z);
    r.m[1] = static_cast<float>(cam.up.x);    r.m[5] = static_cast<float>(cam.up.y);    r.m[9] = static_cast<float>(cam.up.z);
    r.m[2] = static_cast<float>(back.x);      r.m[6] = static_cast<float>(back.y);      r.m[10] = static_cast<float>(back.z);
    r.m[12] = static_cast<float>(-dot(cam.right, cam.position));
    r.m[13] = static_cast<float>(-dot(cam.up, cam.position));
    r.m[14] = static_cast<float>(-dot(back, cam.position));
    r.m[15] = 1.0f;
    return r;
}
Mat4 orthoMatrix(double width, double height) {
    Mat4 r; for (int i = 0; i < 16; ++i) r.m[i] = 0.0f;
    double w = width > 1e-9 ? width : 1.0;
    double h = height > 1e-9 ? height : 1.0;
    r.m[0] = static_cast<float>(2.0 / w);    // x: 0..w -> -1..1
    r.m[5] = static_cast<float>(-2.0 / h);   // y: 0..h -> 1..-1 (flip)
    r.m[10] = 0.5f;   // z: -1..1 -> Vulkan NDC 0..1
    r.m[14] = 0.5f;
    r.m[12] = -1.0f;
    r.m[13] = 1.0f;
    r.m[15] = 1.0f;
    return r;
}
Mat4 modelMatrix(const DrawCommand& cmd) {
    Mat4 r; for (int i = 0; i < 16; ++i) r.m[i] = 0.0f;
    Vec3 back = cmd.look * -1.0;
    r.m[0] = static_cast<float>(cmd.right.x * cmd.size.x);
    r.m[1] = static_cast<float>(cmd.right.y * cmd.size.x);
    r.m[2] = static_cast<float>(cmd.right.z * cmd.size.x);
    r.m[4] = static_cast<float>(cmd.up.x * cmd.size.y);
    r.m[5] = static_cast<float>(cmd.up.y * cmd.size.y);
    r.m[6] = static_cast<float>(cmd.up.z * cmd.size.y);
    r.m[8] = static_cast<float>(back.x * cmd.size.z);
    r.m[9] = static_cast<float>(back.y * cmd.size.z);
    r.m[10] = static_cast<float>(back.z * cmd.size.z);
    r.m[12] = static_cast<float>(cmd.position.x);
    r.m[13] = static_cast<float>(cmd.position.y);
    r.m[14] = static_cast<float>(cmd.position.z);
    r.m[15] = 1.0f;
    return r;
}
std::vector<DrawCommand> buildRenderList(const World& world, const Vec3& cameraPos, double maxDistance) {
    std::vector<DrawCommand> out;
    for (const Instance* n : world.all()) {
        if (!isRenderableClass(n->className)) continue;
        DrawCommand cmd; cmd.instance = n->id; cmd.className = n->className;
        if (const Value* cf = world.getProperty(n->id, "CFrame")) {
            if (const CFrame* c = cf->as<CFrame>()) {
                cmd.position = c->position;
                cmd.right = c->right; cmd.up = c->up; cmd.look = c->look;
            }
        }
        if (cmd.position.length() == 0.0) {
            if (const Value* p = world.getProperty(n->id, "Position")) {
                if (const Vec3* v = p->as<Vec3>()) cmd.position = *v;
            }
        }
        if (const Value* s = world.getProperty(n->id, "Size")) {
            if (const Vec3* v = s->as<Vec3>()) cmd.size = *v;
        }
        if (const Value* col = world.getProperty(n->id, "Color")) {
            if (const Vec3* v = col->as<Vec3>()) cmd.color = *v;  // $color3 arrives as Vec3
        }
        if (const Value* t = world.getProperty(n->id, "Transparency")) {
            if (const double* d = t->as<double>()) cmd.transparency = *d;
            else if (const int64_t* i = t->as<int64_t>()) cmd.transparency = static_cast<double>(*i);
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

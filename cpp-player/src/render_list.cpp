#include "roveplayer/render_list.hpp"
#include <algorithm>
#include <cmath>
#include <cstdio>

namespace rove {
bool isRenderableClass(const std::string& c) {
    return c == "Part" || c == "MeshPart" || c == "WedgePart" || c == "CornerWedgePart" ||
           c == "TruncatedPart" || c == "UnionOperation" || c == "NegateOperation" ||
           c == "IntersectOperation" || c == "PartOperation" || c == "TrussPart" ||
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
    Vec3 size = cmd.size;
    if (!cmd.isUnion && cmd.meshId.empty() && !cmd.shapeEllipsoid) {
        if (cmd.shape == ShapeKind::Ball) {
            double m = std::min(size.x, std::min(size.y, size.z));
            size = {m, m, m};
        } else if (cmd.shape == ShapeKind::Cylinder) {
            double m = std::min(size.y, size.z);
            size = {size.x, m, m};
        }
    }
    r.m[0] = static_cast<float>(cmd.right.x * size.x);
    r.m[1] = static_cast<float>(cmd.right.y * size.x);
    r.m[2] = static_cast<float>(cmd.right.z * size.x);
    r.m[4] = static_cast<float>(cmd.up.x * size.y);
    r.m[5] = static_cast<float>(cmd.up.y * size.y);
    r.m[6] = static_cast<float>(cmd.up.z * size.y);
    r.m[8] = static_cast<float>(back.x * size.z);
    r.m[9] = static_cast<float>(back.y * size.z);
    r.m[10] = static_cast<float>(back.z * size.z);
    r.m[12] = static_cast<float>(cmd.position.x);
    r.m[13] = static_cast<float>(cmd.position.y);
    r.m[14] = static_cast<float>(cmd.position.z);
    r.m[15] = 1.0f;
    return r;
}
Mat4 meshModelMatrix(const DrawCommand& cmd, const Vec3& meshExtent, const Vec3& meshCenter) {
    Vec3 scaleVec{1, 1, 1};
    Vec3 shift{};
    auto comp = [](double v, double d) { return d != 0.0 ? v : 0.0; };
    (void)comp;
    if (cmd.isUnion) {
        scaleVec = cmd.size;
        double c[3] = {meshCenter.x, meshCenter.y, meshCenter.z};
        double e[3] = {meshExtent.x, meshExtent.y, meshExtent.z};
        double sz[3] = {cmd.size.x, cmd.size.y, cmd.size.z};
        double sh[3];
        for (int a = 0; a < 3; ++a) {
            double f = 0.0;
            if (e[a] > 1e-6) {
                double ratio = c[a] / e[a];
                if (std::fabs(ratio) > 1e-5) f = ratio;
            }
            sh[a] = f * sz[a];
        }
        shift = {sh[0], sh[1], sh[2]};
    } else if (cmd.meshFitToPart) {
        if (cmd.hasInitialSize) {
            scaleVec = {cmd.size.x * meshExtent.x / cmd.initialSize.x,
                        cmd.size.y * meshExtent.y / cmd.initialSize.y,
                        cmd.size.z * meshExtent.z / cmd.initialSize.z};
        } else {
            scaleVec = cmd.size;
        }
    } else {
        scaleVec = {meshExtent.x * cmd.meshScale.x, meshExtent.y * cmd.meshScale.y,
                    meshExtent.z * cmd.meshScale.z};
        shift = {cmd.meshOffset.x + meshCenter.x * cmd.meshScale.x,
                 cmd.meshOffset.y + meshCenter.y * cmd.meshScale.y,
                 cmd.meshOffset.z + meshCenter.z * cmd.meshScale.z};
    }
    Mat4 r; for (int i = 0; i < 16; ++i) r.m[i] = 0.0f;
    Vec3 back = cmd.look * -1.0;
    r.m[0] = static_cast<float>(cmd.right.x * scaleVec.x);
    r.m[1] = static_cast<float>(cmd.right.y * scaleVec.x);
    r.m[2] = static_cast<float>(cmd.right.z * scaleVec.x);
    r.m[4] = static_cast<float>(cmd.up.x * scaleVec.y);
    r.m[5] = static_cast<float>(cmd.up.y * scaleVec.y);
    r.m[6] = static_cast<float>(cmd.up.z * scaleVec.y);
    r.m[8] = static_cast<float>(back.x * scaleVec.z);
    r.m[9] = static_cast<float>(back.y * scaleVec.z);
    r.m[10] = static_cast<float>(back.z * scaleVec.z);
    Vec3 world = cmd.position + cmd.right * shift.x + cmd.up * shift.y + back * shift.z;
    r.m[12] = static_cast<float>(world.x);
    r.m[13] = static_cast<float>(world.y);
    r.m[14] = static_cast<float>(world.z);
    r.m[15] = 1.0f;
    return r;
}
namespace {
// Non-empty string content prop (MeshId/TextureID/... arrive as plain
// std::string Values via the converter's $string/plain-string paths).
const std::string* contentStringProp(const World& w, InstanceId id, const char* name) {
    const Value* v = w.getProperty(id, name);
    if (!v) return nullptr;
    const std::string* s = v->as<std::string>();
    return (s && !s->empty()) ? s : nullptr;
}
// Enum prop (Shape/MeshType arrive as int64 via $enum).
bool enumProp(const World& w, InstanceId id, const char* name, int64_t& out) {
    const Value* v = w.getProperty(id, name);
    if (!v) return false;
    if (const int64_t* i = v->as<int64_t>()) { out = *i; return true; }
    if (const double* d = v->as<double>()) { out = static_cast<int64_t>(*d); return true; }
    return false;
}
} // namespace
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
        // Shape kind (v9 scene.rs): wedge classes first, then the
        // Part.Shape enum (0 Ball, 2 Cylinder, 3 Wedge, 4 CornerWedge,
        // anything else Block).
        if (cmd.className == "WedgePart") cmd.shape = ShapeKind::Wedge;
        else if (cmd.className == "CornerWedgePart") cmd.shape = ShapeKind::CornerWedge;
        else {
            int64_t shapeEnum = 1;
            if (enumProp(world, n->id, "Shape", shapeEnum)) {
                if (shapeEnum == 0) { cmd.shape = ShapeKind::Ball; cmd.shapeEllipsoid = false; }
                else if (shapeEnum == 2) { cmd.shape = ShapeKind::Cylinder; cmd.shapeEllipsoid = false; }
                else if (shapeEnum == 3) cmd.shape = ShapeKind::Wedge;
                else if (shapeEnum == 4) cmd.shape = ShapeKind::CornerWedge;
            }
        }
        // Mesh/texture asset ids (v9 scene.rs content props). Carried on
        // the draw command now; the Vulkan shell still draws the sized
        // cube until the geometry/texture upload slice lands.
        auto firstContent = [&](InstanceId owner, const char* a, const char* b) -> std::string {
            if (const std::string* s = contentStringProp(world, owner, a)) return *s;
            if (const std::string* s = contentStringProp(world, owner, b)) return *s;
            return std::string();
        };
        if (cmd.className == "MeshPart") {
            cmd.meshId = firstContent(n->id, "MeshId", "MeshContent");
            cmd.textureId = firstContent(n->id, "TextureID", "TextureContent");
            cmd.meshFitToPart = !cmd.meshId.empty();
        }
        if (cmd.className == "MeshPart") {
            if (const Value* isz = world.getProperty(n->id, "InitialSize")) {
                if (const Vec3* v = isz->as<Vec3>()) {
                    if (std::isfinite(v->x) && std::isfinite(v->y) && std::isfinite(v->z) &&
                        std::min({v->x, v->y, v->z}) > 1e-4) {
                        cmd.initialSize = *v;
                        cmd.hasInitialSize = true;
                    }
                }
            }
        }
        if (cmd.className == "UnionOperation" || cmd.className == "NegateOperation" ||
            cmd.className == "IntersectOperation" || cmd.className == "PartOperation") {
            cmd.isUnion = true;
            const char* names[4] = {"SolidMeshHolder", "MeshData2", "MeshData", "MeshContent"};
            for (const char* nm : names) {
                if (const std::string* bs = contentStringProp(world, n->id, nm)) {
                    cmd.unionBytes = *bs;
                    break;
                }
            }
            if (!cmd.unionBytes.empty()) {
                uint64_t h = 1469598103934665603ull;
                for (unsigned char ch : cmd.unionBytes) { h ^= ch; h *= 1099511628211ull; }
                char buf[48];
                std::snprintf(buf, sizeof(buf), "union:%016llx:%zu",
                              static_cast<unsigned long long>(h), cmd.unionBytes.size());
                cmd.unionKey = buf;
            }
        }
        for (InstanceId childId : n->children) {
            const Instance* child = world.find(childId);
            if (!child || child->className != "SpecialMesh") continue;
            if (cmd.meshId.empty()) {
                cmd.meshId = firstContent(childId, "MeshId", "MeshContent");
                if (!cmd.meshId.empty()) {
                    cmd.meshFitToPart = false;
                    if (const Value* sc = world.getProperty(childId, "Scale")) {
                        if (const Vec3* v = sc->as<Vec3>()) cmd.meshScale = *v;
                    }
                    if (const Value* oc = world.getProperty(childId, "Offset")) {
                        if (const Vec3* v = oc->as<Vec3>()) cmd.meshOffset = *v;
                    }
                }
            }
            if (cmd.textureId.empty())
                cmd.textureId = firstContent(childId, "TextureId", "TextureContent");
            int64_t meshType = -1;
            if (enumProp(world, childId, "MeshType", meshType)) {
                if (meshType == 2) cmd.shape = ShapeKind::Wedge;
                else if (meshType == 3) { cmd.shape = ShapeKind::Ball; cmd.shapeEllipsoid = true; }
                else if (meshType == 4) { cmd.shape = ShapeKind::Cylinder; cmd.shapeEllipsoid = true; }
                else if (meshType == 11) cmd.shape = ShapeKind::CornerWedge;
            }
            break;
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

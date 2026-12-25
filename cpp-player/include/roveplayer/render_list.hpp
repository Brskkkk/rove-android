#pragma once
// Draw-list construction from the live World (the host-testable half of
// rendering): pick renderable parts, cull by distance, sort far-to-near.
// The GPU half is system Vulkan on Android (no custom drivers, no other
// graphics API), consuming this list through cpp-player/android's
// pipeline: one unit cube per DrawCommand (geometry/texture-asset
// upload is a later slice; DrawCommand already carries the mesh and
// texture ids plus the shape kind from the replicated properties,
// using v9 rustudio-render scene.rs semantics), transformed by
// modelMatrix and shaded with its Color.
// Spec refs: rustudio-render scene collection.
#include "roveplayer/instance.hpp"
#include <string>
#include <vector>

namespace rove {
// Column-major 4x4 (m[col*4+row]), matching GLSL mat4 push constants.
struct Mat4 {
    float m[16] = {1,0,0,0, 0,1,0,0, 0,0,1,0, 0,0,0,1};
    float at(int col, int row) const { return m[col * 4 + row]; }
};
// a*b: applying the result to a point applies b first, then a.
Mat4 matMul(const Mat4& a, const Mat4& b);
// Right-handed perspective for Vulkan clip space (NDC z in [0,1], y down
// is handled by the -f term). Camera looks down view-space -Z.
Mat4 perspectiveMatrix(double fovYRadians, double aspect, double nearZ, double farZ);
// World->view for a Roblox-style camera frame (right=X, up=Y, look=-Z):
// rows are the frame axes, translation is -dot(axis, eye).
Mat4 viewMatrix(const CFrame& cameraFrame);
// Screen-space ortho for home/entry UI: viewport pixels (top-left
// origin, y down) map to NDC x[-1,1], y[-1,1] with Vulkan's y flip.
Mat4 orthoMatrix(double width, double height);
// Procedural shape of a part before any mesh asset arrives (v9
// MeshKind): Block is the cube fallback every command still draws as
// until the geometry slice lands.
enum class ShapeKind { Block, Ball, Cylinder, Wedge, CornerWedge };
struct DrawCommand {
    InstanceId instance = 0;
    std::string className;
    Vec3 position{};
    Vec3 size{1, 1, 1};
    // Orientation basis copied from the part's CFrame (identity default).
    Vec3 right{1, 0, 0}, up{0, 1, 0}, look{0, 0, -1};
    Vec3 color{0.64, 0.64, 0.66};   // Part.Color ($color3), Roblox grey default
    double transparency = 0.0;      // Part.Transparency [0,1]
    double distance = 0.0;
    ShapeKind shape = ShapeKind::Block;  // class / Part.Shape / SpecialMesh MeshType
    std::string meshId;                  // MeshPart MeshId|MeshContent, or SpecialMesh child's; empty = procedural
    std::string textureId;               // MeshPart TextureID|TextureContent, or SpecialMesh child's TextureId; empty = untextured
    bool meshFitToPart = false;          // MeshPart meshes fit the Size box; SpecialMesh keeps its own Scale/Offset
    Vec3 meshScale{1, 1, 1};             // SpecialMesh Scale (MeshPart: unused)
    Vec3 meshOffset{};                   // SpecialMesh Offset (MeshPart: unused)
    // CSG / union geometry (slice 2): raw SolidMesh/CSGMDL bytes captured
    // from SolidMeshHolder/MeshData2/MeshData props ($bytes_hex), keyed by
    // a stable content hash for the shell's GPU buffer map.
    std::string unionBytes;
    std::string unionKey;
    bool isUnion = false;
    Vec3 initialSize{};                  // MeshPart InitialSize (fit basis)
    bool hasInitialSize = false;
    bool shapeEllipsoid = true;          // SpecialMesh Ball/Cylinder keep Size;
                                         // Part.Shape Ball/Cylinder splat min-side
};
// Model matrix for one draw: unit cube scaled by size, rotated by the
// basis, translated to position. Columns are right/up/back scaled.
Mat4 modelMatrix(const DrawCommand& cmd);
// Model matrix for a decoded mesh (normalized positions): MeshPart fits
// extent into Size (through InitialSize when present), SpecialMesh keeps
// extent*Scale shifted by Offset + bounds centre, unions fit Size with
// the centre/extent local shift (game_view.rs / mesh_bvh.rs semantics).
Mat4 meshModelMatrix(const DrawCommand& cmd, const Vec3& meshExtent, const Vec3& meshCenter);
std::vector<DrawCommand> buildRenderList(const World& world, const Vec3& cameraPos,
                                         double maxDistance = 512.0);
bool isRenderableClass(const std::string& className);
} // namespace rove

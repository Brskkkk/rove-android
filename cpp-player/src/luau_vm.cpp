// NativeLuauVm implementation: vendored C++ Luau + Roblox datatype
// bindings for the focused player. See luau_vm.hpp.
#include "roveplayer/luau_vm.hpp"
#include "roveplayer/types.hpp"

#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <algorithm>
#include <array>
#include <map>
#include <new>
#include <string>

// NOTE: this vendored Luau declares its C API as C++ functions (the
// mlua-style copy in rove/vendor/luau has no extern "C" guards), so the
// headers are included plainly here to match the mangled definitions.
#include "lua.h"
#include "lualib.h"
#include "luacode.h"

namespace rove {
namespace {

void* luauAlloc(void*, void* ptr, size_t, size_t nsize) {
    if (nsize == 0) { std::free(ptr); return nullptr; }
    return std::realloc(ptr, nsize);
}

NativeLuauVm* vmFromRegistry(lua_State* L) {
    lua_getfield(L, LUA_REGISTRYINDEX, "rove.vm");
    auto* vm = static_cast<NativeLuauVm*>(lua_touserdata(L, -1));
    lua_pop(L, 1);
    return vm;
}

struct Vec3UD { double x, y, z; };
struct UDimUD { double scale, offset; };
struct UDim2UD { UDim x, y; };
struct Vector2UD { double x, y; };
struct ColorUD { double r, g, b; };
struct CFrameUD { CFrame cf; };

Vec3UD* checkVec3(lua_State* L, int idx) {
    return static_cast<Vec3UD*>(luaL_checkudata(L, idx, "Vector3"));
}
ColorUD* checkColor(lua_State* L, int idx) {
    return static_cast<ColorUD*>(luaL_checkudata(L, idx, "Color3"));
}
UDimUD* checkUDim(lua_State* L, int idx) { return static_cast<UDimUD*>(luaL_checkudata(L, idx, "UDim")); }
UDim2UD* checkUDim2(lua_State* L, int idx) { return static_cast<UDim2UD*>(luaL_checkudata(L, idx, "UDim2")); }
Vector2UD* checkVector2(lua_State* L, int idx) { return static_cast<Vector2UD*>(luaL_checkudata(L, idx, "Vector2")); }
CFrameUD* checkCFrame(lua_State* L, int idx) {
    return static_cast<CFrameUD*>(luaL_checkudata(L, idx, "CFrame"));
}

void pushVec3(lua_State* L, const Vec3& v) {
    auto* ud = static_cast<Vec3UD*>(lua_newuserdata(L, sizeof(Vec3UD)));
    ud->x = v.x; ud->y = v.y; ud->z = v.z;
    luaL_getmetatable(L, "Vector3");
    lua_setmetatable(L, -2);
}
void pushColor(lua_State* L, double r, double g, double b) {
    auto* ud = static_cast<ColorUD*>(lua_newuserdata(L, sizeof(ColorUD)));
    ud->r = r; ud->g = g; ud->b = b;
    luaL_getmetatable(L, "Color3");
    lua_setmetatable(L, -2);
}
void pushCFrame(lua_State* L, const CFrame& cf) {
    auto* ud = static_cast<CFrameUD*>(lua_newuserdata(L, sizeof(CFrameUD)));
    ud->cf = cf;
    luaL_getmetatable(L, "CFrame");
    lua_setmetatable(L, -2);
}

void pushUDim(lua_State* L, const UDim& u) {
    auto* ud = static_cast<UDimUD*>(lua_newuserdata(L, sizeof(UDimUD)));
    ud->scale = u.scale; ud->offset = u.offset;
    luaL_getmetatable(L, "UDim"); lua_setmetatable(L, -2);
}
void pushUDim2(lua_State* L, const UDim2Value& u) {
    auto* ud = static_cast<UDim2UD*>(lua_newuserdata(L, sizeof(UDim2UD)));
    ud->x = u.x; ud->y = u.y;
    luaL_getmetatable(L, "UDim2"); lua_setmetatable(L, -2);
}
void pushVector2(lua_State* L, double x, double y) {
    auto* ud = static_cast<Vector2UD*>(lua_newuserdata(L, sizeof(Vector2UD)));
    ud->x = x; ud->y = y;
    luaL_getmetatable(L, "Vector2"); lua_setmetatable(L, -2);
}
void pushVector2(lua_State* L, const Vector2Value& v) { pushVector2(L, v.x, v.y); }

std::string fmtNum(double v) {
    char buf[64];
    std::snprintf(buf, sizeof(buf), "%.6g", v);
    return buf;
}
// ---- datatype helpers shared by Vector3/CFrame bindings ----
using Mat9 = std::array<double, 9>;
double clampd(double v, double lo, double hi) { return v < lo ? lo : (v > hi ? hi : v); }
Vec3 toVec3(lua_State* L, int idx) {
    Vec3UD* u = checkVec3(L, idx);
    return {u->x, u->y, u->z};
}
bool tryVec3(lua_State* L, int idx, Vec3& out) {
    if (lua_type(L, idx) != LUA_TUSERDATA) return false;
    if (!lua_getmetatable(L, idx)) return false;
    lua_getfield(L, -1, "__name");
    bool ok = lua_isstring(L, -1) && std::strcmp(lua_tostring(L, -1), "Vector3") == 0;
    lua_pop(L, 2);
    if (!ok) return false;
    out = toVec3(L, idx);
    return true;
}
bool tryCFrame(lua_State* L, int idx, CFrame& out) {
    if (lua_type(L, idx) != LUA_TUSERDATA) return false;
    if (!lua_getmetatable(L, idx)) return false;
    lua_getfield(L, -1, "__name");
    bool ok = lua_isstring(L, -1) && std::strcmp(lua_tostring(L, -1), "CFrame") == 0;
    lua_pop(L, 2);
    if (!ok) return false;
    out = checkCFrame(L, idx)->cf;
    return true;
}
std::string enumItemName(lua_State* L, int idx) {
    if (lua_type(L, idx) != LUA_TUSERDATA) return "";
    lua_getfield(L, idx, "Name");
    std::string name;
    if (lua_isstring(L, -1)) name = lua_tostring(L, -1);
    lua_pop(L, 1);
    return name;
}
std::string rotationOrderArg(lua_State* L, int idx) {
    if (lua_isnoneornil(L, idx)) return "XYZ";
    if (lua_isstring(L, idx)) return lua_tostring(L, idx);
    std::string n = enumItemName(L, idx);
    if (n.empty()) luaL_argerror(L, idx, "Enum.RotationOrder expected");
    return n;
}
Mat9 cfToMat(const CFrame& cf) {
    Vec3 b = cf.back();
    return {cf.right.x, cf.up.x, b.x, cf.right.y, cf.up.y, b.y, cf.right.z, cf.up.z, b.z};
}
CFrame cfFromMat(const Vec3& pos, const Mat9& m) {
    CFrame cf = CFrame::fromColumns({m[0], m[3], m[6]}, {m[1], m[4], m[7]}, {m[2], m[5], m[8]});
    cf.position = pos;
    return cf;
}
Mat9 matMul(const Mat9& a, const Mat9& b) {
    Mat9 r{};
    for (int row = 0; row < 3; ++row)
        for (int col = 0; col < 3; ++col) {
            double sum = 0;
            for (int k = 0; k < 3; ++k) sum += a[row * 3 + k] * b[k * 3 + col];
            r[row * 3 + col] = sum;
        }
    return r;
}
Mat9 rotAxisMat(int axis, double a) {
    double c = std::cos(a), s = std::sin(a);
    if (axis == 0) return {1, 0, 0, 0, c, -s, 0, s, c};
    if (axis == 1) return {c, 0, s, 0, 1, 0, -s, 0, c};
    return {c, -s, 0, s, c, 0, 0, 0, 1};
}
bool validOrder(const std::string& o) {
    if (o.size() != 3) return false;
    bool seen[3] = {false, false, false};
    for (char ch : o) {
        int i = (ch == 'X') ? 0 : (ch == 'Y') ? 1 : (ch == 'Z') ? 2 : -1;
        if (i < 0 || seen[i]) return false;
        seen[i] = true;
    }
    return true;
}
Mat9 eulerOrderMat(double x, double y, double z, const std::string& order) {
    double angles[3] = {x, y, z};
    Mat9 result{1, 0, 0, 0, 1, 0, 0, 0, 1};
    for (char ch : order) {
        int axis = (ch == 'X') ? 0 : (ch == 'Y') ? 1 : 2;
        result = matMul(result, rotAxisMat(axis, angles[axis]));
    }
    return result;
}
std::array<double, 3> toEulerXYZ(const Mat9& r) {
    double y = std::asin(clampd(r[2], -1.0, 1.0));
    double x, z;
    if (std::fabs(std::cos(y)) > 1e-7) {
        x = std::atan2(-r[5], r[8]);
        z = std::atan2(-r[1], r[0]);
    } else {
        x = std::atan2(r[7], r[4]);
        z = 0;
    }
    return {x, y, z};
}
std::array<double, 3> toEulerYXZ(const Mat9& r) {
    double x = std::asin(clampd(-r[5], -1.0, 1.0));
    double y, z;
    if (std::fabs(std::cos(x)) > 1e-7) {
        y = std::atan2(r[2], r[8]);
        z = std::atan2(r[3], r[4]);
    } else {
        y = std::atan2(-r[6], r[0]);
        z = 0;
    }
    return {x, y, z};
}
std::array<double, 3> toEulerGeneral(const Mat9& r, const std::string& order) {
    int axes[3];
    for (int i = 0; i < 3; ++i) axes[i] = (order[i] == 'X') ? 0 : (order[i] == 'Y') ? 1 : 2;
    int inversions = (axes[0] > axes[1]) + (axes[0] > axes[2]) + (axes[1] > axes[2]);
    double sign = (inversions % 2) ? -1 : 1;
    Mat9 m;
    for (int row = 0; row < 3; ++row)
        for (int col = 0; col < 3; ++col) m[row * 3 + col] = r[axes[row] * 3 + axes[col]];
    auto local = toEulerXYZ(m);
    std::array<double, 3> angles{};
    for (int i = 0; i < 3; ++i) angles[axes[i]] = sign * local[i];
    return angles;
}
std::array<double, 4> matToQuat(const Mat9& r) {
    std::array<double, 4> q{};
    double trace = r[0] + r[4] + r[8];
    if (trace > 0) {
        double s = 2 * std::sqrt(trace + 1);
        q = {(r[7] - r[5]) / s, (r[2] - r[6]) / s, (r[3] - r[1]) / s, s / 4};
    } else if (r[0] >= r[4] && r[0] >= r[8]) {
        double s = 2 * std::sqrt(std::max(0.0, 1 + r[0] - r[4] - r[8]));
        q = {s / 4, (r[1] + r[3]) / s, (r[2] + r[6]) / s, (r[7] - r[5]) / s};
    } else if (r[4] >= r[8]) {
        double s = 2 * std::sqrt(std::max(0.0, 1 + r[4] - r[0] - r[8]));
        q = {(r[1] + r[3]) / s, s / 4, (r[5] + r[7]) / s, (r[2] - r[6]) / s};
    } else {
        double s = 2 * std::sqrt(std::max(0.0, 1 + r[8] - r[0] - r[4]));
        q = {(r[2] + r[6]) / s, (r[5] + r[7]) / s, s / 4, (r[3] - r[1]) / s};
    }
    double scale = 0;
    for (double v : q) scale = std::max(scale, std::fabs(v));
    if (scale > 0) {
        double sq = 0;
        for (double& v : q) { v /= scale; sq += v * v; }
        double len = std::sqrt(sq);
        if (len > 0) for (double& v : q) v /= len;
    }
    return q;
}
Mat9 quatToMat(const std::array<double, 4>& q) {
    double x = q[0], y = q[1], z = q[2], w = q[3];
    return {1 - 2 * (y * y + z * z), 2 * (x * y - z * w), 2 * (x * z + y * w),
            2 * (x * y + z * w), 1 - 2 * (x * x + z * z), 2 * (y * z - x * w),
            2 * (x * z - y * w), 2 * (y * z + x * w), 1 - 2 * (x * x + y * y)};
}
CFrame lookBasis(const Vec3& pos, const Vec3& lookDirRaw, const Vec3& upRaw, double epsSq) {
    Vec3 look = lookDirRaw.length() > 0 ? lookDirRaw.normalized() : Vec3{0, 0, -1};
    Vec3 up = upRaw.length() > 0 ? upRaw.normalized() : Vec3{0, 1, 0};
    Vec3 right = cross(look, up);
    if (dot(right, right) <= epsSq) right = cross(look, {1, 0, 0});
    right = right.length() > 0 ? right.normalized() : Vec3{1, 0, 0};
    CFrame cf;
    cf.position = pos;
    cf.right = right;
    cf.up = cross(right, look);
    cf.look = look;
    return cf;
}
}

int luauVmPrintCapture(lua_State* L, bool isWarn) {
    NativeLuauVm* vm = vmFromRegistry(L);
    std::string line = isWarn ? "warn: " : "";
    int n = lua_gettop(L);
    for (int i = 1; i <= n; ++i) {
        const char* s = luaL_tolstring(L, i, nullptr);
        if (i > 1) line += "\t";
        line += s ? s : "?";
        lua_pop(L, 1);
    }
    line += "\n";
    if (vm) vm->output_ += line;
    return 0;
}
namespace {
int printCapture(lua_State* L) { return luauVmPrintCapture(L, false); }
int warnCapture(lua_State* L) { return luauVmPrintCapture(L, true); }

int typeofCapture(lua_State* L) {
    int t = lua_type(L, 1);
    if (t == LUA_TUSERDATA) {
        if (lua_getmetatable(L, 1)) {
            lua_getfield(L, -1, "__name");
            if (lua_isstring(L, -1)) {
                const char* name = lua_tostring(L, -1);
                lua_pushstring(L, name);
                return 1;
            }
            lua_pop(L, 2);
        }
    }
    lua_pushstring(L, lua_typename(L, t));
    return 1;
}

// ---- Vector3 ----
int vec3New(lua_State* L) {
    int n = lua_gettop(L);
    if (n != 0 && n != 3) luaL_argerror(L, 1, "Vector3.new expects 0 or 3 numbers");
    Vec3 v{};
    if (n == 3) {
        v.x = luaL_checknumber(L, 1);
        v.y = luaL_checknumber(L, 2);
        v.z = luaL_checknumber(L, 3);
    }
    pushVec3(L, v);
    return 1;
}
int vec3Dot(lua_State* L) {
    Vec3 a = toVec3(L, 1), b = toVec3(L, 2);
    lua_pushnumber(L, dot(a, b));
    return 1;
}
int vec3Cross(lua_State* L) {
    Vec3 a = toVec3(L, 1), b = toVec3(L, 2);
    pushVec3(L, cross(a, b));
    return 1;
}
int vec3Lerp(lua_State* L) {
    Vec3 a = toVec3(L, 1), b = toVec3(L, 2);
    double t = luaL_checknumber(L, 3);
    pushVec3(L, a + (b - a) * t);
    return 1;
}
int vec3FuzzyEq(lua_State* L) {
    Vec3 a = toVec3(L, 1), b = toVec3(L, 2);
    double eps = luaL_optnumber(L, 3, 1e-5);
    lua_pushboolean(L, std::fabs(a.x - b.x) <= eps && std::fabs(a.y - b.y) <= eps && std::fabs(a.z - b.z) <= eps);
    return 1;
}
int vec3Angle(lua_State* L) {
    Vec3 a = toVec3(L, 1), b = toVec3(L, 2);
    double la = a.length(), lb = b.length();
    double ang = (la > 0 && lb > 0) ? std::acos(clampd(dot(a, b) / (la * lb), -1.0, 1.0)) : 0;
    if (!lua_isnoneornil(L, 3)) {
        Vec3 axis = toVec3(L, 3);
        if (dot(axis, cross(a, b)) < 0) ang = -ang;
    }
    lua_pushnumber(L, ang);
    return 1;
}
int vec3Abs(lua_State* L) {
    Vec3 a = toVec3(L, 1);
    pushVec3(L, {std::fabs(a.x), std::fabs(a.y), std::fabs(a.z)});
    return 1;
}
int vec3Floor(lua_State* L) {
    Vec3 a = toVec3(L, 1);
    pushVec3(L, {std::floor(a.x), std::floor(a.y), std::floor(a.z)});
    return 1;
}
int vec3Ceil(lua_State* L) {
    Vec3 a = toVec3(L, 1);
    pushVec3(L, {std::ceil(a.x), std::ceil(a.y), std::ceil(a.z)});
    return 1;
}
int vec3Sign(lua_State* L) {
    auto sgn = [](double v) { return v > 0 ? 1.0 : (v < 0 ? -1.0 : 0.0); };
    Vec3 a = toVec3(L, 1);
    pushVec3(L, {sgn(a.x), sgn(a.y), sgn(a.z)});
    return 1;
}
int vec3FromAxis(lua_State* L) {
    std::string n = enumItemName(L, 1);
    if (n == "Y") pushVec3(L, {0, 1, 0});
    else if (n == "Z") pushVec3(L, {0, 0, 1});
    else if (n == "X") pushVec3(L, {1, 0, 0});
    else luaL_argerror(L, 1, "Enum.Axis expected");
    return 1;
}
int vec3FromNormalId(lua_State* L) {
    std::string n = enumItemName(L, 1);
    if (n == "Right") pushVec3(L, {1, 0, 0});
    else if (n == "Top") pushVec3(L, {0, 1, 0});
    else if (n == "Back") pushVec3(L, {0, 0, 1});
    else if (n == "Left") pushVec3(L, {-1, 0, 0});
    else if (n == "Bottom") pushVec3(L, {0, -1, 0});
    else if (n == "Front") pushVec3(L, {0, 0, -1});
    else luaL_argerror(L, 1, "Enum.NormalId expected");
    return 1;
}
int vec3Min(lua_State* L) {
    if (lua_gettop(L) < 1) luaL_argerror(L, 1, "Vector3 expected");
    Vec3 acc = toVec3(L, 1);
    for (int i = 2; i <= lua_gettop(L); ++i) {
        Vec3 o = toVec3(L, i);
        acc = {std::min(acc.x, o.x), std::min(acc.y, o.y), std::min(acc.z, o.z)};
    }
    pushVec3(L, acc);
    return 1;
}
int vec3Max(lua_State* L) {
    if (lua_gettop(L) < 1) luaL_argerror(L, 1, "Vector3 expected");
    Vec3 acc = toVec3(L, 1);
    for (int i = 2; i <= lua_gettop(L); ++i) {
        Vec3 o = toVec3(L, i);
        acc = {std::max(acc.x, o.x), std::max(acc.y, o.y), std::max(acc.z, o.z)};
    }
    pushVec3(L, acc);
    return 1;
}
int vec3Index(lua_State* L) {
    Vec3UD* v = checkVec3(L, 1);
    const char* key = luaL_checkstring(L, 2);
    Vec3 self{v->x, v->y, v->z};
    if (!std::strcmp(key, "X") || !std::strcmp(key, "x")) lua_pushnumber(L, v->x);
    else if (!std::strcmp(key, "Y") || !std::strcmp(key, "y")) lua_pushnumber(L, v->y);
    else if (!std::strcmp(key, "Z") || !std::strcmp(key, "z")) lua_pushnumber(L, v->z);
    else if (!std::strcmp(key, "Magnitude")) lua_pushnumber(L, self.length());
    else if (!std::strcmp(key, "Unit")) pushVec3(L, self.normalized());
    else if (!std::strcmp(key, "Dot")) lua_pushcfunction(L, vec3Dot, nullptr);
    else if (!std::strcmp(key, "Cross")) lua_pushcfunction(L, vec3Cross, nullptr);
    else if (!std::strcmp(key, "Lerp") || !std::strcmp(key, "lerp")) lua_pushcfunction(L, vec3Lerp, nullptr);
    else if (!std::strcmp(key, "FuzzyEq")) lua_pushcfunction(L, vec3FuzzyEq, nullptr);
    else if (!std::strcmp(key, "Angle")) lua_pushcfunction(L, vec3Angle, nullptr);
    else if (!std::strcmp(key, "Abs")) lua_pushcfunction(L, vec3Abs, nullptr);
    else if (!std::strcmp(key, "Floor")) lua_pushcfunction(L, vec3Floor, nullptr);
    else if (!std::strcmp(key, "Ceil")) lua_pushcfunction(L, vec3Ceil, nullptr);
    else if (!std::strcmp(key, "Sign")) lua_pushcfunction(L, vec3Sign, nullptr);
    else luaL_error(L, "Vector3 has no field '%s'", key);
    return 1;
}
int vec3Add(lua_State* L) {
    Vec3 a = toVec3(L, 1), b = toVec3(L, 2);
    pushVec3(L, a + b);
    return 1;
}
int vec3Sub(lua_State* L) {
    Vec3 a = toVec3(L, 1), b = toVec3(L, 2);
    pushVec3(L, a - b);
    return 1;
}
int vec3Mul(lua_State* L) {
    Vec3 a, b;
    bool aVec = tryVec3(L, 1, a), bVec = tryVec3(L, 2, b);
    if (aVec && lua_type(L, 2) == LUA_TNUMBER) { pushVec3(L, a * lua_tonumber(L, 2)); return 1; }
    if (bVec && lua_type(L, 1) == LUA_TNUMBER) { pushVec3(L, b * lua_tonumber(L, 1)); return 1; }
    if (aVec && bVec) { pushVec3(L, a * b); return 1; }
    luaL_argerror(L, 1, "Vector3 * expects a number or Vector3");
}
int vec3Div(lua_State* L) {
    Vec3 a, b;
    bool aVec = tryVec3(L, 1, a), bVec = tryVec3(L, 2, b);
    if (aVec && lua_type(L, 2) == LUA_TNUMBER) { pushVec3(L, a / lua_tonumber(L, 2)); return 1; }
    if (aVec && bVec) { pushVec3(L, a / b); return 1; }
    if (bVec && lua_type(L, 1) == LUA_TNUMBER) {
        double s = lua_tonumber(L, 1);
        pushVec3(L, {s / b.x, s / b.y, s / b.z});
        return 1;
    }
    luaL_argerror(L, 1, "Vector3 / expects a number or Vector3");
}
int vec3Unm(lua_State* L) {
    Vec3 a = toVec3(L, 1);
    pushVec3(L, -a);
    return 1;
}
int vec3Eq(lua_State* L) {
    Vec3 a = toVec3(L, 1), b = toVec3(L, 2);
    lua_pushboolean(L, a == b);
    return 1;
}
int vec3Tostring(lua_State* L) {
    Vec3 v = toVec3(L, 1);
    std::string s = fmtNum(v.x) + ", " + fmtNum(v.y) + ", " + fmtNum(v.z);
    lua_pushstring(L, s.c_str());
    return 1;
}

// ---- Color3 ----
int colorNew(lua_State* L) {
    if (lua_gettop(L) != 3) luaL_argerror(L, 1, "Color3.new expects 3 numbers");
    pushColor(L, luaL_checknumber(L, 1), luaL_checknumber(L, 2), luaL_checknumber(L, 3));
    return 1;
}
int colorIndex(lua_State* L) {
    ColorUD* c = checkColor(L, 1);
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "R")) lua_pushnumber(L, c->r);
    else if (!std::strcmp(key, "G")) lua_pushnumber(L, c->g);
    else if (!std::strcmp(key, "B")) lua_pushnumber(L, c->b);
    else luaL_error(L, "Color3 has no field '%s'", key);
    return 1;
}
int colorEq(lua_State* L) {
    ColorUD* a = checkColor(L, 1); ColorUD* b = checkColor(L, 2);
    lua_pushboolean(L, a->r == b->r && a->g == b->g && a->b == b->b);
    return 1;
}
int colorTostring(lua_State* L) {
    ColorUD* c = checkColor(L, 1);
    std::string s = fmtNum(c->r) + ", " + fmtNum(c->g) + ", " + fmtNum(c->b);
    lua_pushstring(L, s.c_str());
    return 1;
}

// ---- CFrame ----
int cframeNew(lua_State* L) {
    int n = lua_gettop(L);
    CFrame cf;
    Vec3 v1, v2;
    if (n == 0) {
    } else if (n == 1 && tryVec3(L, 1, v1)) {
        cf.position = v1;
    } else if (n == 2 && tryVec3(L, 1, v1) && tryVec3(L, 2, v2)) {
        cf = lookBasis(v1, v2 - v1, {0, 1, 0}, 1e-8);
    } else if (n == 3) {
        cf.position = {luaL_checknumber(L, 1), luaL_checknumber(L, 2), luaL_checknumber(L, 3)};
    } else if (n == 7) {
        cf.position = {luaL_checknumber(L, 1), luaL_checknumber(L, 2), luaL_checknumber(L, 3)};
        std::array<double, 4> q{luaL_checknumber(L, 4), luaL_checknumber(L, 5),
                               luaL_checknumber(L, 6), luaL_checknumber(L, 7)};
        double len = std::sqrt(q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]);
        if (!(len > 0) || !std::isfinite(len)) luaL_argerror(L, 4, "CFrame quaternion must be nonzero and finite");
        for (double& x : q) x /= len;
        cf = cfFromMat(cf.position, quatToMat(q));
    } else if (n == 12) {
        cf.position = {luaL_checknumber(L, 1), luaL_checknumber(L, 2), luaL_checknumber(L, 3)};
        Mat9 m;
        for (int i = 0; i < 9; ++i) m[i] = luaL_checknumber(L, 4 + i);
        cf = cfFromMat(cf.position, m);
    } else {
        luaL_argerror(L, 1, "CFrame.new expects 0, 1 Vector3, 2 Vector3, 3, 7 or 12 numbers");
    }
    pushCFrame(L, cf);
    return 1;
}
int cframeEulerImpl(lua_State* L, const char* order) {
    double x = luaL_checknumber(L, 1), y = luaL_checknumber(L, 2), z = luaL_checknumber(L, 3);
    pushCFrame(L, cfFromMat({}, eulerOrderMat(x, y, z, order)));
    return 1;
}
int cframeAngles(lua_State* L) { return cframeEulerImpl(L, "XYZ"); }
int cframeFromEulerXYZ(lua_State* L) { return cframeEulerImpl(L, "XYZ"); }
int cframeFromEulerYXZ(lua_State* L) { return cframeEulerImpl(L, "YXZ"); }
int cframeFromOrientation(lua_State* L) { return cframeEulerImpl(L, "YXZ"); }
int cframeFromEuler(lua_State* L) {
    double x = luaL_checknumber(L, 1), y = luaL_checknumber(L, 2), z = luaL_checknumber(L, 3);
    std::string order = rotationOrderArg(L, 4);
    if (!validOrder(order)) luaL_argerror(L, 4, "Enum.RotationOrder expected");
    pushCFrame(L, cfFromMat({}, eulerOrderMat(x, y, z, order)));
    return 1;
}
int cframeLookAt(lua_State* L) {
    Vec3 pos = toVec3(L, 1), target = toVec3(L, 2);
    Vec3 up{0, 1, 0};
    if (!lua_isnoneornil(L, 3)) up = toVec3(L, 3);
    pushCFrame(L, lookBasis(pos, target - pos, up, 0.0));
    return 1;
}
int cframeLookAlong(lua_State* L) {
    Vec3 pos = toVec3(L, 1), dir = toVec3(L, 2);
    Vec3 up{0, 1, 0};
    if (!lua_isnoneornil(L, 3)) up = toVec3(L, 3);
    pushCFrame(L, lookBasis(pos, dir, up, 0.0));
    return 1;
}
int cframeFromAxisAngle(lua_State* L) {
    Vec3 axis = toVec3(L, 1);
    double angle = luaL_checknumber(L, 2);
    pushCFrame(L, CFrame::fromAxisAngle(axis, angle));
    return 1;
}
int cframeFromMatrix(lua_State* L) {
    Vec3 pos = toVec3(L, 1), xAxis = toVec3(L, 2), up = toVec3(L, 3);
    CFrame cf = CFrame::fromColumns(xAxis, up, cross(xAxis, up));
    cf.position = pos;
    pushCFrame(L, cf);
    return 1;
}
int cframeFromRotationBetween(lua_State* L) {
    Vec3 from = toVec3(L, 1).normalized(), to = toVec3(L, 2).normalized();
    Vec3 axis = cross(from, to);
    double sine = axis.length();
    double cosine = clampd(dot(from, to), -1.0, 1.0);
    if (sine < 1e-12 && cosine > 0) { pushCFrame(L, CFrame()); return 1; }
    if (sine < 1e-12) {
        Vec3 basis{1, 0, 0};
        double least = std::fabs(from.x), lv = from.x;
        int li = 0;
        double comps[3] = {std::fabs(from.x), std::fabs(from.y), std::fabs(from.z)};
        for (int i = 1; i < 3; ++i) if (comps[i] < least) { least = comps[i]; li = i; lv = comps[i]; }
        (void)lv;
        basis = li == 0 ? Vec3{1, 0, 0} : (li == 1 ? Vec3{0, 1, 0} : Vec3{0, 0, 1});
        axis = cross(from, basis);
    }
    pushCFrame(L, CFrame::fromAxisAngle(axis, std::atan2(sine, cosine)));
    return 1;
}
int cframeInverse(lua_State* L) {
    pushCFrame(L, checkCFrame(L, 1)->cf.inverse());
    return 1;
}
int cframeLerp(lua_State* L) {
    CFrame a = checkCFrame(L, 1)->cf, b = checkCFrame(L, 2)->cf;
    double alpha = luaL_checknumber(L, 3);
    if (alpha == 0) { pushCFrame(L, a); return 1; }
    if (alpha == 1) { pushCFrame(L, b); return 1; }
    auto qa = matToQuat(cfToMat(a)), qb = matToQuat(cfToMat(b));
    double d = 0;
    for (int i = 0; i < 4; ++i) d += qa[i] * qb[i];
    if (d < 0) { for (double& v : qb) v = -v; d = -d; }
    d = clampd(d, 0.0, 1.0);
    double sine = std::sqrt(std::max(0.0, 1 - d * d));
    double wa = 1 - alpha, wb = alpha;
    if (sine > 1e-8) {
        double angle = std::atan2(sine, d);
        wa = std::sin((1 - alpha) * angle) / sine;
        wb = std::sin(alpha * angle) / sine;
    }
    std::array<double, 4> q{};
    for (int i = 0; i < 4; ++i) q[i] = wa * qa[i] + wb * qb[i];
    double len = std::sqrt(q[0]*q[0] + q[1]*q[1] + q[2]*q[2] + q[3]*q[3]);
    if (len > 0) for (double& v : q) v /= len;
    CFrame out = cfFromMat(a.position + (b.position - a.position) * alpha, quatToMat(q));
    pushCFrame(L, out);
    return 1;
}
int cframeGetComponents(lua_State* L) {
    CFrame cf = checkCFrame(L, 1)->cf;
    Mat9 m = cfToMat(cf);
    lua_pushnumber(L, cf.position.x);
    lua_pushnumber(L, cf.position.y);
    lua_pushnumber(L, cf.position.z);
    for (double v : m) lua_pushnumber(L, v);
    return 12;
}
int cframeToEulerXYZImpl(lua_State* L, bool yxz) {
    auto a = yxz ? toEulerYXZ(cfToMat(checkCFrame(L, 1)->cf))
                 : toEulerXYZ(cfToMat(checkCFrame(L, 1)->cf));
    lua_pushnumber(L, a[0]); lua_pushnumber(L, a[1]); lua_pushnumber(L, a[2]);
    return 3;
}
int cframeToEulerXYZ(lua_State* L) { return cframeToEulerXYZImpl(L, false); }
int cframeToEulerYXZ(lua_State* L) { return cframeToEulerXYZImpl(L, true); }
int cframeToOrientation(lua_State* L) { return cframeToEulerXYZImpl(L, true); }
int cframeToEulerGeneral(lua_State* L) {
    std::string order = rotationOrderArg(L, 2);
    if (!validOrder(order)) luaL_argerror(L, 2, "Enum.RotationOrder expected");
    auto a = toEulerGeneral(cfToMat(checkCFrame(L, 1)->cf), order);
    lua_pushnumber(L, a[0]); lua_pushnumber(L, a[1]); lua_pushnumber(L, a[2]);
    return 3;
}
int cframeToAxisAngle(lua_State* L) {
    auto q = matToQuat(cfToMat(checkCFrame(L, 1)->cf));
    if (q[3] < 0) for (double& v : q) v = -v;
    double len = std::sqrt(q[0]*q[0] + q[1]*q[1] + q[2]*q[2]);
    if (len == 0) pushVec3(L, {1, 0, 0});
    else pushVec3(L, {q[0] / len, q[1] / len, q[2] / len});
    lua_pushnumber(L, 2 * std::atan2(len, q[3]));
    return 2;
}
int cframeOrthonormalize(lua_State* L) {
    CFrame cf = checkCFrame(L, 1)->cf;
    Vec3 x = cf.right.length() > 0 ? cf.right.normalized() : Vec3{1, 0, 0};
    Vec3 z = cross(x, cf.up);
    z = z.length() > 0 ? z.normalized() : cf.back();
    Vec3 y = cross(z, x);
    CFrame out = CFrame::fromColumns(x, y, z);
    out.position = cf.position;
    pushCFrame(L, out);
    return 1;
}
int cframeFuzzyEq(lua_State* L) {
    CFrame a = checkCFrame(L, 1)->cf, b = checkCFrame(L, 2)->cf;
    double eps = luaL_optnumber(L, 3, 1e-5);
    auto close = [&](const Vec3& p, const Vec3& q) {
        return std::fabs(p.x - q.x) <= eps && std::fabs(p.y - q.y) <= eps && std::fabs(p.z - q.z) <= eps;
    };
    lua_pushboolean(L, close(a.position, b.position) && close(a.right, b.right) &&
                           close(a.up, b.up) && close(a.look, b.look));
    return 1;
}
int cframeAngleBetween(lua_State* L) {
    CFrame a = checkCFrame(L, 1)->cf, b = checkCFrame(L, 2)->cf;
    Mat9 rel = matMul(cfToMat(a.inverse()), cfToMat(b));
    double trace = rel[0] + rel[4] + rel[8];
    lua_pushnumber(L, std::acos(clampd((trace - 1) / 2, -1.0, 1.0)));
    return 1;
}
int cframeSpace(lua_State* L, int mode) {
    CFrame self = checkCFrame(L, 1)->cf;
    CFrame base = (mode == 1 || mode == 4 || mode == 5) ? self.inverse() : self;
    int n = lua_gettop(L);
    int count = 0;
    for (int i = 2; i <= n; ++i) {
        if (mode <= 1) {
            CFrame o = checkCFrame(L, i)->cf;
            pushCFrame(L, base * o);
        } else if (mode == 2 || mode == 5) {
            pushVec3(L, base.pointToWorld(toVec3(L, i)));
        } else if (mode == 3) {
            pushVec3(L, base.rotate(toVec3(L, i)));
        } else {
            pushVec3(L, base.rotate(toVec3(L, i)));
        }
        ++count;
    }
    return count;
}
int cframeToWorldSpace(lua_State* L) { return cframeSpace(L, 0); }
int cframeToObjectSpace(lua_State* L) { return cframeSpace(L, 1); }
int cframePointToWorldSpace(lua_State* L) { return cframeSpace(L, 2); }
int cframePointToObjectSpace(lua_State* L) { return cframeSpace(L, 5); }
int cframeVectorToWorldSpace(lua_State* L) { return cframeSpace(L, 3); }
int cframeVectorToObjectSpace(lua_State* L) { return cframeSpace(L, 4); }
int cframeIndex(lua_State* L) {
    CFrameUD* f = checkCFrame(L, 1);
    const char* key = luaL_checkstring(L, 2);
    const CFrame& cf = f->cf;
    if (!std::strcmp(key, "Position") || !std::strcmp(key, "p")) pushVec3(L, cf.position);
    else if (!std::strcmp(key, "X") || !std::strcmp(key, "x")) lua_pushnumber(L, cf.position.x);
    else if (!std::strcmp(key, "Y") || !std::strcmp(key, "y")) lua_pushnumber(L, cf.position.y);
    else if (!std::strcmp(key, "Z") || !std::strcmp(key, "z")) lua_pushnumber(L, cf.position.z);
    else if (!std::strcmp(key, "LookVector") || !std::strcmp(key, "lookVector")) pushVec3(L, cf.look);
    else if (!std::strcmp(key, "RightVector") || !std::strcmp(key, "rightVector") || !std::strcmp(key, "XVector")) pushVec3(L, cf.right);
    else if (!std::strcmp(key, "UpVector") || !std::strcmp(key, "upVector") || !std::strcmp(key, "YVector")) pushVec3(L, cf.up);
    else if (!std::strcmp(key, "ZVector")) pushVec3(L, cf.back());
    else if (!std::strcmp(key, "Rotation")) {
        CFrame r = cf; r.position = {};
        pushCFrame(L, r);
    }
    else if (!std::strcmp(key, "Inverse") || !std::strcmp(key, "inverse")) lua_pushcfunction(L, cframeInverse, nullptr);
    else if (!std::strcmp(key, "Lerp") || !std::strcmp(key, "lerp")) lua_pushcfunction(L, cframeLerp, nullptr);
    else if (!std::strcmp(key, "GetComponents") || !std::strcmp(key, "components")) lua_pushcfunction(L, cframeGetComponents, nullptr);
    else if (!std::strcmp(key, "ToEulerAnglesXYZ") || !std::strcmp(key, "toEulerAnglesXYZ")) lua_pushcfunction(L, cframeToEulerXYZ, nullptr);
    else if (!std::strcmp(key, "ToEulerAnglesYXZ") || !std::strcmp(key, "toEulerAnglesYXZ")) lua_pushcfunction(L, cframeToEulerYXZ, nullptr);
    else if (!std::strcmp(key, "ToEulerAngles") || !std::strcmp(key, "toEulerAngles")) lua_pushcfunction(L, cframeToEulerGeneral, nullptr);
    else if (!std::strcmp(key, "ToOrientation") || !std::strcmp(key, "toOrientation")) lua_pushcfunction(L, cframeToOrientation, nullptr);
    else if (!std::strcmp(key, "ToAxisAngle") || !std::strcmp(key, "toAxisAngle")) lua_pushcfunction(L, cframeToAxisAngle, nullptr);
    else if (!std::strcmp(key, "Orthonormalize")) lua_pushcfunction(L, cframeOrthonormalize, nullptr);
    else if (!std::strcmp(key, "FuzzyEq")) lua_pushcfunction(L, cframeFuzzyEq, nullptr);
    else if (!std::strcmp(key, "AngleBetween")) lua_pushcfunction(L, cframeAngleBetween, nullptr);
    else if (!std::strcmp(key, "ToWorldSpace") || !std::strcmp(key, "toWorldSpace")) lua_pushcfunction(L, cframeToWorldSpace, nullptr);
    else if (!std::strcmp(key, "ToObjectSpace") || !std::strcmp(key, "toObjectSpace")) lua_pushcfunction(L, cframeToObjectSpace, nullptr);
    else if (!std::strcmp(key, "PointToWorldSpace") || !std::strcmp(key, "pointToWorldSpace")) lua_pushcfunction(L, cframePointToWorldSpace, nullptr);
    else if (!std::strcmp(key, "PointToObjectSpace") || !std::strcmp(key, "pointToObjectSpace")) lua_pushcfunction(L, cframePointToObjectSpace, nullptr);
    else if (!std::strcmp(key, "VectorToWorldSpace") || !std::strcmp(key, "vectorToWorldSpace")) lua_pushcfunction(L, cframeVectorToWorldSpace, nullptr);
    else if (!std::strcmp(key, "VectorToObjectSpace") || !std::strcmp(key, "vectorToObjectSpace")) lua_pushcfunction(L, cframeVectorToObjectSpace, nullptr);
    else luaL_error(L, "CFrame has no field '%s'", key);
    return 1;
}
int cframeMul(lua_State* L) {
    CFrame a = checkCFrame(L, 1)->cf;
    Vec3 v;
    if (tryVec3(L, 2, v)) { pushVec3(L, a.pointToWorld(v)); return 1; }
    CFrame b;
    if (!tryCFrame(L, 2, b)) luaL_argerror(L, 2, "CFrame or Vector3 expected");
    pushCFrame(L, a * b);
    return 1;
}
int cframeAdd(lua_State* L) {
    CFrame a = checkCFrame(L, 1)->cf;
    a.position = a.position + toVec3(L, 2);
    pushCFrame(L, a);
    return 1;
}
int cframeSub(lua_State* L) {
    CFrame a = checkCFrame(L, 1)->cf;
    a.position = a.position - toVec3(L, 2);
    pushCFrame(L, a);
    return 1;
}
int cframeEq(lua_State* L) {
    CFrame a = checkCFrame(L, 1)->cf, b = checkCFrame(L, 2)->cf;
    lua_pushboolean(L, a == b);
    return 1;
}
int cframeTostring(lua_State* L) {
    CFrame cf = checkCFrame(L, 1)->cf;
    Mat9 m = cfToMat(cf);
    std::string s = fmtNum(cf.position.x) + ", " + fmtNum(cf.position.y) + ", " + fmtNum(cf.position.z);
    for (double v : m) s += ", " + fmtNum(v);
    lua_pushstring(L, s.c_str());
    return 1;
}

// ---- UDim / UDim2 / Vector2 ----
int udimNew(lua_State* L) {
    int n = lua_gettop(L);
    UDim u{};
    if (n == 2) { u.scale = luaL_checknumber(L, 1); u.offset = luaL_checknumber(L, 2); }
    else if (n != 0) luaL_argerror(L, 1, "UDim.new expects 0 or 2 numbers");
    pushUDim(L, u);
    return 1;
}
int udimIndex(lua_State* L) {
    UDimUD* u = checkUDim(L, 1);
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "Scale")) lua_pushnumber(L, u->scale);
    else if (!std::strcmp(key, "Offset")) lua_pushnumber(L, u->offset);
    else luaL_error(L, "UDim has no field '%s'", key);
    return 1;
}
int udimEq(lua_State* L) {
    UDimUD* a = checkUDim(L, 1); UDimUD* b = checkUDim(L, 2);
    lua_pushboolean(L, a->scale == b->scale && a->offset == b->offset);
    return 1;
}
int udim2New(lua_State* L) {
    int n = lua_gettop(L);
    UDim2Value u{};
    if (n == 0) {
    } else if (n == 2 && lua_type(L, 1) == LUA_TUSERDATA && lua_type(L, 2) == LUA_TUSERDATA) {
        UDimUD* x = checkUDim(L, 1); UDimUD* y = checkUDim(L, 2);
        u.x = {x->scale, x->offset}; u.y = {y->scale, y->offset};
    } else if (n == 4) {
        u.x = {luaL_checknumber(L, 1), luaL_checknumber(L, 2)};
        u.y = {luaL_checknumber(L, 3), luaL_checknumber(L, 4)};
    } else luaL_argerror(L, 1, "UDim2.new expects 0, 2 UDims, or 4 numbers");
    pushUDim2(L, u);
    return 1;
}
int udim2FromScale(lua_State* L) {
    UDim2Value u{};
    u.x.scale = luaL_checknumber(L, 1); u.y.scale = luaL_checknumber(L, 2);
    pushUDim2(L, u);
    return 1;
}
int udim2FromOffset(lua_State* L) {
    UDim2Value u{};
    u.x.offset = luaL_checknumber(L, 1); u.y.offset = luaL_checknumber(L, 2);
    pushUDim2(L, u);
    return 1;
}
int udim2Index(lua_State* L) {
    UDim2UD* u = checkUDim2(L, 1);
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "X")) pushUDim(L, u->x);
    else if (!std::strcmp(key, "Y")) pushUDim(L, u->y);
    else luaL_error(L, "UDim2 has no field '%s'", key);
    return 1;
}
int udim2Eq(lua_State* L) {
    UDim2UD* a = checkUDim2(L, 1); UDim2UD* b = checkUDim2(L, 2);
    lua_pushboolean(L, a->x == b->x && a->y == b->y);
    return 1;
}
int udim2Tostring(lua_State* L) {
    UDim2UD* u = checkUDim2(L, 1);
    std::string s = "{" + fmtNum(u->x.scale) + ", " + fmtNum(u->x.offset) + "}, {" +
                    fmtNum(u->y.scale) + ", " + fmtNum(u->y.offset) + "}";
    lua_pushstring(L, s.c_str());
    return 1;
}
int vector2New(lua_State* L) {
    int n = lua_gettop(L);
    Vector2Value v{};
    if (n == 2) { v.x = luaL_checknumber(L, 1); v.y = luaL_checknumber(L, 2); }
    else if (n != 0) luaL_argerror(L, 1, "Vector2.new expects 0 or 2 numbers");
    pushVector2(L, v);
    return 1;
}
int vector2Index(lua_State* L) {
    Vector2UD* v = checkVector2(L, 1);
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "X")) lua_pushnumber(L, v->x);
    else if (!std::strcmp(key, "Y")) lua_pushnumber(L, v->y);
    else if (!std::strcmp(key, "Magnitude")) lua_pushnumber(L, std::sqrt(v->x * v->x + v->y * v->y));
    else if (!std::strcmp(key, "Unit")) {
        double m = std::sqrt(v->x * v->x + v->y * v->y);
        pushVector2(L, m > 1e-12 ? v->x / m : 0.0, m > 1e-12 ? v->y / m : 0.0);
    } else luaL_error(L, "Vector2 has no field '%s'", key);
    return 1;
}
int vector2Add(lua_State* L) {
    Vector2UD* a = checkVector2(L, 1); Vector2UD* b = checkVector2(L, 2);
    pushVector2(L, a->x + b->x, a->y + b->y);
    return 1;
}
int vector2Sub(lua_State* L) {
    Vector2UD* a = checkVector2(L, 1); Vector2UD* b = checkVector2(L, 2);
    pushVector2(L, a->x - b->x, a->y - b->y);
    return 1;
}
int vector2Mul(lua_State* L) {
    if (lua_type(L, 1) == LUA_TUSERDATA && lua_type(L, 2) == LUA_TNUMBER) {
        Vector2UD* a = checkVector2(L, 1);
        double s = lua_tonumber(L, 2);
        pushVector2(L, a->x * s, a->y * s);
        return 1;
    }
    if (lua_type(L, 1) == LUA_TNUMBER) {
        Vector2UD* b = checkVector2(L, 2);
        double s = lua_tonumber(L, 1);
        pushVector2(L, b->x * s, b->y * s);
        return 1;
    }
    luaL_argerror(L, 1, "Vector2 * expects a number");
}
int vector2Eq(lua_State* L) {
    Vector2UD* a = checkVector2(L, 1); Vector2UD* b = checkVector2(L, 2);
    lua_pushboolean(L, a->x == b->x && a->y == b->y);
    return 1;
}
int vector2Tostring(lua_State* L) {
    Vector2UD* v = checkVector2(L, 1);
    std::string s = fmtNum(v->x) + ", " + fmtNum(v->y);
    lua_pushstring(L, s.c_str());
    return 1;
}

// ---- Enum (generated on demand, cached identity) ----
struct EnumItemUD { std::string category, name; int value = 0; };
struct EnumCategoryUD { std::string name; int next = 0; };
int enumItemGc(lua_State* L) {
    auto* ud = static_cast<EnumItemUD*>(lua_touserdata(L, 1));
    if (ud) ud->~EnumItemUD();
    return 0;
}
int enumCategoryGc(lua_State* L) {
    auto* ud = static_cast<EnumCategoryUD*>(lua_touserdata(L, 1));
    if (ud) ud->~EnumCategoryUD();
    return 0;
}
void pushEnumValue(lua_State* L, const char* category, const char* item) {
    lua_getglobal(L, "Enum");
    lua_getfield(L, -1, category);      // __index generates the category
    lua_getfield(L, -1, item);          // __index generates the item
    lua_remove(L, -2);
    lua_remove(L, -2);
}
int enumItemIndex(lua_State* L) {
    EnumItemUD* it = static_cast<EnumItemUD*>(luaL_checkudata(L, 1, "EnumItem"));
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "Name")) lua_pushstring(L, it->name.c_str());
    else if (!std::strcmp(key, "Value")) lua_pushnumber(L, it->value);
    else luaL_error(L, "EnumItem has no field '%s'", key);
    return 1;
}
int enumItemEq(lua_State* L) {
    EnumItemUD* a = static_cast<EnumItemUD*>(luaL_checkudata(L, 1, "EnumItem"));
    EnumItemUD* b = static_cast<EnumItemUD*>(luaL_checkudata(L, 2, "EnumItem"));
    lua_pushboolean(L, a->category == b->category && a->name == b->name);
    return 1;
}
int enumItemTostring(lua_State* L) {
    EnumItemUD* it = static_cast<EnumItemUD*>(luaL_checkudata(L, 1, "EnumItem"));
    lua_pushstring(L, it->name.c_str());
    return 1;
}

int enumCategoryGetEnumItems(lua_State* L) {
    auto* cat = static_cast<EnumCategoryUD*>(lua_touserdata(L, lua_upvalueindex(1)));
    std::string category = cat ? cat->name : "";
    lua_newtable(L);
    int idx = 1;
    auto pushItem = [&](const char* item) {
        pushEnumValue(L, category.c_str(), item);
        lua_rawseti(L, -2, idx++);
    };
    if (category == "KeyCode") {
        static const char* const keys[] = {
            "Unknown","Backspace","Tab","Clear","Return","Pause","Escape","Space",
            "Exclaim","DoubleQuote","Hash","Dollar","Percent","Ampersand","Quote",
            "LeftParenthesis","RightParenthesis","Asterisk","Plus","Comma","Minus",
            "Period","Slash","Zero","One","Two","Three","Four","Five","Six","Seven",
            "Eight","Nine","Colon","Semicolon","LessThan","Equals","GreaterThan",
            "Question","At","LeftBracket","BackSlash","RightBracket","Caret","Underscore",
            "BackQuote","A","B","C","D","E","F","G","H","I","J","K","L","M",
            "N","O","P","Q","R","S","T","U","V","W","X","Y","Z",
            "LeftBrace","RightBrace","Bar","Tilde","Delete",
            "F1","F2","F3","F4","F5","F6","F7","F8","F9","F10","F11","F12","F13","F14","F15",
            "NumLock","CapsLock","ScrollLock","RightShift","LeftShift","RightControl","LeftControl",
            "RightAlt","LeftAlt","RightMeta","LeftMeta","LeftSuper","RightSuper",
            "Insert","Home","PageUp","End","PageDown","Right","Left","Down","Up",
            "Numpad0","Numpad1","Numpad2","Numpad3","Numpad4","Numpad5","Numpad6","Numpad7",
            "Numpad8","Numpad9","NumpadMultiply","NumpadAdd","NumpadSubtract","NumpadPeriod",
            "NumpadDivide","NumpadEnter","ButtonStart","ButtonSelect","ButtonL1","ButtonR1",
            "ButtonL2","ButtonR2","ButtonL3","ButtonR3","ButtonA","ButtonB","ButtonX","ButtonY",
            "ButtonUp","ButtonDown","ButtonLeft","ButtonRight","Thumbstick1","Thumbstick2",
            "MouseLeft","MouseRight","MouseMiddle","MouseWheelUp","MouseWheelDown",
            "MouseButton1","MouseButton2","MouseButton3","MouseButton4","MouseButton5"};
        for (const char* k : keys) pushItem(k);
        return 1;
    }
    // Generic category: enumerate items already minted into the cache.
    lua_getfield(L, LUA_REGISTRYINDEX, "rove.enumItems");
    lua_pushnil(L);
    std::string prefix = category + ":";
    while (lua_next(L, -2) != 0) {
        const char* k = lua_isstring(L, -2) ? lua_tostring(L, -2) : nullptr;
        if (k && std::string(k).compare(0, prefix.size(), prefix) == 0) {
            lua_pushvalue(L, -1);
            lua_rawseti(L, -3, idx++);
        }
        lua_pop(L, 1);
    }
    lua_pop(L, 1);  // cache table
    return 1;
}
int enumCategoryIndex(lua_State* L) {
    EnumCategoryUD* cat = static_cast<EnumCategoryUD*>(luaL_checkudata(L, 1, "EnumCategory"));
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "GetEnumItems")) {
        lua_pushvalue(L, 1);
        lua_pushcclosure(L, enumCategoryGetEnumItems, nullptr, 1);
        return 1;
    }
    // Cache per (category,item) in the registry so identity holds.
    lua_getfield(L, LUA_REGISTRYINDEX, "rove.enumItems");
    std::string cacheKey = cat->name + ":" + key;
    lua_getfield(L, -1, cacheKey.c_str());
    if (!lua_isnil(L, -1)) {
        lua_remove(L, -2);
        return 1;
    }
    lua_pop(L, 1);  // nil
    auto* ud = new (lua_newuserdata(L, sizeof(EnumItemUD))) EnumItemUD;
    ud->category = cat->name; ud->name = key; ud->value = cat->next++;
    luaL_getmetatable(L, "EnumItem");
    lua_setmetatable(L, -2);
    lua_pushvalue(L, -1);
    lua_setfield(L, -3, cacheKey.c_str());  // into cache table (at -3 now: cache, item)
    lua_remove(L, -2);                      // drop cache table, keep item
    return 1;
}
int enumGetCategory(lua_State* L) {
    const char* key = luaL_checkstring(L, 2);
    lua_getfield(L, LUA_REGISTRYINDEX, "rove.enumCategories");
    lua_getfield(L, -1, key);
    if (!lua_isnil(L, -1)) {
        lua_remove(L, -2);
        return 1;
    }
    lua_pop(L, 1);
    auto* ud = new (lua_newuserdata(L, sizeof(EnumCategoryUD))) EnumCategoryUD;
    ud->name = key; ud->next = 0;
    luaL_getmetatable(L, "EnumCategory");
    lua_setmetatable(L, -2);
    lua_pushvalue(L, -1);
    lua_setfield(L, -3, key);
    lua_remove(L, -2);
    return 1;
}
void registerEnum(lua_State* L) {
    luaL_newmetatable(L, "EnumItem");
    lua_pushstring(L, "EnumItem"); lua_setfield(L, -2, "__name");
    lua_pushstring(L, "EnumItem"); lua_setfield(L, -2, "__type");
    lua_pushcfunction(L, enumItemIndex, nullptr); lua_setfield(L, -2, "__index");
    lua_pushcfunction(L, enumItemEq, nullptr); lua_setfield(L, -2, "__eq");
    lua_pushcfunction(L, enumItemTostring, nullptr); lua_setfield(L, -2, "__tostring");
    lua_pushcfunction(L, enumItemGc, nullptr); lua_setfield(L, -2, "__gc");
    lua_pop(L, 1);
    luaL_newmetatable(L, "EnumCategory");
    lua_pushstring(L, "EnumCategory"); lua_setfield(L, -2, "__name");
    lua_pushstring(L, "EnumCategory"); lua_setfield(L, -2, "__type");
    lua_pushcfunction(L, enumCategoryIndex, nullptr); lua_setfield(L, -2, "__index");
    lua_pushcfunction(L, enumCategoryGc, nullptr); lua_setfield(L, -2, "__gc");
    lua_pop(L, 1);
    lua_newtable(L);
    lua_newtable(L);
    lua_pushcfunction(L, enumGetCategory, nullptr);
    lua_setfield(L, -2, "__index");
    lua_setmetatable(L, -2);
    lua_setglobal(L, "Enum");
    lua_newtable(L);
    lua_setfield(L, LUA_REGISTRYINDEX, "rove.enumCategories");
    lua_newtable(L);
    lua_setfield(L, LUA_REGISTRYINDEX, "rove.enumItems");
}

// ---- RBXScriptSignal / Connection ----
struct SignalUD { InstanceId instance = 0; std::string event; };
int signalGc(lua_State* L) {
    auto* ud = static_cast<SignalUD*>(lua_touserdata(L, 1));
    if (ud) ud->~SignalUD();
    return 0;
}
struct ConnectionUD { int ref = 0; };
void pushSignal(lua_State* L, InstanceId inst, const std::string& event);
int signalConnect(lua_State* L) {
    SignalUD* sig = static_cast<SignalUD*>(luaL_checkudata(L, 1, "RBXScriptSignal"));
    if (lua_type(L, 2) != LUA_TFUNCTION) luaL_argerror(L, 2, "Connect expects a function");
    NativeLuauVm* vm = vmFromRegistry(L);
    lua_pushvalue(L, 2);
    int ref = lua_ref(L, -1);
    lua_pop(L, 1);  // vendored lua_ref does not pop
    if (vm) vm->addSignalHandler(sig->instance, sig->event, ref);
    else lua_unref(L, ref);
    auto* ud = static_cast<ConnectionUD*>(lua_newuserdata(L, sizeof(ConnectionUD)));
    ud->ref = ref;
    luaL_getmetatable(L, "RBXScriptConnection");
    lua_setmetatable(L, -2);
    return 1;
}
int connectionDisconnect(lua_State* L) {
    ConnectionUD* c = static_cast<ConnectionUD*>(luaL_checkudata(L, 1, "RBXScriptConnection"));
    NativeLuauVm* vm = vmFromRegistry(L);
    if (vm) vm->disconnectHandlerRef(c->ref);
    return 0;
}
int connectionIndex(lua_State* L) {
    ConnectionUD* c = static_cast<ConnectionUD*>(luaL_checkudata(L, 1, "RBXScriptConnection"));
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "Connected")) {
        NativeLuauVm* vm = vmFromRegistry(L);
        lua_pushboolean(L, vm ? vm->handlerConnected(c->ref) : 0);
        return 1;
    }
    if (!std::strcmp(key, "Disconnect") || !std::strcmp(key, "disconnect")) {
        lua_pushvalue(L, 1);
        lua_pushcclosure(L, connectionDisconnect, nullptr, 1);
        return 1;
    }
    luaL_error(L, "RBXScriptConnection has no field '%s'", key);
}
void pushSignal(lua_State* L, InstanceId inst, const std::string& event) {
    auto* ud = new (lua_newuserdata(L, sizeof(SignalUD))) SignalUD;
    ud->instance = inst; ud->event = event;
    luaL_getmetatable(L, "RBXScriptSignal");
    lua_setmetatable(L, -2);
}
void registerSignals(lua_State* L) {
    luaL_newmetatable(L, "RBXScriptSignal");
    lua_pushstring(L, "RBXScriptSignal"); lua_setfield(L, -2, "__name");
    lua_pushstring(L, "RBXScriptSignal"); lua_setfield(L, -2, "__type");
    lua_pushcfunction(L, signalConnect, nullptr); lua_setfield(L, -2, "Connect");
    lua_pushcfunction(L, signalConnect, nullptr); lua_setfield(L, -2, "connect");
    lua_pushvalue(L, -1); lua_setfield(L, -2, "__index");  // metatable indexes itself
    lua_pushcfunction(L, signalGc, nullptr); lua_setfield(L, -2, "__gc");
    lua_pop(L, 1);
    luaL_newmetatable(L, "RBXScriptConnection");
    lua_pushstring(L, "RBXScriptConnection"); lua_setfield(L, -2, "__name");
    lua_pushstring(L, "RBXScriptConnection"); lua_setfield(L, -2, "__type");
    lua_pushcfunction(L, connectionIndex, nullptr); lua_setfield(L, -2, "__index");
    lua_pop(L, 1);
}
bool isSignalName(const char* key) {
    static const char* const names[] = {
        "Activated", "MouseButton1Click", "MouseButton1Down", "MouseButton1Up",
        "MouseButton2Click", "MouseButton2Down", "MouseButton2Up",
        "InputBegan", "InputEnded", "InputChanged", "ChildAdded",
        "DescendantAdded", "AncestryChanged", "Changed", "Destroying",
        "MouseEnter", "MouseLeave", "Stepped", "Heartbeat", "RenderStepped",
        "PreRender", "Completed", "TouchTap", "PropertyChanged",
        "WindowFocused", "WindowFocusReleased", "TextBoxFocused",
        "TextBoxFocusReleased", "TouchMoved", "TouchEnded", "PointerAction",
        "GamepadConnected", "GamepadDisconnected", "MenuOpened",
        "PlayerAdded", "PlayerRemoving", "CharacterAdded", "CharacterRemoving",
        "ChildRemoved", "DescendantRemoving", "Died", "Seated", "Loaded",
        "UserCFrameEnabled", "UserCFrameChanged", "NavigationRequested",
        "StateEnabledChanged",
    };
    for (const char* n : names) if (!std::strcmp(key, n)) return true;
    return false;
}


void makeType(lua_State* L, const char* name, const luaL_Reg* methods,
              const luaL_Reg* metamethods) {
    luaL_newmetatable(L, name);
    lua_pushstring(L, name);
    lua_setfield(L, -2, "__name");
    lua_pushstring(L, name);
    lua_setfield(L, -2, "__type");
    for (const luaL_Reg* m = methods; m && m->name; ++m) {
        lua_pushcfunction(L, m->func, nullptr);
        lua_setfield(L, -2, m->name);
    }
    for (const luaL_Reg* m = metamethods; m && m->name; ++m) {
        lua_pushcfunction(L, m->func, nullptr);
        lua_setfield(L, -2, m->name);
    }
    // The class table doubles as the Roblox-style global (Vector3.new).
    lua_setglobal(L, name);
}


int tickCapture(lua_State* L) {
    NativeLuauVm* vm = vmFromRegistry(L);
    lua_pushnumber(L, vm ? vm->clock() : 0.0);
    return 1;
}
// ---- Ray / RaycastParams / OverlapParams / TweenInfo (m10 loader) ----
// PlayerModule (Popper/CameraModule) indexes Ray.new /
// RaycastParams.new / OverlapParams.new / TweenInfo.new at load time, so
// these globals must exist before any world script runs. String/vector
// bearing userdata use placement-new + __gc (see EnumItemUD).
void pushInstance(lua_State* L, World* world, InstanceId id);
bool tryInstanceId(lua_State* L, int idx, InstanceId& out);

struct RayUD { Vec3 origin{0, 0, 0}; Vec3 direction{0, 0, -1}; };
RayUD* checkRay(lua_State* L, int idx) { return static_cast<RayUD*>(luaL_checkudata(L, idx, "Ray")); }
void pushRay(lua_State* L, const Vec3& origin, const Vec3& direction) {
    auto* ud = new (lua_newuserdata(L, sizeof(RayUD))) RayUD;
    ud->origin = origin; ud->direction = direction;
    luaL_getmetatable(L, "Ray"); lua_setmetatable(L, -2);
}
int rayGc(lua_State* L) { auto* ud = static_cast<RayUD*>(lua_touserdata(L, 1)); if (ud) ud->~RayUD(); return 0; }
int rayNew(lua_State* L) {
    Vec3 origin{0, 0, 0}; Vec3 direction{0, 0, -1};
    if (lua_gettop(L) >= 1 && !lua_isnoneornil(L, 1)) origin = toVec3(L, 1);
    if (lua_gettop(L) >= 2 && !lua_isnoneornil(L, 2)) direction = toVec3(L, 2);
    pushRay(L, origin, direction);
    return 1;
}
int rayIndex(lua_State* L) {
    RayUD* r = checkRay(L, 1);
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "Origin")) { pushVec3(L, r->origin); return 1; }
    if (!std::strcmp(key, "Direction")) { pushVec3(L, r->direction); return 1; }
    if (!std::strcmp(key, "Unit")) { pushVec3(L, r->direction.normalized()); return 1; }
    luaL_error(L, "Ray has no field '%s'", key);
    return 0;
}
int rayNewindex(lua_State* L) {
    RayUD* r = checkRay(L, 1);
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "Origin")) { r->origin = toVec3(L, 3); return 0; }
    if (!std::strcmp(key, "Direction")) { r->direction = toVec3(L, 3); return 0; }
    luaL_error(L, "Ray field '%s' is read-only or unknown", key);
    return 0;
}
int rayTostring(lua_State* L) {
    RayUD* r = checkRay(L, 1);
    std::string out = fmtNum(r->origin.x) + "," + fmtNum(r->origin.y) + "," + fmtNum(r->origin.z) +
                      "," + fmtNum(r->direction.x) + "," + fmtNum(r->direction.y) + "," + fmtNum(r->direction.z);
    lua_pushstring(L, out.c_str());
    return 1;
}

std::string enumArgName(lua_State* L, int idx) {
    if (lua_isstring(L, idx)) return lua_tostring(L, idx);
    return enumItemName(L, idx);
}
void readFilterList(lua_State* L, int idx, std::vector<InstanceId>& out) {
    out.clear();
    if (lua_type(L, idx) != LUA_TTABLE) {
        InstanceId id = 0;
        if (tryInstanceId(L, idx, id)) out.push_back(id);
        return;
    }
    for (int i = 1;; ++i) {
        lua_rawgeti(L, idx, i);
        if (lua_isnil(L, -1)) { lua_pop(L, 1); break; }
        InstanceId id = 0;
        if (tryInstanceId(L, -1, id)) out.push_back(id);
        lua_pop(L, 1);
    }
}
void pushFilterList(lua_State* L, const std::vector<InstanceId>& filters) {
    lua_newtable(L);
    NativeLuauVm* vm = vmFromRegistry(L);
    World* world = vm ? vm->world() : nullptr;
    for (size_t i = 0; i < filters.size(); ++i) {
        pushInstance(L, world, filters[i]);
        lua_rawseti(L, -2, (int)(i + 1));
    }
}

struct RaycastParamsUD {
    std::string filterType = "Exclude";
    std::vector<InstanceId> filters;
    bool ignoreWater = false;
    bool respectCanCollide = false;
    std::string collisionGroup;
};
RaycastParamsUD* checkRaycastParams(lua_State* L, int idx) {
    return static_cast<RaycastParamsUD*>(luaL_checkudata(L, idx, "RaycastParams"));
}
int raycastParamsGc(lua_State* L) { auto* ud = static_cast<RaycastParamsUD*>(lua_touserdata(L, 1)); if (ud) ud->~RaycastParamsUD(); return 0; }
int raycastParamsNew(lua_State* L) {
    (void)L;
    new (lua_newuserdata(L, sizeof(RaycastParamsUD))) RaycastParamsUD;
    luaL_getmetatable(L, "RaycastParams"); lua_setmetatable(L, -2);
    return 1;
}
int raycastParamsAddToFilter(lua_State* L) {
    auto* self = static_cast<RaycastParamsUD*>(lua_touserdata(L, lua_upvalueindex(1)));
    int argIdx = 1;
    if (!self) { self = checkRaycastParams(L, 1); argIdx = 2; }
    InstanceId id = 0;
    if (!tryInstanceId(L, argIdx, id)) luaL_argerror(L, argIdx, "AddToFilter expects an Instance");
    self->filters.push_back(id);
    return 0;
}
int raycastParamsRemoveFromFilter(lua_State* L) {
    auto* self = static_cast<RaycastParamsUD*>(lua_touserdata(L, lua_upvalueindex(1)));
    int argIdx = 1;
    if (!self) { self = checkRaycastParams(L, 1); argIdx = 2; }
    InstanceId id = 0;
    if (!tryInstanceId(L, argIdx, id)) luaL_argerror(L, argIdx, "RemoveFromFilter expects an Instance");
    std::vector<InstanceId> kept;
    for (InstanceId f : self->filters) if (f != id) kept.push_back(f);
    self->filters = std::move(kept);
    return 0;
}
int raycastParamsIndex(lua_State* L) {
    RaycastParamsUD* p = checkRaycastParams(L, 1);
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "FilterType")) { pushEnumValue(L, "RaycastFilterType", p->filterType.c_str()); return 1; }
    if (!std::strcmp(key, "FilterDescendantsInstances")) { pushFilterList(L, p->filters); return 1; }
    if (!std::strcmp(key, "IgnoreWater")) { lua_pushboolean(L, p->ignoreWater ? 1 : 0); return 1; }
    if (!std::strcmp(key, "RespectCanCollide")) { lua_pushboolean(L, p->respectCanCollide ? 1 : 0); return 1; }
    if (!std::strcmp(key, "CollisionGroup")) { lua_pushstring(L, p->collisionGroup.c_str()); return 1; }
    if (!std::strcmp(key, "AddToFilter")) { lua_pushvalue(L, 1); lua_pushcclosure(L, raycastParamsAddToFilter, nullptr, 1); return 1; }
    if (!std::strcmp(key, "RemoveFromFilter")) { lua_pushvalue(L, 1); lua_pushcclosure(L, raycastParamsRemoveFromFilter, nullptr, 1); return 1; }
    luaL_error(L, "RaycastParams has no field '%s'", key);
    return 0;
}
int raycastParamsNewindex(lua_State* L) {
    RaycastParamsUD* p = checkRaycastParams(L, 1);
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "FilterType")) { std::string n = enumArgName(L, 3); if (!n.empty()) p->filterType = n; return 0; }
    if (!std::strcmp(key, "FilterDescendantsInstances")) { readFilterList(L, 3, p->filters); return 0; }
    if (!std::strcmp(key, "IgnoreWater")) { p->ignoreWater = lua_toboolean(L, 3) != 0; return 0; }
    if (!std::strcmp(key, "RespectCanCollide")) { p->respectCanCollide = lua_toboolean(L, 3) != 0; return 0; }
    if (!std::strcmp(key, "CollisionGroup")) { p->collisionGroup = lua_isstring(L, 3) ? lua_tostring(L, 3) : ""; return 0; }
    luaL_error(L, "RaycastParams has no field '%s'", key);
    return 0;
}
int raycastParamsTostring(lua_State* L) { (void)L; lua_pushstring(L, "RaycastParams"); return 1; }

struct OverlapParamsUD {
    std::string filterType = "Exclude";
    std::vector<InstanceId> filters;
    bool ignoreWater = false;
    bool respectCanCollide = false;
    std::string collisionGroup;
    double maxParts = 10.0;
};
OverlapParamsUD* checkOverlapParams(lua_State* L, int idx) {
    return static_cast<OverlapParamsUD*>(luaL_checkudata(L, idx, "OverlapParams"));
}
int overlapParamsGc(lua_State* L) { auto* ud = static_cast<OverlapParamsUD*>(lua_touserdata(L, 1)); if (ud) ud->~OverlapParamsUD(); return 0; }
int overlapParamsNew(lua_State* L) {
    (void)L;
    new (lua_newuserdata(L, sizeof(OverlapParamsUD))) OverlapParamsUD;
    luaL_getmetatable(L, "OverlapParams"); lua_setmetatable(L, -2);
    return 1;
}
int overlapParamsAddToFilter(lua_State* L) {
    auto* self = static_cast<OverlapParamsUD*>(lua_touserdata(L, lua_upvalueindex(1)));
    int argIdx = 1;
    if (!self) { self = checkOverlapParams(L, 1); argIdx = 2; }
    InstanceId id = 0;
    if (!tryInstanceId(L, argIdx, id)) luaL_argerror(L, argIdx, "AddToFilter expects an Instance");
    self->filters.push_back(id);
    return 0;
}
int overlapParamsRemoveFromFilter(lua_State* L) {
    auto* self = static_cast<OverlapParamsUD*>(lua_touserdata(L, lua_upvalueindex(1)));
    int argIdx = 1;
    if (!self) { self = checkOverlapParams(L, 1); argIdx = 2; }
    InstanceId id = 0;
    if (!tryInstanceId(L, argIdx, id)) luaL_argerror(L, argIdx, "RemoveFromFilter expects an Instance");
    std::vector<InstanceId> kept;
    for (InstanceId f : self->filters) if (f != id) kept.push_back(f);
    self->filters = std::move(kept);
    return 0;
}
int overlapParamsIndex(lua_State* L) {
    OverlapParamsUD* p = checkOverlapParams(L, 1);
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "FilterType")) { pushEnumValue(L, "RaycastFilterType", p->filterType.c_str()); return 1; }
    if (!std::strcmp(key, "FilterDescendantsInstances")) { pushFilterList(L, p->filters); return 1; }
    if (!std::strcmp(key, "IgnoreWater")) { lua_pushboolean(L, p->ignoreWater ? 1 : 0); return 1; }
    if (!std::strcmp(key, "RespectCanCollide")) { lua_pushboolean(L, p->respectCanCollide ? 1 : 0); return 1; }
    if (!std::strcmp(key, "CollisionGroup")) { lua_pushstring(L, p->collisionGroup.c_str()); return 1; }
    if (!std::strcmp(key, "MaxParts")) { lua_pushnumber(L, p->maxParts); return 1; }
    if (!std::strcmp(key, "AddToFilter")) { lua_pushvalue(L, 1); lua_pushcclosure(L, overlapParamsAddToFilter, nullptr, 1); return 1; }
    if (!std::strcmp(key, "RemoveFromFilter")) { lua_pushvalue(L, 1); lua_pushcclosure(L, overlapParamsRemoveFromFilter, nullptr, 1); return 1; }
    luaL_error(L, "OverlapParams has no field '%s'", key);
    return 0;
}
int overlapParamsNewindex(lua_State* L) {
    OverlapParamsUD* p = checkOverlapParams(L, 1);
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "FilterType")) { std::string n = enumArgName(L, 3); if (!n.empty()) p->filterType = n; return 0; }
    if (!std::strcmp(key, "FilterDescendantsInstances")) { readFilterList(L, 3, p->filters); return 0; }
    if (!std::strcmp(key, "IgnoreWater")) { p->ignoreWater = lua_toboolean(L, 3) != 0; return 0; }
    if (!std::strcmp(key, "RespectCanCollide")) { p->respectCanCollide = lua_toboolean(L, 3) != 0; return 0; }
    if (!std::strcmp(key, "CollisionGroup")) { p->collisionGroup = lua_isstring(L, 3) ? lua_tostring(L, 3) : ""; return 0; }
    if (!std::strcmp(key, "MaxParts")) { p->maxParts = luaL_checknumber(L, 3); return 0; }
    luaL_error(L, "OverlapParams has no field '%s'", key);
    return 0;
}
int overlapParamsTostring(lua_State* L) { (void)L; lua_pushstring(L, "OverlapParams"); return 1; }

struct TweenInfoUD {
    double time = 1.0;
    std::string style = "Quad";
    std::string direction = "Out";
    double repeatCount = 0.0;
    bool reverses = false;
    double delayTime = 0.0;
};
TweenInfoUD* checkTweenInfo(lua_State* L, int idx) {
    return static_cast<TweenInfoUD*>(luaL_checkudata(L, idx, "TweenInfo"));
}
int tweenInfoGc(lua_State* L) { auto* ud = static_cast<TweenInfoUD*>(lua_touserdata(L, 1)); if (ud) ud->~TweenInfoUD(); return 0; }
int tweenInfoNew(lua_State* L) {
    auto* ud = new (lua_newuserdata(L, sizeof(TweenInfoUD))) TweenInfoUD;
    if (lua_gettop(L) >= 1 && lua_isnumber(L, 1)) ud->time = lua_tonumber(L, 1);
    if (lua_gettop(L) >= 2 && !lua_isnoneornil(L, 2)) { std::string n = enumArgName(L, 2); if (!n.empty()) ud->style = n; }
    if (lua_gettop(L) >= 3 && !lua_isnoneornil(L, 3)) { std::string n = enumArgName(L, 3); if (!n.empty()) ud->direction = n; }
    if (lua_gettop(L) >= 4 && lua_isnumber(L, 4)) ud->repeatCount = lua_tonumber(L, 4);
    if (lua_gettop(L) >= 5 && !lua_isnoneornil(L, 5)) ud->reverses = lua_toboolean(L, 5) != 0;
    if (lua_gettop(L) >= 6 && lua_isnumber(L, 6)) ud->delayTime = lua_tonumber(L, 6);
    luaL_getmetatable(L, "TweenInfo"); lua_setmetatable(L, -2);
    return 1;
}
int tweenInfoIndex(lua_State* L) {
    TweenInfoUD* t = checkTweenInfo(L, 1);
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "Time")) { lua_pushnumber(L, t->time); return 1; }
    if (!std::strcmp(key, "EasingStyle")) { pushEnumValue(L, "EasingStyle", t->style.c_str()); return 1; }
    if (!std::strcmp(key, "EasingDirection")) { pushEnumValue(L, "EasingDirection", t->direction.c_str()); return 1; }
    if (!std::strcmp(key, "RepeatCount")) { lua_pushnumber(L, t->repeatCount); return 1; }
    if (!std::strcmp(key, "Reverses")) { lua_pushboolean(L, t->reverses ? 1 : 0); return 1; }
    if (!std::strcmp(key, "DelayTime")) { lua_pushnumber(L, t->delayTime); return 1; }
    luaL_error(L, "TweenInfo has no field '%s'", key);
    return 0;
}
int tweenInfoNewindex(lua_State* L) {
    TweenInfoUD* t = checkTweenInfo(L, 1);
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "Time")) { t->time = luaL_checknumber(L, 3); return 0; }
    if (!std::strcmp(key, "EasingStyle")) { std::string n = enumArgName(L, 3); if (!n.empty()) t->style = n; return 0; }
    if (!std::strcmp(key, "EasingDirection")) { std::string n = enumArgName(L, 3); if (!n.empty()) t->direction = n; return 0; }
    if (!std::strcmp(key, "RepeatCount")) { t->repeatCount = luaL_checknumber(L, 3); return 0; }
    if (!std::strcmp(key, "Reverses")) { t->reverses = lua_toboolean(L, 3) != 0; return 0; }
    if (!std::strcmp(key, "DelayTime")) { t->delayTime = luaL_checknumber(L, 3); return 0; }
    luaL_error(L, "TweenInfo has no field '%s'", key);
    return 0;
}
int tweenInfoTostring(lua_State* L) {
    TweenInfoUD* t = checkTweenInfo(L, 1);
    std::string out = fmtNum(t->time) + " " + t->style + " " + t->direction;
    lua_pushstring(L, out.c_str());
    return 1;
}

void registerDatatypes(lua_State* L) {
    static const luaL_Reg vecMethods[] = {{"new", vec3New}, {nullptr, nullptr}};
    static const luaL_Reg vecMeta[] = {
        {"__index", vec3Index}, {"__add", vec3Add}, {"__sub", vec3Sub},
        {"__mul", vec3Mul}, {"__div", vec3Div}, {"__unm", vec3Unm}, {"__eq", vec3Eq},
        {"__tostring", vec3Tostring}, {nullptr, nullptr}};
    makeType(L, "Vector3", vecMethods, vecMeta);
    lua_getglobal(L, "Vector3");
    lua_pushcfunction(L, vec3New, nullptr); lua_setfield(L, -2, "new");
    pushVec3(L, {0, 0, 0}); lua_setfield(L, -2, "zero");
    pushVec3(L, {1, 1, 1}); lua_setfield(L, -2, "one");
    pushVec3(L, {1, 0, 0}); lua_setfield(L, -2, "xAxis");
    pushVec3(L, {0, 1, 0}); lua_setfield(L, -2, "yAxis");
    pushVec3(L, {0, 0, 1}); lua_setfield(L, -2, "zAxis");
    lua_pushcfunction(L, vec3FromAxis, nullptr); lua_setfield(L, -2, "FromAxis");
    lua_pushcfunction(L, vec3FromAxis, nullptr); lua_setfield(L, -2, "fromAxis");
    lua_pushcfunction(L, vec3FromNormalId, nullptr); lua_setfield(L, -2, "FromNormalId");
    lua_pushcfunction(L, vec3FromNormalId, nullptr); lua_setfield(L, -2, "fromNormalId");
    lua_pushcfunction(L, vec3Min, nullptr); lua_setfield(L, -2, "min");
    lua_pushcfunction(L, vec3Max, nullptr); lua_setfield(L, -2, "max");
    lua_pop(L, 1);

    static const luaL_Reg colorMethods[] = {{"new", colorNew}, {nullptr, nullptr}};
    static const luaL_Reg colorMeta[] = {
        {"__index", colorIndex}, {"__eq", colorEq},
        {"__tostring", colorTostring}, {nullptr, nullptr}};
    makeType(L, "Color3", colorMethods, colorMeta);
    lua_getglobal(L, "Color3");
    lua_pushcfunction(L, colorNew, nullptr);
    lua_setfield(L, -2, "new");
    lua_pop(L, 1);

    static const luaL_Reg cfMethods[] = {{"new", cframeNew}, {nullptr, nullptr}};
    static const luaL_Reg cfMeta[] = {
        {"__index", cframeIndex}, {"__mul", cframeMul}, {"__add", cframeAdd},
        {"__sub", cframeSub}, {"__eq", cframeEq},
        {"__tostring", cframeTostring}, {nullptr, nullptr}};
    makeType(L, "CFrame", cfMethods, cfMeta);
    lua_getglobal(L, "CFrame");
    lua_pushcfunction(L, cframeNew, nullptr); lua_setfield(L, -2, "new");
    pushCFrame(L, CFrame()); lua_setfield(L, -2, "identity");
    lua_pushcfunction(L, cframeAngles, nullptr); lua_setfield(L, -2, "Angles");
    lua_pushcfunction(L, cframeFromEulerXYZ, nullptr); lua_setfield(L, -2, "fromEulerAnglesXYZ");
    lua_pushcfunction(L, cframeFromEulerYXZ, nullptr); lua_setfield(L, -2, "fromEulerAnglesYXZ");
    lua_pushcfunction(L, cframeFromEuler, nullptr); lua_setfield(L, -2, "fromEulerAngles");
    lua_pushcfunction(L, cframeFromOrientation, nullptr); lua_setfield(L, -2, "fromOrientation");
    lua_pushcfunction(L, cframeFromAxisAngle, nullptr); lua_setfield(L, -2, "fromAxisAngle");
    lua_pushcfunction(L, cframeFromMatrix, nullptr); lua_setfield(L, -2, "fromMatrix");
    lua_pushcfunction(L, cframeLookAt, nullptr); lua_setfield(L, -2, "lookAt");
    lua_pushcfunction(L, cframeLookAlong, nullptr); lua_setfield(L, -2, "lookAlong");
    lua_pushcfunction(L, cframeFromRotationBetween, nullptr); lua_setfield(L, -2, "fromRotationBetweenVectors");
    lua_pop(L, 1);

    static const luaL_Reg udimMethods[] = {{"new", udimNew}, {nullptr, nullptr}};
    static const luaL_Reg udimMeta[] = {
        {"__index", udimIndex}, {"__eq", udimEq}, {nullptr, nullptr}};
    makeType(L, "UDim", udimMethods, udimMeta);
    lua_getglobal(L, "UDim");
    lua_pushcfunction(L, udimNew, nullptr);
    lua_setfield(L, -2, "new");
    lua_pop(L, 1);

    static const luaL_Reg udim2Methods[] = {{"new", udim2New}, {nullptr, nullptr}};
    static const luaL_Reg udim2Meta[] = {
        {"__index", udim2Index}, {"__eq", udim2Eq}, {"__tostring", udim2Tostring}, {nullptr, nullptr}};
    makeType(L, "UDim2", udim2Methods, udim2Meta);
    lua_getglobal(L, "UDim2");
    lua_pushcfunction(L, udim2New, nullptr);
    lua_setfield(L, -2, "new");
    lua_pushcfunction(L, udim2FromScale, nullptr);
    lua_setfield(L, -2, "fromScale");
    lua_pushcfunction(L, udim2FromOffset, nullptr);
    lua_setfield(L, -2, "fromOffset");
    lua_pop(L, 1);

    static const luaL_Reg vec2Methods[] = {{"new", vector2New}, {nullptr, nullptr}};
    static const luaL_Reg vec2Meta[] = {
        {"__index", vector2Index}, {"__add", vector2Add}, {"__sub", vector2Sub},
        {"__mul", vector2Mul}, {"__eq", vector2Eq}, {"__tostring", vector2Tostring}, {nullptr, nullptr}};
    makeType(L, "Vector2", vec2Methods, vec2Meta);
    lua_getglobal(L, "Vector2");
    lua_pushcfunction(L, vector2New, nullptr);
    lua_setfield(L, -2, "new");
    lua_pop(L, 1);

    static const luaL_Reg rayMethods[] = {{"new", rayNew}, {nullptr, nullptr}};
    static const luaL_Reg rayMeta[] = {
        {"__index", rayIndex}, {"__newindex", rayNewindex},
        {"__gc", rayGc}, {"__tostring", rayTostring}, {nullptr, nullptr}};
    makeType(L, "Ray", rayMethods, rayMeta);
    lua_getglobal(L, "Ray");
    lua_pushcfunction(L, rayNew, nullptr);
    lua_setfield(L, -2, "new");
    lua_pop(L, 1);

    static const luaL_Reg raycastParamsMethods[] = {{"new", raycastParamsNew}, {nullptr, nullptr}};
    static const luaL_Reg raycastParamsMeta[] = {
        {"__index", raycastParamsIndex}, {"__newindex", raycastParamsNewindex},
        {"__gc", raycastParamsGc}, {"__tostring", raycastParamsTostring}, {nullptr, nullptr}};
    makeType(L, "RaycastParams", raycastParamsMethods, raycastParamsMeta);
    lua_getglobal(L, "RaycastParams");
    lua_pushcfunction(L, raycastParamsNew, nullptr);
    lua_setfield(L, -2, "new");
    lua_pop(L, 1);

    static const luaL_Reg overlapParamsMethods[] = {{"new", overlapParamsNew}, {nullptr, nullptr}};
    static const luaL_Reg overlapParamsMeta[] = {
        {"__index", overlapParamsIndex}, {"__newindex", overlapParamsNewindex},
        {"__gc", overlapParamsGc}, {"__tostring", overlapParamsTostring}, {nullptr, nullptr}};
    makeType(L, "OverlapParams", overlapParamsMethods, overlapParamsMeta);
    lua_getglobal(L, "OverlapParams");
    lua_pushcfunction(L, overlapParamsNew, nullptr);
    lua_setfield(L, -2, "new");
    lua_pop(L, 1);

    static const luaL_Reg tweenInfoMethods[] = {{"new", tweenInfoNew}, {nullptr, nullptr}};
    static const luaL_Reg tweenInfoMeta[] = {
        {"__index", tweenInfoIndex}, {"__newindex", tweenInfoNewindex},
        {"__gc", tweenInfoGc}, {"__tostring", tweenInfoTostring}, {nullptr, nullptr}};
    makeType(L, "TweenInfo", tweenInfoMethods, tweenInfoMeta);
    lua_getglobal(L, "TweenInfo");
    lua_pushcfunction(L, tweenInfoNew, nullptr);
    lua_setfield(L, -2, "new");
    lua_pop(L, 1);
}

// ---- Instance <-> World bridge (m8b) ----
// Instance userdata wraps (World*, InstanceId). Field reads resolve in
// Roblox order: special fields (Name/ClassName/Parent), methods,
// child-by-name, the BasePart Position shortcut over the CFrame
// property, then replicated properties. Writes go to the same places.
struct InstanceUD { World* world; InstanceId id; };

InstanceUD* checkInstance(lua_State* L, int idx) {
    return static_cast<InstanceUD*>(luaL_checkudata(L, idx, "Instance"));
}
void pushInstance(lua_State* L, World* world, InstanceId id) {
    auto* ud = static_cast<InstanceUD*>(lua_newuserdata(L, sizeof(InstanceUD)));
    ud->world = world;
    ud->id = id;
    luaL_getmetatable(L, "Instance");
    lua_setmetatable(L, -2);
}
std::string metatableName(lua_State* L, int idx) {
    std::string name;
    if (lua_getmetatable(L, idx)) {
        lua_getfield(L, -1, "__name");
        if (lua_isstring(L, -1)) name = lua_tostring(L, -1);
        lua_pop(L, 2);
    }
    return name;
}
bool tryInstanceId(lua_State* L, int idx, InstanceId& out) {
    if (lua_type(L, idx) != LUA_TUSERDATA) return false;
    if (metatableName(L, idx) != "Instance") return false;
    out = checkInstance(L, idx)->id;
    return out != 0;
}
void valueToLua(lua_State* L, World* world, const Value& v) {
    if (const bool* b = v.as<bool>()) lua_pushboolean(L, *b);
    else if (const int64_t* i = v.as<int64_t>()) lua_pushnumber(L, (double)*i);
    else if (const double* d = v.as<double>()) lua_pushnumber(L, *d);
    else if (const std::string* st = v.as<std::string>()) lua_pushstring(L, st->c_str());
    else if (const Vec3* p = v.as<Vec3>()) pushVec3(L, *p);
    else if (const CFrame* c = v.as<CFrame>()) pushCFrame(L, *c);
    else if (const UDim* u = v.as<UDim>()) pushUDim(L, *u);
    else if (const UDim2Value* u = v.as<UDim2Value>()) pushUDim2(L, *u);
    else if (const Vector2Value* u = v.as<Vector2Value>()) pushVector2(L, *u);
    else if (const RefValue* r = v.as<RefValue>()) {
        if (r->id == 0) lua_pushnil(L);
        else pushInstance(L, world, r->id);
    } else lua_pushnil(L);
}
bool luaToValue(lua_State* L, int idx, Value& out) {
    int t = lua_type(L, idx);
    if (t == LUA_TNUMBER) { out = Value(lua_tonumber(L, idx)); return true; }
    if (t == LUA_TSTRING) { out = Value(std::string(lua_tostring(L, idx))); return true; }
    if (t == LUA_TBOOLEAN) { out = Value(lua_toboolean(L, idx) != 0); return true; }
    if (t == LUA_TNIL) { out = Value(); return true; }
    if (t == LUA_TUSERDATA) {
        std::string mt = metatableName(L, idx);
        if (mt == "Vector3") {
            Vec3UD* u = checkVec3(L, idx);
            out = Value(Vec3{u->x, u->y, u->z});
            return true;
        }
        if (mt == "Color3") {
            ColorUD* u = checkColor(L, idx);
            out = Value(Vec3{u->r, u->g, u->b});  // World stores $color3 as Vec3
            return true;
        }
        if (mt == "CFrame") {
            out = Value(checkCFrame(L, idx)->cf);
            return true;
        }
        if (mt == "Instance") {
            out = Value(RefValue{checkInstance(L, idx)->id});
            return true;
        }
        if (mt == "UDim") {
            UDimUD* u = checkUDim(L, idx);
            out = Value(UDim{u->scale, u->offset});
            return true;
        }
        if (mt == "UDim2") {
            UDim2UD* u = checkUDim2(L, idx);
            out = Value(UDim2Value{u->x, u->y});
            return true;
        }
        if (mt == "Vector2") {
            Vector2UD* u = checkVector2(L, idx);
            out = Value(Vector2Value{u->x, u->y});
            return true;
        }
    }
    return false;
}
bool classIsA(const std::string& cls, const std::string& query) {
    if (cls == query || query == "Instance") return true;
    static const std::map<std::string, std::vector<std::string>> kAliases = {
        {"BasePart", {"Part", "MeshPart", "WedgePart", "CornerWedgePart",
                      "UnionOperation", "SpawnLocation"}},
        {"GuiObject", {"GuiButton", "TextButton", "TextLabel", "Frame",
                       "ImageButton", "ImageLabel", "ScrollingFrame", "TextBox"}},
        {"GuiButton", {"TextButton", "ImageButton"}},
    };
    auto it = kAliases.find(query);
    if (it == kAliases.end()) return false;
    for (const auto& c : it->second) if (cls == c) return true;
    return false;
}
// Colon-call convention: obj:Method(x) passes obj as arg 1, x as arg 2
// (the upvalue copy from __index is only a fallback identity source).
int instFindFirstChild(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    const char* name = luaL_checkstring(L, 2);
    Instance* child = self->world ? self->world->findChild(self->id, name) : nullptr;
    if (!child) lua_pushnil(L);
    else pushInstance(L, self->world, child->id);
    return 1;
}
int instGetChildren(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    lua_newtable(L);
    if (self->world) {
        if (const Instance* inst = self->world->find(self->id)) {
            std::vector<InstanceId> kids = inst->children;
            for (size_t i = 0; i < kids.size(); ++i) {
                pushInstance(L, self->world, kids[i]);
                lua_rawseti(L, -2, (int)(i + 1));
            }
        }
    }
    return 1;
}


int instGetMouse(lua_State* L) {
    lua_getfield(L, LUA_REGISTRYINDEX, "rove.mouse");
    if (!lua_isnil(L, -1)) return 1;
    lua_pop(L, 1);
    lua_newtable(L);
    lua_pushstring(L, "");
    lua_setfield(L, -2, "Icon");
    lua_pushnumber(L, 0.0);
    lua_setfield(L, -2, "X");
    lua_pushnumber(L, 0.0);
    lua_setfield(L, -2, "Y");
    pushCFrame(L, CFrame());
    lua_setfield(L, -2, "Hit");
    lua_pushnil(L);
    lua_setfield(L, -2, "Target");
    lua_pushvalue(L, -1);
    lua_setfield(L, LUA_REGISTRYINDEX, "rove.mouse");
    return 1;
}

int instMoveVector(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    if (!self->world) return 0;
    Vec3 v = lua_gettop(L) >= 2 ? toVec3(L, 2) : Vec3{0, 0, 0};
    World* world = self->world;
    const Instance* inst = world->find(self->id);
    InstanceId humanoid = 0;
    if (inst && inst->className == "Humanoid") {
        humanoid = self->id;
    } else if (inst && inst->className == "Player") {
        InstanceId character = 0;
        if (const Value* cv = world->getProperty(self->id, "Character")) {
            if (const RefValue* r = cv->as<RefValue>()) character = r->id;
        }
        if (character) {
            if (const Instance* model = world->find(character)) {
                for (InstanceId cid : model->children) {
                    const Instance* n = world->find(cid);
                    if (n && (n->className == "Humanoid" || n->name == "Humanoid")) { humanoid = cid; break; }
                }
            }
        }
        if (!humanoid) world->setProperty(self->id, "MoveDirection", Value(v));
    }
    if (humanoid) world->setProperty(humanoid, "MoveDirection", Value(v));
    return 0;
}
int instGetPlayers(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    lua_newtable(L);
    if (self->world) {
        if (const Instance* inst = self->world->find(self->id)) {
            int idx = 1;
            for (InstanceId cid : inst->children) {
                const Instance* n = self->world->find(cid);
                if (n && n->className == "Player") {
                    pushInstance(L, self->world, cid);
                    lua_rawseti(L, -2, idx++);
                }
            }
        }
    }
    return 1;
}
int instGetPlayerFromCharacter(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    InstanceUD* character = checkInstance(L, 2);
    InstanceId found = 0;
    if (self->world && character->world) {
        if (const Instance* inst = self->world->find(self->id)) {
            for (InstanceId cid : inst->children) {
                const Instance* n = self->world->find(cid);
                if (!n || n->className != "Player") continue;
                if (const Value* cv = self->world->getProperty(cid, "Character")) {
                    if (const RefValue* r = cv->as<RefValue>()) {
                        if (r->id == character->id) { found = cid; break; }
                    }
                }
            }
        }
    }
    if (!found) lua_pushnil(L);
    else pushInstance(L, self->world, found);
    return 1;
}
int instIsA(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    const char* q = luaL_checkstring(L, 2);
    bool ok = false;
    if (self->world) {
        if (const Instance* inst = self->world->find(self->id)) ok = classIsA(inst->className, q);
    }
    lua_pushboolean(L, ok);
    return 1;
}
void collectDescendants(World* world, InstanceId id, std::vector<InstanceId>& out) {
    const Instance* inst = world->find(id);
    if (!inst) return;
    for (InstanceId c : inst->children) {
        out.push_back(c);
        collectDescendants(world, c, out);
    }
}
int instGetDescendants(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    lua_newtable(L);
    if (self->world) {
        std::vector<InstanceId> out;
        collectDescendants(self->world, self->id, out);
        for (size_t i = 0; i < out.size(); ++i) {
            pushInstance(L, self->world, out[i]);
            lua_rawseti(L, -2, (int)(i + 1));
        }
    }
    return 1;
}
int instWaitForChild(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    const char* name = luaL_checkstring(L, 2);
    Instance* child = self->world ? self->world->findChild(self->id, name) : nullptr;
    if (!child) lua_pushnil(L);
    else pushInstance(L, self->world, child->id);
    return 1;
}
int instFindFirstOfClass(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    const char* q = luaL_checkstring(L, 2);
    Instance* found = nullptr;
    if (self->world) {
        if (const Instance* inst = self->world->find(self->id)) {
            for (InstanceId c : inst->children) {
                Instance* n = self->world->find(c);
                if (n && classIsA(n->className, q)) { found = n; break; }
            }
        }
    }
    if (!found) lua_pushnil(L);
    else pushInstance(L, self->world, found->id);
    return 1;
}
int instFindFirstDescendant(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    const char* name = luaL_checkstring(L, 2);
    InstanceId found = 0;
    if (self->world) {
        std::vector<InstanceId> out;
        collectDescendants(self->world, self->id, out);
        for (InstanceId id : out) {
            const Instance* n = self->world->find(id);
            if (n && n->name == name) { found = id; break; }
        }
    }
    if (!found) lua_pushnil(L);
    else pushInstance(L, self->world, found);
    return 1;
}
int instIsDescendantOf(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    InstanceUD* other = checkInstance(L, 2);
    bool ok = false;
    if (self->world) {
        InstanceId cur = self->id;
        while (const Instance* n = self->world->find(cur)) {
            if (n->parent == other->id) { ok = true; break; }
            if (n->parent == 0) break;
            cur = n->parent;
        }
    }
    lua_pushboolean(L, ok);
    return 1;
}

// ---- Workspace raycast / overlap / camera rays (m10) ----
// Axis-aligned part boxes (rotation ignored, same stated limitation as
// the character grounding scan): good enough for camera occlusion and
// PlayerModule occupancy probes, honest about what it skips.
bool filterAllowsId(InstanceId id, const std::string& filterType,
                    const std::vector<InstanceId>& filters) {
    bool listed = false;
    for (InstanceId f : filters) if (f == id) listed = true;
    if (filterType == "Include") return listed;
    return !listed;
}
bool partAabb(World* world, const Instance* inst, Vec3& center, Vec3& half) {
    const Value* cfv = world->getProperty(inst->id, "CFrame");
    const Value* szv = world->getProperty(inst->id, "Size");
    const CFrame* cf = cfv ? cfv->as<CFrame>() : nullptr;
    const Vec3* sz = szv ? szv->as<Vec3>() : nullptr;
    if (!cf || !sz) return false;
    center = cf->position;
    half = {std::fabs(sz->x) * 0.5, std::fabs(sz->y) * 0.5, std::fabs(sz->z) * 0.5};
    return true;
}
bool rayAabb(const Vec3& origin, const Vec3& dir, const Vec3& center, const Vec3& half,
             double& tOut, Vec3& normalOut) {
    double tmin = -1e100, tmax = 1e100;
    int hitAxis = -1;
    double hitSign = 0.0;
    const double o[3] = {origin.x, origin.y, origin.z};
    const double d[3] = {dir.x, dir.y, dir.z};
    const double lo[3] = {center.x - half.x, center.y - half.y, center.z - half.z};
    const double hi[3] = {center.x + half.x, center.y + half.y, center.z + half.z};
    for (int a = 0; a < 3; ++a) {
        if (std::fabs(d[a]) < 1e-12) {
            if (o[a] < lo[a] || o[a] > hi[a]) return false;
            continue;
        }
        double t1 = (lo[a] - o[a]) / d[a];
        double t2 = (hi[a] - o[a]) / d[a];
        double sign = -1.0;
        if (t1 > t2) { double tmp = t1; t1 = t2; t2 = tmp; sign = 1.0; }
        if (t1 > tmin) { tmin = t1; hitAxis = a; hitSign = sign; }
        if (t2 < tmax) tmax = t2;
        if (tmin > tmax) return false;
    }
    if (tmax < 0.0 || hitAxis < 0) return false;
    tOut = tmin > 0.0 ? tmin : 0.0;
    normalOut = {0, 0, 0};
    if (hitAxis == 0) normalOut.x = hitSign;
    else if (hitAxis == 1) normalOut.y = hitSign;
    else normalOut.z = hitSign;
    return true;
}
struct RayHitInfo { InstanceId id = 0; double t = 0.0; Vec3 normal{0, 0, 0}; Vec3 point{0, 0, 0}; };
bool nearestRayHit(World* world, const Vec3& origin, const Vec3& dir,
                   const std::string& filterType, const std::vector<InstanceId>& filters,
                   RayHitInfo& outHit) {
    bool found = false;
    double best = 1e100;
    for (Instance* inst : world->all()) {
        if (!filterAllowsId(inst->id, filterType, filters)) continue;
        Vec3 center, half;
        if (!partAabb(world, inst, center, half)) continue;
        double t = 0.0; Vec3 n{0, 0, 0};
        if (!rayAabb(origin, dir, center, half, t, n)) continue;
        if (t <= 1e-4 || t >= best) continue;
        best = t;
        outHit.id = inst->id; outHit.t = t; outHit.normal = n;
        outHit.point = origin + dir * t;
        found = true;
    }
    return found;
}
void pushRaycastResult(lua_State* L, World* world, const RayHitInfo& hit) {
    lua_newtable(L);
    pushInstance(L, world, hit.id);
    lua_setfield(L, -2, "Instance");
    pushVec3(L, hit.point);
    lua_setfield(L, -2, "Position");
    pushVec3(L, hit.normal);
    lua_setfield(L, -2, "Normal");
    pushVec3(L, hit.normal);
    lua_setfield(L, -2, "FaceNormal");
    lua_pushnumber(L, hit.t);
    lua_setfield(L, -2, "Distance");
    pushEnumValue(L, "Material", "Plastic");
    lua_setfield(L, -2, "Material");
}
int instRaycast(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    if (!self->world) luaL_error(L, "Raycast: no world bound");
    Vec3 origin = toVec3(L, 2);
    Vec3 dir = toVec3(L, 3);
    std::string filterType = "Exclude";
    std::vector<InstanceId> filters;
    if (lua_gettop(L) >= 4 && lua_type(L, 4) == LUA_TUSERDATA &&
        metatableName(L, 4) == "RaycastParams") {
        RaycastParamsUD* p = checkRaycastParams(L, 4);
        filterType = p->filterType;
        filters = p->filters;
    }
    RayHitInfo hit;
    if (!nearestRayHit(self->world, origin, dir, filterType, filters, hit)) {
        lua_pushnil(L);
        return 1;
    }
    pushRaycastResult(L, self->world, hit);
    return 1;
}
int findPartOnRayCommon(lua_State* L, bool whitelist) {
    InstanceUD* self = checkInstance(L, 1);
    if (!self->world) luaL_error(L, "FindPartOnRay: no world bound");
    RayUD* ray = checkRay(L, 2);
    std::vector<InstanceId> filters;
    if (lua_gettop(L) >= 3) readFilterList(L, 3, filters);
    RayHitInfo hit;
    bool found = nearestRayHit(self->world, ray->origin, ray->direction,
                               whitelist ? "Include" : "Exclude", filters, hit);
    if (!found) { lua_pushnil(L); lua_pushnil(L); lua_pushnil(L); lua_pushnil(L); return 4; }
    pushInstance(L, self->world, hit.id);
    pushVec3(L, hit.point);
    pushVec3(L, hit.normal);
    pushEnumValue(L, "Material", "Plastic");
    return 4;
}
int instFindPartOnRayIgnore(lua_State* L) { return findPartOnRayCommon(L, false); }
int instFindPartOnRayWhitelist(lua_State* L) { return findPartOnRayCommon(L, true); }
int instGetPartBoundsInBox(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    if (!self->world) luaL_error(L, "GetPartBoundsInBox: no world bound");
    CFrame box;
    if (!tryCFrame(L, 2, box)) luaL_argerror(L, 2, "GetPartBoundsInBox expects a CFrame");
    Vec3 size = toVec3(L, 3);
    std::string filterType = "Exclude";
    std::vector<InstanceId> filters;
    if (lua_gettop(L) >= 4 && lua_type(L, 4) == LUA_TUSERDATA &&
        metatableName(L, 4) == "OverlapParams") {
        OverlapParamsUD* p = checkOverlapParams(L, 4);
        filterType = p->filterType;
        filters = p->filters;
    }
    lua_newtable(L);
    int idx = 1;
    const double cap = lua_gettop(L) >= 4 && metatableName(L, 4) == "OverlapParams"
                           ? checkOverlapParams(L, 4)->maxParts : 1e100;
    for (Instance* inst : self->world->all()) {
        if ((double)idx > cap) break;
        if (!filterAllowsId(inst->id, filterType, filters)) continue;
        Vec3 center, half;
        if (!partAabb(self->world, inst, center, half)) continue;
        Vec3 bs{std::fabs(size.x) * 0.5, std::fabs(size.y) * 0.5, std::fabs(size.z) * 0.5};
        if (std::fabs(center.x - box.position.x) > half.x + bs.x) continue;
        if (std::fabs(center.y - box.position.y) > half.y + bs.y) continue;
        if (std::fabs(center.z - box.position.z) > half.z + bs.z) continue;
        pushInstance(L, self->world, inst->id);
        lua_rawseti(L, -2, idx++);
    }
    return 1;
}
CFrame instanceCFrame(World* world, InstanceId id) {
    if (world) {
        if (const Value* v = world->getProperty(id, "CFrame")) {
            if (const CFrame* cf = v->as<CFrame>()) return *cf;
        }
    }
    return CFrame();
}
int cameraRayCommon(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    double x = luaL_checknumber(L, 2);
    double y = luaL_checknumber(L, 3);
    CFrame cf = instanceCFrame(self->world, self->id);
    // No viewport registry in the VM yet: 800x600 / 70deg FOV nominal,
    // direction-correct at screen centre and in trend off-centre.
    const double vw = 800.0, vh = 600.0;
    const double tanHalf = 0.7002;  // tan(35deg)
    double nx = (x / vw) * 2.0 - 1.0;
    double ny = 1.0 - (y / vh) * 2.0;
    Vec3 dir = cf.look + cf.right * (nx * tanHalf * (vw / vh)) + cf.up * (ny * tanHalf);
    pushRay(L, cf.position, dir.normalized());
    return 1;
}
int instWorldToViewportPoint(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    Vec3 p = toVec3(L, 2);
    CFrame cf = instanceCFrame(self->world, self->id);
    Vec3 rel = p - cf.position;
    double cx = dot(rel, cf.right);
    double cy = dot(rel, cf.up);
    double cz = dot(rel, cf.look);
    const double vw = 800.0, vh = 600.0;
    const double tanHalf = 0.7002;
    double sx = vw * 0.5, sy = vh * 0.5;
    bool onScreen = cz > 0.001;
    if (onScreen) {
        sx += (cx / cz) / (tanHalf * (vw / vh)) * vw * 0.5;
        sy -= (cy / cz) / tanHalf * vh * 0.5;
    }
    pushVec3(L, {sx, sy, cz});
    lua_pushboolean(L, onScreen ? 1 : 0);
    return 2;
}
int instGetPartsObscuringTarget(lua_State* L) {
    (void)L;
    lua_newtable(L);
    lua_pushnumber(L, 0.0);
    return 2;
}

int instDestroy(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    NativeLuauVm* vm = vmFromRegistry(L);
    if (vm) vm->fireEvent(self->id, "Destroying");
    if (self->world) self->world->destroy(self->id);
    return 0;
}
void pushServiceInstance(lua_State* L, World* world, const char* name) {
    InstanceId dmId = 0;
    for (Instance* n : world->all()) if (n->className == "DataModel") { dmId = n->id; break; }
    if (!dmId) luaL_error(L, "GetService: DataModel not found");
    if (const Instance* dm = world->find(dmId)) {
        for (InstanceId cid : dm->children) {
            Instance* n = world->find(cid);
            if (n && (n->className == name || n->name == name)) {
                pushInstance(L, world, n->id);
                return;
            }
        }
    }
    InstanceId created = world->create(name, name, dmId);
    pushInstance(L, world, created);
}
int userSettingsGetService(lua_State* L) {
    NativeLuauVm* vm = vmFromRegistry(L);
    World* world = vm ? vm->world() : nullptr;
    if (!world) luaL_error(L, "UserSettings:GetService: no world bound");
    const char* name = luaL_checkstring(L, 2);
    pushServiceInstance(L, world, name);
    return 1;
}
struct UserSettingsUD {};
int userSettingsIndex(lua_State* L) {
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "GameSettings")) {
        NativeLuauVm* vm = vmFromRegistry(L);
        World* world = vm ? vm->world() : nullptr;
        if (world) { pushServiceInstance(L, world, "UserGameSettings"); return 1; }
        lua_newtable(L);
        return 1;
    }
    if (!std::strcmp(key, "GetService")) {
        lua_pushvalue(L, 1);
        lua_pushcclosure(L, userSettingsGetService, nullptr, 1);
        return 1;
    }
    luaL_error(L, "UserSettings has no field '%s'", key);
}
int userSettingsNew(lua_State* L) {
    auto* ud = static_cast<UserSettingsUD*>(lua_newuserdata(L, sizeof(UserSettingsUD)));
    new (ud) UserSettingsUD();
    luaL_getmetatable(L, "UserSettings");
    lua_setmetatable(L, -2);
    return 1;
}


int instBindToRenderStep(lua_State* L) {
    NativeLuauVm* vm = vmFromRegistry(L);
    if (!vm) luaL_error(L, "BindToRenderStep: no VM");
    const char* name = luaL_checkstring(L, 2);
    if (lua_type(L, 4) != LUA_TFUNCTION) luaL_argerror(L, 4, "BindToRenderStep expects a function");
    lua_pushvalue(L, 4);
    int ref = lua_ref(L, -1);
    lua_pop(L, 1);
    vm->addRenderStepHandler(name, ref);
    return 0;
}
int instUnbindFromRenderStep(lua_State* L) {
    NativeLuauVm* vm = vmFromRegistry(L);
    const char* name = luaL_checkstring(L, 2);
    if (vm) vm->removeRenderStepHandler(name);
    return 0;
}
int instGetCameraYInvertValue(lua_State* L) { lua_pushnumber(L, 1.0); return 1; }
int instNoopMethod(lua_State*) { return 0; }
int instGetService(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    const char* name = luaL_checkstring(L, 2);
    World* world = self->world;
    if (!world) luaL_error(L, "GetService: no world bound");
    pushServiceInstance(L, world, name);
    return 1;
}
int instGetPropertyChangedSignal(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    const char* prop = luaL_checkstring(L, 2);
    pushSignal(L, self->id, std::string("PropertyChanged:") + prop);
    return 1;
}
int instGetAttributeChangedSignal(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    const char* attr = luaL_checkstring(L, 2);
    pushSignal(L, self->id, std::string("AttributeChanged:") + attr);
    return 1;
}
int instGetMouseLocation(lua_State* L) {
    pushVector2(L, 0.0, 0.0);
    return 1;
}
int instIsRunning(lua_State* L) { lua_pushboolean(L, 1); return 1; }
int instIsClient(lua_State* L) { lua_pushboolean(L, 1); return 1; }
int instIsServer(lua_State* L) { lua_pushboolean(L, 0); return 1; }
int instIsEdit(lua_State* L) { lua_pushboolean(L, 0); return 1; }
int instGetUserCFrameEnabled(lua_State* L) { lua_pushboolean(L, 0); return 1; }
int instBindAction(lua_State*) { return 0; }
int instUnbindAction(lua_State*) { return 0; }
int instGetGuiInset(lua_State* L) {
    pushVector2(L, 0.0, 48.0);
    pushVector2(L, 0.0, 0.0);
    return 2;
}
int instBindableFire(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    NativeLuauVm* vm = vmFromRegistry(L);
    if (!vm || !self->world) luaL_error(L, "BindableEvent:Fire: no world bound");
    const Instance* inst = self->world->find(self->id);
    if (!inst || inst->className != "BindableEvent") {
        luaL_error(L, "Fire is only supported on BindableEvent in this client");
    }
    int argc = lua_gettop(L) - 1;
    if (argc < 0) argc = 0;
    vm->fireEventWithStackArgs(self->id, "Event", 2, argc);
    return 0;
}
int instCreateTween(lua_State* L) {
    // TweenService:Create returns an inert Tween (Play is a no-op in
    // this milestone; the Completed signal never fires).
    lua_newtable(L);
    lua_newtable(L);
    lua_pushcfunction(L, [](lua_State*) -> int { return 0; }, nullptr);
    lua_setfield(L, -2, "Play");
    lua_pushcfunction(L, [](lua_State*) -> int { return 0; }, nullptr);
    lua_setfield(L, -2, "Cancel");
    lua_pushboolean(L, 0);
    lua_setfield(L, -2, "IsPlaying");
    lua_setmetatable(L, -2);
    return 1;
}
int instanceNew(lua_State* L) {
    const char* cls = luaL_checkstring(L, 1);
    NativeLuauVm* vm = vmFromRegistry(L);
    World* world = vm ? vm->world() : nullptr;
    if (!world) luaL_error(L, "Instance.new: no world bound");
    InstanceId parent = 0;
    if (lua_gettop(L) >= 2 && lua_type(L, 2) == LUA_TUSERDATA) parent = checkInstance(L, 2)->id;
    InstanceId id = world->create(cls, cls, parent);
    pushInstance(L, world, id);
    if (vm && parent) {
        vm->fireEvent(parent, "ChildAdded", 0, 0, id);
        InstanceId anc = parent;
        while (const Instance* n = world->find(anc)) {
            vm->fireEvent(anc, "DescendantAdded", 0, 0, id);
            if (n->parent == 0) break;
            anc = n->parent;
        }
    }
    return 1;
}
int requireInstance(lua_State* L) {
    NativeLuauVm* vm = vmFromRegistry(L);
    if (!vm || !vm->world()) luaL_error(L, "require: no world bound");
    World* world = vm->world();
    if (lua_type(L, 1) != LUA_TUSERDATA || metatableName(L, 1) != "Instance") {
        luaL_error(L, "require only accepts a ModuleScript Instance in this client");
    }
    InstanceId id = checkInstance(L, 1)->id;
    int cached = 0;
    if (vm->moduleRefFor(id, cached)) {
        lua_rawgeti(L, LUA_REGISTRYINDEX, cached);
        return 1;
    }
    if (vm->moduleLoading(id)) luaL_error(L, "require cycle detected for %s", world->find(id) ? world->find(id)->name.c_str() : "?");
    const Instance* inst = world->find(id);
    if (!inst) luaL_error(L, "require: module instance no longer exists");
    const Value* src = world->getProperty(id, "Source");
    const std::string* source = src ? src->as<std::string>() : nullptr;
    if (!source || source->empty()) luaL_error(L, "require: %s has no Source", inst->name.c_str());
    vm->markModuleLoading(id);
    std::string chunkName = "=" + inst->name;
    lua_CompileOptions opts{};
    opts.optimizationLevel = 1;
    opts.debugLevel = 1;
    size_t outsize = 0;
    char* bytecode = luau_compile(source->data(), source->size(), &opts, &outsize);
    if (!bytecode) { vm->clearModuleLoading(id); luaL_error(L, "require: compile failed for %s", inst->name.c_str()); }
    // `script` is per-script in Roblox: save the caller's instance id
    // on the VM stack and restore it after (a module requiring its
    // siblings must not clobber the caller's `script`).
    InstanceId savedScript = 0;
    lua_getglobal(L, "script");
    if (lua_type(L, -1) == LUA_TUSERDATA && metatableName(L, -1) == "Instance") {
        savedScript = checkInstance(L, -1)->id;
    }
    lua_pop(L, 1);
    vm->pushScriptStack(savedScript);
    auto restoreScript = [&]() {
        vm->clearModuleLoading(id);
        InstanceId restore = vm->popScriptStack();
        if (restore && world->find(restore)) pushInstance(L, world, restore);
        else lua_pushnil(L);
        lua_setglobal(L, "script");
    };
    pushInstance(L, world, id);
    lua_setglobal(L, "script");
    int lr = luau_load(L, chunkName.c_str(), bytecode, outsize, 0);
    std::free(bytecode);
    if (lr != 0) { restoreScript(); lua_error(L); return 0; }
    int pr = lua_pcall(L, 0, 1, 0);
    if (pr != 0) { restoreScript(); lua_error(L); return 0; }
    restoreScript();
    int ref = lua_ref(L, -1);  // does not pop in vendored Luau
    vm->setModuleRef(id, ref);
    lua_rawgeti(L, LUA_REGISTRYINDEX, ref);
    lua_remove(L, -2);  // drop the original result below the cached copy
    return 1;
}
int taskWait(lua_State* L) {
    (void)L;
    lua_pushnumber(L, 0.0);
    return 1;
}
int taskSpawn(lua_State* L) {
    NativeLuauVm* vm = vmFromRegistry(L);
    int nargs = lua_gettop(L) - 1;
    if (nargs < 0 || lua_type(L, 1) != LUA_TFUNCTION) luaL_argerror(L, 1, "task.spawn expects a function");
    int pr = lua_pcall(L, nargs, 0, 0);
    if (pr != 0) {
        const char* msg = lua_tostring(L, -1);
        if (vm) vm->appendOutput(std::string("task error: ") + (msg ? msg : "?") + "\n");
        lua_pop(L, 1);
    }
    lua_newtable(L);
    return 1;
}
int taskDelayFn(lua_State* L) {
    NativeLuauVm* vm = vmFromRegistry(L);
    double secs = luaL_checknumber(L, 1);
    if (lua_type(L, 2) != LUA_TFUNCTION) luaL_argerror(L, 2, "task.delay expects a function");
    lua_pushvalue(L, 2);
    int ref = lua_ref(L, -1);
    lua_pop(L, 1);  // vendored lua_ref does not pop
    if (vm) vm->addDelayed(secs, ref);
    else lua_unref(L, ref);
    lua_newtable(L);
    return 1;
}
int taskCancel(lua_State* L) { (void)L; return 0; }
void registerTaskLib(lua_State* L) {
    lua_newtable(L);
    lua_pushcfunction(L, taskWait, nullptr); lua_setfield(L, -2, "wait");
    lua_pushcfunction(L, taskSpawn, nullptr); lua_setfield(L, -2, "spawn");
    lua_pushcfunction(L, taskSpawn, nullptr); lua_setfield(L, -2, "defer");
    lua_pushcfunction(L, taskDelayFn, nullptr); lua_setfield(L, -2, "delay");
    lua_pushcfunction(L, taskCancel, nullptr); lua_setfield(L, -2, "cancel");
    lua_setglobal(L, "task");
    lua_pushcfunction(L, taskWait, nullptr); lua_setglobal(L, "wait");
    lua_pushcfunction(L, taskSpawn, nullptr); lua_setglobal(L, "spawn");
    lua_pushcfunction(L, taskDelayFn, nullptr); lua_setglobal(L, "delay");
}

int instanceIndex(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    const char* key = luaL_checkstring(L, 2);
    Instance* inst = self->world ? self->world->find(self->id) : nullptr;
    if (!inst) luaL_error(L, "instance no longer exists");
    if (!std::strcmp(key, "Name")) { lua_pushstring(L, inst->name.c_str()); return 1; }
    if (!std::strcmp(key, "ClassName")) { lua_pushstring(L, inst->className.c_str()); return 1; }
    if (!std::strcmp(key, "Parent")) {
        if (inst->parent == 0) lua_pushnil(L);
        else pushInstance(L, self->world, inst->parent);
        return 1;
    }
    struct Method { const char* name; lua_CFunction fn; };
    static const Method methods[] = {
        {"FindFirstChild", instFindFirstChild},
        {"GetChildren", instGetChildren},
        {"GetPlayers", instGetPlayers},
        {"GetMouse", instGetMouse},
        {"Move", instMoveVector},
        {"MoveTo", instMoveVector},
        {"GetPlayerFromCharacter", instGetPlayerFromCharacter},
        {"GetDescendants", instGetDescendants},
        {"WaitForChild", instWaitForChild},
        {"FindFirstChildOfClass", instFindFirstOfClass},
        {"FindFirstChildWhichIsA", instFindFirstOfClass},
        {"FindFirstDescendant", instFindFirstDescendant},
        {"IsDescendantOf", instIsDescendantOf},
        {"IsA", instIsA},
        {"Destroy", instDestroy},
        {"GetService", instGetService},
        {"GetPropertyChangedSignal", instGetPropertyChangedSignal},
        {"GetAttributeChangedSignal", instGetAttributeChangedSignal},
        {"GetMouseLocation", instGetMouseLocation},
        {"IsRunning", instIsRunning},
        {"IsClient", instIsClient},
        {"IsServer", instIsServer},
        {"IsEdit", instIsEdit},
        {"BindAction", instBindAction},
        {"BindActionAtPriority", instBindAction},
        {"UnbindAction", instUnbindAction},
        {"GetGuiInset", instGetGuiInset},
        {"Create", instCreateTween},
        {"Fire", instBindableFire},
        {"GetUserCFrameEnabled", instGetUserCFrameEnabled},
        {"BindToRenderStep", instBindToRenderStep},
        {"UnbindFromRenderStep", instUnbindFromRenderStep},
        {"GetCameraYInvertValue", instGetCameraYInvertValue},
        {"SetCameraYInvertVisible", instNoopMethod},
        {"SetGamepadCameraSensitivityVisible", instNoopMethod},
        {"RegisterTouchCameraMovementMode", instNoopMethod},
        {"RegisterComputerCameraMovementMode", instNoopMethod},
        {"Raycast", instRaycast},
        {"FindPartOnRayWithIgnoreList", instFindPartOnRayIgnore},
        {"FindPartOnRayWithWhitelist", instFindPartOnRayWhitelist},
        {"FindPartOnRay", instFindPartOnRayIgnore},
        {"GetPartBoundsInBox", instGetPartBoundsInBox},
        {"ScreenPointToRay", cameraRayCommon},
        {"ViewportPointToRay", cameraRayCommon},
        {"WorldToViewportPoint", instWorldToViewportPoint},
        {"WorldToScreenPoint", instWorldToViewportPoint},
        {"GetPartsObscuringTarget", instGetPartsObscuringTarget},
    };
    for (const auto& m : methods) {
        if (!std::strcmp(key, m.name)) {
            lua_pushvalue(L, 1);
            lua_pushcclosure(L, m.fn, nullptr, 1);
            return 1;
        }
    }
    if (!std::strcmp(key, "Event") && inst->className == "BindableEvent") {
        pushSignal(L, self->id, "Event");
        return 1;
    }
    if (isSignalName(key)) {
        pushSignal(L, self->id, key);
        return 1;
    }
    if (!std::strcmp(key, "PropertyChanged")) {
        pushSignal(L, self->id, "PropertyChanged:");
        return 1;
    }
    if (Instance* child = self->world->findChild(self->id, key)) {
        pushInstance(L, self->world, child->id);
        return 1;
    }
    if (!std::strcmp(key, "Position")) {
        if (const Value* cf = self->world->getProperty(self->id, "CFrame")) {
            if (const CFrame* c = cf->as<CFrame>()) {
                pushVec3(L, c->position);
                return 1;
            }
        }
    }
    if (const Value* prop = self->world->getProperty(self->id, key)) {
        // Schema stub: well-known Color3 properties are stored as Vec3
        // in the World ($color3) but read back as Color3, as in Roblox.
        static const char* const kColorProps[] = {
            "Color", "BackgroundColor3", "TextColor3", "BorderColor3",
            "ShadowColor3", "Color3Tint"};
        if (const Vec3* rgb = prop->as<Vec3>()) {
            for (const char* cp : kColorProps) {
                if (!std::strcmp(key, cp)) {
                    pushColor(L, rgb->x, rgb->y, rgb->z);
                    return 1;
                }
            }
        }
        valueToLua(L, self->world, *prop);
        return 1;
    }
    if (!std::strcmp(key, "DevEnableMouseLock") && inst->className == "Player") { lua_pushboolean(L, 0); return 1; }
    if (!std::strcmp(key, "Character") && inst->className == "Player") { lua_pushnil(L); return 1; }
    if (!std::strcmp(key, "UserId") && inst->className == "Player") { lua_pushnumber(L, 0); return 1; }
    if (!std::strcmp(key, "CharacterAppearanceId") && inst->className == "Player") { lua_pushnumber(L, 0); return 1; }
    if (!std::strcmp(key, "CameraSubject") && inst->className == "Camera") { lua_pushnil(L); return 1; }
    if (!std::strcmp(key, "NearPlaneZ") && inst->className == "Camera") { lua_pushnumber(L, 0.1); return 1; }
    if (!std::strcmp(key, "FarPlaneZ") && inst->className == "Camera") { lua_pushnumber(L, 10000.0); return 1; }
    if (!std::strcmp(key, "ViewportSize") && inst->className == "Camera") {
        pushVector2(L, 800.0, 600.0);
        return 1;
    }
    if (!std::strcmp(key, "CameraType") && inst->className == "Camera") {
        pushEnumValue(L, "CameraType", "Custom");
        return 1;
    }
    if (!std::strcmp(key, "Focus") && inst->className == "Camera") {
        pushCFrame(L, CFrame());
        return 1;
    }
    // Synthesized/core service defaults PlayerModule reads at load.
    struct Def { const char* prop; const char* cat; const char* item; };
    static const Def kEnumDefaults[] = {
        {"PreferredInput", "PreferredInput", "Touch"},
        {"MouseBehavior", "MouseBehavior", "Default"},
        {"CameraMode", "CameraMode", "Classic"},
        {"DevComputerCameraMovementMode", "DevComputerCameraMovementMode", "UserChoice"},
        {"DevComputerMovementMode", "DevComputerMovementMode", "Scriptable"},
        {"DevCameraOcclusionMode", "DevCameraOcclusionMode", "Invisicam"},
        {"DevTouchCameraMovementMode", "DevTouchCameraMovementMode", "Classic"},
        {"TouchCameraMovementMode", "TouchCameraMovementMode", "Classic"},
        {"ComputerCameraMovementMode", "ComputerCameraMovementMode", "Default"},
        {"ComputerMovementMode", "ComputerMovementMode", "Scriptable"},
        {"TouchMovementMode", "TouchMovementMode", "Thumbstick"},
        {"DevTouchMovementMode", "DevTouchMovementMode", "UserChoice"},
        {"RotationType", "RotationType", "CameraRelative"},
        {"ControlMode", "ControlMode", "Thumbstick"},
        {"DevTouchCameraMode", "DevTouchCameraMode", "UserChoice"},
        {"DevComputerCameraMode", "DevComputerCameraMode", "UserChoice"},
    };
    for (const auto& d : kEnumDefaults) {
        if (!std::strcmp(key, d.prop)) { pushEnumValue(L, d.cat, d.item); return 1; }
    }
    struct NumDef { const char* prop; double value; };
    static const NumDef kNumDefaults[] = {
        {"MouseSensitivity", 1.0}, {"GamepadCameraSensitivity", 1.0},
        {"CameraMinZoomDistance", 0.5}, {"CameraMaxZoomDistance", 128.0},
        {"FieldOfView", 70.0}, {"GraphicsQuality", 10.0},
    };
    for (const auto& d : kNumDefaults) {
        if (!std::strcmp(key, d.prop)) { lua_pushnumber(L, d.value); return 1; }
    }
    struct BoolDef { const char* prop; bool value; };
    static const BoolDef kBoolDefaults[] = {
        {"VREnabled", false},
        {"TouchEnabled", true},
        {"KeyboardEnabled", false},
        {"MouseEnabled", false},
        {"GamepadEnabled", false},
        {"TouchControlsEnabled", true},
        {"AvatarGestures", false},
        {"UserCFrameEnabled", false},
        {"ThirdPersonFollowCamEnabled", false},
        {"VRSmoothRotationEnabled", false},
        {"VignetteEnabled", true},
    };
    for (const auto& d : kBoolDefaults) {
        if (!std::strcmp(key, d.prop)) { lua_pushboolean(L, d.value ? 1 : 0); return 1; }
    }
    if (!std::strcmp(key, "Camera")) { lua_pushnil(L); return 1; }
    if (!std::strcmp(key, "CurrentCamera")) { lua_pushnil(L); return 1; }
    if (!std::strcmp(key, "LocalPlayer")) { lua_pushnil(L); return 1; }
    luaL_error(L, "%s \"%s\" is not a valid member of %s",
                      key, inst->name.c_str(), inst->className.c_str());
}
int instanceNewindex(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    const char* key = luaL_checkstring(L, 2);
    World* world = self->world;
    if (!world || !world->find(self->id)) luaL_error(L, "instance no longer exists");
    if (!std::strcmp(key, "Name")) {
        const char* n = luaL_checkstring(L, 3);
        if (!world->setName(self->id, n)) luaL_error(L, "setName failed");
        return 0;
    }
    if (!std::strcmp(key, "ClassName")) luaL_error(L, "ClassName is read-only");
    if (!std::strcmp(key, "Parent")) {
        InstanceId parent = 0;
        if (lua_type(L, 3) == LUA_TUSERDATA) parent = checkInstance(L, 3)->id;
        else if (lua_type(L, 3) != LUA_TNIL) luaL_error(L, "Parent must be an Instance or nil");
        if (!world->reparent(self->id, parent)) luaL_error(L, "Parent assignment failed");
        if (NativeLuauVm* vm = vmFromRegistry(L); vm && parent) {
            vm->fireEvent(parent, "ChildAdded", 0, 0, self->id);
            InstanceId anc = parent;
            while (const Instance* n = world->find(anc)) {
                vm->fireEvent(anc, "DescendantAdded", 0, 0, self->id);
                if (n->parent == 0) break;
                anc = n->parent;
            }
        }
        return 0;
    }
    if (!std::strcmp(key, "Position")) {
        // BasePart.Position is the Vec3 shortcut over CFrame; GuiObject
        // .Position is UDim2 and goes through the generic path below.
        Vec3 pos;
        if (tryVec3(L, 3, pos)) {
            CFrame cf = CFrame::identity(pos);
            if (const Value* cur = world->getProperty(self->id, "CFrame")) {
                if (const CFrame* c = cur->as<CFrame>()) cf = *c;
            }
            cf.position = pos;
            if (!world->setProperty(self->id, "CFrame", Value(cf))) luaL_error(L, "Position assignment failed");
            return 0;
        }
    }
    Value v;
    if (!luaToValue(L, 3, v)) luaL_error(L, "cannot assign %s to property '%s'", lua_typename(L, lua_type(L, 3)), key);
    if (!world->setProperty(self->id, key, v)) luaL_error(L, "property assignment failed");
    if (NativeLuauVm* vm = vmFromRegistry(L); vm) {
        vm->fireEvent(self->id, "Changed", 0, 0, 0, key);
        vm->fireEvent(self->id, std::string("PropertyChanged:") + key);
    }
    return 0;
}
int instanceEq(lua_State* L) {
    lua_pushboolean(L, checkInstance(L, 1)->id == checkInstance(L, 2)->id);
    return 1;
}
int instanceTostring(lua_State* L) {
    InstanceUD* self = checkInstance(L, 1);
    std::string s = self->id ? "" : "";
    if (self->world) {
        if (const Instance* inst = self->world->find(self->id)) s = inst->name;
    }
    lua_pushstring(L, s.c_str());
    return 1;
}
void registerInstanceMetatable(lua_State* L) {
    luaL_newmetatable(L, "Instance");
    lua_pushstring(L, "Instance");
    lua_setfield(L, -2, "__name");
    lua_pushstring(L, "Instance");
    lua_setfield(L, -2, "__type");
    lua_pushcfunction(L, instanceIndex, nullptr);
    lua_setfield(L, -2, "__index");
    lua_pushcfunction(L, instanceNewindex, nullptr);
    lua_setfield(L, -2, "__newindex");
    lua_pushcfunction(L, instanceEq, nullptr);
    lua_setfield(L, -2, "__eq");
    lua_pushcfunction(L, instanceTostring, nullptr);
    lua_setfield(L, -2, "__tostring");
    lua_pop(L, 1);
}
} // namespace

void NativeLuauVm::resetForNewPlace() {
    if (!state_) return;
    for (auto& kv : handlers_) {
        for (auto& entry : kv.second) {
            if (entry.connected) lua_unref(state_, entry.ref);
        }
    }
    handlers_.clear();
    for (const auto& kv : moduleRefs_) lua_unref(state_, kv.second);
    moduleRefs_.clear();
    for (const auto& kv : renderStepHandlers_) lua_unref(state_, kv.second);
    renderStepHandlers_.clear();
    for (const auto& d : delayed_) lua_unref(state_, d.ref);
    delayed_.clear();
    loadingModules_.clear();
    ranScripts_.clear();
    scriptStack_.clear();
    clock_ = 0.0;
    output_.clear();
}

void NativeLuauVm::attachWorld(World& world) {
    world_ = &world;
    refreshGlobals();
}

void NativeLuauVm::refreshGlobals() {
    if (!state_ || !world_) return;
    Instance* dm = nullptr;
    for (Instance* inst : world_->all()) {
        if (inst->className == "DataModel") { dm = inst; break; }
    }
    if (!dm) {
        lua_pushnil(state_);
        lua_setglobal(state_, "game");
        lua_pushnil(state_);
        lua_setglobal(state_, "workspace");
        return;
    }
    pushInstance(state_, world_, dm->id);
    lua_setglobal(state_, "game");
    if (Instance* ws = world_->findChild(dm->id, "Workspace")) pushInstance(state_, world_, ws->id);
    else lua_pushnil(state_);
    lua_setglobal(state_, "workspace");
}

int NativeLuauVm::addSignalHandler(InstanceId inst, const std::string& event, int ref) {
    handlers_[{inst, event}].push_back(Handler{ref, true});
    return ref;
}
void NativeLuauVm::disconnectHandlerRef(int ref) {
    if (!state_) return;
    for (auto& kv : handlers_) {
        for (auto& hEntry : kv.second) {
            if (hEntry.ref == ref && hEntry.connected) {
                hEntry.connected = false;
                lua_unref(state_, ref);
                return;
            }
        }
    }
}
bool NativeLuauVm::handlerConnected(int ref) const {
    for (const auto& kv : handlers_)
        for (const auto& hEntry : kv.second)
            if (hEntry.ref == ref) return hEntry.connected;
    return false;
}
bool NativeLuauVm::moduleRefFor(InstanceId id, int& ref) const {
    auto it = moduleRefs_.find(id);
    if (it == moduleRefs_.end()) return false;
    ref = it->second;
    return true;
}
void NativeLuauVm::setModuleRef(InstanceId id, int ref) { moduleRefs_[id] = ref; }
void NativeLuauVm::fireEventWithStackArgs(InstanceId instance, const std::string& event,
                                            int firstArg, int argCount) {
    if (!state_ || argCount < 0) return;
    auto it = handlers_.find({instance, event});
    if (it == handlers_.end() || it->second.empty()) return;
    std::vector<int> refs;
    for (const auto& hEntry : it->second) if (hEntry.connected) refs.push_back(hEntry.ref);
    for (int ref : refs) {
        if (!handlerConnected(ref)) continue;
        lua_rawgeti(state_, LUA_REGISTRYINDEX, ref);
        if (lua_type(state_, -1) != LUA_TFUNCTION) { lua_pop(state_, 1); continue; }
        for (int i = 0; i < argCount; ++i) lua_pushvalue(state_, firstArg + i);
        int pr = lua_pcall(state_, argCount, 0, 0);
        if (pr != 0) {
            const char* msg = lua_tostring(state_, -1);
            output_ += "signal " + event + " error: " + (msg ? msg : "?") + "\n";
            lua_pop(state_, 1);
        }
    }
}
void NativeLuauVm::addRenderStepHandler(const std::string& name, int ref) {
    auto it = renderStepHandlers_.find(name);
    if (it != renderStepHandlers_.end()) { lua_unref(state_, it->second); it->second = ref; return; }
    renderStepHandlers_[name] = ref;
}
void NativeLuauVm::removeRenderStepHandler(const std::string& name) {
    auto it = renderStepHandlers_.find(name);
    if (it != renderStepHandlers_.end()) { lua_unref(state_, it->second); renderStepHandlers_.erase(it); }
}
void NativeLuauVm::addDelayed(double secondsFromNow, int ref) {
    delayed_.push_back(Delayed{clock_ + secondsFromNow, ref});
}
void NativeLuauVm::fireEvent(InstanceId instance, const std::string& event, double x,
                             double y, InstanceId argInstance, const std::string& argString) {
    if (!state_) return;
    auto it = handlers_.find({instance, event});
    if (it == handlers_.end() || it->second.empty()) return;
    std::vector<int> refs;
    for (const auto& hEntry : it->second) if (hEntry.connected) refs.push_back(hEntry.ref);
    for (int ref : refs) {
        if (!handlerConnected(ref)) continue;
        lua_rawgeti(state_, LUA_REGISTRYINDEX, ref);
        if (lua_type(state_, -1) != LUA_TFUNCTION) { lua_pop(state_, 1); continue; }
        int argc = 0;
        if (event == "ChildAdded" || event == "DescendantAdded") {
            if (argInstance && world_) pushInstance(state_, world_, argInstance);
            else lua_pushnil(state_);
            argc = 1;
        } else if (event == "Changed") {
            lua_pushstring(state_, argString.c_str());
            argc = 1;
        } else if (event == "Stepped" || event == "Heartbeat" ||
                   event == "RenderStepped" || event == "PreRender") {
            lua_pushnumber(state_, x);
            argc = 1;
        } else if (event.rfind("PropertyChanged:", 0) == 0 ||
                   event.rfind("AttributeChanged:", 0) == 0) {
            argc = 0;
        } else {
            lua_newtable(state_);
            pushVec3(state_, Vec3{x, y, 0.0});
            lua_setfield(state_, -2, "Position");
            pushEnumValue(state_, "UserInputType", "Touch");
            lua_setfield(state_, -2, "UserInputType");
            pushEnumValue(state_, "UserInputState", "Begin");
            lua_setfield(state_, -2, "UserInputState");
            argc = 1;
        }
        int pr = lua_pcall(state_, argc, 0, 0);
        if (pr != 0) {
            const char* msg = lua_tostring(state_, -1);
            output_ += "signal " + event + " error: " + (msg ? msg : "?") + "\n";
            lua_pop(state_, 1);
        }
    }
}
void NativeLuauVm::stepFrame(double dt, double elapsed) {
    (void)elapsed;
    if (!state_) return;
    clock_ += dt;
    std::vector<Delayed> due, keep;
    for (const auto& d : delayed_) (d.at <= clock_ + 1e-9 ? due : keep).push_back(d);
    delayed_ = keep;
    for (const auto& d : due) {
        lua_rawgeti(state_, LUA_REGISTRYINDEX, d.ref);
        lua_unref(state_, d.ref);
        int pr = lua_pcall(state_, 0, 0, 0);
        if (pr != 0) {
            const char* msg = lua_tostring(state_, -1);
            output_ += std::string("task.delay error: ") + (msg ? msg : "?") + "\n";
            lua_pop(state_, 1);
        }
    }
    if (world_) {
        InstanceId runService = 0;
        for (Instance* n : world_->all()) {
            if (n->className == "DataModel") {
                for (InstanceId cid : n->children) {
                    const Instance* c = world_->find(cid);
                    if (c && c->className == "RunService") { runService = cid; break; }
                }
                break;
            }
        }
        if (runService) {
            fireEvent(runService, "Stepped", dt);
            fireEvent(runService, "RenderStepped", dt);
            fireEvent(runService, "Heartbeat", dt);
        }
        if (!renderStepHandlers_.empty()) {
            std::vector<int> refs;
            for (const auto& kv : renderStepHandlers_) refs.push_back(kv.second);
            for (int ref : refs) {
                lua_rawgeti(state_, LUA_REGISTRYINDEX, ref);
                if (lua_type(state_, -1) != LUA_TFUNCTION) { lua_pop(state_, 1); continue; }
                lua_pushnumber(state_, dt);
                int pr = lua_pcall(state_, 1, 0, 0);
                if (pr != 0) {
                    const char* msg = lua_tostring(state_, -1);
                    output_ += std::string("BindToRenderStep error: ") + (msg ? msg : "?") + "\n";
                    lua_pop(state_, 1);
                }
            }
        }
    }
}
bool NativeLuauVm::runImplNamed(std::string_view source, const std::string& chunkName,
                                InstanceId scriptId, std::string& error) {
    error.clear();
    if (!state_) { error = "Luau VM failed to create state"; return false; }
    lua_CompileOptions opts{};
    opts.optimizationLevel = 1;
    opts.debugLevel = 1;
    size_t outsize = 0;
    char* bytecode = luau_compile(source.data(), source.size(), &opts, &outsize);
    if (!bytecode) { error = "Luau compile failed (no bytecode) for " + chunkName; return false; }
    int lr = luau_load(state_, chunkName.c_str(), bytecode, outsize, 0);
    std::free(bytecode);
    if (lr != 0) {
        const char* msg = lua_tostring(state_, -1);
        error = msg ? msg : "Luau load failed";
        lua_pop(state_, 1);
        return false;
    }
    if (scriptId && world_) {
        pushInstance(state_, world_, scriptId);
        lua_setglobal(state_, "script");
    }
    int pr = lua_pcall(state_, 0, 0, 0);
    if (pr != 0) {
        const char* msg = lua_tostring(state_, -1);
        error = msg ? msg : "Luau runtime error";
        lua_pop(state_, 1);
        return false;
    }
    return true;
}
bool NativeLuauVm::runWorldScripts(std::string& error) {
    error.clear();
    if (!state_ || !world_) { error = "Luau VM not attached to a world"; return false; }
    std::vector<InstanceId> ids;
    for (const Instance* n : world_->all()) ids.push_back(n->id);
    std::string firstErr;
    for (InstanceId id : ids) {
        const Instance* inst = world_->find(id);
        if (!inst) continue;
        if (inst->className != "LocalScript" && inst->className != "Script") continue;
        if (ranScripts_.count(id)) continue;
        const Value* src = world_->getProperty(id, "Source");
        const std::string* source = src ? src->as<std::string>() : nullptr;
        if (!source || source->empty()) continue;
        ranScripts_.insert(id);
        std::string err;
        if (!runImplNamed(*source, "=" + inst->name, id, err) && firstErr.empty()) {
            firstErr = inst->name + ": " + err;
        }
    }
    error = firstErr;
    return firstErr.empty();
}


NativeLuauVm::NativeLuauVm() {
    state_ = lua_newstate(luauAlloc, nullptr);
    if (!state_) return;
    lua_pushlightuserdata(state_, this);
    lua_setfield(state_, LUA_REGISTRYINDEX, "rove.vm");
    luaL_openlibs(state_);
    // Capture print/warn instead of stdout (Roblox shape: warn prefixes).
    lua_pushcfunction(state_, printCapture, nullptr);
    lua_setglobal(state_, "print");
    lua_pushcfunction(state_, warnCapture, nullptr);
    lua_setglobal(state_, "warn");
    lua_pushcfunction(state_, typeofCapture, nullptr);
    lua_setglobal(state_, "typeof");
    lua_pushcfunction(state_, tickCapture, nullptr);
    lua_setglobal(state_, "tick");
    lua_pushcfunction(state_, tickCapture, nullptr);
    lua_setglobal(state_, "time");
    registerDatatypes(state_);
    registerInstanceMetatable(state_);
    registerSignals(state_);
    registerEnum(state_);
    registerTaskLib(state_);
    lua_pushcfunction(state_, requireInstance, nullptr);
    lua_setglobal(state_, "require");
    luaL_newmetatable(state_, "UserSettings");
    lua_pushstring(state_, "UserSettings"); lua_setfield(state_, -2, "__name");
    lua_pushstring(state_, "UserSettings"); lua_setfield(state_, -2, "__type");
    lua_pushcfunction(state_, userSettingsIndex, nullptr); lua_setfield(state_, -2, "__index");
    lua_pop(state_, 1);
    lua_pushcfunction(state_, userSettingsNew, nullptr);
    lua_setglobal(state_, "UserSettings");
    lua_newtable(state_);
    lua_pushcfunction(state_, instanceNew, nullptr);
    lua_setfield(state_, -2, "new");
    lua_setglobal(state_, "Instance");
}

NativeLuauVm::~NativeLuauVm() {
    if (state_) lua_close(state_);
    state_ = nullptr;
}

bool NativeLuauVm::runChunk(std::string_view source, std::string& error) {
    double ignored = 0;
    return runImpl(source, false, ignored, error);
}

bool NativeLuauVm::runChunkNumber(std::string_view source, double& out, std::string& error) {
    return runImpl(source, true, out, error);
}

bool NativeLuauVm::runImpl(std::string_view source, bool wantNumber, double& numOut,
                           std::string& error) {
    error.clear();
    if (!state_) { error = "Luau VM failed to create state"; return false; }
    lua_CompileOptions opts{};
    opts.optimizationLevel = 1;
    opts.debugLevel = 1;
    size_t outsize = 0;
    char* bytecode = luau_compile(source.data(), source.size(), &opts, &outsize);
    if (!bytecode) { error = "Luau compile failed (no bytecode)"; return false; }
    int lr = luau_load(state_, "=client", bytecode, outsize, 0);
    std::free(bytecode);
    if (lr != 0) {
        const char* msg = lua_tostring(state_, -1);
        error = msg ? msg : "Luau load failed";
        lua_pop(state_, 1);
        return false;
    }
    int pr = lua_pcall(state_, 0, wantNumber ? 1 : 0, 0);
    if (pr != 0) {
        const char* msg = lua_tostring(state_, -1);
        error = msg ? msg : "Luau runtime error";
        lua_pop(state_, 1);
        return false;
    }
    if (wantNumber) {
        if (!lua_isnumber(state_, -1)) {
            error = "chunk did not return a number";
            lua_pop(state_, 1);
            return false;
        }
        numOut = lua_tonumber(state_, -1);
        lua_pop(state_, 1);
    }
    return true;
}

} // namespace rove

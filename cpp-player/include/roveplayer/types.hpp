#pragma once
// Minimal datatype layer for the focused C++ player.
// Behaviour spec: the Value/CFrame/Vector3 shapes the live wire carries
// (see rove/client-core and rustudio-join physics_codec in the Rust tree).
// Rewritten as plain C++ values; no Rust types are carried over.
#include <cmath>
#include <cstdint>
#include <string>
#include <variant>

namespace rove {

struct Vec3 {
    double x = 0.0, y = 0.0, z = 0.0;
    Vec3 operator+(const Vec3& o) const { return {x + o.x, y + o.y, z + o.z}; }
    Vec3 operator-(const Vec3& o) const { return {x - o.x, y - o.y, z - o.z}; }
    Vec3 operator*(double s) const { return {x * s, y * s, z * s}; }
    double length() const { return std::sqrt(x * x + y * y + z * z); }
    Vec3 normalized() const {
        double n = length();
        return n > 1e-12 ? Vec3{x / n, y / n, z / n} : Vec3{0, 0, 0};
    }
};
inline Vec3 cross(const Vec3& a, const Vec3& b) {
    return {a.y * b.z - a.z * b.y, a.z * b.x - a.x * b.z, a.x * b.y - a.y * b.x};
}
inline double dot(const Vec3& a, const Vec3& b) { return a.x * b.x + a.y * b.y + a.z * b.z; }

// Roblox-style CFrame: position plus an orthonormal basis.
// `look` is the -Z axis (the way the object faces), as in Roblox.
struct CFrame {
    Vec3 position{};
    Vec3 right{1, 0, 0}, up{0, 1, 0}, look{0, 0, -1};
    static CFrame identity(const Vec3& pos = {}) { CFrame c; c.position = pos; return c; }
    static CFrame lookAt(const Vec3& eye, const Vec3& target, const Vec3& worldUp = {0, 1, 0}) {
        CFrame c;
        c.position = eye;
        Vec3 z = (eye - target).normalized();          // +Z points backwards
        Vec3 x = cross(worldUp, z).normalized();
        if (x.length() < 1e-6) x = {1, 0, 0};           // looking straight up/down
        Vec3 y = cross(z, x);
        c.right = x; c.up = y; c.look = z * -1.0;
        return c;
    }
    Vec3 pointToWorld(const Vec3& local) const {
        return position + right * local.x + up * local.y - look * local.z;
    }
};

// One replicated value. Deliberately small: the live client only needs
// these on the wire. Richer Roblox datatypes (NumberSequence, Faces, ...)
// join when the property schema port reaches them.
// A replicated instance reference ($ref on the wire). The numeric id is the
// C++ World id the wire string id was mapped to by the replication converter.
struct RefValue {
    uint64_t id = 0;
    bool operator==(const RefValue& o) const { return id == o.id; }
};

struct Value {
    std::variant<std::monostate, bool, int64_t, double, std::string, Vec3, CFrame, RefValue> v;
    Value() = default;
    Value(bool b) : v(b) {}
    Value(int64_t i) : v(i) {}
    Value(int i) : v(static_cast<int64_t>(i)) {}
    Value(double d) : v(d) {}
    Value(const char* s) : v(std::string(s)) {}
    Value(std::string s) : v(std::move(s)) {}
    Value(Vec3 p) : v(p) {}
    Value(CFrame c) : v(c) {}
    Value(RefValue r) : v(r) {}
    bool isNull() const { return std::holds_alternative<std::monostate>(v); }
    template <typename T> const T* as() const { return std::get_if<T>(&v); }
    std::string typeName() const {
        struct V {
            std::string operator()(std::monostate) const { return "nil"; }
            std::string operator()(bool) const { return "bool"; }
            std::string operator()(int64_t) const { return "int64"; }
            std::string operator()(double) const { return "double"; }
            std::string operator()(const std::string&) const { return "string"; }
            std::string operator()(Vec3) const { return "Vector3"; }
            std::string operator()(CFrame) const { return "CFrame"; }
            std::string operator()(const RefValue&) const { return "Ref"; }
        };
        return std::visit(V{}, v);
    }
};

} // namespace rove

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
    Vec3 operator*(const Vec3& o) const { return {x * o.x, y * o.y, z * o.z}; }
    Vec3 operator/(double s) const { return {x / s, y / s, z / s}; }
    Vec3 operator/(const Vec3& o) const { return {x / o.x, y / o.y, z / o.z}; }
    Vec3 operator-() const { return {-x, -y, -z}; }
    bool operator==(const Vec3& o) const { return x == o.x && y == o.y && z == o.z; }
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
    // Roblox CFrame.lookAt basis (Rove/Studio spec): look = normalized
    // target-eye (fallback -Z), right = look x up (however short; only an
    // exactly parallel up falls back to look x X), up2 = right x look.
    static CFrame lookAt(const Vec3& eye, const Vec3& target, const Vec3& worldUp = {0, 1, 0}) {
        CFrame c;
        c.position = eye;
        Vec3 look = (target - eye);
        look = look.length() > 0 ? look.normalized() : Vec3{0, 0, -1};
        Vec3 right = cross(look, worldUp);
        if (dot(right, right) <= 0.0) right = cross(look, {1, 0, 0});
        right = right.length() > 0 ? right.normalized() : Vec3{1, 0, 0};
        c.right = right;
        c.up = cross(right, look);
        c.look = look;
        return c;
    }
    Vec3 back() const { return look * -1.0; }  // +Z column (right, up, back)
    Vec3 rotate(const Vec3& local) const {
        return right * local.x + up * local.y - look * local.z;
    }
    static CFrame fromColumns(const Vec3& colRight, const Vec3& colUp, const Vec3& colBack) {
        CFrame c;
        c.right = colRight;
        c.up = colUp;
        c.look = colBack * -1.0;
        return c;
    }
    // Roblox CFrame multiplication: apply the right-hand transform first,
    // then this transform (pos = p + R * o.pos, rot = R * o.rot).
    CFrame operator*(const CFrame& o) const {
        CFrame c;
        c.position = position + rotate(o.position);
        c.right = rotate(o.right);
        c.up = rotate(o.up);
        c.look = rotate(o.look);
        return c;
    }
    CFrame inverse() const {
        // Inverse rotation is the transpose; store its columns.
        CFrame inv = fromColumns(
            Vec3{right.x, up.x, back().x},
            Vec3{right.y, up.y, back().y},
            Vec3{right.z, up.z, back().z});
        inv.position = inv.rotate(position) * -1.0;
        return inv;
    }
    bool operator==(const CFrame& o) const {
        return position == o.position && right == o.right && up == o.up && look == o.look;
    }
    static Vec3 rotateAroundAxis(const Vec3& v, const Vec3& axisUnit, double angle) {
        double c = std::cos(angle), s = std::sin(angle);
        return v * c + cross(axisUnit, v) * s + axisUnit * (dot(axisUnit, v) * (1.0 - c));
    }
    static CFrame fromAxisAngle(const Vec3& axis, double angle) {
        Vec3 a = axis.normalized();
        if (a.length() < 1e-12) a = {0, 1, 0};
        CFrame c;
        c.right = rotateAroundAxis(c.right, a, angle);
        c.up = rotateAroundAxis(c.up, a, angle);
        c.look = rotateAroundAxis(c.look, a, angle);
        return c;
    }
    Vec3 pointToWorld(const Vec3& local) const {
        return position + rotate(local);
    }
};

// One replicated value. Deliberately small: the live client only needs
// these on the wire. Richer Roblox datatypes (NumberSequence, Faces, ...)
// join when the property schema port reaches them.
// A replicated instance reference ($ref on the wire). The numeric id is the
// C++ World id the wire string id was mapped to by the replication converter.
struct UDim {
    double scale = 0.0, offset = 0.0;
    bool operator==(const UDim& o) const { return scale == o.scale && offset == o.offset; }
};
struct UDim2Value {
    UDim x{}, y{};
    bool operator==(const UDim2Value& o) const { return x == o.x && y == o.y; }
};
struct Vector2Value {
    double x = 0.0, y = 0.0;
    bool operator==(const Vector2Value& o) const { return x == o.x && y == o.y; }
};

struct RefValue {
    uint64_t id = 0;
    bool operator==(const RefValue& o) const { return id == o.id; }
};

struct Value {
    std::variant<std::monostate, bool, int64_t, double, std::string, Vec3, CFrame, RefValue, UDim, UDim2Value, Vector2Value> v;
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
    Value(UDim u) : v(u) {}
    Value(UDim2Value u) : v(u) {}
    Value(Vector2Value u) : v(u) {}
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
            std::string operator()(UDim) const { return "UDim"; }
            std::string operator()(UDim2Value) const { return "UDim2"; }
            std::string operator()(Vector2Value) const { return "Vector2"; }
        };
        return std::visit(V{}, v);
    }
};

} // namespace rove

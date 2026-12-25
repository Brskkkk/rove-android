// NativeLuauVm implementation: vendored C++ Luau + Roblox datatype
// bindings for the focused player. See luau_vm.hpp.
#include "roveplayer/luau_vm.hpp"
#include "roveplayer/types.hpp"

#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <map>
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
struct ColorUD { double r, g, b; };
struct CFrameUD { CFrame cf; };

Vec3UD* checkVec3(lua_State* L, int idx) {
    return static_cast<Vec3UD*>(luaL_checkudata(L, idx, "Vector3"));
}
ColorUD* checkColor(lua_State* L, int idx) {
    return static_cast<ColorUD*>(luaL_checkudata(L, idx, "Color3"));
}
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

std::string fmtNum(double v) {
    char buf[64];
    std::snprintf(buf, sizeof(buf), "%.6g", v);
    return buf;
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
int vec3Index(lua_State* L) {
    Vec3UD* v = checkVec3(L, 1);
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "X")) lua_pushnumber(L, v->x);
    else if (!std::strcmp(key, "Y")) lua_pushnumber(L, v->y);
    else if (!std::strcmp(key, "Z")) lua_pushnumber(L, v->z);
    else if (!std::strcmp(key, "Magnitude")) lua_pushnumber(L, std::sqrt(v->x*v->x + v->y*v->y + v->z*v->z));
    else if (!std::strcmp(key, "Unit")) {
        Vec3 u{v->x, v->y, v->z};
        pushVec3(L, u.normalized());
    } else {
        luaL_error(L, "Vector3 has no field '%s'", key);
    }
    return 1;
}
int vec3Add(lua_State* L) {
    Vec3UD* a = checkVec3(L, 1); Vec3UD* b = checkVec3(L, 2);
    pushVec3(L, Vec3{a->x + b->x, a->y + b->y, a->z + b->z});
    return 1;
}
int vec3Sub(lua_State* L) {
    Vec3UD* a = checkVec3(L, 1); Vec3UD* b = checkVec3(L, 2);
    pushVec3(L, Vec3{a->x - b->x, a->y - b->y, a->z - b->z});
    return 1;
}
int vec3Mul(lua_State* L) {
    if (lua_type(L, 1) == LUA_TUSERDATA && lua_type(L, 2) == LUA_TNUMBER) {
        Vec3UD* a = checkVec3(L, 1);
        double s = lua_tonumber(L, 2);
        pushVec3(L, Vec3{a->x * s, a->y * s, a->z * s});
        return 1;
    }
    if (lua_type(L, 1) == LUA_TNUMBER && lua_type(L, 2) == LUA_TUSERDATA) {
        double s = lua_tonumber(L, 1);
        Vec3UD* b = checkVec3(L, 2);
        pushVec3(L, Vec3{b->x * s, b->y * s, b->z * s});
        return 1;
    }
    luaL_argerror(L, 1, "Vector3 * expects a number");
}
int vec3Unm(lua_State* L) {
    Vec3UD* a = checkVec3(L, 1);
    pushVec3(L, Vec3{-a->x, -a->y, -a->z});
    return 1;
}
int vec3Eq(lua_State* L) {
    Vec3UD* a = checkVec3(L, 1); Vec3UD* b = checkVec3(L, 2);
    lua_pushboolean(L, a->x == b->x && a->y == b->y && a->z == b->z);
    return 1;
}
int vec3Tostring(lua_State* L) {
    Vec3UD* v = checkVec3(L, 1);
    std::string s = fmtNum(v->x) + ", " + fmtNum(v->y) + ", " + fmtNum(v->z);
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

// ---- CFrame (position + identity rotation for the 3-arg form) ----
int cframeNew(lua_State* L) {
    int n = lua_gettop(L);
    CFrame cf;
    if (n == 3) {
        cf.position = {luaL_checknumber(L, 1), luaL_checknumber(L, 2), luaL_checknumber(L, 3)};
    } else if (n != 0) {
        luaL_argerror(L, 1, "CFrame.new expects 0 or 3 numbers in this milestone");
    }
    pushCFrame(L, cf);
    return 1;
}
int cframeIndex(lua_State* L) {
    CFrameUD* f = checkCFrame(L, 1);
    const char* key = luaL_checkstring(L, 2);
    if (!std::strcmp(key, "Position")) pushVec3(L, f->cf.position);
    else if (!std::strcmp(key, "X")) lua_pushnumber(L, f->cf.position.x);
    else if (!std::strcmp(key, "Y")) lua_pushnumber(L, f->cf.position.y);
    else if (!std::strcmp(key, "Z")) lua_pushnumber(L, f->cf.position.z);
    else luaL_error(L, "CFrame has no field '%s'", key);
    return 1;
}
int cframeEq(lua_State* L) {
    CFrameUD* a = checkCFrame(L, 1); CFrameUD* b = checkCFrame(L, 2);
    const Vec3& p = a->cf.position; const Vec3& q = b->cf.position;
    lua_pushboolean(L, p.x == q.x && p.y == q.y && p.z == q.z);
    return 1;
}
int cframeTostring(lua_State* L) {
    CFrameUD* f = checkCFrame(L, 1);
    const Vec3& p = f->cf.position;
    std::string s = fmtNum(p.x) + ", " + fmtNum(p.y) + ", " + fmtNum(p.z);
    lua_pushstring(L, s.c_str());
    return 1;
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

void registerDatatypes(lua_State* L) {
    static const luaL_Reg vecMethods[] = {{"new", vec3New}, {nullptr, nullptr}};
    static const luaL_Reg vecMeta[] = {
        {"__index", vec3Index}, {"__add", vec3Add}, {"__sub", vec3Sub},
        {"__mul", vec3Mul}, {"__unm", vec3Unm}, {"__eq", vec3Eq},
        {"__tostring", vec3Tostring}, {nullptr, nullptr}};
    makeType(L, "Vector3", vecMethods, vecMeta);
    lua_getglobal(L, "Vector3");
    lua_pushcfunction(L, vec3New, nullptr);
    lua_setfield(L, -2, "new");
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
        {"__index", cframeIndex}, {"__eq", cframeEq},
        {"__tostring", cframeTostring}, {nullptr, nullptr}};
    makeType(L, "CFrame", cfMethods, cfMeta);
    lua_getglobal(L, "CFrame");
    lua_pushcfunction(L, cframeNew, nullptr);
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
void valueToLua(lua_State* L, World* world, const Value& v) {
    if (const bool* b = v.as<bool>()) lua_pushboolean(L, *b);
    else if (const int64_t* i = v.as<int64_t>()) lua_pushnumber(L, (double)*i);
    else if (const double* d = v.as<double>()) lua_pushnumber(L, *d);
    else if (const std::string* st = v.as<std::string>()) lua_pushstring(L, st->c_str());
    else if (const Vec3* p = v.as<Vec3>()) pushVec3(L, *p);
    else if (const CFrame* c = v.as<CFrame>()) pushCFrame(L, *c);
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
        {"IsA", instIsA},
    };
    for (const auto& m : methods) {
        if (!std::strcmp(key, m.name)) {
            lua_pushvalue(L, 1);
            lua_pushcclosure(L, m.fn, nullptr, 1);
            return 1;
        }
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
        return 0;
    }
    if (!std::strcmp(key, "Position")) {
        Vec3UD* v = checkVec3(L, 3);
        CFrame cf = CFrame::identity({v->x, v->y, v->z});
        if (const Value* cur = world->getProperty(self->id, "CFrame")) {
            if (const CFrame* c = cur->as<CFrame>()) cf = *c;
        }
        cf.position = {v->x, v->y, v->z};
        if (!world->setProperty(self->id, "CFrame", Value(cf))) luaL_error(L, "Position assignment failed");
        return 0;
    }
    Value v;
    if (!luaToValue(L, 3, v)) luaL_error(L, "cannot assign %s to property '%s'", lua_typename(L, lua_type(L, 3)), key);
    if (!world->setProperty(self->id, key, v)) luaL_error(L, "property assignment failed");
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
    registerDatatypes(state_);
    registerInstanceMetatable(state_);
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

#include "roveplayer/replication_json.hpp"
#include <cmath>
#include <limits>

namespace rove {
namespace {

bool numArr(const Json* v, size_t n, double* out) {
    if (!v || v->type != Json::Type::Arr || v->arr.size() != n) return false;
    for (size_t i = 0; i < n; ++i) {
        if (v->arr[i].type != Json::Type::Num) return false;
        out[i] = v->arr[i].num;
    }
    return true;
}

int hexVal(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

// Row-major 3x3 basis from rove's selector space (1..=36), ported from
// crates/rustudio-live/src/cframe.rs selector_matrix: columns of the
// returned matrix are the X/Y/Z axes in world space.
bool selectorMatrix(uint64_t selector, double m[9]) {
    static const double AXES[6][3] = {{1,0,0},{0,1,0},{0,0,1},{-1,0,0},{0,-1,0},{0,0,-1}};
    if (selector < 1 || selector > 36) return false;
    uint64_t code = selector - 1;
    const double* first = AXES[code / 6];
    const double* second = AXES[code % 6];
    double dot = first[0]*second[0] + first[1]*second[1] + first[2]*second[2];
    if (dot != 0.0) return false;
    double cr[3] = {first[1]*second[2]-first[2]*second[1],
                    first[2]*second[0]-first[0]*second[2],
                    first[0]*second[1]-first[1]*second[0]};
    for (int r = 0; r < 3; ++r) { m[r*3] = first[r]; m[r*3+1] = second[r]; m[r*3+2] = cr[r]; }
    return true;
}

// Six packed bytes -> basis, ported from unpack_rotation in the same file.
bool unpackRotation(const std::string& hex, double m[9]) {
    if (hex.size() != 12) return false;
    unsigned char bytes[6];
    for (int i = 0; i < 6; ++i) {
        int hi = hexVal(hex[i*2]), lo = hexVal(hex[i*2+1]);
        if (hi < 0 || lo < 0) return false;
        bytes[i] = static_cast<unsigned char>(hi * 16 + lo);
    }
    uint32_t first = static_cast<uint32_t>(bytes[0]) | (static_cast<uint32_t>(bytes[1]) << 8);
    uint32_t second = static_cast<uint32_t>(bytes[2]) | (static_cast<uint32_t>(bytes[3]) << 8) |
                      (static_cast<uint32_t>(bytes[4]) << 16) | (static_cast<uint32_t>(bytes[5]) << 24);
    size_t omitted = second >> 30;
    if (omitted > 3) return false;
    uint32_t packed[3] = {first & 0x7fff, (second >> 15) & 0x7fff, second & 0x7fff};
    static const int COMP[4][3] = {{1,2,3},{0,2,3},{0,1,3},{0,1,2}};
    double values[4] = {0,0,0,0};
    const double kSqrtHalf = 0.7071067811865476;
    for (int i = 0; i < 3; ++i) {
        uint32_t pk = packed[i];
        int32_t signedVal = (pk & 0x4000) ? static_cast<int32_t>(pk) - 0x8000 : static_cast<int32_t>(pk);
        values[COMP[omitted][i]] = (signedVal / 16383.0) * kSqrtHalf;
    }
    double sumSq = 0.0;
    for (double v : values) sumSq += v * v;
    values[omitted] = std::sqrt(std::max(0.0, 1.0 - sumSq));
    double norm = 0.0;
    for (double v : values) norm += v * v;
    norm = std::sqrt(norm);
    if (!(norm > 0.0) || !std::isfinite(norm)) return false;
    for (double& v : values) v /= norm;
    double x = values[0], y = values[1], z = values[2], w = values[3];
    m[0] = 1.0-2.0*(y*y+z*z); m[1] = 2.0*(x*y-z*w);   m[2] = 2.0*(x*z+y*w);
    m[3] = 2.0*(x*y+z*w);     m[4] = 1.0-2.0*(x*x+z*z); m[5] = 2.0*(y*z-x*w);
    m[6] = 2.0*(x*z-y*w);     m[7] = 2.0*(y*z+x*w);   m[8] = 1.0-2.0*(x*x+y*y);
    return true;
}

bool readUDim(const Json& v, UDim& out) {
    const Json* part = &v;
    if (v.type == Json::Type::Obj) {
        if (const Json* u = v.get("$udim")) part = u;
    }
    if (part->type == Json::Type::Arr && part->arr.size() == 2 &&
        part->arr[0].type == Json::Type::Num && part->arr[1].type == Json::Type::Num) {
        out.scale = part->arr[0].num; out.offset = part->arr[1].num; return true;
    }
    if (part->type == Json::Type::Obj) {
        const Json* sc = part->get("scale"); const Json* off = part->get("offset");
        if (sc && off && sc->type == Json::Type::Num && off->type == Json::Type::Num) {
            out.scale = sc->num; out.offset = off->num; return true;
        }
    }
    return false;
}
bool readUDim2(const Json& v, UDim2Value& out) {
    if (v.type == Json::Type::Arr && v.arr.size() == 2) return readUDim(v.arr[0], out.x) && readUDim(v.arr[1], out.y);
    if (v.type == Json::Type::Obj) {
        const Json* x = v.get("x"); const Json* y = v.get("y");
        if (x && y) return readUDim(*x, out.x) && readUDim(*y, out.y);
    }
    return false;
}
bool readVector2(const Json& v, Vector2Value& out) {
    const Json* part = &v;
    if (v.type == Json::Type::Obj) { if (const Json* u = v.get("$vector2")) part = u; }
    if (part->type == Json::Type::Arr && part->arr.size() == 2 &&
        part->arr[0].type == Json::Type::Num && part->arr[1].type == Json::Type::Num) {
        out.x = part->arr[0].num; out.y = part->arr[1].num; return true;
    }
    if (part->type == Json::Type::Obj) {
        const Json* x = part->get("x"); const Json* y = part->get("y");
        if (x && y && x->type == Json::Type::Num && y->type == Json::Type::Num) {
            out.x = x->num; out.y = y->num; return true;
        }
    }
    return false;
}

CFrame frameFromBasis(const double pos[3], const double m[9]) {
    CFrame c;
    c.position = {pos[0], pos[1], pos[2]};
    c.right = {m[0], m[3], m[6]};
    c.up = {m[1], m[4], m[7]};
    Vec3 back{m[2], m[5], m[8]};
    c.look = back * -1.0;
    return c;
}

// The $cframe payload (or an untagged frame object), in the order the Rust
// reader accepts: 9-number rotation; rotation_id selector; selector 0 with
// packed quaternion; position alone = identity basis.
bool convertCFrame(const Json& v, CFrame& out) {
    const Json* posJ = v.get("position");
    double pos[3];
    if (!numArr(posJ, 3, pos)) return false;
    double m[9];
    const Json* rot = v.get("rotation");
    if (rot && rot->type == Json::Type::Arr && rot->arr.size() == 9 && numArr(rot, 9, m)) {
        out = frameFromBasis(pos, m);
        return true;
    }
    const Json* sel = v.get("rotation_id");
    if (!sel) sel = v.get("rotation_selector");
    if (sel && sel->type == Json::Type::Num) {
        uint64_t s = static_cast<uint64_t>(sel->num);
        if (s != 0) {
            if (!selectorMatrix(s, m)) return false;
            out = frameFromBasis(pos, m);
            return true;
        }
        const Json* packed = v.get("packed_rotation");
        if (!packed || !packed->asStr() || !unpackRotation(*packed->asStr(), m)) return false;
        out = frameFromBasis(pos, m);
        return true;
    }
    if (rot && rot->type == Json::Type::Num) {
        uint64_t s = static_cast<uint64_t>(rot->num);
        if (s == 0 || s == 128) {
            const Json* packed = v.get("packed_rotation");
            if (!packed || !packed->asStr() || !unpackRotation(*packed->asStr(), m)) return false;
        } else if (!selectorMatrix(s, m)) {
            return false;
        }
        out = frameFromBasis(pos, m);
        return true;
    }
    if (rot && rot->asStr()) {
        if (!unpackRotation(*rot->asStr(), m)) return false;
        out = frameFromBasis(pos, m);
        return true;
    }
    if (!rot && !sel) {  // position only: identity basis
        double ident[9] = {1,0,0, 0,1,0, 0,0,1};
        out = frameFromBasis(pos, ident);
        return true;
    }
    return false;
}

std::optional<std::string> nameOfImpl(const Json* v) {
    if (!v) return std::nullopt;
    if (auto* s = v->asStr()) return *s;
    if (v->type == Json::Type::Obj && v->obj.size() == 1) {
        if (auto* it1 = v->get("$string")) if (auto* s = it1->asStr()) return *s;
        if (auto* it2 = v->get("$shared_string")) if (auto* s = it2->asStr()) return *s;
        if (auto* hex = v->get("$bytes_hex")) if (auto* h = hex->asStr()) {
            if (h->size() % 2 == 0) {
                std::string out;
                bool ok = true;
                for (size_t i = 0; i < h->size(); i += 2) {
                    int hi = hexVal((*h)[i]), lo = hexVal((*h)[i+1]);
                    if (hi < 0 || lo < 0) { ok = false; break; }
                    out += static_cast<char>(hi * 16 + lo);
                }
                if (ok) return out;
            }
        }
    }
    return std::nullopt;
}

} // namespace

InstanceId ReplicationJsonConverter::idFor(const std::string& wireId) {
    auto it = ids_.find(wireId);
    if (it != ids_.end()) return it->second;
    InstanceId id = nextId_++;
    ids_[wireId] = id;
    revIds_[id] = wireId;
    return id;
}

uint64_t ReplicationJsonConverter::mappedId(const std::string& wireId) const {
    auto it = ids_.find(wireId);
    return it == ids_.end() ? 0 : it->second;
}

std::optional<std::string> ReplicationJsonConverter::wireIdFor(InstanceId id) const {
    auto it = revIds_.find(id);
    if (it == revIds_.end()) return std::nullopt;
    return it->second;
}

std::optional<uint64_t> ReplicationJsonConverter::poseRootKey(InstanceId id) const {
    auto wire = wireIdFor(id);
    if (!wire) return std::nullopt;
    size_t colon = wire->find(':');
    if (colon == std::string::npos) return std::nullopt;
    auto parseU32 = [](const std::string& text) -> std::optional<uint64_t> {
        if (text.empty() || text.size() > 10) return std::nullopt;
        uint64_t v = 0;
        for (char c : text) {
            if (c < '0' || c > '9') return std::nullopt;
            v = v * 10 + static_cast<uint64_t>(c - '0');
        }
        if (v > 0xffffffffULL) return std::nullopt;
        return v;
    };
    auto scope = parseU32(wire->substr(0, colon));
    auto index = parseU32(wire->substr(colon + 1));
    if (!scope || !index || *scope == 0) return std::nullopt;
    return (*scope << 32) | *index;
}

void ReplicationJsonConverter::reset() {
    ids_.clear();
    revIds_.clear();
    waitingChildren_.clear();
    attributeNames_.clear();
    nextId_ = 1;
    nextSeq_ = 1;
    stats_ = Stats{};
}

std::optional<std::string> ReplicationJsonConverter::nameOf(const Json* v) const {
    return nameOfImpl(v);
}

bool ReplicationJsonConverter::parentWire(const Json* v, std::string& wireId, bool& present) const {
    present = false;
    if (!v) return false;
    present = true;
    if (v->isNull()) return false;
    if (auto* s = v->asStr()) { wireId = *s; return true; }
    if (auto* ref = v->get("$ref")) {
        if (auto* s = ref->asStr()) { wireId = *s; return true; }
        if (ref->isNull()) return false;
    }
    present = false;  // unrecognized shape: treat as absent, counted by caller paths
    return false;
}

std::optional<Value> ReplicationJsonConverter::convertValue(const Json& v) {
    switch (v.type) {
        case Json::Type::Null: return Value{};
        case Json::Type::Bool: return Value(v.boolean);
        case Json::Type::Num: {
            if (v.isIntegral() && v.num >= static_cast<double>(std::numeric_limits<int64_t>::min()) &&
                v.num <= static_cast<double>(std::numeric_limits<int64_t>::max()))
                return Value(static_cast<int64_t>(v.num));
            return Value(v.num);
        }
        case Json::Type::Str: return Value(v.str);
        case Json::Type::Arr: break;
        case Json::Type::Obj: break;
    }
    if (v.type == Json::Type::Obj && v.obj.size() == 1) {
        auto it = v.obj.begin();
        const std::string& key = it->first;
        const Json& inner = it->second;
        if (key == "$ref") {
            if (inner.isNull()) return Value{};
            if (auto* s = inner.asStr()) {
                Value out;
                out.v = RefValue{idFor(*s)};
                return out;
            }
        } else if (key == "$bytes_hex" || key == "$buffer_hex") {
            // BinaryString/SolidMesh bytes: raw string Value (render_list
            // union capture reads it as geometry bytes, never as text).
            if (auto* hexStr = inner.asStr()) {
                if (hexStr->size() % 2 == 0) {
                    std::string out;
                    bool ok = true;
                    for (size_t i = 0; i + 1 < hexStr->size(); i += 2) {
                        int hi = hexVal((*hexStr)[i]), lo = hexVal((*hexStr)[i + 1]);
                        if (hi < 0 || lo < 0) { ok = false; break; }
                        out += static_cast<char>(hi * 16 + lo);
                    }
                    if (ok) return Value(out);
                }
            }
        } else if (key == "$string" || key == "$shared_string") {
            if (auto* s = inner.asStr()) return Value(*s);
        } else if (key == "$number") {
            if (inner.type == Json::Type::Num) return Value(inner.num);
        } else if (key == "$int") {
            if (inner.type == Json::Type::Num) return Value(static_cast<int64_t>(inner.num));
        } else if (key == "$enum") {
            if (inner.type == Json::Type::Num) return Value(static_cast<int64_t>(inner.num));
            if (auto* num = inner.get("value")) if (num->type == Json::Type::Num)
                return Value(static_cast<int64_t>(num->num));
        } else if (key == "$color3" || key == "$color3uint8") {
            // rove sends both as 0..1 float triples; stored as Vec3 until a
            // dedicated Color3 type exists (render_list reads it as color).
            double a[3];
            if (numArr(&inner, 3, a)) {
                if (key == "$color3uint8" && (a[0] > 1.0 || a[1] > 1.0 || a[2] > 1.0)) {
                    a[0] /= 255.0; a[1] /= 255.0; a[2] /= 255.0;
                }
                return Value(Vec3{a[0], a[1], a[2]});
            }
        } else if (key == "$vector3") {
            double a[3];
            if (numArr(&inner, 3, a)) return Value(Vec3{a[0], a[1], a[2]});
        } else if (key == "$udim") {
            UDim u; if (readUDim(inner, u)) return Value(u);
        } else if (key == "$udim2") {
            UDim2Value u; if (readUDim2(inner, u)) return Value(u);
        } else if (key == "$vector2") {
            Vector2Value u; if (readVector2(inner, u)) return Value(u);
        } else if (key == "$cframe") {
            CFrame c;
            if (convertCFrame(inner, c)) return Value(c);
        }
    }
    // Untagged frame object {position, rotation_id/rotation} on a CFrame field.
    if (v.type == Json::Type::Obj && v.get("position")) {
        CFrame c;
        if (convertCFrame(v, c)) return Value(c);
    }
    ++stats_.unconvertedValues;
    return std::nullopt;
}

void ReplicationJsonConverter::applyAttributesSnapshot(InstanceId target, const Json* snapshot, Batch& batch) {
    if (!snapshot || snapshot->type != Json::Type::Obj) return;
    const Json* known = snapshot->get("attributes_known");
    if (!known || known->type != Json::Type::Bool || !known->boolean) return;
    const Json* values = snapshot->get("attributes");
    if (!values || values->type != Json::Type::Obj) return;
    std::set<std::string>& mine = attributeNames_[target];
    // Deletions are not representable as Ops yet (World has no erase): count them.
    for (const std::string& old : mine) {
        if (values->obj.find(old) == values->obj.end()) ++stats_.attributeDeletesSkipped;
    }
    mine.clear();
    for (const auto& [name, raw] : values->obj) {
        if (auto val = convertValue(raw)) {
            Op op;
            op.kind = OpKind::SetAttribute;
            op.target = target;
            op.key = name;
            op.value = *val;
            batch.ops.push_back(std::move(op));
            mine.insert(name);
        }
    }
}

void ReplicationJsonConverter::convertAction(const Json& action, Batch& batch) {
    const Json* kindJ = action.get("kind");
    const std::string* kind = kindJ ? kindJ->asStr() : nullptr;
    if (!kind) { ++stats_.unknownActions; return; }

    if (*kind == "event") { ++stats_.eventsSkipped; return; }

    if (*kind == "attribute") {
        const Json* idJ = action.get("id");
        const Json* upd = action.get("attribute_update");
        if (!idJ || !idJ->asStr() || !upd) { ++stats_.unknownActions; return; }
        const Json* known = upd->get("known");
        if (!known || known->type != Json::Type::Bool || !known->boolean) return;
        const Json* nameJ = upd->get("name");
        const Json* valueJ = upd->get("value");
        if (!nameJ || !nameJ->asStr() || !valueJ) return;
        Op op;
        op.kind = OpKind::SetAttribute;
        op.target = idFor(*idJ->asStr());
        op.key = *nameJ->asStr();
        if (valueJ->isNull()) {
            op.value = Value{};
        } else if (auto val = convertValue(*valueJ)) {
            op.value = *val;
        } else {
            return;
        }
        attributeNames_[op.target].insert(op.key);
        batch.ops.push_back(std::move(op));
        ++stats_.attributes;
        return;
    }

    if (*kind == "create") {
        const Json* node = action.get("node");
        const Json* idJ = action.get("id");
        if (!idJ || !idJ->asStr()) idJ = node ? node->get("id") : nullptr;
        if (!node || !idJ || !idJ->asStr()) { ++stats_.unknownActions; return; }
        const Json* classJ = node->get("class_name");
        if (!classJ) classJ = node->get("class");
        if (!classJ || !classJ->asStr()) { ++stats_.unknownActions; return; }
        const std::string wireId = *idJ->asStr();
        InstanceId target = idFor(wireId);

        std::string parentStr;
        bool parentPresent = false;
        parentWire(node->get("parent"), parentStr, parentPresent);
        InstanceId parentId = 0;
        if (!parentStr.empty()) {
            auto pit = ids_.find(parentStr);
            if (pit != ids_.end()) parentId = pit->second;
            else waitingChildren_[parentStr].push_back(wireId);
        }

        std::string name = *classJ->asStr();
        if (auto n = nameOf(node->get("name"))) name = *n;

        Op op;
        op.kind = OpKind::CreateInstance;
        op.target = target;
        op.parent = parentId;
        op.className = *classJ->asStr();
        op.name = name;
        batch.ops.push_back(std::move(op));
        ++stats_.creates;

        if (const Json* props = node->get("properties"); props && props->type == Json::Type::Obj) {
            for (const auto& [key, raw] : props->obj) {
                if (key == "AttributesReplicate") continue;  // snapshot path below
                if (key == "Name") {
                    if (auto n = nameOf(&raw)) {
                        Op nop;
                        nop.kind = OpKind::SetName;
                        nop.target = target;
                        nop.name = *n;
                        batch.ops.push_back(std::move(nop));
                    }
                    continue;
                }
                if (key == "Parent") continue;  // structural parent already handled
                if (auto val = convertValue(raw)) {
                    Op sop;
                    sop.kind = OpKind::SetProperty;
                    sop.target = target;
                    sop.key = key;
                    sop.value = *val;
                    batch.ops.push_back(std::move(sop));
                }
            }
        }
        applyAttributesSnapshot(target, node, batch);
        applyAttributesSnapshot(target, action.get("attribute_snapshot"), batch);

        auto wit = waitingChildren_.find(wireId);
        if (wit != waitingChildren_.end()) {
            for (const std::string& childWire : wit->second) {
                Op rop;
                rop.kind = OpKind::Reparent;
                rop.target = idFor(childWire);
                rop.parent = target;
                batch.ops.push_back(std::move(rop));
                ++stats_.waitingReparents;
            }
            waitingChildren_.erase(wit);
        }
        return;
    }

    if (*kind == "set") {
        const Json* idJ = action.get("id");
        if (!idJ || !idJ->asStr()) { ++stats_.unknownActions; return; }
        InstanceId target = idFor(*idJ->asStr());
        ++stats_.sets;
        if (const Json* fields = action.get("fields"); fields && fields->type == Json::Type::Obj) {
            for (const auto& [key, raw] : fields->obj) {
                if (key == "AttributesReplicate") continue;
                if (key == "Name") {
                    if (auto n = nameOf(&raw)) {
                        Op nop;
                        nop.kind = OpKind::SetName;
                        nop.target = target;
                        nop.name = *n;
                        batch.ops.push_back(std::move(nop));
                    }
                    continue;
                }
                if (key == "Parent") {
                    std::string pstr;
                    bool present = false;
                    parentWire(&raw, pstr, present);
                    Op rop;
                    rop.kind = OpKind::Reparent;
                    rop.target = target;
                    rop.parent = pstr.empty() ? 0 : idFor(pstr);
                    batch.ops.push_back(std::move(rop));
                    continue;
                }
                if (auto val = convertValue(raw)) {
                    Op sop;
                    sop.kind = OpKind::SetProperty;
                    sop.target = target;
                    sop.key = key;
                    sop.value = *val;
                    batch.ops.push_back(std::move(sop));
                }
            }
        }
        applyAttributesSnapshot(target, action.get("attribute_snapshot"), batch);
        return;
    }

    if (*kind == "remove") {
        const Json* idJ = action.get("id");
        if (!idJ || !idJ->asStr()) { ++stats_.unknownActions; return; }
        Op op;
        op.kind = OpKind::DestroyInstance;
        op.target = idFor(*idJ->asStr());
        batch.ops.push_back(std::move(op));
        ++stats_.removes;
        return;
    }

    ++stats_.unknownActions;
}

bool ReplicationJsonConverter::convertChunk(const std::string& chunkJson, Batch& out, std::string& error) {
    Json doc;
    if (!parseJson(chunkJson, doc) || doc.type != Json::Type::Obj) {
        error = "replication chunk is not a JSON object";
        return false;
    }
    out = Batch{};
    out.seq = nextSeq_++;
    if (const Json* c = doc.get("completed")) out.completedChunk = !(c->type == Json::Type::Bool && !c->boolean);
    if (const Json* t = doc.get("initial_world_tag"))
        out.initialWorldTag = t->type == Json::Type::Bool && t->boolean;
    const Json* actions = doc.get("actions");
    if (actions && actions->type == Json::Type::Arr) {
        for (const Json& a : actions->arr) convertAction(a, out);
    } else if (actions) {
        error = "replication chunk actions is not an array";
        return false;
    }
    ++stats_.batches;
    stats_.ops += out.ops.size();
    return true;
}
} // namespace rove

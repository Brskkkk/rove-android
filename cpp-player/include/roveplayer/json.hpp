#pragma once
// Minimal JSON reader for the replication action stream that arrives over
// the Rust bridge (rove_bridge_take_chunk_json). Deliberately tiny: it only
// needs to parse the bridge's own serialized batches on host and Android,
// with no external dependency. Object key order is not preserved (std::map);
// the converter does not depend on it.
#include <cmath>
#include <map>
#include <string>
#include <vector>

namespace rove {
struct Json {
    enum class Type { Null, Bool, Num, Str, Arr, Obj };
    Type type = Type::Null;
    bool boolean = false;
    double num = 0.0;
    std::string str;
    std::vector<Json> arr;
    std::map<std::string, Json> obj;

    bool isNull() const { return type == Type::Null; }
    const Json* get(const char* key) const {
        if (type != Type::Obj) return nullptr;
        auto it = obj.find(key);
        return it == obj.end() ? nullptr : &it->second;
    }
    const std::string* asStr() const { return type == Type::Str ? &str : nullptr; }
    bool isIntegral() const {
        if (type != Type::Num) return false;
        double iv = 0.0;
        return modf(num, &iv) == 0.0;
    }
    // One-key tagged shapes the wire uses everywhere: {"$ref": ...} etc.
    bool singleKey(const char*& key, const Json*& value) const {
        if (type != Type::Obj || obj.size() != 1) return false;
        key = obj.begin()->first.c_str();
        value = &obj.begin()->second;
        return true;
    }
};
// Parses a complete JSON document; trailing non-space input is an error.
bool parseJson(const std::string& text, Json& out);
} // namespace rove

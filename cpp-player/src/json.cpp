#include "roveplayer/json.hpp"
#include <cmath>
#include <cstdlib>

namespace rove {
namespace {
struct Parser {
    const char* p;
    const char* end;
    void ws() { while (p < end && (*p == ' ' || *p == '\t' || *p == '\n' || *p == '\r')) ++p; }
    bool consume(char c) { ws(); if (p < end && *p == c) { ++p; return true; } return false; }
    bool literal(const char* lit) {
        size_t n = 0;
        while (lit[n]) ++n;
        if (static_cast<size_t>(end - p) < n || std::string(p, p + n) != lit) return false;
        p += n;
        return true;
    }
    static void utf8(std::string& out, unsigned cp) {
        if (cp < 0x80) out += static_cast<char>(cp);
        else if (cp < 0x800) {
            out += static_cast<char>(0xC0 | (cp >> 6));
            out += static_cast<char>(0x80 | (cp & 0x3F));
        } else if (cp < 0x10000) {
            out += static_cast<char>(0xE0 | (cp >> 12));
            out += static_cast<char>(0x80 | ((cp >> 6) & 0x3F));
            out += static_cast<char>(0x80 | (cp & 0x3F));
        } else {
            out += static_cast<char>(0xF0 | (cp >> 18));
            out += static_cast<char>(0x80 | ((cp >> 12) & 0x3F));
            out += static_cast<char>(0x80 | ((cp >> 6) & 0x3F));
            out += static_cast<char>(0x80 | (cp & 0x3F));
        }
    }
    bool hex4(unsigned& cp) {
        if (end - p < 4) return false;
        cp = 0;
        for (int i = 0; i < 4; ++i) {
            char c = *p++;
            cp <<= 4;
            if (c >= '0' && c <= '9') cp += static_cast<unsigned>(c - '0');
            else if (c >= 'a' && c <= 'f') cp += static_cast<unsigned>(c - 'a' + 10);
            else if (c >= 'A' && c <= 'F') cp += static_cast<unsigned>(c - 'A' + 10);
            else return false;
        }
        return true;
    }
    bool string(std::string& out) {
        if (!consume('"')) return false;
        while (p < end) {
            char c = *p++;
            if (c == '"') return true;
            if (c != '\\') { out += c; continue; }
            if (p >= end) return false;
            char e = *p++;
            switch (e) {
                case '"': out += '"'; break;
                case '\\': out += '\\'; break;
                case '/': out += '/'; break;
                case 'b': out += '\b'; break;
                case 'f': out += '\f'; break;
                case 'n': out += '\n'; break;
                case 'r': out += '\r'; break;
                case 't': out += '\t'; break;
                case 'u': {
                    unsigned cp = 0;
                    if (!hex4(cp)) return false;
                    if (cp >= 0xD800 && cp <= 0xDBFF && end - p >= 2 && p[0] == '\\' && p[1] == 'u') {
                        p += 2;
                        unsigned lo = 0;
                        if (!hex4(lo)) return false;
                        if (lo >= 0xDC00 && lo <= 0xDFFF)
                            cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                    }
                    utf8(out, cp);
                    break;
                }
                default: return false;
            }
        }
        return false;
    }
    bool value(Json& out, int depth) {
        if (depth > 200) return false;
        ws();
        if (p >= end) return false;
        char c = *p;
        if (c == '{') {
            ++p;
            out.type = Json::Type::Obj;
            if (consume('}')) return true;
            while (true) {
                std::string key;
                if (!string(key)) return false;
                if (!consume(':')) return false;
                Json v;
                if (!value(v, depth + 1)) return false;
                out.obj[std::move(key)] = std::move(v);
                if (consume('}')) return true;
                if (!consume(',')) return false;
            }
        }
        if (c == '[') {
            ++p;
            out.type = Json::Type::Arr;
            if (consume(']')) return true;
            while (true) {
                Json v;
                if (!value(v, depth + 1)) return false;
                out.arr.push_back(std::move(v));
                if (consume(']')) return true;
                if (!consume(',')) return false;
            }
        }
        if (c == '"') {
            out.type = Json::Type::Str;
            return string(out.str);
        }
        if (c == 't') { if (!literal("true")) return false; out.type = Json::Type::Bool; out.boolean = true; return true; }
        if (c == 'f') { if (!literal("false")) return false; out.type = Json::Type::Bool; out.boolean = false; return true; }
        if (c == 'n') { if (!literal("null")) return false; out.type = Json::Type::Null; return true; }
        char* stop = nullptr;
        out.num = std::strtod(p, &stop);
        if (stop == p) return false;
        p = stop;
        out.type = Json::Type::Num;
        return true;
    }
};
} // namespace

bool parseJson(const std::string& text, Json& out) {
    Parser ps{text.data(), text.data() + text.size()};
    Json v;
    if (!ps.value(v, 0)) return false;
    ps.ws();
    if (ps.p != ps.end) return false;
    out = std::move(v);
    return true;
}
} // namespace rove

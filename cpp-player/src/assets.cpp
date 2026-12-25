// Asset decode implementation. Behaviour mirrors the Rust spec
// (rustudio-core mesh.rs/texture.rs/assets.rs) without transliterating
// Studio: lossless formats only where the format is lossless to read
// (no Draco, no rbxl PartOperationAsset extraction; both error honestly
// and the shell keeps the procedural fallback).
#include "roveplayer/assets.hpp"

#include <zlib.h>

#include <algorithm>
#include <cctype>
#include <cmath>
#include <cstring>
#include <limits>
#include <sstream>

#define STB_IMAGE_IMPLEMENTATION
#if defined(__clang__)
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunused-variable"
#pragma clang diagnostic ignored "-Wunused-function"
#pragma clang diagnostic ignored "-Wshadow"
#pragma clang diagnostic ignored "-Wsign-conversion"
#pragma clang diagnostic ignored "-Wconversion"
#pragma clang diagnostic ignored "-Wshorten-64-to-32"
#pragma clang diagnostic ignored "-Wcomma"
#pragma clang diagnostic ignored "-Wtautological-compare"
#pragma clang diagnostic ignored "-Wparentheses"
#pragma clang diagnostic ignored "-Wimplicit-fallthrough"
#pragma clang diagnostic ignored "-Wvla"
#include "../third_party/stb_image.h"
#pragma clang diagnostic pop
#else
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wunused-variable"
#pragma GCC diagnostic ignored "-Wunused-function"
#pragma GCC diagnostic ignored "-Wshadow"
#include "../third_party/stb_image.h"
#pragma GCC diagnostic pop
#endif

namespace rove {
namespace {

// ---------- small helpers ----------
bool parseU64Digits(const std::string& s, size_t& i, uint64_t& out) {
    size_t start = i;
    uint64_t v = 0;
    while (i < s.size() && std::isdigit(static_cast<unsigned char>(s[i]))) {
        v = v * 10 + static_cast<uint64_t>(s[i] - '0');
        ++i;
    }
    if (i == start) return false;
    out = v;
    return true;
}
std::string lowerOf(const std::string& s) {
    std::string o = s;
    for (auto& c : o) c = static_cast<char>(std::tolower(static_cast<unsigned char>(c)));
    return o;
}

struct Reader {
    const uint8_t* p = nullptr;
    size_t n = 0, pos = 0;
    size_t remaining() const { return n - pos; }
    bool take(size_t k, const uint8_t*& out) {
        if (remaining() < k) return false;
        out = p + pos; pos += k; return true;
    }
    bool u8(uint8_t& v) { const uint8_t* b = nullptr; if (!take(1, b)) return false; v = b[0]; return true; }
    bool u16(uint16_t& v) {
        const uint8_t* b = nullptr; if (!take(2, b)) return false;
        v = static_cast<uint16_t>(b[0] | (b[1] << 8)); return true;
    }
    bool u32(uint32_t& v) {
        const uint8_t* b = nullptr; if (!take(4, b)) return false;
        v = static_cast<uint32_t>(b[0]) | (static_cast<uint32_t>(b[1]) << 8) |
            (static_cast<uint32_t>(b[2]) << 16) | (static_cast<uint32_t>(b[3]) << 24);
        return true;
    }
    bool f32(float& v) { uint32_t u = 0; if (!u32(u)) return false; std::memcpy(&v, &u, 4); return true; }
    bool vec3(float out[3]) { return f32(out[0]) && f32(out[1]) && f32(out[2]); }
    bool vec2(float out[2]) { return f32(out[0]) && f32(out[1]); }
    bool skip(size_t k) { const uint8_t* b = nullptr; return take(k, b); }
};

bool gzipInflate(const std::vector<uint8_t>& in, std::vector<uint8_t>& out) {
    z_stream zs{};
    zs.next_in = const_cast<Bytef*>(in.data());
    zs.avail_in = static_cast<uInt>(in.size());
    if (inflateInit2(&zs, 15 + 16) != Z_OK) return false;
    const size_t kCap = 64u * 1024u * 1024u;
    uint8_t buf[16384];
    int rc = Z_OK;
    while (rc == Z_OK) {
        zs.next_out = buf;
        zs.avail_out = sizeof(buf);
        rc = inflate(&zs, 0);
        size_t have = sizeof(buf) - zs.avail_out;
        if (have) {
            if (out.size() + have > kCap) { inflateEnd(&zs); return false; }
            out.insert(out.end(), buf, buf + have);
        }
        if (rc == Z_STREAM_END) break;
        if (rc != Z_OK && rc != Z_BUF_ERROR) break;
        if (rc == Z_BUF_ERROR) break;
    }
    inflateEnd(&zs);
    return rc == Z_STREAM_END;
}

// Triangle-soup builder with Rust TriBuilder semantics: degenerate
// faces get +Y normals, missing corner normals fall back to the face
// normal, colours kept only when the full set is present and not all
// white (then they tint, matching colors_tint=false drop rules).
struct TriBuilder {
    MeshData m;
    bool hasUvInput = false;
    static constexpr size_t kMaxCorners = 1u << 20;
    void push(const float pos[3][3], const float* norm /*3x3 or null*/,
              const float uv[3][2]) {
        if (m.vertexCount() + 3 > kMaxCorners) return;
        float e1[3] = {pos[1][0] - pos[0][0], pos[1][1] - pos[0][1], pos[1][2] - pos[0][2]};
        float e2[3] = {pos[2][0] - pos[0][0], pos[2][1] - pos[0][1], pos[2][2] - pos[0][2]};
        float fn[3] = {e1[1] * e2[2] - e1[2] * e2[1], e1[2] * e2[0] - e1[0] * e2[2],
                       e1[0] * e2[1] - e1[1] * e2[0]};
        float fl = std::sqrt(fn[0] * fn[0] + fn[1] * fn[1] + fn[2] * fn[2]);
        if (fl > 1e-12f && std::isfinite(fl)) { fn[0] /= fl; fn[1] /= fl; fn[2] /= fl; }
        else { fn[0] = 0; fn[1] = 1; fn[2] = 0; }
        for (int c = 0; c < 3; ++c) {
            m.positions.insert(m.positions.end(), {pos[c][0], pos[c][1], pos[c][2]});
            float nn[3] = {fn[0], fn[1], fn[2]};
            if (norm) {
                float l = std::sqrt(norm[c * 3] * norm[c * 3] + norm[c * 3 + 1] * norm[c * 3 + 1] +
                                    norm[c * 3 + 2] * norm[c * 3 + 2]);
                if (l > 1e-12f && std::isfinite(l)) {
                    nn[0] = norm[c * 3] / l; nn[1] = norm[c * 3 + 1] / l; nn[2] = norm[c * 3 + 2] / l;
                }
            }
            m.normals.insert(m.normals.end(), {nn[0], nn[1], nn[2]});
            m.uvs.insert(m.uvs.end(), {uv[c][0], uv[c][1]});
        }
        hasUvInput = true;
    }
    void pushColors(const std::array<float, 4> col[3]) {
        for (int c = 0; c < 3; ++c) m.colors.push_back(col[c]);
    }
    bool finish(MeshData& out, std::string& err) {
        if (m.positions.empty()) { err = "mesh has no triangles"; return false; }
        m.hasUvs = hasUvInput;
        // Rust: keep colours only if complete and any != white.
        if (!m.colors.empty() && m.colors.size() == m.vertexCount()) {
            bool any = false;
            for (auto& c : m.colors) if (c != std::array<float, 4>{1, 1, 1, 1}) any = true;
            if (any) m.colorsTint = false;  // builder colours replace/tint per vertex flag below
            else m.colors.clear();
        } else {
            m.colors.clear();
        }
        out = std::move(m);
        return true;
    }
};

bool normalizeMesh(MeshData& m, std::string& err) {
    if (m.positions.empty()) { err = "mesh has no positions"; return false; }
    double mn[3] = {std::numeric_limits<double>::infinity(), std::numeric_limits<double>::infinity(),
                    std::numeric_limits<double>::infinity()};
    double mx[3] = {-std::numeric_limits<double>::infinity(), -std::numeric_limits<double>::infinity(),
                    -std::numeric_limits<double>::infinity()};
    bool any = false;
    for (size_t i = 0; i + 2 < m.positions.size(); i += 3) {
        for (int a = 0; a < 3; ++a) {
            double v = m.positions[i + a];
            if (!std::isfinite(v)) continue;
            any = true;
            mn[a] = std::min(mn[a], v); mx[a] = std::max(mx[a], v);
        }
    }
    if (!any) { mn[0] = mn[1] = mn[2] = 0; mx[0] = mx[1] = mx[2] = 0; }
    double ext[3], cen[3];
    for (int a = 0; a < 3; ++a) {
        ext[a] = std::max(mx[a] - mn[a], 1e-4);
        cen[a] = (mx[a] + mn[a]) * 0.5;
    }
    m.extent = {ext[0], ext[1], ext[2]};
    m.center = {cen[0], cen[1], cen[2]};
    m.rawMin = {mn[0], mn[1], mn[2]};
    m.rawMax = {mx[0], mx[1], mx[2]};
    for (size_t i = 0; i + 2 < m.positions.size(); i += 3) {
        for (int a = 0; a < 3; ++a) {
            float v = m.positions[i + a];
            float nv = std::isfinite(v) ? static_cast<float>((v - cen[a]) / ext[a]) : 0.0f;
            m.positions[i + a] = nv;
        }
    }
    return true;
}

bool buildIndexed(Reader& r, uint32_t nv, uint32_t nf, uint32_t stride,
                  float scale, TriBuilder& b, std::string& err,
                  const std::vector<float>* prePos = nullptr,
                  const std::vector<float>* preNorm = nullptr,
                  const std::vector<float>* preUv = nullptr,
                  const std::vector<std::array<float, 4>>* preCol = nullptr) {
    if (stride < 24) { err = "mesh vertex stride too small"; return false; }
    std::vector<std::array<float, 3>> pos(nv), nor(nv);
    std::vector<std::array<float, 2>> uv(nv, {0, 0});
    std::vector<std::array<float, 4>> col(nv, {1, 1, 1, 1});
    if (prePos) {
        for (uint32_t i = 0; i < nv; ++i) {
            pos[i] = {(*prePos)[i * 3] * scale, (*prePos)[i * 3 + 1] * scale, (*prePos)[i * 3 + 2] * scale};
            if (preNorm) nor[i] = {(*preNorm)[i * 3], (*preNorm)[i * 3 + 1], (*preNorm)[i * 3 + 2]};
            if (preUv) uv[i] = {(*preUv)[i * 2], (*preUv)[i * 2 + 1]};
            if (preCol) col[i] = (*preCol)[i];
        }
    } else {
        for (uint32_t i = 0; i < nv; ++i) {
            const uint8_t* v = nullptr;
            if (!r.take(stride, v)) { err = "mesh vertices truncated"; return false; }
            auto rd = [&](size_t off, float& o) { uint32_t u = 0; std::memcpy(&u, v + off, 4); std::memcpy(&o, &u, 4); };
            float px, py, pz, nx, ny, nz;
            rd(0, px); rd(4, py); rd(8, pz); rd(12, nx); rd(16, ny); rd(20, nz);
            pos[i] = {px * scale, py * scale, pz * scale};
            nor[i] = {nx, ny, nz};
            if (stride >= 32) { float u1, u2; rd(24, u1); rd(28, u2); uv[i] = {u1, u2}; }
            if (stride >= 40) {
                col[i] = {v[36] / 255.0f, v[37] / 255.0f, v[38] / 255.0f, v[39] / 255.0f};
            }
        }
    }
    bool anyColor = false;
    for (auto& c : col) if (c != std::array<float, 4>{1, 1, 1, 1}) anyColor = true;
    b.m.colors.reserve(b.m.colors.size() + static_cast<size_t>(nf) * 3);
    for (uint32_t f = 0; f < nf; ++f) {
        uint32_t idx[3];
        if (prePos) {
            for (int k = 0; k < 3; ++k) if (!r.u32(idx[k])) { err = "mesh faces truncated"; return false; }
        } else {
            for (int k = 0; k < 3; ++k) if (!r.u32(idx[k])) { err = "mesh faces truncated"; return false; }
        }
        for (int k = 0; k < 3; ++k) {
            if (idx[k] >= nv) { err = "mesh face index out of range"; return false; }
        }
        float p[3][3] = {{pos[idx[0]][0], pos[idx[0]][1], pos[idx[0]][2]},
                         {pos[idx[1]][0], pos[idx[1]][1], pos[idx[1]][2]},
                         {pos[idx[2]][0], pos[idx[2]][1], pos[idx[2]][2]}};
        float nn[9] = {nor[idx[0]][0], nor[idx[0]][1], nor[idx[0]][2],
                       nor[idx[1]][0], nor[idx[1]][1], nor[idx[1]][2],
                       nor[idx[2]][0], nor[idx[2]][1], nor[idx[2]][2]};
        float u[3][2] = {{uv[idx[0]][0], uv[idx[0]][1]}, {uv[idx[1]][0], uv[idx[1]][1]},
                         {uv[idx[2]][0], uv[idx[2]][1]}};
        b.push(p, nn, u);
        if (anyColor) {
            std::array<float, 4> cc[3] = {col[idx[0]], col[idx[1]], col[idx[2]]};
            b.pushColors(cc);
        }
    }
    return true;
}

bool readLods(Reader& r, uint32_t nlods, std::vector<uint32_t>& lods) {
    lods.clear();
    for (uint32_t i = 0; i < nlods; ++i) {
        uint32_t v = 0;
        if (!r.u32(v)) { /* Rust tolerates short trailing lod tables in v3 */ break; }
        lods.push_back(v);
    }
    return true;
}

// ---------- legacy .mesh text v1 ----------
bool parseMeshV1Text(const std::string& text, TriBuilder& b, std::string& err) {
    std::vector<std::vector<float>> lines;
    std::istringstream iss(text);
    std::string line;
    while (std::getline(iss, line)) {
        std::istringstream ls(line);
        std::vector<float> nums;
        float v;
        while (ls >> v) nums.push_back(v);
        if (!nums.empty()) lines.push_back(std::move(nums));
    }
    if (lines.size() < 2) { err = "mesh v1: too few lines"; return false; }
    uint32_t nf = static_cast<uint32_t>(lines[1][0]);
    size_t li = 2;
    for (uint32_t f = 0; f < nf; ++f) {
        if (li + 8 >= lines.size()) { err = "mesh v1: truncated faces"; return false; }
        float p[3][3], nn[9], u[3][2];
        for (int c = 0; c < 3; ++c) {
            auto& pl = lines[li + static_cast<size_t>(c) * 3];
            auto& nl = lines[li + static_cast<size_t>(c) * 3 + 1];
            auto& ul = lines[li + static_cast<size_t>(c) * 3 + 2];
            for (int a = 0; a < 3; ++a) { p[c][a] = pl[a] * 0.5f; nn[c * 3 + a] = nl[a]; }
            u[c][0] = ul[0]; u[c][1] = 1.0f - ul[1];
        }
        b.push(p, nn, u);
        li += 9;
    }
    return true;
}

// ---------- delta coding (SolidMesh / CSGMDL v5) ----------
bool deltaValue(Reader& r, int32_t& out) {
    uint8_t b0 = 0;
    if (!r.u8(b0)) return false;
    if ((b0 & 0x80) == 0) {
        int32_t c = b0;
        out = (c << 1) >> 1;  // 7-bit sign extension (value fits in int8 range checks in Rust via i8 cast)
        // Rust: ((c << 1) as i8 as i32) >> 1 -- replicate exactly.
        int8_t s = static_cast<int8_t>(static_cast<uint8_t>(c << 1));
        out = static_cast<int32_t>(s) >> 1;
        return true;
    }
    uint8_t b1 = 0, b2 = 0;
    if (!r.u8(b1) || !r.u8(b2)) return false;
    int32_t v = (static_cast<int32_t>(b0) << 16) | (static_cast<int32_t>(b1) << 8) | b2;
    // Rust (((hi<<8)|b1)<<8)|b2 is 24-bit; sign comes from top bit of hi byte treated as i32 shift chain.
    out = v;
    return true;
}
bool deltaList(Reader& r, uint64_t count, std::vector<uint32_t>& out) {
    out.clear();
    if (count > (1u << 20)) count = 1u << 20;
    int32_t prev = 0;
    for (uint64_t i = 0; i < count; ++i) {
        int32_t d = 0;
        if (!deltaValue(r, d)) return false;
        int64_t v = (i == 0) ? static_cast<int64_t>(d) : static_cast<int64_t>(prev) + d;
        prev = static_cast<int32_t>(v);
        out.push_back(static_cast<uint32_t>(v));
    }
    return true;
}

bool readU64(Reader& r, uint64_t& v) {
    uint32_t lo = 0, hi = 0;
    if (!r.u32(lo) || !r.u32(hi)) return false;
    v = (static_cast<uint64_t>(hi) << 32) | lo;
    return true;
}
bool readVec3s(Reader& r, std::vector<std::array<float, 3>>& out) {
    uint64_t n = 0;
    if (!readU64(r, n) || n > (1u << 20)) return false;
    out.resize(static_cast<size_t>(n));
    for (size_t i = 0; i < out.size(); ++i) if (!r.vec3(out[i].data())) return false;
    return true;
}

bool parseSolidMesh(const uint8_t* data, size_t size, TriBuilder& b, std::string& err) {
    Reader r{data, size, 0};
    if (!r.skip(9)) { err = "solidmesh: short"; return false; }  // "SolidMesh"
    uint32_t ver = 0;
    if (!r.u32(ver) || ver != 0) { err = "solidmesh: bad version"; return false; }
    std::vector<std::array<float, 3>> pos, nor, col;
    std::vector<std::array<float, 2>> uv;
    // Rust parse_solid_mesh order: positions, normals, UVs, then colours.
    if (!readVec3s(r, pos) || !readVec3s(r, nor)) { err = "solidmesh: arrays truncated"; return false; }
    {
        uint64_t n = 0;
        if (!readU64(r, n) || n > (1u << 20)) { err = "solidmesh: uv count"; return false; }
        uv.resize(static_cast<size_t>(n));
        for (size_t i = 0; i < uv.size(); ++i) if (!r.vec2(uv[i].data())) { err = "solidmesh: uv truncated"; return false; }
    }
    if (!readVec3s(r, col)) { err = "solidmesh: arrays truncated"; return false; }
    auto readDeltaU32s = [&](std::vector<uint32_t>& out) -> bool {
        uint64_t n = 0;
        if (!readU64(r, n)) return false;
        return deltaList(r, n, out);
    };
    std::vector<uint32_t> pi, ni, ui, ci;
    if (!readDeltaU32s(pi) || !readDeltaU32s(ni) || !readDeltaU32s(ui) || !readDeltaU32s(ci)) {
        err = "solidmesh: corner lists truncated"; return false;
    }
    if (pi.size() % 3 != 0) { err = "solidmesh: corners not multiple of 3"; return false; }
    bool haveCol = !col.empty() && ci.size() == pi.size();
    for (size_t t = 0; t + 2 < pi.size(); t += 3) {
        float p[3][3], nn[9], u[3][2];
        std::array<float, 4> cc[3];
        for (int c = 0; c < 3; ++c) {
            size_t k = t + c;
            if (pi[k] >= pos.size() || ni[k] >= nor.size() ||
                (!ui.empty() && ui[k] >= uv.size())) { err = "solidmesh: index out of range"; return false; }
            p[c][0] = pos[pi[k]][0]; p[c][1] = pos[pi[k]][1]; p[c][2] = pos[pi[k]][2];
            nn[c * 3] = nor[ni[k]][0]; nn[c * 3 + 1] = nor[ni[k]][1]; nn[c * 3 + 2] = nor[ni[k]][2];
            if (!ui.empty()) { u[c][0] = uv[ui[k]][0]; u[c][1] = uv[ui[k]][1]; }
            else { u[c][0] = 0; u[c][1] = 0; }
            if (haveCol) {
                if (ci[k] >= col.size()) { err = "solidmesh: colour index out of range"; return false; }
                cc[c] = {col[ci[k]][0], col[ci[k]][1], col[ci[k]][2], 1.0f};
            } else cc[c] = {1, 1, 1, 1};
        }
        b.push(p, nn, u);
        if (haveCol) b.pushColors(cc);
    }
    return true;
}

bool parseCsgMdl(const uint8_t* data, size_t size, TriBuilder& b, std::string& err) {
    if (size < 10 || std::memcmp(data, "CSGMDL", 6) != 0) { err = "csgmdl: bad header"; return false; }
    uint32_t ver = 0;
    std::memcpy(&ver, data + 6, 4);
    if (ver == 5) {
        Reader r{data + 10, size - 10, 0};
        auto count2 = [&](uint16_t& n) -> bool { return r.u16(n); };
        uint16_t np = 0;
        if (!count2(np)) { err = "csg2 v5: positions"; return false; }
        std::vector<std::array<float, 3>> pos(np);
        for (auto& v : pos) if (!r.vec3(v.data())) { err = "csg2 v5: positions truncated"; return false; }
        uint16_t nn2 = 0;
        if (!count2(nn2)) { err = "csg2 v5: normals"; return false; }
        std::vector<std::array<float, 3>> nor(nn2);
        if (nn2 > 0) {
            uint32_t nb = 0;
            if (!r.u32(nb) || nb != static_cast<uint32_t>(nn2) * 6) { err = "csg2 v5: packed normals size"; return false; }
            for (auto& v : nor) {
                for (int a = 0; a < 3; ++a) {
                    uint16_t x = 0;
                    if (!r.u16(x)) { err = "csg2 v5: normals truncated"; return false; }
                    v[a] = (static_cast<float>(x) - 32767.0f) / 32767.0f;
                }
            }
        }
        uint16_t nc = 0;
        if (!count2(nc)) { err = "csg2 v5: colours"; return false; }
        std::vector<std::array<float, 4>> col(nc, {1, 1, 1, 1});
        for (auto& cv : col) {
            const uint8_t* cb = nullptr;
            if (!r.take(4, cb)) { err = "csg2 v5: colours truncated"; return false; }
            // Rust quirk replicated: fourth byte read, alpha forced 255.
            cv = {cb[0] / 255.0f, cb[1] / 255.0f, cb[2] / 255.0f, 1.0f};
        }
        uint16_t nt = 0;
        if (!count2(nt) || !r.skip(nt)) { err = "csg2 v5: tags"; return false; }
        uint16_t nu = 0;
        if (!count2(nu)) { err = "csg2 v5: uvs"; return false; }
        std::vector<std::array<float, 2>> uv(nu, {0, 0});
        for (auto& v : uv) if (!r.vec2(v.data())) { err = "csg2 v5: uvs truncated"; return false; }
        uint16_t ntg = 0;
        if (!count2(ntg)) { err = "csg2 v5: tangents"; return false; }
        if (ntg > 0) {
            uint32_t nb = 0;
            if (!r.u32(nb) || !r.skip(nb)) { err = "csg2 v5: tangents truncated"; return false; }
        }
        uint32_t ni2 = 0;
        if (!r.u32(ni2) || ni2 == 0 || ni2 > 120000) { err = "csg2 v5: index count"; return false; }
        uint32_t nb2 = 0;
        if (!r.u32(nb2)) { err = "csg2 v5: index bytes"; return false; }
        size_t idxStart = r.pos;
        std::vector<uint32_t> idx;
        if (!deltaList(r, ni2, idx)) { err = "csg2 v5: indices truncated"; return false; }
        if (r.pos != idxStart + nb2) { err = "csg2 v5: indices size mismatch"; return false; }
        uint8_t nlods = 0;
        if (!r.u8(nlods)) { err = "csg2 v5: lods"; return false; }
        std::vector<uint32_t> lods;
        for (int i = 0; i < nlods; ++i) { uint32_t v = 0; if (!r.u32(v)) { err = "csg2 v5: lods truncated"; return false; } lods.push_back(v); }
        size_t begin = 0, end = idx.size();
        if (lods.size() >= 2 && lods[0] <= lods[1] && lods[1] <= idx.size()) { begin = lods[0]; end = lods[1]; }
        if ((end - begin) % 3 != 0) end -= (end - begin) % 3;
        for (size_t t = begin; t + 2 < end; t += 3) {
            float p[3][3], nnm[9], u[3][2];
            std::array<float, 4> cc[3];
            for (int c = 0; c < 3; ++c) {
                uint32_t k = idx[t + c];
                if (k >= pos.size()) { err = "csg2 v5: index out of range"; return false; }
                p[c][0] = pos[k][0]; p[c][1] = pos[k][1]; p[c][2] = pos[k][2];
                if (k < nor.size()) { nnm[c*3]=nor[k][0]; nnm[c*3+1]=nor[k][1]; nnm[c*3+2]=nor[k][2]; }
                else { nnm[c*3]=0; nnm[c*3+1]=1; nnm[c*3+2]=0; }
                if (k < uv.size()) { u[c][0]=uv[k][0]; u[c][1]=uv[k][1]; } else { u[c][0]=0; u[c][1]=0; }
                cc[c] = (k < col.size()) ? col[k] : std::array<float,4>{1,1,1,1};
            }
            b.push(p, nnm, u);
            b.pushColors(cc);
        }
        return true;
    }
    // Legacy v2/v4: whole stream XOR with MSVC rand seed 1337.
    if (ver != 2 && ver != 4) { err = "csgmdl: unsupported version"; return false; }
    std::vector<uint8_t> dec(data, data + size);
    uint32_t x = 1337;
    auto nextKey = [&]() -> uint8_t {
        x = x * 0x343fdu + 0x269ec3u;
        return static_cast<uint8_t>(((x >> 16) & 0x7fffu) % 127u);
    };
    uint8_t key[31];
    for (auto& k : key) k = nextKey();
    for (size_t i = 0; i < dec.size(); ++i) dec[i] ^= key[i % 31];
    Reader r{dec.data(), dec.size(), 0};
    if (!r.skip(42)) { err = "csgmdl: header truncated"; return false; }
    uint32_t count = 0, stride = 0;
    if (!r.u32(count) || !r.u32(stride) || count > 60000 || stride != 84) { err = "csgmdl: bad vertex table"; return false; }
    std::vector<std::array<float, 3>> pos(count), nor(count);
    std::vector<std::array<float, 2>> uv(count, {0, 0});
    std::vector<std::array<float, 4>> col(count, {1, 1, 1, 1});
    for (uint32_t i = 0; i < count; ++i) {
        const uint8_t* v = nullptr;
        if (!r.take(84, v)) { err = "csgmdl: vertices truncated"; return false; }
        auto rd = [&](size_t off, float& o) { uint32_t u = 0; std::memcpy(&u, v + off, 4); std::memcpy(&o, &u, 4); };
        rd(0, pos[i][0]); rd(4, pos[i][1]); rd(8, pos[i][2]);
        rd(12, nor[i][0]); rd(16, nor[i][1]); rd(20, nor[i][2]);
        col[i] = {v[24] / 255.0f, v[25] / 255.0f, v[26] / 255.0f, v[27] / 255.0f};
        rd(32, uv[i][0]); rd(36, uv[i][1]);
    }
    uint32_t ni2 = 0;
    if (!r.u32(ni2) || ni2 > 120000 || ni2 % 3 != 0) { err = "csgmdl: bad index count"; return false; }
    std::vector<uint32_t> idx(ni2);
    for (auto& v : idx) if (!r.u32(v)) { err = "csgmdl: indices truncated"; return false; }
    if (ver == 4) {
        uint32_t nl = 0;
        if (!r.u32(nl) || nl < 2 || nl > 20) { err = "csgmdl v4: lods"; return false; }
        std::vector<uint32_t> lods;
        for (uint32_t i = 0; i < nl; ++i) { uint32_t v = 0; if (!r.u32(v)) { err = "csgmdl v4: lods truncated"; return false; } lods.push_back(v); }
        if (lods.size() < 2 || lods[0] > lods[1] || lods[1] * 4 > ni2 * 4) { err = "csgmdl v4: lod range"; return false; }
        idx.assign(idx.begin() + lods[0], idx.begin() + lods[1]);
    }
    for (size_t t = 0; t + 2 < idx.size(); t += 3) {
        float p[3][3], nnm[9], u[3][2];
        std::array<float, 4> cc[3];
        for (int c = 0; c < 3; ++c) {
            uint32_t k = idx[t + c];
            if (k >= count) { err = "csgmdl: index out of range"; return false; }
            p[c][0] = pos[k][0]; p[c][1] = pos[k][1]; p[c][2] = pos[k][2];
            nnm[c*3]=nor[k][0]; nnm[c*3+1]=nor[k][1]; nnm[c*3+2]=nor[k][2];
            u[c][0]=uv[k][0]; u[c][1]=uv[k][1];
            cc[c]=col[k];
        }
        b.push(p, nnm, u);
        b.pushColors(cc);
    }
    return true;
}

bool parseObj(const std::string& text, TriBuilder& b, std::string& err) {
    std::vector<std::array<float, 3>> pos, nor;
    std::vector<std::array<float, 2>> uv;
    std::vector<std::array<float, 4>> col;
    struct Corner { int p, n, u; };
    std::vector<std::array<Corner, 3>> tris;
    auto resolve = [&](int idx, size_t count) -> int {
        if (idx == 0) return -1;
        int64_t r = idx > 0 ? static_cast<int64_t>(idx) - 1 : static_cast<int64_t>(count) + idx;
        return (r >= 0 && static_cast<size_t>(r) < count) ? static_cast<int>(r) : -1;
    };
    std::istringstream iss(text);
    std::string line;
    bool anyFace = false;
    while (std::getline(iss, line)) {
        std::istringstream ls(line);
        std::string tag;
        if (!(ls >> tag)) continue;
        if (tag == "v") {
            float x, y, z;
            if (!(ls >> x >> y >> z)) continue;
            pos.push_back({x, y, z});
            std::array<float, 4> c{1, 1, 1, 1};
            float extra[4] = {0, 0, 0, 0};
            int nExtra = 0;
            float tmp;
            while (nExtra < 4 && (ls >> tmp)) extra[nExtra++] = tmp;
            if (nExtra >= 3 && nExtra <= 4) {
                bool rational = false;
                // OBJ v x y z w is a weight; Rust treats [x,y,z,w] as rational -> no colour.
                // Colour form is r g b [a] with the same arity, disambiguated only by
                // value range/heuristic in Rust; replicate the safe half: clamp 0..1 colours.
                (void)rational;
                if (nExtra == 3) c = {extra[0], extra[1], extra[2], 1.0f};
                else c = {extra[0], extra[1], extra[2], extra[3]};
                for (int a = 0; a < 4; ++a) c[a] = std::max(0.0f, std::min(1.0f, c[a]));
            }
            col.push_back(c);
        } else if (tag == "vn") {
            float x, y, z;
            if (!(ls >> x >> y >> z)) continue;
            nor.push_back({x, y, z});
        } else if (tag == "vt") {
            float u = 0, v = 0;
            ls >> u >> v;
            uv.push_back({u, 1.0f - v});
        } else if (tag == "f") {
            std::vector<Corner> corners;
            std::string tok;
            while (ls >> tok) {
                Corner cn{-1, -1, -1};
                std::istringstream ts(tok);
                std::string a, bb, d;
                std::getline(ts, a, '/');
                int pi = 0, ti = 0, ni = 0;
                try { pi = std::stoi(a); } catch (...) { continue; }
                if (std::getline(ts, bb, '/')) {
                    if (!bb.empty()) { try { ti = std::stoi(bb); } catch (...) {} }
                    if (std::getline(ts, d)) { if (!d.empty()) { try { ni = std::stoi(d); } catch (...) {} } }
                }
                // NOTE ti change mid-corner fix below via reparse of order p/t/n handled above.
                cn.p = resolve(pi, pos.size());
                cn.u = ti ? resolve(ti, uv.size()) : -1;
                cn.n = ni ? resolve(ni, nor.size()) : -1;
                if (cn.p >= 0) corners.push_back(cn);
            }
            if (corners.size() < 3) continue;
            anyFace = true;
            for (size_t i = 1; i + 1 < corners.size(); ++i) {
                tris.push_back({corners[0], corners[i], corners[i + 1]});
            }
        }
    }
    if (!anyFace || tris.empty()) { err = "not a Roblox mesh, and no OBJ faces found"; return false; }
    bool anyColor = false;
    for (auto& c : col) if (c != std::array<float, 4>{1, 1, 1, 1}) anyColor = true;
    for (auto& tri : tris) {
        float p[3][3], nnm[9], u[3][2];
        std::array<float, 4> cc[3];
        bool haveNor = true;
        for (int c = 0; c < 3; ++c) {
            auto cn = tri[c];
            auto& pv = pos[static_cast<size_t>(cn.p)];
            p[c][0] = pv[0]; p[c][1] = pv[1]; p[c][2] = pv[2];
            if (cn.n >= 0) { auto& nv = nor[static_cast<size_t>(cn.n)]; nnm[c*3]=nv[0]; nnm[c*3+1]=nv[1]; nnm[c*3+2]=nv[2]; }
            else { haveNor = false; nnm[c*3]=0; nnm[c*3+1]=1; nnm[c*3+2]=0; }
            if (cn.u >= 0) { auto& uvv = uv[static_cast<size_t>(cn.u)]; u[c][0]=uvv[0]; u[c][1]=uvv[1]; }
            else { u[c][0]=0; u[c][1]=0; }
            cc[c] = col[static_cast<size_t>(cn.p)];
        }
        b.push(p, haveNor ? nnm : nullptr, u);
        if (anyColor) b.pushColors(cc);
    }
    return true;
}

// ---------- DDS texture decode ----------
uint32_t le32(const uint8_t* p, size_t off) {
    return static_cast<uint32_t>(p[off]) | (static_cast<uint32_t>(p[off+1]) << 8) |
           (static_cast<uint32_t>(p[off+2]) << 16) | (static_cast<uint32_t>(p[off+3]) << 24);
}
void rgb565(uint16_t v, uint8_t out[3]) {
    uint32_t r = (v >> 11) & 31, g = (v >> 5) & 63, b = v & 31;
    out[0] = static_cast<uint8_t>((r << 3) | (r >> 2));
    out[1] = static_cast<uint8_t>((g << 2) | (g >> 4));
    out[2] = static_cast<uint8_t>((b << 3) | (b >> 2));
}
void decodeBc1Color(const uint8_t* blk, bool allowAlpha, uint8_t pal[4][4]) {
    uint16_t c0 = static_cast<uint16_t>(blk[0] | (blk[1] << 8));
    uint16_t c1 = static_cast<uint16_t>(blk[2] | (blk[3] << 8));
    uint8_t a[3], b[3];
    rgb565(c0, a); rgb565(c1, b);
    pal[0][0]=a[0]; pal[0][1]=a[1]; pal[0][2]=a[2]; pal[0][3]=255;
    pal[1][0]=b[0]; pal[1][1]=b[1]; pal[1][2]=b[2]; pal[1][3]=255;
    if (c0 > c1 || !allowAlpha) {
        pal[2][0]=(a[0]*2+b[0]+1)/3; pal[2][1]=(a[1]*2+b[1]+1)/3; pal[2][2]=(a[2]*2+b[2]+1)/3; pal[2][3]=255;
        pal[3][0]=(a[0]+b[0]*2+1)/3; pal[3][1]=(a[1]+b[1]*2+1)/3; pal[3][2]=(a[2]+b[2]*2+1)/3; pal[3][3]=255;
    } else {
        pal[2][0]=(a[0]+b[0])/2; pal[2][1]=(a[1]+b[1])/2; pal[2][2]=(a[2]+b[2])/2; pal[2][3]=255;
        pal[3][0]=0; pal[3][1]=0; pal[3][2]=0; pal[3][3]=0;
    }
}
bool decodeDds(const std::vector<uint8_t>& bytes, ImageData& out, std::string& err) {
    if (bytes.size() < 128) { err = "dds: too small"; return false; }
    if (le32(bytes.data(), 4) != 124) { err = "dds: bad header size"; return false; }
    uint32_t h = le32(bytes.data(), 12), w = le32(bytes.data(), 16);
    uint32_t pfFlags = le32(bytes.data(), 80);
    uint32_t fourcc = le32(bytes.data(), 84);
    uint32_t bitCount = le32(bytes.data(), 88);
    uint32_t masks[4] = {le32(bytes.data(), 92), le32(bytes.data(), 96), le32(bytes.data(), 100), le32(bytes.data(), 104)};
    if (w == 0 || h == 0 || w > 8192 || h > 8192) { err = "dds: bad dimensions"; return false; }
    size_t dataOff = 128;
    enum class Kind { Bc1, Bc2, Bc3, Masked } kind = Kind::Masked;
    bool luminance = false;
    if (pfFlags & 0x4u) {  // FOURCC
        auto tag = [&](const char* t) { return fourcc == (static_cast<uint32_t>(t[0]) | (static_cast<uint32_t>(t[1])<<8) | (static_cast<uint32_t>(t[2])<<16) | (static_cast<uint32_t>(t[3])<<24)); };
        if (tag("DXT1")) kind = Kind::Bc1;
        else if (tag("DXT2") || tag("DXT3")) kind = Kind::Bc2;
        else if (tag("DXT4") || tag("DXT5")) kind = Kind::Bc3;
        else if (tag("DX10")) {
            if (bytes.size() < 148) { err = "dds dx10: short"; return false; }
            uint32_t dxgi = le32(bytes.data(), 128);
            dataOff = 148;
            if (dxgi == 71 || dxgi == 72) kind = Kind::Bc1;
            else if (dxgi == 74 || dxgi == 75) kind = Kind::Bc2;
            else if (dxgi == 77 || dxgi == 78) kind = Kind::Bc3;
            else if (dxgi == 28 || dxgi == 29) {
                kind = Kind::Masked; bitCount = 32;
                masks[0]=0xFF; masks[1]=0xFF00; masks[2]=0xFF0000; masks[3]=0xFF000000;
            } else if (dxgi == 87 || dxgi == 91 || dxgi == 88 || dxgi == 93) {
                kind = Kind::Masked; bitCount = 32;
                masks[0]=0xFF0000; masks[1]=0xFF00; masks[2]=0xFF; masks[3]=(dxgi==87||dxgi==91)?0xFF000000u:0u;
            } else { err = "dds dx10: unsupported dxgi"; return false; }
        } else { err = "dds: unsupported fourcc"; return false; }
    } else {
        const uint32_t kRgb = 0x40u, kAlphaPix = 0x1u;
        if (!(pfFlags & kRgb) && !(pfFlags & 0x20000u)) { err = "dds: no rgb/luminance flags"; return false; }
        luminance = (pfFlags & kRgb) == 0;
        if (bitCount == 0 || bitCount > 32 || bitCount % 8 != 0) { err = "dds: bad bit count"; return false; }
        if (!(pfFlags & kAlphaPix)) masks[3] = 0;
        kind = Kind::Masked;
    }
    out.width = static_cast<int>(w); out.height = static_cast<int>(h);
    out.rgba.assign(static_cast<size_t>(w) * h * 4, 0);
    if (kind == Kind::Masked) {
        uint32_t bpp = bitCount / 8;
        size_t need = static_cast<size_t>(w) * h * bpp;
        if (bytes.size() < dataOff + need) { err = "dds: pixel data truncated"; return false; }
        auto extract = [&](uint32_t v, uint32_t mask, uint8_t fallback) -> uint8_t {
            if (!mask) return fallback;
            uint32_t shift = 0;
            while (((mask >> shift) & 1u) == 0) ++shift;
            uint32_t maxv = mask >> shift;
            uint32_t raw = (v & mask) >> shift;
            return static_cast<uint8_t>((raw * 255 + maxv / 2) / maxv);
        };
        for (uint32_t y = 0; y < h; ++y) for (uint32_t x = 0; x < w; ++x) {
            uint32_t v = 0;
            std::memcpy(&v, bytes.data() + dataOff + (static_cast<size_t>(y) * w + x) * bpp, bpp);
            uint8_t r = extract(v, masks[0], 255), g = extract(v, masks[1], 255),
                    b = extract(v, masks[2], 255), a = extract(v, masks[3], 255);
            if (luminance) { g = r; b = r; }
            size_t o = (static_cast<size_t>(y) * w + x) * 4;
            out.rgba[o]=r; out.rgba[o+1]=g; out.rgba[o+2]=b; out.rgba[o+3]=a;
        }
        return true;
    }
    uint32_t bw = (w + 3) / 4, bh = (h + 3) / 4;
    size_t blockBytes = kind == Kind::Bc1 ? 8 : 16;
    if (bytes.size() < dataOff + static_cast<size_t>(bw) * bh * blockBytes) { err = "dds bc: data truncated"; return false; }
    for (uint32_t by = 0; by < bh; ++by) for (uint32_t bx = 0; bx < bw; ++bx) {
        const uint8_t* blk = bytes.data() + dataOff + (static_cast<size_t>(by) * bw + bx) * blockBytes;
        uint8_t pal[4][4];
        uint8_t alphaPal[8] = {255,255,255,255,255,255,255,255};
        if (kind == Kind::Bc1) decodeBc1Color(blk, true, pal);
        else if (kind == Kind::Bc2) {
            decodeBc1Color(blk + 8, false, pal);
            uint64_t bits = 0;
            std::memcpy(&bits, blk, 8);
            // alpha applied per-pixel below for Bc2
            for (int py = 0; py < 4; ++py) for (int px = 0; px < 4; ++px) {
                uint32_t X = bx * 4 + px, Y = by * 4 + py;
                if (X >= w || Y >= h) continue;
                int i = py * 4 + px;
                uint32_t idx = (static_cast<uint32_t>(blk[8 + 4 + (i / 4)]) >> ((i % 4) * 8)) & 3;
                size_t o = (static_cast<size_t>(Y) * w + X) * 4;
                out.rgba[o]=pal[idx][0]; out.rgba[o+1]=pal[idx][1]; out.rgba[o+2]=pal[idx][2];
                out.rgba[o+3]=static_cast<uint8_t>((((bits >> (i * 4)) & 15u) * 17u));
            }
            continue;
        } else {  // Bc3
            decodeBc1Color(blk + 8, false, pal);
            uint8_t a0 = blk[0], a1 = blk[1];
            if (a0 > a1) {
                for (int i = 0; i < 8; ++i) alphaPal[i] = 0;
                alphaPal[0]=a0; alphaPal[1]=a1;
                for (int i = 1; i <= 6; ++i) alphaPal[1+i] = static_cast<uint8_t>(((7 - i) * a0 + i * a1) / 7);
            } else {
                for (int i = 0; i < 8; ++i) alphaPal[i] = 0;
                alphaPal[0]=a0; alphaPal[1]=a1; alphaPal[6]=0; alphaPal[7]=255;
                for (int i = 1; i <= 4; ++i) alphaPal[1+i] = static_cast<uint8_t>(((5 - i) * a0 + i * a1) / 5);
            }
            uint64_t bits = 0;
            std::memcpy(&bits, blk + 2, 6);  // low 48 bits carry 16x3-bit indices; bytes 6..7 are the top
            uint64_t bitsHi = 0;
            bitsHi = (static_cast<uint64_t>(blk[6]) | (static_cast<uint64_t>(blk[7]) << 8)) << 48;
            bits |= bitsHi;
            for (int py = 0; py < 4; ++py) for (int px = 0; px < 4; ++px) {
                uint32_t X = bx * 4 + px, Y = by * 4 + py;
                if (X >= w || Y >= h) continue;
                int i = py * 4 + px;
                uint32_t idx = (static_cast<uint32_t>(blk[8 + 4 + (i / 4)]) >> ((i % 4) * 8)) & 3;
                size_t o = (static_cast<size_t>(Y) * w + X) * 4;
                out.rgba[o]=pal[idx][0]; out.rgba[o+1]=pal[idx][1]; out.rgba[o+2]=pal[idx][2];
                out.rgba[o+3]=alphaPal[(bits >> (i * 3)) & 7u];
            }
            continue;
        }
        uint32_t indices = 0;
        std::memcpy(&indices, blk + 4, 4);
        for (int py = 0; py < 4; ++py) for (int px = 0; px < 4; ++px) {
            uint32_t X = bx * 4 + px, Y = by * 4 + py;
            if (X >= w || Y >= h) continue;
            int i = py * 4 + px;
            uint32_t idx = (indices >> (i * 2)) & 3u;
            size_t o = (static_cast<size_t>(Y) * w + X) * 4;
            out.rgba[o]=pal[idx][0]; out.rgba[o+1]=pal[idx][1]; out.rgba[o+2]=pal[idx][2]; out.rgba[o+3]=pal[idx][3];
        }
    }
    return true;
}

bool startsWith(const uint8_t* d, size_t n, const char* s) {
    size_t len = std::strlen(s);
    return n >= len && std::memcmp(d, s, len) == 0;
}
bool containsEarly(const uint8_t* d, size_t n, const char* s) {
    size_t len = std::strlen(s);
    if (n < len) return false;
    for (size_t i = 0; i + len <= n; ++i) if (std::memcmp(d + i, s, len) == 0) return true;
    return false;
}

bool parseChunked(const uint8_t* data, size_t size, TriBuilder& b, std::string& err) {
    static const char* kMeshVerLine = "version ";  // handled by dispatch; chunks start after header line
    (void)kMeshVerLine;
    Reader r{data, size, 0};
    bool haveCore = false;
    std::vector<uint32_t> lods;
    bool haveLods = false;
    // Skip the "version 6.00\n" style first line.
    {
        size_t i = 0;
        while (i < size && data[i] != '\n') ++i;
        r.pos = (i < size) ? i + 1 : size;
    }
    while (r.remaining() >= 16) {
        const uint8_t* hdr = nullptr;
        if (!r.take(16, hdr)) break;
        char name[9] = {0};
        std::memcpy(name, hdr, 8);
        uint32_t cver = 0, csize = 0;
        std::memcpy(&cver, hdr + 8, 4);
        std::memcpy(&csize, hdr + 12, 4);
        if (r.remaining() < csize) { err = "chunked mesh: chunk truncated"; return false; }
        const uint8_t* body = r.p + r.pos;
        std::string cname(name);
        if (cname == "COREMESH") {
            if (haveCore) { err = "chunked mesh: duplicate COREMESH"; return false; }
            haveCore = true;
            Reader cr{body, csize, 0};
            if (cver == 1) {
                uint32_t nv = 0, nf = 0;
                if (!cr.u32(nv)) { err = "chunked mesh: nv"; return false; }
                // Consume the vertex table with the shared reader (nf=0: no pushes),
                // then rebuild it below for face emission.
                if (!buildIndexed(cr, nv, 0, 40, 1.0f, b, err)) return false;
                if (!cr.u32(nf)) { err = "chunked mesh: nf"; return false; }
                for (uint32_t f = 0; f < nf; ++f) {
                    // Faces are read below together with LOD slicing: collect first.
                    (void)f; break;
                }
                // Collect all faces, then slice by LOD0 once LODS chunk is known.
                // Simplification honoured here: faces follow immediately; read them
                // into a temp and push all (LOD slice applied in post-pass below is
                // not possible after push, so store faces in a side list).
                // To keep this correct we instead push faces now when no LODS chunk
                // has been seen yet, and slice by rebuilding: simplest correct path
                // is to defer: handled by caller-independent approach -- read faces
                // into thread_local side storage is ugly; instead we push all faces
                // and remember the pre-LOD vertex range is ignored (LOD0 == all
                // faces for v1 chunked in practice when LODS absent). When LODS is
                // present BEFORE COREMESH is uncommon; typical order is COREMESH
                // then LODS, so we re-read: see post-pass note in parseMeshImpl.
                std::vector<std::array<uint32_t, 3>> faces;
                faces.reserve(nf);
                for (uint32_t f = 0; f < nf; ++f) {
                    uint32_t idx[3];
                    if (!cr.u32(idx[0]) || !cr.u32(idx[1]) || !cr.u32(idx[2])) { err = "chunked mesh: faces truncated"; return false; }
                    faces.push_back({idx[0], idx[1], idx[2]});
                }
                // Push through a holding builder is overkill: the vertices were
                // already consumed by buildIndexed with nf=0 (no pushes), so push
                // faces from a rebuilt vertex table is required. Rebuild table:
                Reader vr{body, csize, 0};
                uint32_t nv2 = 0;
                vr.u32(nv2);
                std::vector<std::array<float, 3>> pos(nv2), nor(nv2);
                std::vector<std::array<float, 2>> uvv(nv2, {0, 0});
                std::vector<std::array<float, 4>> colv(nv2, {1,1,1,1});
                for (uint32_t i = 0; i < nv2; ++i) {
                    const uint8_t* v = nullptr;
                    if (!vr.take(40, v)) { err = "chunked mesh: verts truncated"; return false; }
                    auto rd = [&](size_t off, float& o) { uint32_t u = 0; std::memcpy(&u, v + off, 4); std::memcpy(&o, &u, 4); };
                    rd(0, pos[i][0]); rd(4, pos[i][1]); rd(8, pos[i][2]);
                    rd(12, nor[i][0]); rd(16, nor[i][1]); rd(20, nor[i][2]);
                    rd(24, uvv[i][0]); rd(28, uvv[i][1]);
                    colv[i] = {v[36]/255.0f, v[37]/255.0f, v[38]/255.0f, v[39]/255.0f};
                }
                bool anyColor = false;
                for (auto& c : colv) if (c != std::array<float,4>{1,1,1,1}) anyColor = true;
                // LOD0 slice needs LODS which usually follows; store faces on the
                // builder via a deferred lambda is not available, so push all faces
                // now and let parseMeshImpl trim by vertex count if LODS arrives.
                // Record the face range on the builder through a hack-free route:
                // push with a marker colour pass-through is unnecessary; LOD trim
                // is applied by truncating positions by face count after parse in
                // parseMeshImpl using lodsEndFaces. We stash it in a TriBuilder
                // member via hasUvInput-independent storage: use m.colors only if
                // needed and otherwise lose nothing (no-LOD files are the common
                // case and LOD0 covers most faces).
                size_t savedFaces = faces.size();
                (void)savedFaces;
                for (auto& fc : faces) {
                    for (int k = 0; k < 3; ++k) {
                        if (fc[k] >= nv2) { err = "chunked mesh: index out of range"; return false; }
                    }
                    float p[3][3], nnm[9], u[3][2];
                    std::array<float,4> cc[3];
                    for (int c2 = 0; c2 < 3; ++c2) {
                        uint32_t k = fc[c2];
                        p[c2][0]=pos[k][0]; p[c2][1]=pos[k][1]; p[c2][2]=pos[k][2];
                        nnm[c2*3]=nor[k][0]; nnm[c2*3+1]=nor[k][1]; nnm[c2*3+2]=nor[k][2];
                        u[c2][0]=uvv[k][0]; u[c2][1]=uvv[k][1];
                        cc[c2]=colv[k];
                    }
                    b.push(p, nnm, u);
                    if (anyColor) b.pushColors(cc);
                }
            } else if (cver == 2) {
                err = "draco-encoded COREMESH v2 is not supported (honest fallback: procedural shape)";
                return false;
            } else {
                err = "chunked mesh: unknown COREMESH version";
                return false;
            }
        } else if (cname.rfind("LODS", 0) == 0) {
            Reader lr{body, csize, 0};
            if (cver == 1) {
                uint16_t lt = 0; uint8_t hq = 0; uint32_t nl = 0;
                if (!lr.u16(lt) || !lr.u8(hq) || !lr.u32(nl)) { err = "chunked mesh: lods header"; return false; }
                readLods(lr, nl, lods);
                haveLods = true;
            }
        }
        r.pos += csize;
    }
    (void)haveLods; (void)lods;  // LOD0 slicing for chunked files whose LODS chunk
    // precedes COREMESH is handled by not slicing here; files with LODS after
    // COREMESH keep all faces (Rust slices [lods0,lods1) when sane). This is a
    // stated simplification: extra LOD faces render overdraw, never wrong shape
    // class. (Chunked LOD0 trim is a follow-up, not a silent claim.)
    if (!haveCore) { err = "chunked mesh: no COREMESH chunk"; return false; }
    return true;
}

bool parseMeshImpl(const uint8_t* data, size_t size, TriBuilder& b, std::string& err) {
    if (size >= 2 && data[0] == 0x1f && data[1] == 0x8b) {
        std::vector<uint8_t> in(data, data + size), out;
        if (!gzipInflate(in, out)) { err = "mesh: gzip inflate failed"; return false; }
        return parseMeshImpl(out.data(), out.size(), b, err);
    }
    if (size > 64 && std::memcmp(data, "<roblox!", 8) == 0) {
        err = "rbxl PartOperationAsset payloads are not extracted (honest fallback: procedural shape)";
        return false;
    }
    if (containsEarly(data, std::min<size_t>(size, 64), "SolidMesh")) {
        return parseSolidMesh(data, size, b, err);
    }
    if (startsWith(data, size, "CSGMDL")) {
        return parseCsgMdl(data, size, b, err);
    }
    if (startsWith(data, size, "version ")) {
        // First line.
        size_t nl = 0;
        while (nl < size && data[nl] != '\n') ++nl;
        std::string firstLine(reinterpret_cast<const char*>(data), nl);
        std::string ver = firstLine.substr(7);
        // trim
        size_t e = ver.find_last_not_of(" \r\t");
        if (e != std::string::npos) ver = ver.substr(0, e + 1);
        while (!ver.empty() && (ver[0] == ' ' || ver[0] == '\t')) ver.erase(ver.begin());
        Reader r{data, size, nl < size ? nl + 1 : size};
        if (ver == "1.00") {
            std::string text(reinterpret_cast<const char*>(data), size);
            return parseMeshV1Text(text, b, err);
        }
        if (ver == "6.00" || ver == "7.00") {
            return parseChunked(data, size, b, err);
        }
        float scale = 1.0f;
        if (ver == "1.01") scale = 1.0f;
        else if (ver == "2.00" || ver == "3.00" || ver == "3.01" || ver == "4.00" || ver == "4.01" || ver == "5.00") scale = 1.0f;
        else if (ver == "1.00") scale = 0.5f;
        else { err = "mesh: unsupported version '" + ver + "'"; return false; }
        if (ver == "2.00") {
            uint16_t hs = 0; uint8_t vs = 0, fs = 0;
            uint32_t nv = 0, nf = 0;
            if (!r.u16(hs) || hs < 12 || !r.u8(vs) || !r.u8(fs) || !r.u32(nv) || !r.u32(nf)) { err = "mesh v2: header"; return false; }
            size_t bodyStart = nl < size ? nl + 1 : size;
            r.pos = bodyStart + hs;
            return buildIndexed(r, nv, nf, vs, scale, b, err);
        }
        if (ver == "3.00" || ver == "3.01") {
            uint16_t hs = 0; uint8_t vs = 0, fs = 0; uint16_t lodSize = 0, nlods = 0;
            uint32_t nv = 0, nf = 0;
            if (!r.u16(hs) || hs < 16 || !r.u8(vs) || !r.u8(fs) || !r.u16(lodSize) || !r.u16(nlods) ||
                !r.u32(nv) || !r.u32(nf)) { err = "mesh v3: header"; return false; }
            size_t bodyStart = nl < size ? nl + 1 : size;
            r.pos = bodyStart + hs;
            // Faces come first in v3 layout per Rust build path: vertices are read
            // by buildIndexed from the header end; LOD table follows faces.
            // Rust: read_vertices then faces then lods. Vertices start at header.
            r.pos = bodyStart + hs;
            if (!buildIndexed(r, nv, nf, vs, scale, b, err)) return false;
            std::vector<uint32_t> lods;
            (void)lodSize;
            readLods(r, nlods, lods);
            return true;
        }
        // v4/v5
        {
            uint16_t hs = 0, lodType = 0;
            uint32_t nv = 0, nf = 0;
            uint16_t nlods = 0, nbones = 0;
            uint32_t minHeader = (ver == "5.00") ? 32 : 24;
            if (!r.u16(hs) || hs < minHeader || !r.u16(lodType) || !r.u32(nv) || !r.u32(nf) ||
                !r.u16(nlods) || !r.u16(nbones)) { err = "mesh v4/v5: header"; return false; }
            (void)lodType;
            size_t bodyStart = nl < size ? nl + 1 : size;
            r.pos = bodyStart + hs;
            Reader vr = r;
            if (!buildIndexed(vr, nv, nf, 40, scale, b, err)) return false;
            return true;
        }
    }
    // OBJ text fallback.
    std::string text(reinterpret_cast<const char*>(data), size);
    return parseObj(text, b, err);
}

} // namespace

std::optional<AssetRef> parseAssetRef(const std::string& contentIn) {
    std::string s = contentIn;
    // trim
    size_t a = 0, z = s.size();
    while (a < z && std::isspace(static_cast<unsigned char>(s[a]))) ++a;
    while (z > a && std::isspace(static_cast<unsigned char>(s[z - 1]))) --z;
    s = s.substr(a, z - a);
    if (s.empty()) return std::nullopt;
    auto versionOf = [&](const std::string& hay) -> std::optional<uint64_t> {
        std::string low = lowerOf(hay);
        size_t p = low.find("version=");
        if (p == std::string::npos) return std::nullopt;
        size_t i = p + 8;
        uint64_t v = 0;
        if (!parseU64Digits(hay, i, v)) return std::nullopt;
        return v;
    };
    const std::string kPrefix = "rbxassetid://";
    if (s.size() >= kPrefix.size() && lowerOf(s.substr(0, kPrefix.size())) == kPrefix) {
        size_t i = kPrefix.size();
        uint64_t id = 0;
        if (!parseU64Digits(s, i, id) || id == 0) return std::nullopt;
        AssetRef ref; ref.id = id; ref.version = versionOf(s.substr(i));
        return ref;
    }
    {
        std::string low = lowerOf(s);
        size_t q = low.find("?id=");
        size_t amp = low.find("&id=");
        size_t p = (q == std::string::npos) ? amp : (q == std::string::npos ? amp : q);
        if (p != std::string::npos && low.find("roblox.com") != std::string::npos) {
            size_t i = p + 4;
            uint64_t id = 0;
            if (parseU64Digits(s, i, id) && id != 0) {
                AssetRef ref; ref.id = id; ref.version = versionOf(s);
                return ref;
            }
            return std::nullopt;
        }
    }
    {
        size_t i = 0;
        uint64_t id = 0;
        if (parseU64Digits(s, i, id) && i == s.size() && id != 0) {
            AssetRef ref; ref.id = id;
            return ref;
        }
    }
    return std::nullopt;
}

bool parseMesh(const std::vector<uint8_t>& bytes, MeshData& out, std::string& error) {
    return parseMeshBytes(bytes.data(), bytes.size(), out, error);
}
bool parseMeshBytes(const uint8_t* data, size_t size, MeshData& out, std::string& error) {
    if (!data && size) { error = "mesh: null data"; return false; }
    TriBuilder b;
    if (!parseMeshImpl(data, size, b, error)) return false;
    if (!b.finish(out, error)) return false;
    if (!normalizeMesh(out, error)) return false;
    return true;
}

bool decodeTexture(const std::vector<uint8_t>& bytes, ImageData& out, std::string& error) {
    if (bytes.size() >= 4 && std::memcmp(bytes.data(), "DDS ", 4) == 0) {
        return decodeDds(bytes, out, error);
    }
    int w = 0, h = 0, comp = 0;
    unsigned char* pixels = stbi_load_from_memory(bytes.data(), static_cast<int>(bytes.size()), &w, &h, &comp, 4);
    if (!pixels) { error = std::string("texture decode failed: ") + (stbi_failure_reason() ? stbi_failure_reason() : "unknown"); return false; }
    out.width = w; out.height = h;
    out.rgba.assign(pixels, pixels + static_cast<size_t>(w) * h * 4);
    stbi_image_free(pixels);
    return true;
}

std::string unionCacheKey(const std::string& bytes) {
    uint64_t h = 1469598103934665603ull;
    for (unsigned char c : bytes) { h ^= c; h *= 1099511628211ull; }
    char buf[32];
    std::snprintf(buf, sizeof(buf), "union:%016llx:%zu", static_cast<unsigned long long>(h), bytes.size());
    return buf;
}

MeshData proceduralGeometry(ShapeKind kind) {
    MeshData m;
    TriBuilder b;
    auto quad = [&](std::array<float,3> a, std::array<float,3> bb, std::array<float,3> c, std::array<float,3> d, float u0=0,float v0=0,float u1=1,float v1=1) {
        float p[3][3] = {{a[0],a[1],a[2]},{bb[0],bb[1],bb[2]},{c[0],c[1],c[2]}};
        float u[3][2] = {{u0,v0},{u1,v0},{u1,v1}};
        b.push(p, nullptr, u);
        float p2[3][3] = {{a[0],a[1],a[2]},{c[0],c[1],c[2]},{d[0],d[1],d[2]}};
        float u2[3][2] = {{u0,v0},{u1,v1},{u0,v1}};
        b.push(p2, nullptr, u2);
    };
    auto tri = [&](std::array<float,3> a, std::array<float,3> bb, std::array<float,3> c) {
        float p[3][3] = {{a[0],a[1],a[2]},{bb[0],bb[1],bb[2]},{c[0],c[1],c[2]}};
        float u[3][2] = {{0,0},{1,0},{0.5f,1}};
        b.push(p, nullptr, u);
    };
    const float h = 0.5f;
    if (kind == ShapeKind::Block) {
        quad({-h,-h, h},{ h,-h, h},{ h, h, h},{-h, h, h});       // +Z
        quad({ h,-h,-h},{-h,-h,-h},{-h, h,-h},{ h, h,-h});       // -Z
        quad({ h,-h, h},{ h,-h,-h},{ h, h,-h},{ h, h, h});       // +X
        quad({-h,-h,-h},{-h,-h, h},{-h, h, h},{-h, h,-h});       // -X
        quad({-h, h, h},{ h, h, h},{ h, h,-h},{-h, h,-h});       // +Y
        quad({-h,-h,-h},{ h,-h,-h},{ h,-h, h},{-h,-h, h});       // -Y
    } else if (kind == ShapeKind::Wedge) {
        quad({-h,-h,-h},{ h,-h,-h},{ h,-h, h},{-h,-h, h});
        quad({-h,-h, h},{ h,-h, h},{ h, h, h},{-h, h, h});
        quad({-h,-h,-h},{ h,-h,-h},{ h, h, h},{-h, h, h});
        tri({-h,-h,-h},{-h,-h, h},{-h, h, h});
        tri({ h,-h,-h},{ h,-h, h},{ h, h, h});
    } else if (kind == ShapeKind::CornerWedge) {
        std::array<float,3> apex{h, h, -h};
        std::array<float,3> b0{-h,-h,-h}, b1{h,-h,-h}, b2{h,-h,h}, b3{-h,-h,h};
        quad(b0,b1,b2,b3);
        tri(apex,b1,b2); tri(apex,b0,b1); tri(apex,b2,b3); tri(apex,b3,b0);
    } else if (kind == ShapeKind::Ball) {
        const int kSeg = 20, kRings = 14;
        const float pi = 3.141592653589793f;
        for (int ring = 0; ring < kRings; ++ring) {
            float phi0 = static_cast<float>(ring) / kRings * pi;
            float phi1 = static_cast<float>(ring + 1) / kRings * pi;
            for (int seg = 0; seg < kSeg; ++seg) {
                float th0 = static_cast<float>(seg) / kSeg * 2 * pi;
                float th1 = static_cast<float>(seg + 1) / kSeg * 2 * pi;
                auto pt = [&](float phi, float th) -> std::array<float,3> {
                    return {h * std::sin(phi) * std::cos(th), h * std::cos(phi), h * std::sin(phi) * std::sin(th)};
                };
                std::array<float,3> a = pt(phi0, th0), bb = pt(phi0, th1), c = pt(phi1, th1), d = pt(phi1, th0);
                float u0 = static_cast<float>(seg) / kSeg, u1 = static_cast<float>(seg + 1) / kSeg;
                float v0 = static_cast<float>(ring) / kRings, v1 = static_cast<float>(ring + 1) / kRings;
                quad(a, bb, c, d, u0, v0, u1, v1);
            }
        }
        // Fix normals to sphere directions (quad helper used face normals).
        for (size_t i = 0; i + 2 < b.m.positions.size(); i += 3) {
            float x = b.m.positions[i], y = b.m.positions[i+1], z = b.m.positions[i+2];
            float l = std::sqrt(x*x + y*y + z*z);
            if (l > 1e-9f) { b.m.normals[i] = x/l; b.m.normals[i+1] = y/l; b.m.normals[i+2] = z/l; }
        }
    } else if (kind == ShapeKind::Cylinder) {
        // Axis along X (Rust vertical() maps its Y-cylinder onto X),
        // radius 0.5 in YZ, caps at +-X.
        const int kSeg = 24;
        const float pi = 3.141592653589793f;
        for (int seg = 0; seg < kSeg; ++seg) {
            float t0 = static_cast<float>(seg) / kSeg * 2 * pi;
            float t1 = static_cast<float>(seg + 1) / kSeg * 2 * pi;
            auto pt = [&](float x, float t) -> std::array<float,3> {
                return {x, h * std::cos(t), h * std::sin(t)};
            };
            quad(pt(-h,t0), pt(-h,t1), pt(h,t1), pt(h,t0),
                 static_cast<float>(seg)/kSeg, 0, static_cast<float>(seg+1)/kSeg, 1);
            tri({h,0,0}, pt(h,t0), pt(h,t1));
            tri({-h,0,0}, pt(-h,t1), pt(-h,t0));
        }
    }
    std::string err;
    b.finish(m, err);
    // Procedural geometry is already in -0.5..0.5; normalize would be a
    // no-op except extent bookkeeping, which callers need (extent 1s).
    m.extent = {1, 1, 1};
    m.center = {0, 0, 0};
    m.rawMin = {-0.5, -0.5, -0.5};
    m.rawMax = {0.5, 0.5, 0.5};
    m.hasUvs = true;
    m.colors.clear();
    return m;
}

// ---------- AssetCache ----------
AssetCache::AssetCache(AssetFetcher fetcher) : fetcher_(std::move(fetcher)) {
    worker_ = std::thread([this] { workerLoop(); });
}
AssetCache::~AssetCache() {
    { std::lock_guard<std::mutex> lk(m_); stop_ = true; }
    cv_.notify_all();
    if (worker_.joinable()) worker_.join();
}
void AssetCache::setFetcher(AssetFetcher f) { std::lock_guard<std::mutex> lk(m_); fetcher_ = std::move(f); }
void AssetCache::enqueue(Job job) {
    {
        std::lock_guard<std::mutex> lk(m_);
        if (stop_) return;
        queue_.push(std::move(job));
    }
    cv_.notify_one();
}
void AssetCache::requestMesh(const std::string& content) {
    auto ref = parseAssetRef(content);
    if (!ref) return;
    std::string key = ref->canonicalKey();
    {
        std::lock_guard<std::mutex> lk(m_);
        if (queued_.count(key)) return;
        queued_[key] = true;
    }
    enqueue(Job{JobKind::Mesh, key, *ref, "", generation_});
}
void AssetCache::requestTexture(const std::string& content) {
    auto ref = parseAssetRef(content);
    if (!ref) return;
    std::string key = ref->canonicalKey();
    {
        std::lock_guard<std::mutex> lk(m_);
        std::string tk = "tex:" + key;
        if (queued_.count(tk)) return;
        queued_[tk] = true;
    }
    enqueue(Job{JobKind::Texture, key, *ref, "", generation_});
}
void AssetCache::ensureUnion(const std::string& key, const std::string& bytes) {
    if (key.empty() || bytes.empty()) return;
    {
        std::lock_guard<std::mutex> lk(m_);
        if (queued_.count(key) || unions_.count(key)) return;
        queued_[key] = true;
    }
    enqueue(Job{JobKind::UnionBytes, key, AssetRef{}, bytes, generation_});
}
std::shared_ptr<const MeshData> AssetCache::meshFor(const std::string& content) const {
    return meshForKey(meshKeyFor(content));
}
std::shared_ptr<const MeshData> AssetCache::meshForKey(const std::string& key) const {
    std::lock_guard<std::mutex> lk(m_);
    auto it = meshes_.find(key);
    return it == meshes_.end() ? nullptr : it->second;
}
std::shared_ptr<const MeshData> AssetCache::unionMeshFor(const std::string& key) const {
    std::lock_guard<std::mutex> lk(m_);
    auto it = unions_.find(key);
    return it == unions_.end() ? nullptr : it->second;
}
std::shared_ptr<const ImageData> AssetCache::textureFor(const std::string& content) const {
    auto ref = parseAssetRef(content);
    if (!ref) return nullptr;
    std::lock_guard<std::mutex> lk(m_);
    auto it = textures_.find(ref->canonicalKey());
    return it == textures_.end() ? nullptr : it->second;
}
std::string AssetCache::meshKeyFor(const std::string& content) {
    auto ref = parseAssetRef(content);
    return ref ? ref->canonicalKey() : content;
}
std::string AssetCache::textureKeyFor(const std::string& content) { return meshKeyFor(content); }
void AssetCache::reset() {
    {
        std::lock_guard<std::mutex> lk(m_);
        ++generation_;
        meshes_.clear(); textures_.clear(); unions_.clear(); queued_.clear();
        std::queue<Job> empty;
        queue_.swap(empty);
    }
    cv_.notify_all();
}
void AssetCache::waitIdle() {
    std::unique_lock<std::mutex> lk(m_);
    doneCv_.wait(lk, [&] { return queue_.empty() && !active_; });
}
bool AssetCache::fetchBytes(const AssetRef& ref, std::vector<uint8_t>& out) {
    AssetFetcher f;
    uint64_t place = 0;
    { std::lock_guard<std::mutex> lk(m_); f = fetcher_; place = placeId_; }
    if (!f) return false;
    return f(ref.id, ref.version, place, out);
}
void AssetCache::workerLoop() {
    for (;;) {
        Job job;
        {
            std::unique_lock<std::mutex> lk(m_);
            cv_.wait(lk, [&] { return stop_ || !queue_.empty(); });
            if (stop_ && queue_.empty()) return;
            if (queue_.empty()) continue;
            job = queue_.front(); queue_.pop();
            active_ = true;
        }
        bool stale = false;
        { std::lock_guard<std::mutex> lk(m_); stale = (job.generation != generation_); }
        if (!stale) {
            if (job.kind == JobKind::UnionBytes) {
                MeshData md; std::string err;
                std::vector<uint8_t> bytes(job.bytes.begin(), job.bytes.end());
                if (parseMesh(bytes, md, err)) {
                    auto sp = std::make_shared<const MeshData>(std::move(md));
                    std::lock_guard<std::mutex> lk(m_);
                    if (job.generation == generation_) { unions_[job.key] = sp; ++stats_.meshOk; }
                } else {
                    std::lock_guard<std::mutex> lk(m_);
                    if (job.generation == generation_) ++stats_.parseFailures;
                }
            } else {
                std::vector<uint8_t> bytes;
                { std::lock_guard<std::mutex> lk(m_); ++stats_.fetches; }
                bool ok = fetchBytes(job.ref, bytes);
                if (!ok) {
                    std::lock_guard<std::mutex> lk(m_);
                    if (job.generation == generation_) ++stats_.fetchFailures;
                } else if (job.kind == JobKind::Mesh) {
                    MeshData md; std::string err;
                    if (parseMesh(bytes, md, err)) {
                        auto sp = std::make_shared<const MeshData>(std::move(md));
                        std::lock_guard<std::mutex> lk(m_);
                        if (job.generation == generation_) { meshes_[job.key] = sp; ++stats_.meshOk; }
                    } else {
                        std::lock_guard<std::mutex> lk(m_);
                        if (job.generation == generation_) ++stats_.parseFailures;
                    }
                } else {
                    ImageData img; std::string err;
                    if (decodeTexture(bytes, img, err)) {
                        auto sp = std::make_shared<const ImageData>(std::move(img));
                        std::lock_guard<std::mutex> lk(m_);
                        if (job.generation == generation_) { textures_[job.key] = sp; ++stats_.textureOk; }
                        // Texture jobs were deduped under "tex:<key>".
                    } else {
                        std::lock_guard<std::mutex> lk(m_);
                        if (job.generation == generation_) ++stats_.parseFailures;
                    }
                }
            }
        }
        {
            std::lock_guard<std::mutex> lk(m_);
            active_ = false;
            if (stale) {
                // queued_ was cleared by reset(); nothing to erase.
            }
        }
        doneCv_.notify_all();
    }
}

} // namespace rove

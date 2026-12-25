#pragma once
// Asset fetch/decode for the focused player: rbxassetid mesh + texture
// content, mesh geometry (Roblox .mesh, SolidMesh, CSGMDL, OBJ) and
// texture decode (PNG/JPEG via stb_image, DDS BC1/BC2/BC3/masked).
// Fetching rides the existing Rove Rust bridge (account session
// download with public fallback); this core parses AssetRefs, decodes
// bytes, and caches results off the frame thread.
// Spec refs: rustudio-core mesh.rs / texture.rs / assets.rs,
// rustudio-account session.rs download_asset_typed + api.rs public.
#include "roveplayer/render_list.hpp"
#include "roveplayer/types.hpp"
#include <array>
#include <condition_variable>
#include <cstdint>
#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <queue>
#include <string>
#include <thread>
#include <vector>

namespace rove {

struct AssetRef {
    uint64_t id = 0;
    std::optional<uint64_t> version;
    bool valid() const { return id != 0; }
    std::string canonicalKey() const {
        std::string k = "rbxassetid://" + std::to_string(id);
        if (version) k += "?version=" + std::to_string(*version);
        return k;
    }
};
// Leading-digits id, optional "?version=N" / "&version=N";
// "https://www.roblox.com/...?id=N" (+ version anywhere); bare digits.
// Legacy rbxasset:// names have no table here and parse as invalid.
std::optional<AssetRef> parseAssetRef(const std::string& content);
inline bool isAssetContent(const std::string& content) { return parseAssetRef(content).has_value(); }

struct MeshData {
    std::vector<float> positions;  // normalized (p-center)/extent, xyz
    std::vector<float> normals;    // unit, xyz (deliberate deviation: Rust
                                   // pre-scales by extent; the Vulkan shell
                                   // only normalizes, so unit is stable)
    std::vector<float> uvs;        // uv pairs; hasUvs=false when never set
    std::vector<std::array<float, 4>> colors;  // kept only if any != white
    bool colorsTint = false;       // true: multiply; false: replace (Rust)
    bool hasUvs = false;
    Vec3 extent{1, 1, 1};          // raw (max-min), min clamped 1e-4
    Vec3 center{};                 // raw bounds centre
    Vec3 rawMin{}, rawMax{};
    size_t vertexCount() const { return positions.size() / 3; }
    bool empty() const { return positions.empty(); }
};

struct ImageData {
    int width = 0, height = 0;
    std::vector<uint8_t> rgba;     // row-major RGBA8
    bool empty() const { return width <= 0 || height <= 0 || rgba.empty(); }
};

// Parse any supported mesh payload and normalize it (extent/center
// semantics per Rust normalize_mesh). Draco COREMESH v2 and rbxl
// PartOperationAsset payloads are honest errors, never faked geometry.
bool parseMesh(const std::vector<uint8_t>& bytes, MeshData& out, std::string& error);
bool parseMeshBytes(const uint8_t* data, size_t size, MeshData& out, std::string& error);
// PNG/JPEG via stb_image; DDS via the ported BC/masked decoder.
bool decodeTexture(const std::vector<uint8_t>& bytes, ImageData& out, std::string& error);
// Already-normalized unit geometry for procedural shapes (-0.5..0.5).
MeshData proceduralGeometry(ShapeKind kind);

// Stable cache key for a union geometry blob (FNV-1a 64).
std::string unionCacheKey(const std::string& bytes);

using AssetFetcher = std::function<bool(uint64_t id, std::optional<uint64_t> version,
                                        uint64_t placeId, std::vector<uint8_t>& out)>;

class AssetCache {
public:
    explicit AssetCache(AssetFetcher fetcher = {});
    ~AssetCache();
    AssetCache(const AssetCache&) = delete;
    AssetCache& operator=(const AssetCache&) = delete;

    void setFetcher(AssetFetcher f);
    void setPlaceId(uint64_t placeId) { std::lock_guard<std::mutex> lk(m_); placeId_ = placeId; }
    // Queue fetches (deduped). Non-asset content is ignored.
    void requestMesh(const std::string& content);
    void requestTexture(const std::string& content);
    // Queue a union blob parse under its cache key (deduped).
    void ensureUnion(const std::string& key, const std::string& bytes);
    // Ready assets only; nullptr while pending/failed/absent.
    std::shared_ptr<const MeshData> meshFor(const std::string& content) const;
    std::shared_ptr<const MeshData> meshForKey(const std::string& key) const;
    std::shared_ptr<const MeshData> unionMeshFor(const std::string& key) const;
    std::shared_ptr<const ImageData> textureFor(const std::string& content) const;
    static std::string meshKeyFor(const std::string& content);
    static std::string textureKeyFor(const std::string& content);
    void reset();        // new place: drop maps, invalidate in-flight jobs
    void waitIdle();     // tests: block until the queue drains
    struct Stats { uint64_t fetches = 0, fetchFailures = 0, meshOk = 0, textureOk = 0, parseFailures = 0; };
    Stats stats() const { std::lock_guard<std::mutex> lk(m_); return stats_; }
    size_t pendingCount() const { std::lock_guard<std::mutex> lk(m_); return queue_.size() + (active_ ? 1 : 0); }

private:
    enum class JobKind { Mesh, Texture, UnionBytes };
    struct Job {
        JobKind kind = JobKind::Mesh;
        std::string key;                    // canonical asset key or union key
        AssetRef ref;                       // Mesh/Texture only
        std::string bytes;                  // UnionBytes only
        uint64_t generation = 0;
    };
    void workerLoop();
    void enqueue(Job job);
    bool fetchBytes(const AssetRef& ref, std::vector<uint8_t>& out);

    AssetFetcher fetcher_;
    uint64_t placeId_ = 0;
    uint64_t generation_ = 0;
    mutable std::mutex m_;
    std::condition_variable cv_;       // queue + idle changes
    std::condition_variable doneCv_;   // waitIdle
    std::queue<Job> queue_;
    bool active_ = false;
    bool stop_ = false;
    std::thread worker_;
    std::map<std::string, std::shared_ptr<const MeshData>> meshes_;
    std::map<std::string, std::shared_ptr<const ImageData>> textures_;
    std::map<std::string, std::shared_ptr<const MeshData>> unions_;
    std::map<std::string, bool> queued_;   // key -> in flight or done this generation
    Stats stats_;
};

} // namespace rove

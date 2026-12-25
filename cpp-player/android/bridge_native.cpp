// Android binding to the Rust bridge (librove_bridge, crates/rustudio-join
// bridge.rs). Symbols are weak: when the Rust library is linked into the
// app they resolve; until that packaging milestone, nativeBridgeApi()
// returns an empty API and connect() fails honestly instead of faking a join.
#include "roveplayer/bridge.hpp"
#include <cstdint>

extern "C" {
__attribute__((weak)) void* rove_bridge_create();
__attribute__((weak)) int rove_bridge_join(void*, uint64_t, int, const char*, const char*);
__attribute__((weak)) int rove_bridge_running(void*);
__attribute__((weak)) int rove_bridge_take_redirect(void*, uint64_t*, int*, char**);
__attribute__((weak)) void rove_bridge_free_string(char*);
__attribute__((weak)) void rove_bridge_request_stop(void*);
__attribute__((weak)) void rove_bridge_destroy(void*);
__attribute__((weak)) char* rove_bridge_take_chunk_json(void*, int);
__attribute__((weak)) int rove_bridge_set_character_pose(void*, uint64_t, const float*, const double*, const double*, int, int);
__attribute__((weak)) void rove_bridge_clear_character_pose(void*);
__attribute__((weak)) int rove_bridge_queue_humanoid_state(void*, const char*, const char*, uint32_t);
__attribute__((weak)) int rove_bridge_fetch_asset(void*, uint64_t, uint64_t, uint64_t, uint8_t**, uint64_t*);
__attribute__((weak)) void rove_bridge_free_asset_bytes(uint8_t*, uint64_t);
}

namespace rove {
BridgeApi nativeBridgeApi() {
    BridgeApi api;
    if (!rove_bridge_create || !rove_bridge_join || !rove_bridge_destroy) return api;
    api.create = [] { return rove_bridge_create(); };
    api.join = [](void* h, uint64_t place, int tp, const char* code, const char* cookie) {
        return rove_bridge_join(h, place, tp, code, cookie);
    };
    api.running = [](void* h) { return rove_bridge_running(h); };
    api.takeRedirect = [](void* h, uint64_t* place, int* hasPlace, char** code) {
        return rove_bridge_take_redirect(h, place, hasPlace, code);
    };
    api.freeString = [](char* p) { rove_bridge_free_string(p); };
    api.requestStop = [](void* h) { rove_bridge_request_stop(h); };
    api.destroy = [](void* h) { rove_bridge_destroy(h); };
    if (rove_bridge_take_chunk_json) {
        api.takeChunkJson = [](void* h, int maxActions) {
            return rove_bridge_take_chunk_json(h, maxActions);
        };
    }
    if (rove_bridge_set_character_pose) {
        api.setCharacterPose = [](void* h, uint64_t root, const float* p, const double* r,
                                  const double* v, int grounded, int state) {
            return rove_bridge_set_character_pose(h, root, p, r, v, grounded, state);
        };
    }
    if (rove_bridge_clear_character_pose) {
        api.clearCharacterPose = [](void* h) { rove_bridge_clear_character_pose(h); };
    }
    if (rove_bridge_fetch_asset && rove_bridge_free_asset_bytes) {
        api.fetchAsset = [](void* h, uint64_t id, uint64_t ver, uint64_t place, uint8_t** out, uint64_t* len) {
            return rove_bridge_fetch_asset(h, id, ver, place, out, len);
        };
        api.freeAssetBytes = [](uint8_t* p, uint64_t len) { rove_bridge_free_asset_bytes(p, len); };
    }
    if (rove_bridge_queue_humanoid_state) {
        api.queueHumanoidState = [](void* h, const char* hum, const char* root, uint32_t state) {
            return rove_bridge_queue_humanoid_state(h, hum, root, state);
        };
    }
    return api;
}
} // namespace rove

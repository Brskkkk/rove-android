#pragma once
// Luau VM boundary. The client runs Luau natively in C++ (the official
// luau-lang/luau VM compiled in — no JVM, no GC pause in the frame path,
// the Horizon-style point: native code, game scripts only).
// This milestone defines the boundary and a NullVm that says so honestly;
// linking the real Luau VM + Instance userdata bindings is the next
// milestone (spec refs: crates/rustudio-vm and engine runtime bindings).
#include <string>
#include <string_view>

namespace rove {
class LuauVm {
public:
    virtual ~LuauVm() = default;
    // Run a chunk in the client VM. Returns false with `error` set when
    // the chunk fails to compile/run; never throws across the boundary.
    virtual bool runChunk(std::string_view source, std::string& error) = 0;
    virtual bool linked() const = 0;   // true only when a real VM is in
};

class NullVm : public LuauVm {
public:
    bool runChunk(std::string_view, std::string& error) override {
        error = "Luau VM not linked yet (interface milestone; vendor luau next)";
        return false;
    }
    bool linked() const override { return false; }
};
} // namespace rove

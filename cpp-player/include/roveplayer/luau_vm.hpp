#pragma once
// Native Luau VM for the focused C++ player (milestone m8a): the real
// vendored C++ Luau (rove/vendor/luau, MIT) compiled straight into the
// client — no JVM, no interpreter-in-interpreter. This milestone binds
// the datatype constructors game/CoreScripts code touches constantly
// (Vector3, Color3, CFrame) plus print/warn capture and typeof, all
// host-tested. Instance userdata (the World<->Luau bridge) is the next
// milestone; NullVm remains the honest unlinked fallback.
#include "roveplayer/instance.hpp"
#include "roveplayer/vm.hpp"
#include <string>
#include <string_view>

struct lua_State;

namespace rove {

class NativeLuauVm : public LuauVm {
public:
    NativeLuauVm();
    ~NativeLuauVm() override;
    NativeLuauVm(const NativeLuauVm&) = delete;
    NativeLuauVm& operator=(const NativeLuauVm&) = delete;

    bool runChunk(std::string_view source, std::string& error) override;
    // Runs a chunk expected to `return <number>`; used by host tests and
    // by diagnostics. False (with error) if it errors or returns non-number.
    bool runChunkNumber(std::string_view source, double& out, std::string& error);
    bool linked() const override { return state_ != nullptr; }
    // Bind the replicated World as `game` (+ `workspace` shortcut).
    // Call refreshGlobals() again after replication creates the
    // DataModel. Instance userdata minted from here reads/writes the
    // live World (properties, Name/Parent, children, Position).
    void attachWorld(World& world);
    void refreshGlobals();
    World* world() const { return world_; }
    const std::string& output() const { return output_; }  // print/warn capture
    void clearOutput() { output_.clear(); }

private:
    bool runImpl(std::string_view source, bool wantNumber, double& numOut, std::string& error);
    lua_State* state_ = nullptr;
    World* world_ = nullptr;
    std::string output_;
    friend int luauVmPrintCapture(lua_State* L, bool isWarn);
};

} // namespace rove

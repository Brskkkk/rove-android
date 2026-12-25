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
#include <map>
#include <set>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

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
    // Drop all per-place VM state (handlers, module cache, timers) on
    // teleport/leave so reused InstanceIds in the new place do not
    // inherit stale handlers or already-run script marks.
    void resetForNewPlace();
    void refreshGlobals();
    // Run replicated LocalScript/Script Sources once (tracked), with
    // the `script` global set per chunk. First error is reported and
    // remaining scripts still run.
    bool runWorldScripts(std::string& error);
    // Fire a signal on an instance. Activated/MouseButton1* get an
    // input-object table {Position, UserInputType}; ChildAdded and
    // DescendantAdded get the child; Changed gets the property name;
    // RunService Stepped/Heartbeat/RenderStepped get dt in `x`.
    void fireEvent(InstanceId instance, const std::string& event, double x = 0.0,
                   double y = 0.0, InstanceId argInstance = 0,
                   const std::string& argString = "");
    void fireActivated(InstanceId instance, double x, double y) {
        fireEvent(instance, "Activated", x, y);
    }
    // Per-frame scheduler: task.delay timers + RunService signals.
    void stepFrame(double dt, double elapsed);
    // Internal plumbing for the C bindings below.
    int  addSignalHandler(InstanceId inst, const std::string& event, int ref);
    void disconnectHandlerRef(int ref);
    bool handlerConnected(int ref) const;
    bool moduleRefFor(InstanceId id, int& ref) const;
    void setModuleRef(InstanceId id, int ref);
    bool moduleLoading(InstanceId id) const { return loadingModules_.count(id) != 0; }
    void markModuleLoading(InstanceId id) { loadingModules_.insert(id); }
    void clearModuleLoading(InstanceId id) { loadingModules_.erase(id); }
    // Fire handlers with arguments already on the Lua stack at
    // absolute indices [firstArg, firstArg+count). Used by
    // BindableEvent:Fire(...) so handlers receive the caller's values.
    void fireEventWithStackArgs(InstanceId instance, const std::string& event,
                                int firstArg, int argCount);
    void addDelayed(double secondsFromNow, int ref);
    void addRenderStepHandler(const std::string& name, int ref);
    void removeRenderStepHandler(const std::string& name);
    void appendOutput(const std::string& line) { output_ += line; }
    void pushScriptStack(InstanceId id) { scriptStack_.push_back(id); }
    InstanceId popScriptStack() {
        InstanceId id = scriptStack_.empty() ? 0 : scriptStack_.back();
        if (!scriptStack_.empty()) scriptStack_.pop_back();
        return id;
    }
    World* world() const { return world_; }
    double clock() const { return clock_; }
    const std::string& output() const { return output_; }  // print/warn capture
    void clearOutput() { output_.clear(); }

private:
    bool runImpl(std::string_view source, bool wantNumber, double& numOut, std::string& error);
    bool runImplNamed(std::string_view source, const std::string& chunkName,
                      InstanceId scriptId, std::string& error);
    lua_State* state_ = nullptr;
    World* world_ = nullptr;
    std::string output_;
    struct Handler { int ref = 0; bool connected = true; };
    std::map<std::pair<InstanceId, std::string>, std::vector<Handler>> handlers_;
    std::map<InstanceId, int> moduleRefs_;
    std::map<std::string, int> renderStepHandlers_;
    std::set<InstanceId> loadingModules_;
    std::set<InstanceId> ranScripts_;
    struct Delayed { double at = 0.0; int ref = 0; };
    std::vector<Delayed> delayed_;
    double clock_ = 0.0;
    std::vector<InstanceId> scriptStack_;
    friend int luauVmPrintCapture(lua_State* L, bool isWarn);
};

} // namespace rove

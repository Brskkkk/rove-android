#pragma once
// Embedded Roblox PlayerModule scripts (m10): installs the vendored
// StarterPlayerScripts tree (PlayerScriptsLoader + PlayerModule with
// CameraModule/ControlModule) under the LocalPlayer as PlayerScripts,
// with each file's source as its Source property, so
// NativeLuauVm::runWorldScripts can require() the loader exactly as
// the official client does. Idempotent: returns true only when it
// newly installed the tree (LocalPlayer not resolved yet -> false).
#include "roveplayer/instance.hpp"

namespace rove {
bool installPlayerModuleScripts(World& world);
} // namespace rove

#include "roveplayer/player_scripts.hpp"
#include "roveplayer/player_scripts_embedded.hpp"

#include <string>
#include <vector>

namespace rove {
namespace {

std::vector<std::string> splitPath(const std::string& path) {
    std::vector<std::string> parts;
    size_t start = 0;
    while (start <= path.size()) {
        size_t slash = path.find('/', start);
        parts.push_back(path.substr(start, slash == std::string::npos
                                                ? std::string::npos
                                                : slash - start));
        if (slash == std::string::npos) break;
        start = slash + 1;
    }
    return parts;
}

bool endsWith(const std::string& s, const std::string& suffix) {
    return s.size() >= suffix.size() &&
           s.compare(s.size() - suffix.size(), suffix.size(), suffix) == 0;
}

} // namespace

bool installPlayerModuleScripts(World& world) {
    const Instance* players = nullptr;
    for (const Instance* n : world.all()) {
        if (n->className == "Players") { players = n; break; }
    }
    if (!players) return false;
    InstanceId localPlayer = 0;
    if (const Value* lp = world.getProperty(players->id, "LocalPlayer")) {
        if (const RefValue* r = lp->as<RefValue>()) localPlayer = r->id;
    }
    if (!localPlayer || !world.find(localPlayer)) return false;
    if (world.findChild(localPlayer, "PlayerScripts")) return false;  // already installed
    InstanceId root = world.create("Folder", "PlayerScripts", localPlayer);

    for (const auto& entry : player_scripts::kScripts) {
        std::vector<std::string> segs = splitPath(entry.path);
        InstanceId current = root;
        for (size_t i = 0; i < segs.size(); ++i) {
            const std::string& seg = segs[i];
            const bool isFile = (i + 1 == segs.size());
            std::string name = seg;
            std::string cls = "Folder";
            if (isFile) {
                if (endsWith(seg, ".module.lua")) {
                    name = seg.substr(0, seg.size() - 11);
                    cls = "ModuleScript";
                } else if (endsWith(seg, ".lua")) {
                    name = seg.substr(0, seg.size() - 4);
                    cls = (name == "PlayerScriptsLoader") ? "LocalScript" : "ModuleScript";
                }
            } else if (endsWith(seg, ".module")) {
                name = seg.substr(0, seg.size() - 7);   // the .module.lua file's instance
            }
            Instance* node = world.findChild(current, name);
            if (!node) {
                InstanceId id = world.create(cls, name, current);
                node = world.find(id);
            }
            if (!node) break;
            if (isFile) {
                world.setProperty(node->id, "Source", Value(std::string(entry.source)));
            }
            current = node->id;
        }
    }
    return true;
}

} // namespace rove

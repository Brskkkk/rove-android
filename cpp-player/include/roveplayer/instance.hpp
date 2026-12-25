#pragma once
// Live-only instance tree: the replicated DataModel a joined client owns.
// Behaviour spec: Document/Instance in crates/rustudio-core and the
// replicated world in rove/client-core (world.rs / instance_state.rs).
// Cut on purpose: editor selection, gizmos, undo history, place-file
// serialization, edit-mode copy. A joined client never edits; it receives.
#include "roveplayer/types.hpp"
#include <map>
#include <memory>
#include <set>
#include <string>
#include <vector>

namespace rove {
using InstanceId = uint64_t;

struct DirtyFlags {
    bool properties = false, attributes = false, children = false, tags = false, name = false;
    bool any() const { return properties || attributes || children || tags || name; }
    void clear() { *this = DirtyFlags{}; }
};

struct Instance {
    InstanceId id = 0;
    std::string className;
    std::string name;
    InstanceId parent = 0;
    std::vector<InstanceId> children;                 // replication order
    std::map<std::string, Value> properties;
    std::map<std::string, Value> attributes;
    std::set<std::string> tags;
    DirtyFlags dirty;
};

class World {
public:
    InstanceId create(const std::string& className, const std::string& name, InstanceId parent = 0);
    // Replication creates nodes under wire referent ids.
    InstanceId createWithId(InstanceId id, const std::string& className,
                            const std::string& name, InstanceId parent = 0);
    bool destroy(InstanceId id);                       // destroys the subtree
    Instance* find(InstanceId id);
    const Instance* find(InstanceId id) const;
    Instance* findChild(InstanceId parent, const std::string& name);
    const Instance* findChild(InstanceId parent, const std::string& name) const;
    Instance* findDescendant(InstanceId root, const std::string& path); // "A.B.C"
    bool reparent(InstanceId id, InstanceId newParent);
    bool setProperty(InstanceId id, const std::string& key, Value value);
    const Value* getProperty(InstanceId id, const std::string& key) const;
    bool setAttribute(InstanceId id, const std::string& key, Value value);
    bool addTag(InstanceId id, const std::string& tag);
    bool removeTag(InstanceId id, const std::string& tag);
    bool setName(InstanceId id, const std::string& name);
    std::vector<Instance*> collectDirty();             // returns and clears
    std::vector<Instance*> all() const;
    size_t size() const { return nodes_.size(); }
private:
    Instance* makeNode(InstanceId id, std::string className, std::string name, InstanceId parent);
    std::map<InstanceId, std::unique_ptr<Instance>> nodes_;
    InstanceId nextId_ = 1;
};
} // namespace rove

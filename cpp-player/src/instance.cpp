#include "roveplayer/instance.hpp"
#include <algorithm>

namespace rove {
Instance* World::makeNode(InstanceId id, std::string className, std::string name, InstanceId parent) {
    auto node = std::make_unique<Instance>();
    node->id = id; node->className = std::move(className); node->name = std::move(name); node->parent = parent;
    Instance* raw = node.get();
    nodes_[id] = std::move(node);
    if (id >= nextId_) nextId_ = id + 1;
    if (parent) if (Instance* p = find(parent)) { p->children.push_back(id); p->dirty.children = true; }
    return raw;
}
InstanceId World::create(const std::string& c, const std::string& n, InstanceId p) {
    return makeNode(nextId_, c, n, p)->id;
}
InstanceId World::createWithId(InstanceId id, const std::string& c, const std::string& n, InstanceId p) {
    if (Instance* e = find(id)) return e->id;          // already replicated: keep state
    return makeNode(id, c, n, p)->id;
}
bool World::destroy(InstanceId id) {
    std::vector<InstanceId> stack{id};
    std::vector<InstanceId> dead;
    while (!stack.empty()) {
        InstanceId cur = stack.back(); stack.pop_back();
        Instance* n = find(cur); if (!n) continue;
        dead.push_back(cur);
        for (auto ch : n->children) stack.push_back(ch);
    }
    if (dead.empty()) return false;
    if (Instance* top = find(id)) if (Instance* p = find(top->parent)) {
        auto& sib = p->children;
        sib.erase(std::remove(sib.begin(), sib.end(), id), sib.end());
        p->dirty.children = true;
    }
    for (auto d : dead) nodes_.erase(d);
    return true;
}
Instance* World::find(InstanceId id) { auto it = nodes_.find(id); return it == nodes_.end() ? nullptr : it->second.get(); }
const Instance* World::find(InstanceId id) const { auto it = nodes_.find(id); return it == nodes_.end() ? nullptr : it->second.get(); }
Instance* World::findChild(InstanceId parent, const std::string& name) {
    Instance* p = find(parent); if (!p) return nullptr;
    for (auto c : p->children) if (Instance* n = find(c)) if (n->name == name) return n;
    return nullptr;
}
const Instance* World::findChild(InstanceId parent, const std::string& name) const {
    const Instance* p = find(parent); if (!p) return nullptr;
    for (auto c : p->children) if (const Instance* n = find(c)) if (n->name == name) return n;
    return nullptr;
}
Instance* World::findDescendant(InstanceId root, const std::string& path) {
    Instance* cur = find(root); if (!cur) return nullptr;
    size_t start = 0;
    while (start <= path.size()) {
        size_t dot = path.find('.', start);
        std::string part = path.substr(start, dot == std::string::npos ? std::string::npos : dot - start);
        cur = findChild(cur->id, part); if (!cur) return nullptr;
        if (dot == std::string::npos) break;
        start = dot + 1;
    }
    return cur;
}
bool World::reparent(InstanceId id, InstanceId newParent) {
    Instance* n = find(id); if (!n || n->parent == newParent) return false;
    if (Instance* old = find(n->parent)) {
        auto& sib = old->children;
        sib.erase(std::remove(sib.begin(), sib.end(), id), sib.end()); old->dirty.children = true;
    }
    n->parent = newParent;
    if (Instance* p = find(newParent)) { p->children.push_back(id); p->dirty.children = true; }
    return true;
}
bool World::setProperty(InstanceId id, const std::string& key, Value value) {
    Instance* n = find(id); if (!n) return false;
    n->properties[key] = std::move(value); n->dirty.properties = true; return true;
}
const Value* World::getProperty(InstanceId id, const std::string& key) const {
    const Instance* n = find(id); if (!n) return nullptr;
    auto it = n->properties.find(key); return it == n->properties.end() ? nullptr : &it->second;
}
bool World::setAttribute(InstanceId id, const std::string& key, Value value) {
    Instance* n = find(id); if (!n) return false;
    n->attributes[key] = std::move(value); n->dirty.attributes = true; return true;
}
bool World::addTag(InstanceId id, const std::string& tag) {
    Instance* n = find(id); if (!n) return false;
    n->tags.insert(tag); n->dirty.tags = true; return true;
}
bool World::removeTag(InstanceId id, const std::string& tag) {
    Instance* n = find(id); if (!n) return false;
    n->tags.erase(tag); n->dirty.tags = true; return true;
}
bool World::setName(InstanceId id, const std::string& name) {
    Instance* n = find(id); if (!n) return false;
    n->name = name; n->dirty.name = true; return true;
}
std::vector<Instance*> World::collectDirty() {
    std::vector<Instance*> out;
    for (auto& kv : nodes_) if (kv.second->dirty.any()) { out.push_back(kv.second.get()); kv.second->dirty.clear(); }
    return out;
}
std::vector<Instance*> World::all() const {
    std::vector<Instance*> out; out.reserve(nodes_.size());
    for (auto& kv : nodes_) out.push_back(kv.second.get());
    return out;
}
} // namespace rove

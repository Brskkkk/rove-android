#include "roveplayer/gui.hpp"
#include <algorithm>

namespace rove {
void GuiScreen::layoutInto(GuiElement& el, const Rect& parentAbs) {
    el.abs.x = parentAbs.x + el.position.scaleX * parentAbs.w + el.position.offsetX;
    el.abs.y = parentAbs.y + el.position.scaleY * parentAbs.h + el.position.offsetY;
    el.abs.w = el.size.scaleX * parentAbs.w + el.size.offsetX;
    el.abs.h = el.size.scaleY * parentAbs.h + el.size.offsetY;
    el.abs.x -= el.anchorX * el.abs.w;
    el.abs.y -= el.anchorY * el.abs.h;
    for (auto& c : el.children) layoutInto(c, el.abs);
}
void GuiScreen::layout() {
    for (auto& r : roots) {
        Rect root = viewport;
        if (r.respectTopbarInset) {
            root.y += topbarInsetBottom;
            root.h = std::max(0.0, root.h - topbarInsetBottom);
        }
        layoutInto(r, root);
    }
}
const GuiElement* GuiScreen::hitIn(const GuiElement& el, double px, double py, int parentZ, bool parentVisible) {
    if (!parentVisible || !el.visible) return nullptr;
    const GuiElement* best = nullptr;
    int bestZ = -2147483647;
    // children first (they draw above parents), reverse order = topmost last
    for (auto it = el.children.rbegin(); it != el.children.rend(); ++it) {
        if (const GuiElement* hit = hitIn(*it, px, py, el.zIndex, el.visible)) {
            int z = std::max(el.zIndex, it->zIndex);
            if (z >= bestZ) { best = hit; bestZ = z; }
        }
    }
    if (best) return best;
    if (el.abs.contains(px, py) && el.active) return &el;
    (void)parentZ;
    return nullptr;
}
const GuiElement* GuiScreen::hitTest(double px, double py) const {
    const GuiElement* best = nullptr;
    int bestZ = -2147483647;
    for (auto it = roots.rbegin(); it != roots.rend(); ++it) {
        if (const GuiElement* hit = hitIn(*it, px, py, 0, true)) {
            if (it->zIndex >= bestZ) { best = hit; bestZ = it->zIndex; }
        }
    }
    return best;
}

namespace {
bool isGuiObjectClass(const std::string& c) {
    return c == "GuiObject" || c == "Frame" || c == "TextButton" || c == "ImageButton" ||
           c == "TextLabel" || c == "ImageLabel" || c == "ScrollingFrame" || c == "TextBox" ||
           c == "ViewportFrame" || c == "CanvasGroup" || c == "GuiButton";
}
bool isButtonClass(const std::string& c) {
    return c == "TextButton" || c == "ImageButton" || c == "GuiButton";
}
UDim2Like udim2Of(const World& w, InstanceId id, const char* key) {
    UDim2Like u{};
    if (const Value* v = w.getProperty(id, key)) {
        if (const UDim2Value* u2 = v->as<UDim2Value>()) {
            u.scaleX = u2->x.scale; u.offsetX = u2->x.offset;
            u.scaleY = u2->y.scale; u.offsetY = u2->y.offset;
        }
    }
    return u;
}
bool boolOf(const World& w, InstanceId id, const char* key, bool dflt) {
    if (const Value* v = w.getProperty(id, key)) {
        if (const bool* b = v->as<bool>()) return *b;
    }
    return dflt;
}
void buildInto(const World& w, const Instance* inst, GuiElement& parentEl) {
    // GuiObject descendants become elements; non-GuiObject wrappers
    // (UIListLayout, UICorner, ...) are flattened through.
    if (!inst) return;
    for (InstanceId cid : inst->children) {
        const Instance* child = w.find(cid);
        if (!child) continue;
        if (!isGuiObjectClass(child->className)) {
            buildInto(w, child, parentEl);
            continue;
        }
        GuiElement el;
        el.id = child->id;
        el.className = child->className;
        el.name = child->name;
        el.position = udim2Of(w, child->id, "Position");
        el.size = udim2Of(w, child->id, "Size");
        if (const Value* ap = w.getProperty(child->id, "AnchorPoint")) {
            if (const Vector2Value* a = ap->as<Vector2Value>()) { el.anchorX = a->x; el.anchorY = a->y; }
            else if (const Vec3* a = ap->as<Vec3>()) { el.anchorX = a->x; el.anchorY = a->y; }
        }
        el.visible = boolOf(w, child->id, "Visible", true);
        el.active = boolOf(w, child->id, "Active", isButtonClass(child->className));
        if (const Value* z = w.getProperty(child->id, "ZIndex")) {
            if (const int64_t* i = z->as<int64_t>()) el.zIndex = (int)*i;
            else if (const double* d = z->as<double>()) el.zIndex = (int)*d;
        }
        if (const Value* t = w.getProperty(child->id, "Text")) {
            if (const std::string* st = t->as<std::string>()) el.text = *st;
        }
        const char* colorKey = isButtonClass(child->className) ? "BackgroundColor3" : "BackgroundColor3";
        if (const Value* c = w.getProperty(child->id, colorKey)) {
            if (const Vec3* rgb = c->as<Vec3>()) el.bgColor = *rgb;
        }
        if (const Value* c = w.getProperty(child->id, "Color")) {
            if (const Vec3* rgb = c->as<Vec3>()) el.bgColor = *rgb;
        }
        if (const Value* tr = w.getProperty(child->id, "BackgroundTransparency")) {
            if (const double* d = tr->as<double>()) el.bgTransparency = *d;
        }
        parentEl.children.push_back(std::move(el));
        buildInto(w, child, parentEl.children.back());
    }
}
void collectInto(const GuiElement& el, std::vector<const GuiElement*>& out) {
    if (!el.visible) return;
    out.push_back(&el);
    for (const auto& c : el.children) collectInto(c, out);
}
} // namespace

bool GuiScreen::rebuildFromWorld(const World& world) {
    roots.clear();
    const Instance* dm = nullptr;
    for (const Instance* n : world.all()) if (n->className == "DataModel") { dm = n; break; }
    if (!dm) return false;
    std::vector<InstanceId> screenGuis;
    // Game UI first (lower layer), CoreGui on top.
    if (const Instance* players = world.findChild(dm->id, "Players")) {
        InstanceId localPlayer = 0;
        if (const Value* lp = world.getProperty(players->id, "LocalPlayer")) {
            if (const RefValue* r = lp->as<RefValue>()) localPlayer = r->id;
        }
        if (localPlayer && world.find(localPlayer)) {
            if (const Instance* pg = world.findChild(localPlayer, "PlayerGui")) {
                for (InstanceId cid : pg->children) screenGuis.push_back(cid);
            }
        }
    }
    if (const Instance* core = world.findChild(dm->id, "CoreGui")) {
        for (InstanceId cid : core->children) screenGuis.push_back(cid);
    }
    if (const Instance* sgSvc = world.findChild(dm->id, "StarterGui")) {
        for (InstanceId cid : sgSvc->children) screenGuis.push_back(cid);
    }
    for (InstanceId gid : screenGuis) {
        const Instance* g = world.find(gid);
        if (!g || g->className != "ScreenGui") continue;
        GuiElement root;
        root.id = g->id;
        root.className = g->className;
        root.name = g->name;
        root.position = {};                 // ScreenGui has no Position/Size
        root.size = {1, 0, 1, 0};             // it always covers its root rect
        root.visible = boolOf(world, g->id, "Enabled", true);
        root.respectTopbarInset = !boolOf(world, g->id, "IgnoreGuiInset", false);
        buildInto(world, g, root);
        roots.push_back(std::move(root));
    }
    return !roots.empty();
}

void GuiScreen::collectDrawElements(std::vector<const GuiElement*>& out) const {
    out.clear();
    for (const auto& r : roots) collectInto(r, out);
}
} // namespace rove

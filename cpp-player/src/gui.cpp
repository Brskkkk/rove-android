#include "roveplayer/gui.hpp"
#include <algorithm>

namespace rove {
void GuiScreen::layoutInto(GuiElement& el, const Rect& parentAbs) {
    el.abs.x = parentAbs.x + el.position.scaleX * parentAbs.w + el.position.offsetX;
    el.abs.y = parentAbs.y + el.position.scaleY * parentAbs.h + el.position.offsetY;
    el.abs.w = el.size.scaleX * parentAbs.w + el.size.offsetX;
    el.abs.h = el.size.scaleY * parentAbs.h + el.size.offsetY;
    for (auto& c : el.children) layoutInto(c, el.abs);
}
void GuiScreen::layout() {
    Rect root = viewport;
    // TopbarSafeInsets: the usable rect starts below the top bar.
    root.y += topbarInsetBottom;
    root.h = std::max(0.0, root.h - topbarInsetBottom);
    for (auto& r : roots) layoutInto(r, root);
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
} // namespace rove

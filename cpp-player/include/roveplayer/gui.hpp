#pragma once
// PlayerGui layout + hit testing: where a tap lands, in viewport pixels.
// Behaviour spec: GuiService topbar inset (GUI_TOP_INSET /
// GUI_TOPBAR_LEFT in rustudio-core mech.rs) and engine gui_walk layout —
// ScreenGuis with TopbarSafeInsets start below the top bar, and a tap on
// an Active GuiButton fires Activated. This is the routing the v9 build
// rendered but never delivered taps through: hitTest must return the
// topmost ACTIVE element, and the input router consumes the tap there
// before camera look ever sees it.
#include "roveplayer/types.hpp"
#include "roveplayer/instance.hpp"
#include <string>
#include <vector>

namespace rove {
struct Rect {
    double x = 0, y = 0, w = 0, h = 0;
    bool contains(double px, double py) const {
        return px >= x && px < x + w && py >= y && py < y + h;
    }
};
struct UDim2Like { double scaleX = 0, offsetX = 0, scaleY = 0, offsetY = 0; };

struct GuiElement {
    uint64_t id = 0;
    std::string className;   // ScreenGui, Frame, TextButton, ImageButton, ...
    std::string name;
    UDim2Like position{};
    UDim2Like size{};
    bool active = false;     // GuiButton.Activated requires Active
    bool visible = true;
    bool respectTopbarInset = true;  // roots only: ScreenGui.IgnoreGuiInset=false
    double anchorX = 0.0, anchorY = 0.0;
    int zIndex = 1;
    std::string text;
    Vec3 bgColor{0.64, 0.64, 0.66};
    double bgTransparency = 0.0;
    Rect abs{};              // filled by layout()
    std::vector<GuiElement> children;
};

class GuiScreen {
public:
    Rect viewport{0, 0, 0, 0};
    double topbarInsetBottom = 48.0;   // TopbarSafeInsets: content starts here
    std::vector<GuiElement> roots;     // ScreenGuis / top-level elements

    void layout();
    // Rebuild roots from the live World: LocalPlayer.PlayerGui ScreenGuis
    // then DataModel.CoreGui ScreenGuis (later = on top for hit testing).
    // Returns true when any root was found. layout() must follow.
    bool rebuildFromWorld(const World& world);
    // Visible elements in draw order (parents before children).
    void collectDrawElements(std::vector<const GuiElement*>& out) const;
    // Topmost active, visible element under the point, or nullptr.
    // Higher ZIndex wins; later siblings win ties (render order).
    const GuiElement* hitTest(double px, double py) const;
private:
    static void layoutInto(GuiElement& el, const Rect& parentAbs);
    static const GuiElement* hitIn(const GuiElement& el, double px, double py,
                                   int parentZ, bool parentVisible);
};
} // namespace rove

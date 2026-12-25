// Host demo for milestone m1: a fake place joins by place ID, replication
// batches build the world, touch drives camera/gui/joystick, and the
// render list is printed. No network, no GPU, no Luau yet — those are
// the next milestones (see ARCHITECTURE.md). Run: make demo
#include "roveplayer/camera.hpp"
#include "roveplayer/gui.hpp"
#include "roveplayer/input.hpp"
#include "roveplayer/instance.hpp"
#include "roveplayer/join_target.hpp"
#include "roveplayer/place_id.hpp"
#include "roveplayer/render_list.hpp"
#include "roveplayer/replication.hpp"
#include <deque>
#include <cstdio>

using namespace rove;
int main() {
    auto placeId = parsePlaceId("https://www.roblox.com/games/189707/x");
    if (!placeId) { std::printf("bad place id\n"); return 1; }
    std::string err;
    auto shape = JoinTarget::place(*placeId).requestShape(err);
    std::printf("join: %s %s\n", shape ? shape->path.c_str() : "ERR", err.c_str());

    World world; ReplicationApplier applier(world);
    std::deque<Batch> queue;
    queue.push_back(Batch{1, {{OpKind::CreateInstance, 100, 0, "DataModel", "Place", "", Value(), ""}}});
    queue.push_back(Batch{2, {{OpKind::CreateInstance, 200, 100, "Workspace", "Workspace", "", Value(), ""},
                              {OpKind::CreateInstance, 300, 200, "Part", "Ground", "", Value(), ""},
                              {OpKind::SetProperty, 300, 0, "", "", "CFrame", Value(CFrame::identity({0, -2, 0})), ""},
                              {OpKind::SetProperty, 300, 0, "", "", "Size", Value(Vec3{64, 4, 64}), ""}}});
    auto drained = applier.drain(queue, 4000);
    std::printf("replication: %zu batches, %zu ops, world=%zu instances\n",
                drained.batches, drained.ops, world.size());

    GuiScreen gui; gui.viewport = {0, 0, 800, 400};
    GuiElement root; root.id = 1; root.className = "ScreenGui"; root.size = {1, 0, 1, 0};
    GuiElement play; play.id = 42; play.className = "TextButton"; play.name = "Play";
    play.active = true; play.text = "Play"; play.position = {0.5, -60, 0.5, -20}; play.size = {0, 120, 0, 40};
    root.children = {play}; gui.roots = {root}; gui.layout();

    OrbitCamera cam; InputRouter input(cam, &gui, 800, 400);
    input.onTouch({TouchEvent::Type::Down, 1, 400, 210});          // tap Play (center)
    std::printf("tap: guiTaps=%llu last=%llu camYaw=%.3f\n",
                (unsigned long long)input.guiTapCount,
                (unsigned long long)input.lastGuiTap.value_or(0), cam.yaw);
    input.onTouch({TouchEvent::Type::Down, 2, 600, 200});          // look drag
    input.onTouch({TouchEvent::Type::Move, 2, 700, 190});
    std::printf("look: camYaw=%.3f pitch=%.3f eye=(%.1f,%.1f,%.1f)\n", cam.yaw, cam.pitch,
                cam.eyePosition().x, cam.eyePosition().y, cam.eyePosition().z);
    input.onTouch({TouchEvent::Type::Down, 3, 80, 300});           // joystick up
    input.onTouch({TouchEvent::Type::Move, 3, 80, 250});
    Vec3 mv = input.moveDirection();
    std::printf("move: dir=(%.2f,%.2f,%.2f) jumpHeld=%d\n", mv.x, mv.y, mv.z, (int)input.jumpHeld);

    auto draws = buildRenderList(world, cam.eyePosition());
    std::printf("render list: %zu draws\n", draws.size());
    std::printf("demo ok (host core only; wire/luau/vulkan are later milestones)\n");
    return 0;
}

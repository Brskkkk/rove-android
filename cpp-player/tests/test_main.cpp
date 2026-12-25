// Host tests for the focused C++ player core (milestone m1).
// Plain asserts, no framework: every check prints PASS/FAIL and the
// process exits non-zero on any failure.
#include "roveplayer/camera.hpp"
#include "roveplayer/character.hpp"
#include "roveplayer/gui.hpp"
#include "roveplayer/input.hpp"
#include "roveplayer/instance.hpp"
#include "roveplayer/join_target.hpp"
#include "roveplayer/place_id.hpp"
#include "roveplayer/place_entry.hpp"
#include "roveplayer/render_list.hpp"
#include "roveplayer/replication.hpp"
#include "roveplayer/transport.hpp"
#include "roveplayer/bridge.hpp"
#include "roveplayer/replication_json.hpp"
#include "roveplayer/session.hpp"
#include "roveplayer/vm.hpp"
#include "roveplayer/luau_vm.hpp"
#include "roveplayer/player_scripts.hpp"
#include "roveplayer/assets.hpp"
#include <cmath>
#include <cstdio>
#include <deque>
#include <cstring>
#include <vector>

using namespace rove;
static int g_pass = 0, g_fail = 0;
#define CHECK(cond) do { if (cond) { ++g_pass; std::printf("PASS %s:%d %s\n", __FILE__, __LINE__, #cond); } \
    else { ++g_fail; std::printf("FAIL %s:%d %s\n", __FILE__, __LINE__, #cond); } } while (0)
static bool near(double a, double b, double eps = 1e-9) { return std::fabs(a - b) <= eps; }

static void testPlaceId() {
    CHECK(parsePlaceId("189707") == std::optional<uint64_t>(189707));
    CHECK(parsePlaceId("  92058723746328 ") == std::optional<uint64_t>(92058723746328ULL));
    CHECK(parsePlaceId("https://www.roblox.com/games/189707/Survive") == std::optional<uint64_t>(189707));
    CHECK(parsePlaceId("roblox://placeId=12345") == std::optional<uint64_t>(12345));
    CHECK(!parsePlaceId("hello").has_value());
    CHECK(!parsePlaceId("").has_value());
    CHECK(!parsePlaceId("0").has_value());
}
static void testWorld() {
    World w;
    InstanceId place = w.create("DataModel", "Place");
    InstanceId ws = w.create("Workspace", "Workspace", place);
    InstanceId part = w.create("Part", "SpawnPart", ws);
    CHECK(w.findChild(place, "Workspace") != nullptr);
    CHECK(w.findDescendant(place, "Workspace.SpawnPart") != nullptr);
    CHECK(w.findDescendant(place, "Workspace.Missing") == nullptr);
    CHECK(w.setProperty(part, "CFrame", Value(CFrame::identity({1, 2, 3}))));
    const Value* cf = w.getProperty(part, "CFrame");
    CHECK(cf && cf->as<CFrame>() && near(cf->as<CFrame>()->position.x, 1.0));
    CHECK(w.setAttribute(part, "Round", Value(std::string("1"))));
    CHECK(w.addTag(part, "Spawn"));
    CHECK(!w.collectDirty().empty());
    CHECK(w.collectDirty().empty());           // dirty flags cleared on collect
    InstanceId folder = w.create("Folder", "F", place);
    CHECK(w.reparent(part, folder));
    CHECK(w.findDescendant(place, "F.SpawnPart") != nullptr);
    CHECK(w.destroy(ws));
    CHECK(w.find(ws) == nullptr);
    CHECK(w.find(part) != nullptr);            // moved out before destroy
    CHECK(w.destroy(folder));
    CHECK(w.find(part) == nullptr);            // subtree destroy
}
static void testReplication() {
    World w; ReplicationApplier applier(w);
    InstanceId place = w.createWithId(100, "DataModel", "Place", 0);
    Batch b1{1, {{OpKind::CreateInstance, 200, place, "Workspace", "Workspace", "", Value(), ""}}};
    Batch b2{2, {{OpKind::CreateInstance, 300, 200, "Part", "Block", "", Value(), ""},
                 {OpKind::SetProperty, 300, 0, "", "", "Size", Value(Vec3{4, 1, 4}), ""}}};
    CHECK(applier.applyBatch(b1));
    CHECK(applier.applyBatch(b2));
    CHECK(!applier.applyBatch(b1));            // stale seq dropped
    CHECK(applier.counters().droppedStale == 1);
    CHECK(w.findDescendant(place, "Workspace.Block") != nullptr);
    CHECK(applier.applyBatch(Batch{0, {{OpKind::SetName, 300, 0, "", "Renamed", "", Value(), ""}}})); // seq 0 = unordered
    CHECK(w.findChild(200, "Renamed") != nullptr);
    std::deque<Batch> q;
    q.push_back(Batch{10, {{OpKind::AddTag, 300, 0, "", "", "", Value(), "Hot"}}});
    q.push_back(Batch{11, {{OpKind::RemoveTag, 300, 0, "", "", "", Value(), "Hot"}}});
    q.push_back(Batch{12, {{OpKind::SetAttribute, 300, 0, "", "", "Round", Value(int64_t{2}), ""}}});
    auto drained = applier.drain(q, 60L * 1000L);
    CHECK(drained.batches == 3 && drained.remaining == 0);
    CHECK(applier.lastSeq() == 12);
    q.push_back(Batch{13, {{OpKind::SetProperty, 999, 0, "", "", "X", Value(1.0), ""}}}); // missing target
    applier.drain(q, 1000);
    CHECK(applier.counters().failedOps >= 1);
}
static void testJoinTarget() {
    std::string err;
    auto place = JoinTarget::place(189707).requestShape(err);
    CHECK(place && place->path == "/v1/join-game" && err.empty());
    CHECK(place && place->fields.at("placeId") == "189707" && place->fields.at("isTeleport") == "false");
    auto tp = JoinTarget::teleport(189707, std::string("SECRETCODE")).requestShape(err);
    CHECK(tp && tp->fields.at("isTeleport") == "true");
    std::string described = JoinTarget::teleport(189707, std::string("SECRETCODE")).describe();
    CHECK(described.find("SECRETCODE") == std::string::npos);   // never printed whole
    CHECK(described.find("[REDACTED]") != std::string::npos);
    auto bad = JoinTarget::server(1, "not-a-uuid").requestShape(err);
    CHECK(!bad.has_value() && !err.empty());
    const char* job = "123e4567-e89b-12d3-a456-426614174000";
    auto srv = JoinTarget::server(1, job).requestShape(err);
    CHECK(srv && srv->path == "/v1/join-game-instance" && srv->fields.at("gameId") == job);
    auto priv = JoinTarget::privateServer(7, "linkcred", InviteKind::LinkCode).requestShape(err);
    CHECK(priv && priv->path == "/v1/join-private-game" && priv->fields.at("linkCode") == "linkcred");
    JoinTarget unplayable = JoinTarget::place(1); unplayable.isPlayable = false;
    CHECK(!unplayable.requestShape(err).has_value());
}
static void testCamera() {
    OrbitCamera cam;
    double yaw0 = cam.yaw, pitch0 = cam.pitch;
    Vec3 eye0 = cam.eyePosition();
    cam.applyLookDelta(100.0, 0.0);
    CHECK(!near(cam.yaw, yaw0));                       // drag rotates (v9 failure)
    CHECK((cam.eyePosition() - eye0).length() > 0.1);
    cam.applyLookDelta(0.0, -100000.0);                // hard up-drag: clamped
    CHECK(cam.pitch <= cam.maxPitch && !near(cam.pitch, pitch0));
    Vec3 heading = cam.viewHeading();
    CHECK(near(heading.y, 0.0) && heading.length() > 0.99);
    Vec3 eye1 = cam.eyePosition();
    cam.followTarget(cam.focus + Vec3{10, 0, 0});      // character moved
    Vec3 eye2 = cam.eyePosition();
    CHECK(near((eye2 - eye1).x, 10.0) && near((eye2 - eye1).y, 0.0));
    cam.zoomBy(1000.0);
    CHECK(cam.distance == cam.minDistance);
}
static GuiScreen makeGui() {
    GuiScreen gui; gui.viewport = {0, 0, 800, 400}; gui.topbarInsetBottom = 48.0;
    GuiElement screen; screen.id = 1; screen.className = "ScreenGui"; screen.name = "PlayerGuiTest";
    screen.size = {1, 0, 1, 0};
    GuiElement button; button.id = 42; button.className = "TextButton"; button.name = "Play";
    button.active = true; button.text = "Play";
    button.position = {0, 100, 0, 0}; button.size = {0, 120, 0, 40};
    GuiElement passive; passive.id = 43; passive.className = "Frame"; passive.name = "Cover";
    passive.active = false; passive.position = {0, 100, 0, 0}; passive.size = {0, 120, 0, 40};
    screen.children = {button, passive};   // passive drawn later (above) but not Active
    gui.roots = {screen};
    gui.layout();
    return gui;
}
static void testGuiAndInput() {
    GuiScreen gui = makeGui();
    // Button abs rect: x=100, y=48 (below topbar inset), w=120, h=40
    const GuiElement* hit = gui.hitTest(110, 55);
    CHECK(hit && hit->id == 42);
    CHECK(gui.hitTest(110, 40) == nullptr);            // inside topbar band: inset shifted it
    CHECK(gui.hitTest(500, 200) == nullptr);
    OrbitCamera cam; InputRouter router(cam, &gui, 800, 400);
    double yaw0 = cam.yaw;
    router.onTouch({TouchEvent::Type::Down, 1, 110, 55});     // tap game button
    CHECK(router.guiTapCount == 1 && router.lastGuiTap == std::optional<uint64_t>(42));
    CHECK(near(cam.yaw, yaw0) && !router.looking);             // consumed, no camera drag
    router.onTouch({TouchEvent::Type::Up, 1, 110, 55});
    router.onTouch({TouchEvent::Type::Down, 2, 600, 200});     // right-side drag = look
    router.onTouch({TouchEvent::Type::Move, 2, 700, 200});
    CHECK(!near(cam.yaw, yaw0) && router.cameraDragSamples >= 1);
    router.onTouch({TouchEvent::Type::Up, 2, 700, 200});
    router.onTouch({TouchEvent::Type::Down, 3, 80, 300});      // left-side = joystick
    router.onTouch({TouchEvent::Type::Move, 3, 80, 240});      // push up = forward
    CHECK(router.joystickActive && router.stickDeflection.y < -0.5);
    Vec3 dir = router.moveDirection();
    CHECK(dir.length() > 0.5 && near(dir.y, 0.0));
    router.onTouch({TouchEvent::Type::Up, 3, 80, 240});
    CHECK(!router.joystickActive && near(router.moveDirection().length(), 0.0));
    router.pressJump();
    CHECK(router.consumeJumpPressed());
    CHECK(!router.consumeJumpPressed());               // edge fires once
    router.releaseJump();
}
static void testRenderList() {
    World w;
    InstanceId place = w.create("DataModel", "Place");
    InstanceId ws = w.create("Workspace", "Workspace", place);
    auto addPart = [&](const char* name, Vec3 pos) {
        InstanceId id = w.create("Part", name, ws);
        w.setProperty(id, "CFrame", Value(CFrame::identity(pos)));
        w.setProperty(id, "Size", Value(Vec3{4, 4, 4}));
        return id;
    };
    addPart("Near", {0, 0, 0});
    addPart("Far", {100, 0, 0});
    addPart("Culled", {10000, 0, 0});
    w.create("Folder", "NotAPart", ws);
    auto list = buildRenderList(w, {0, 0, 0}, 512.0);
    CHECK(list.size() == 2);
    CHECK(list.size() == 2 && list[0].distance >= list[1].distance);  // far first
    CHECK(isRenderableClass("MeshPart") && !isRenderableClass("Folder"));
    // Rotation + Color + Transparency ride along into the draw command.
    CFrame rot; rot.position = {0, 0, 0}; rot.right = {0,0,-1}; rot.up = {0,1,0}; rot.look = {-1,0,0};
    InstanceId tinted = w.create("Part", "Tinted", ws);
    w.setProperty(tinted, "CFrame", Value(rot));
    w.setProperty(tinted, "Size", Value(Vec3{2, 2, 2}));
    w.setProperty(tinted, "Color", Value(Vec3{1.0, 0.25, 0.5}));
    w.setProperty(tinted, "Transparency", Value(0.25));
    auto list2 = buildRenderList(w, {0, 0, 0}, 512.0);
    const DrawCommand* tc = nullptr;
    for (auto& d : list2) if (d.instance == tinted) tc = &d;
    CHECK(tc != nullptr);
    CHECK(tc && near(tc->color.y, 0.25) && near(tc->color.z, 0.5));
    CHECK(tc && near(tc->transparency, 0.25));
    CHECK(tc && near(tc->look.x, -1.0) && near(tc->right.z, -1.0));
    // Model matrix: unit-cube corner (0.5,0.5,0.5) -> pos + R*(size/2)
    if (tc) {
        Mat4 model = modelMatrix(*tc);
        // world = col0*0.5 + col1*0.5 + col2*0.5 + col3 ; col2 = -look*size.z
        double wx = model.at(0,0)*0.5 + model.at(1,0)*0.5 + model.at(2,0)*0.5 + model.at(3,0);
        double wy = model.at(0,1)*0.5 + model.at(1,1)*0.5 + model.at(2,1)*0.5 + model.at(3,1);
        double wz = model.at(0,2)*0.5 + model.at(1,2)*0.5 + model.at(2,2)*0.5 + model.at(3,2);
        CHECK(near(wx, 1.0, 1e-6) && near(wy, 1.0, 1e-6) && near(wz, -1.0, 1e-6));
    }
    // View matrix: camera at (0,0,10) looking at origin maps origin to (0,0,-10).
    CFrame cam = CFrame::lookAt({0,0,10}, {0,0,0});
    Mat4 view = viewMatrix(cam);
    double vx = view.at(0,0)*0 + view.at(1,0)*0 + view.at(2,0)*0 + view.at(3,0);
    double vz = view.at(0,2)*0 + view.at(1,2)*0 + view.at(2,2)*0 + view.at(3,2);
    CHECK(near(vx, 0.0, 1e-6) && near(vz, -10.0, 1e-6));
    // Shape kind + mesh/texture ids ride into the draw command (v9
    // scene.rs semantics; the Vulkan shell still draws sized cubes).
    auto shapePart = [&](const char* name, const char* cls, int64_t shapeEnum) {
        InstanceId id = w.create(cls, name, ws);
        w.setProperty(id, "CFrame", Value(CFrame::identity({0, 0, 0})));
        w.setProperty(id, "Size", Value(Vec3{2, 2, 2}));
        if (shapeEnum >= 0) w.setProperty(id, "Shape", Value(shapeEnum));
        return id;
    };
    InstanceId ball = shapePart("BallP", "Part", 0);
    InstanceId cyl = shapePart("CylP", "Part", 2);
    InstanceId wedgeProp = shapePart("WedgeProp", "Part", 3);
    InstanceId blockP = shapePart("BlockP", "Part", 1);
    InstanceId wedgeCls = shapePart("WedgeCls", "WedgePart", -1);
    InstanceId cornerCls = shapePart("CornerCls", "CornerWedgePart", -1);
    InstanceId meshPart = shapePart("MeshP", "MeshPart", -1);
    w.setProperty(meshPart, "MeshId", Value(std::string("rbxassetid://111")));
    w.setProperty(meshPart, "TextureID", Value(std::string("rbxassetid://222")));
    InstanceId meshPart2 = shapePart("MeshP2", "MeshPart", -1);
    w.setProperty(meshPart2, "MeshContent", Value(std::string("rbxassetid://333")));
    w.setProperty(meshPart2, "TextureContent", Value(std::string("rbxassetid://444")));
    w.setProperty(meshPart2, "MeshId", Value(std::string("")));
    InstanceId smParent = shapePart("SmParent", "Part", -1);
    InstanceId sm = w.create("SpecialMesh", "SpecialMesh", smParent);
    w.setProperty(sm, "MeshId", Value(std::string("rbxassetid://555")));
    w.setProperty(sm, "TextureId", Value(std::string("rbxassetid://666")));
    w.setProperty(sm, "MeshType", Value(int64_t{3}));
    w.setProperty(sm, "Scale", Value(Vec3{2, 3, 4}));
    w.setProperty(sm, "Offset", Value(Vec3{1, 0, -1}));
    auto list3 = buildRenderList(w, {0, 0, 0}, 512.0);
    auto findCmd = [&](InstanceId id) -> const DrawCommand* {
        for (auto& d : list3) if (d.instance == id) return &d;
        return nullptr;
    };
    CHECK(findCmd(ball) && findCmd(ball)->shape == ShapeKind::Ball);
    CHECK(findCmd(cyl) && findCmd(cyl)->shape == ShapeKind::Cylinder);
    CHECK(findCmd(wedgeProp) && findCmd(wedgeProp)->shape == ShapeKind::Wedge);
    CHECK(findCmd(blockP) && findCmd(blockP)->shape == ShapeKind::Block);
    CHECK(findCmd(wedgeCls) && findCmd(wedgeCls)->shape == ShapeKind::Wedge);
    CHECK(findCmd(cornerCls) && findCmd(cornerCls)->shape == ShapeKind::CornerWedge);
    const DrawCommand* mp = findCmd(meshPart);
    CHECK(mp && mp->meshId == "rbxassetid://111" && mp->textureId == "rbxassetid://222" && mp->meshFitToPart);
    const DrawCommand* mp2 = findCmd(meshPart2);
    CHECK(mp2 && mp2->meshId == "rbxassetid://333" && mp2->textureId == "rbxassetid://444");
    const DrawCommand* smc = findCmd(smParent);
    CHECK(smc && smc->meshId == "rbxassetid://555" && smc->textureId == "rbxassetid://666" && !smc->meshFitToPart);
    CHECK(smc && smc->shape == ShapeKind::Ball);
    CHECK(smc && near(smc->meshScale.y, 3.0) && near(smc->meshScale.z, 4.0) && near(smc->meshOffset.x, 1.0) && near(smc->meshOffset.z, -1.0));
    const DrawCommand* bp = findCmd(blockP);
    CHECK(bp && bp->shape == ShapeKind::Block && bp->meshId.empty() && bp->textureId.empty() && !bp->meshFitToPart);
    // Perspective: point in front (-Z) lands in [0,1] clip z after divide.
    Mat4 proj = perspectiveMatrix(1.2, 16.0/9.0, 0.1, 1000.0);
    Mat4 mvp = matMul(proj, view);
    double cz = mvp.at(0,2)*0 + mvp.at(1,2)*0 + mvp.at(2,2)*0 + mvp.at(3,2);
    double cw = mvp.at(0,3)*0 + mvp.at(1,3)*0 + mvp.at(2,3)*0 + mvp.at(3,3);
    CHECK(cw > 0 && cz/cw > 0.0 && cz/cw < 1.0);
}
static void testHonestStubs() {
    NullVm vm; std::string err;
    CHECK(!vm.linked());
    CHECK(!vm.runChunk("print(1)", err) && err.find("not linked") != std::string::npos);
    NullTransport tr;
    CHECK(!tr.connect(JoinTarget::place(1), "cookie-ref", err) && !err.empty());
    CHECK(!tr.poll().has_value());
}

struct FakeTransport : Transport {
    std::vector<JoinTarget> connects;
    std::vector<std::string> cookies;
    std::deque<TransportEvents> script;
    bool connect(const JoinTarget& t, const std::string& c, std::string&) override {
        connects.push_back(t); cookies.push_back(c); return true;
    }
    std::optional<TransportEvents> poll() override {
        if (script.empty()) return std::nullopt;
        auto v = script.front(); script.pop_front(); return v;
    }
    void sendInput(const Vec3&, bool) override {}
    void disconnect() override {}
};
static Batch makeCreateBatch(uint64_t seq, InstanceId id) {
    Batch b; b.seq = seq;
    Op op; op.kind = OpKind::CreateInstance; op.target = id; op.className = "Workspace"; op.name = "Workspace";
    b.ops.push_back(op);
    return b;
}
static void testBridgeAndTeleport() {
    // Idle redirects are ignored, whichever shape they arrive in.
    FakeTransport idle;
    PlayerSession s0(idle);
    std::string err;
    Redirect stray; stray.placeId = 999;
    CHECK(!s0.handleTeleport(stray, err));
    CHECK(s0.ignoredRedirects() == 1 && idle.connects.empty());

    FakeTransport fake;
    PlayerSession s(fake);
    s.settings().cookieRef = "cookie-ref-test";
    s.settings().graphicsQuality = 0.75;
    CHECK(s.joinPlace(123, err));
    CHECK(s.state() == PlayerSession::State::Playing && s.currentPlace() == 123);
    CHECK(fake.connects.size() == 1 && !fake.connects[0].isTeleport);
    CHECK(!s.joinPlace(5, err));  // already in a place (v9 rule)

    // One replication batch lands in the world.
    TransportEvents ev1; ev1.batches.push_back(makeCreateBatch(1, 7));
    fake.script.push_back(ev1);
    s.frame();
    CHECK(s.world().size() == 1);

    // Sea switch: same place, new reserved code. Old world/seq must die,
    // auth + settings survive, rejoins counted, code never in status text.
    TransportEvents sea;
    Redirect seaR; seaR.placeId = 123; seaR.reservedServerAccessCode = "sea-2";
    sea.redirect = seaR;
    fake.script.push_back(sea);
    uint64_t gpuBefore = s.gpuGeneration();
    s.frame();
    CHECK(s.world().size() == 0);
    CHECK(s.gpuGeneration() == gpuBefore + 1);
    CHECK(s.applier().lastSeq() == 0);
    CHECK(s.currentPlace() == 123 && s.teleportRejoins() == 1);
    CHECK(s.settings().cookieRef == "cookie-ref-test" && s.settings().graphicsQuality == 0.75);
    CHECK(fake.connects.size() == 2 && fake.connects[1].isTeleport);
    CHECK(fake.connects[1].reservedServerAccessCode.value_or("") == "sea-2");
    CHECK(fake.cookies.size() == 2 && fake.cookies[1] == "cookie-ref-test");
    CHECK(s.statusLine().find("sea-2") == std::string::npos);
    CHECK(s.state() == PlayerSession::State::Playing);

    // Seq restarted at 1 for the new place: accepted, not dropped stale.
    TransportEvents ev2; ev2.batches.push_back(makeCreateBatch(1, 9));
    fake.script.push_back(ev2);
    s.frame();
    CHECK(s.world().size() == 1 && s.applier().counters().droppedStale == 0);

    // Cross-place teleport, then a bare redirect (no target): rejoin the
    // current place with no code — the E-2 fallback.
    TransportEvents cross; Redirect crossR; crossR.placeId = 456; cross.redirect = crossR;
    fake.script.push_back(cross); s.frame();
    CHECK(s.currentPlace() == 456 && s.teleportRejoins() == 2);
    CHECK(fake.connects.back().isTeleport && fake.connects.back().placeId == 456);
    CHECK(!fake.connects.back().reservedServerAccessCode.has_value());
    TransportEvents bare; Redirect bareR; bare.redirect = bareR;
    fake.script.push_back(bare); s.frame();
    CHECK(s.currentPlace() == 456 && s.teleportRejoins() == 3);

    // Fourth redirect in one manual join: bound hit, session fails closed.
    TransportEvents fourth; Redirect fourthR; fourthR.placeId = 789; fourth.redirect = fourthR;
    fake.script.push_back(fourth); s.frame();
    CHECK(s.state() == PlayerSession::State::Failed);
    CHECK(s.teleportRejoins() == 3 && fake.connects.size() == 4);
    CHECK(s.lastError().find("limit") != std::string::npos);

    // Manual rejoin resets the bound; leave returns to idle.
    CHECK(s.joinPlace(123, err));
    CHECK(s.teleportRejoins() == 0 && s.state() == PlayerSession::State::Playing);
    s.leave();
    CHECK(s.state() == PlayerSession::State::Idle && s.currentPlace() == 0);
    CHECK(!s.handleTeleport(fourthR, err));
}
static void testBridgeTransportFakeApi() {
    struct State {
        int joins = 0; uint64_t place = 0; int teleport = 0;
        std::string code, cookie; bool pending = false; bool destroyed = false;
    };
    static State* st = nullptr;
    State local; st = &local;
    BridgeApi api;
    api.create = [] { return static_cast<void*>(st); };
    api.join = [](void*, uint64_t place, int tp, const char* code, const char* cookie) {
        st->joins++; st->place = place; st->teleport = tp;
        st->code = code ? code : ""; st->cookie = cookie ? cookie : "";
        return 0;
    };
    api.running = [](void*) { return 1; };
    api.takeRedirect = [](void*, uint64_t* place, int* hasPlace, char** code) {
        if (!st->pending) return 0;
        st->pending = false; *place = 77; *hasPlace = 1;
        *code = strdup("bridge-sea");
        return 1;
    };
    api.freeString = [](char* p) { std::free(p); };
    api.requestStop = [](void*) {};
    api.destroy = [](void*) { st->destroyed = true; };
    RoveBridgeTransport tr(api);
    std::string err;
    CHECK(tr.connect(JoinTarget::teleport(9, "code-1"), "cookie-ref-9", err));
    CHECK(local.joins == 1 && local.place == 9 && local.teleport == 1);
    CHECK(local.code == "code-1" && local.cookie == "cookie-ref-9");
    CHECK(tr.connected() && tr.lastPlace() == 9);
    CHECK(tr.poll().has_value());  // running, no redirect yet
    local.pending = true;
    auto ev = tr.poll();
    CHECK(ev.has_value() && ev->redirect.has_value());
    CHECK(ev && ev->redirect && ev->redirect->placeId == 77);
    CHECK(ev && ev->redirect && ev->redirect->reservedServerAccessCode.value_or("") == "bridge-sea");
    tr.disconnect();
    CHECK(!tr.connected() && local.destroyed);
    st = nullptr;
}


static void testReplicationJson() {
    ReplicationJsonConverter conv;
    Batch batch;
    std::string err;
    // Child arrives before its parent (receipt order), then parent, a set
    // with $ref + rename + attribute snapshot, one attribute action, one event.
    const char* chunk1 = R"JSON({
      "actions":[
        {"kind":"create","id":"1:10","node":{"id":"1:10","class_name":"Part","name":"Spawn","parent":"1:99",
          "properties":{"Size":{"$vector3":[4,1,4]},"Anchored":true,
                        "CFrame":{"$cframe":{"position":[1,2,3],"rotation_id":2}}},
          "attributes_known":true,"attributes":{"Round":{"$int":2}}}},
        {"kind":"create","id":"1:99","node":{"id":"1:99","class_name":"Workspace","name":"Workspace","parent":"0:1"}},
        {"kind":"set","id":"1:10","fields":{"Name":"Renamed","Target":{"$ref":"1:99"}},
          "attribute_snapshot":{"attributes_known":true,"attributes":{"Level":5}}},
        {"kind":"attribute","id":"1:10","attribute_update":{"known":true,"name":"Mode","value":"fast"}},
        {"kind":"event","id":"1:99","name":"Something"}
      ],
      "initial_world_tag":true,"completed":true
    })JSON";
    CHECK(conv.convertChunk(chunk1, batch, err));
    CHECK(batch.seq == 1 && batch.initialWorldTag && batch.completedChunk);
    CHECK(batch.ops.size() == 11);
    CHECK(conv.stats().creates == 2 && conv.stats().sets == 1);
    CHECK(conv.stats().attributes == 1 && conv.stats().eventsSkipped == 1);
    CHECK(conv.mappedId("1:10") != 0 && conv.mappedId("1:99") != 0 && conv.mappedId("nope") == 0);

    World w;
    ReplicationApplier applier(w);
    CHECK(applier.applyBatch(batch));
    InstanceId ws = conv.mappedId("1:99");
    InstanceId part = conv.mappedId("1:10");
    CHECK(w.find(ws) && w.find(ws)->className == "Workspace");
    Instance* renamed = w.findChild(ws, "Renamed");   // waiting-parent reparent + SetName landed
    CHECK(renamed && renamed->id == part);
    const Value* size = w.getProperty(part, "Size");
    CHECK(size && size->as<Vec3>() && near(size->as<Vec3>()->x, 4.0) && near(size->as<Vec3>()->z, 4.0));
    const Value* cf = w.getProperty(part, "CFrame");
    CHECK(cf && cf->as<CFrame>());
    CHECK(cf && near(cf->as<CFrame>()->position.y, 2.0));
    CHECK(cf && near(cf->as<CFrame>()->look.z, -1.0) && near(cf->as<CFrame>()->right.x, 1.0));  // selector 2 = identity basis
    const Value* target = w.getProperty(part, "Target");
    CHECK(target && target->as<RefValue>() && target->as<RefValue>()->id == ws);
    CHECK(renamed && renamed->attributes.count("Round") && renamed->attributes["Round"].as<int64_t>() && *renamed->attributes["Round"].as<int64_t>() == 2);
    CHECK(renamed && renamed->attributes.count("Level") && renamed->attributes["Level"].as<int64_t>() && *renamed->attributes["Level"].as<int64_t>() == 5);
    CHECK(renamed && renamed->attributes.count("Mode") && renamed->attributes["Mode"].as<std::string>() && *renamed->attributes["Mode"].as<std::string>() == "fast");

    // Packed quaternion (identity) + an unknown action kind.
    const char* chunk2 = R"JSON({"actions":[
      {"kind":"set","id":"1:10","fields":{"CFrame":{"$cframe":{"position":[7,8,9],"rotation_id":0,"packed_rotation":"0000000000c0"}}}},
      {"kind":"mystery","id":"1:10"}
    ],"completed":true})JSON";
    Batch b2;
    CHECK(conv.convertChunk(chunk2, b2, err));
    CHECK(b2.seq == 2 && conv.stats().unknownActions == 1);
    CHECK(applier.applyBatch(b2));
    const Value* cf2 = w.getProperty(part, "CFrame");
    CHECK(cf2 && cf2->as<CFrame>() && near(cf2->as<CFrame>()->position.x, 7.0));
    CHECK(cf2 && near(cf2->as<CFrame>()->up.y, 1.0) && near(cf2->as<CFrame>()->look.z, -1.0));

    // $color3 converts to a Vec3 color (render_list reads it as Part.Color).
    {
        Batch bc; std::string e2;
        // part was removed below in older flow? No: still present here.
        CHECK(conv.convertChunk(R"JSON({"actions":[{"kind":"set","id":"1:10","fields":{"Color":{"$color3":[0.2,0.4,0.6]}}}],"completed":true})JSON", bc, e2));
        CHECK(applier.applyBatch(bc));
        const Value* col = w.getProperty(part, "Color");
        CHECK(col && col->as<Vec3>() && near(col->as<Vec3>()->y, 0.4));
    }
    // Remove destroys; malformed chunks fail without producing a batch.
    Batch b3;
    CHECK(conv.convertChunk(R"JSON({"actions":[{"kind":"remove","id":"1:10"}],"completed":true})JSON", b3, err));
    CHECK(applier.applyBatch(b3));
    CHECK(w.find(part) == nullptr);
    Batch bad;
    CHECK(!conv.convertChunk("not json", bad, err));
    CHECK(!conv.convertChunk("[]", bad, err));

    // reset() (teleport/leave) drops wire-id mapping and restarts seq.
    conv.reset();
    CHECK(conv.mappedId("1:99") == 0);
    Batch b4;
    CHECK(conv.convertChunk(R"JSON({"actions":[]})JSON", b4, err));
    CHECK(b4.seq == 1 && b4.ops.empty() && b4.completedChunk);
}

static void testBridgeChunkPoll() {
    struct State { bool served = false; };
    static State* st = nullptr;
    State local; st = &local;
    BridgeApi api;
    api.create = [] { return static_cast<void*>(st); };
    api.join = [](void*, uint64_t, int, const char*, const char*) { return 0; };
    api.running = [](void*) { return 1; };
    api.takeRedirect = [](void*, uint64_t*, int*, char**) { return 0; };
    api.freeString = [](char* p) { std::free(p); };
    api.requestStop = [](void*) {};
    api.destroy = [](void*) {};
    api.takeChunkJson = [](void*, int) {
        if (st->served) return static_cast<char*>(nullptr);
        st->served = true;
        return strdup(R"JSON({"actions":[{"kind":"create","id":"9:1","node":{"id":"9:1","class_name":"Workspace","name":"Workspace","parent":null}}],"completed":true})JSON");
    };
    RoveBridgeTransport tr(api);
    std::string err;
    CHECK(tr.connect(JoinTarget::place(5), "", err));
    auto ev = tr.poll();
    CHECK(ev.has_value() && ev->batches.size() == 1);
    CHECK(ev && ev->batches[0].ops.size() == 1 && ev->batches[0].ops[0].kind == OpKind::CreateInstance);
    CHECK(tr.replicationStats().creates == 1 && tr.replicationStats().batches == 1);
    auto ev2 = tr.poll();  // drained: running, no batches
    CHECK(ev2.has_value() && ev2->batches.empty() && !ev2->redirect.has_value());
    tr.disconnect();
    st = nullptr;
}


static void testConverterReverseAndPoseKey() {
    ReplicationJsonConverter conv;
    Batch batch;
    std::string err;
    CHECK(conv.convertChunk(R"JSON({"actions":[
      {"kind":"create","id":"3:17","node":{"id":"3:17","class_name":"Model","name":"Character","parent":"0:1"}},
      {"kind":"create","id":"0:5","node":{"id":"0:5","class_name":"Folder","name":"Odd","parent":"0:1"}},
      {"kind":"create","id":"garbage","node":{"id":"garbage","class_name":"Folder","name":"NoColon","parent":"0:1"}}
    ],"completed":true})JSON", batch, err));
    InstanceId root = conv.mappedId("3:17");
    CHECK(root != 0);
    CHECK(conv.wireIdFor(root) == std::optional<std::string>("3:17"));
    CHECK(conv.poseRootKey(root) == std::optional<uint64_t>((3ULL << 32) | 17ULL));
    CHECK(!conv.poseRootKey(conv.mappedId("0:5")).has_value());       // scope 0 rejected (v9 parity)
    CHECK(!conv.poseRootKey(conv.mappedId("garbage")).has_value());   // no colon
    CHECK(!conv.wireIdFor(999999).has_value());
    CHECK(!conv.poseRootKey(999999).has_value());
}

static void testBridgeUplinkFakeApi() {
    struct State {
        uint64_t root = 0; float pos[3] = {0,0,0}; double rot[9] = {0};
        double vel[3] = {0,0,0}; int grounded = -1; int hstate = -1; int poses = 0;
        std::string hum, rootWire; uint32_t queuedState = 0; int queued = 0; int clears = 0;
    };
    static State* st = nullptr;
    State local; st = &local;
    BridgeApi api;
    api.create = [] { return static_cast<void*>(st); };
    api.join = [](void*, uint64_t, int, const char*, const char*) { return 0; };
    api.running = [](void*) { return 1; };
    api.takeRedirect = [](void*, uint64_t*, int*, char**) { return 0; };
    api.freeString = [](char* p) { std::free(p); };
    api.requestStop = [](void*) {};
    api.destroy = [](void*) {};
    api.setCharacterPose = [](void*, uint64_t root, const float* p, const double* r,
                              const double* v, int grounded, int hs) {
        st->root = root; st->grounded = grounded; st->hstate = hs; ++st->poses;
        for (int i = 0; i < 3; ++i) { st->pos[i] = p[i]; st->vel[i] = v[i]; }
        for (int i = 0; i < 9; ++i) st->rot[i] = r[i];
        return root == 0 ? 0 : 1;
    };
    api.clearCharacterPose = [](void*) { ++st->clears; };
    api.queueHumanoidState = [](void*, const char* hum, const char* root, uint32_t state) {
        st->hum = hum; st->rootWire = root; st->queuedState = state; ++st->queued;
        return 0;
    };
    RoveBridgeTransport tr(api);
    std::string err;
    CHECK(tr.connect(JoinTarget::place(5), "", err));
    CharacterPoseInput pose;
    pose.rootKey = (3ULL << 32) | 17ULL;
    pose.position = {1, 2, 3};
    pose.velocity = {0, -4, 0.5};
    pose.grounded = false;
    pose.humanoidState = 5;  // Freefall
    CHECK(tr.sendCharacterPose(pose));
    CHECK(local.root == pose.rootKey && local.hstate == 5 && local.grounded == 0);
    CHECK(near(local.pos[1], 2.0) && near(local.vel[1], -4.0));
    CHECK(near(local.rot[0], 1.0) && near(local.rot[4], 1.0));
    pose.rootKey = 0;
    CHECK(!tr.sendCharacterPose(pose));  // root 0 never reaches the bridge
    CHECK(tr.queueHumanoidState("3:18", "3:17", 3));
    CHECK(local.hum == "3:18" && local.rootWire == "3:17" && local.queuedState == 3);
    tr.clearCharacterPose();
    CHECK(local.clears == 1);
    tr.disconnect();
    // Without the uplink fns bound, sends fail honestly instead of faking.
    RoveBridgeTransport bare(api);
    BridgeApi thin = api; thin.setCharacterPose = nullptr; thin.queueHumanoidState = nullptr;
    RoveBridgeTransport tr2(thin);
    CHECK(tr2.connect(JoinTarget::place(5), "", err));
    CHECK(!tr2.sendCharacterPose(pose));
    CHECK(!tr2.queueHumanoidState("3:18", "3:17", 3));
    tr2.disconnect();
    st = nullptr;
}


static void testPlaceEntry() {
    PlaceEntry e;
    CHECK(e.text().empty() && !e.canJoin());
    CHECK(e.appendDigit('1'));
    CHECK(!e.appendDigit('a'));            // non-digits filtered
    CHECK(!e.appendDigit(' '));
    CHECK(e.appendDigit('2'));
    CHECK(e.text() == "12");
    uint64_t joined = 0;
    CHECK(!e.submit(joined) == false);     // "12" is a valid place id
    CHECK(joined == 12);
    e.clear();
    CHECK(e.text().empty() && e.error().empty());
    CHECK(!e.submit(joined));              // empty: honest error, no join
    CHECK(!e.error().empty());
    CHECK(!e.canJoin());
    e.backspace();                          // safe on empty
    for (char d : std::string("189707")) e.appendDigit(d);
    CHECK(e.canJoin() && e.parsed() == std::optional<uint64_t>(189707));
    CHECK(e.submit(joined) && joined == 189707);
    e.backspace();
    CHECK(e.text() == "18970");
    PlaceEntry full;                        // buffer cap
    for (int i = 0; i < 30; ++i) full.appendDigit('7');
    CHECK(full.text().size() == PlaceEntry::kMaxDigits);
    // Keypad layout + hit test (800x450 viewport).
    auto keys = placeEntryLayout(800, 450);
    CHECK(keys.size() == 13);
    const EntryKey* five = nullptr;
    const EntryKey* join = nullptr;
    for (const auto& k : keys) {
        if (k.kind == EntryKey::Kind::Digit && k.digit == '5') five = &k;
        if (k.kind == EntryKey::Kind::Join) join = &k;
    }
    CHECK(five != nullptr && join != nullptr);
    if (five) {
        double cx = five->rect.x + five->rect.w / 2;
        double cy = five->rect.y + five->rect.h / 2;
        const EntryKey* hit = hitPlaceEntryKey(keys, cx, cy);
        CHECK(hit && hit->kind == EntryKey::Kind::Digit && hit->digit == '5');
    }
    CHECK(hitPlaceEntryKey(keys, -10, -10) == nullptr);
    if (join) CHECK(join->rect.w > 200);    // JOIN spans all three columns
    // Apply: digits append, JOIN with content submits, empty JOIN errors.
    PlaceEntry e2;
    uint64_t out = 0;
    for (char want : {'4', '2'})
        for (const auto& k : keys) if (k.digit == want) applyPlaceEntryKey(e2, k, out);
    CHECK(e2.text() == "42");
    if (join) CHECK(applyPlaceEntryKey(e2, *join, out) && out == 42);
    PlaceEntry e3;
    if (join) CHECK(!applyPlaceEntryKey(e3, *join, out) && !e3.error().empty());
    // Display strip sits above the first key row.
    Rect disp = placeEntryDisplayRect(800, 450);
    CHECK(disp.w > 0 && disp.h > 0 && !keys.empty() && disp.y + disp.h <= keys[0].rect.y + 1);
    // Ortho screen mapping endpoints (entries, column-major).
    Mat4 o = orthoMatrix(800, 450);
    CHECK(near(o.m[0], 2.0 / 800.0, 1e-6) && near(o.m[5], -2.0 / 450.0, 1e-6));
    CHECK(near(o.m[12], -1.0) && near(o.m[13], 1.0));
}


static void testLuauVm() {
    NativeLuauVm vm;
    CHECK(vm.linked());
    std::string err;
    double v = 0;
    CHECK(vm.runChunkNumber("return 6 * 7", v, err) && near(v, 42));
    // Datatype bindings: Vector3 / Color3 / CFrame fields and math.
    CHECK(vm.runChunkNumber(
        "local v = Vector3.new(1, 2, 3)\n"
        "local c = Color3.new(0.5, 0.25, 1)\n"
        "local f = CFrame.new(10, 5, 0)\n"
        "return v.Y + c.B + f.Position.X", v, err) && near(v, 13));
    CHECK(vm.runChunkNumber(
        "local a = Vector3.new(1, 2, 3) + Vector3.new(10, 20, 30)\nreturn a.Z", v, err)
        && near(v, 33));
    CHECK(vm.runChunkNumber("return Vector3.new(3, 4, 0).Magnitude", v, err) && near(v, 5));
    CHECK(vm.runChunkNumber("return (2 * Vector3.new(1, 1, 1)).X", v, err) && near(v, 2));
    CHECK(vm.runChunkNumber(
        "return typeof(Vector3.new(0,0,0)) == 'Vector3' and 7 or 0", v, err) && near(v, 7));
    CHECK(vm.runChunkNumber(
        "local c = CFrame.new(1, 2, 3) return c.Position.Y + c.Z", v, err) && near(v, 5));
    // print capture (no stdout in the client path).
    vm.clearOutput();
    CHECK(vm.runChunk("print('hello', 42)", err));
    CHECK(vm.output().find("hello") != std::string::npos);
    CHECK(vm.output().find("42") != std::string::npos);
    CHECK(vm.runChunk("warn('careful')", err));
    CHECK(vm.output().find("warn:") != std::string::npos);
    // Honest failures: syntax error, bad constructor args, non-number return.
    CHECK(!vm.runChunk("local x = = 1", err) && !err.empty());
    CHECK(vm.runChunkNumber("return Vector3.new().X", v, err) && near(v, 0));  // Roblox: no-arg = zero
    CHECK(!vm.runChunk("Vector3.new(1, 2)", err) && !err.empty());
    CHECK(!vm.runChunkNumber("return 'nope'", v, err) && !err.empty());
    CHECK(!vm.runChunk("error('boom')", err) && err.find("boom") != std::string::npos);
    // NullVm stays the honest fallback (existing stub contract).
    NullVm nullVm;
    CHECK(!nullVm.linked());
    CHECK(!nullVm.runChunk("return 1", err));
}


static void testLuauInstanceBridge() {
    World w;
    InstanceId dm = w.create("DataModel", "Place");
    InstanceId ws = w.create("Workspace", "Workspace", dm);
    InstanceId part = w.create("Part", "Spawn", ws);
    w.setProperty(part, "CFrame", Value(CFrame::identity({5, 0, 0})));
    w.setProperty(part, "Color", Value(Vec3{1, 0.5, 0}));
    NativeLuauVm vm;
    vm.attachWorld(w);
    std::string err;
    double v = 0;
    // game/workspace globals, child-by-name indexing, Position shortcut.
    CHECK(vm.runChunkNumber("return game.Workspace.Spawn.Position.X", v, err) && near(v, 5));
    CHECK(vm.runChunkNumber("return workspace.Spawn.Position.X", v, err) && near(v, 5));
    CHECK(vm.runChunkNumber("return game.Workspace.Spawn.Color.G", v, err) && near(v, 0.5));
    CHECK(vm.runChunkNumber("return game.ClassName == 'DataModel' and 1 or 0", v, err) && near(v, 1));
    CHECK(vm.runChunkNumber("return game.Workspace.Spawn:IsA('BasePart') and 1 or 0", v, err) && near(v, 1));
    CHECK(vm.runChunkNumber("return #game.Workspace:GetChildren()", v, err) && near(v, 1));
    CHECK(vm.runChunkNumber(
        "return game.Workspace:FindFirstChild('Spawn') ~= nil and 1 or 0", v, err) && near(v, 1));
    CHECK(vm.runChunkNumber(
        "return game.Workspace:FindFirstChild('Missing') == nil and 1 or 0", v, err) && near(v, 1));
    CHECK(vm.runChunkNumber("return tostring(game.Workspace.Spawn) == 'Spawn' and 1 or 0", v, err) && near(v, 1));
    CHECK(vm.runChunkNumber("return typeof(game) == 'Instance' and 1 or 0", v, err) && near(v, 1));
    // Writes land in the World: Name, Position (over CFrame), properties.
    CHECK(vm.runChunk("game.Workspace.Spawn.Name = 'Base'", err));
    const Instance* sp = w.find(part);
    CHECK(sp && sp->name == "Base");
    CHECK(vm.runChunk("game.Workspace.Base.Position = Vector3.new(9, 8, 7)", err));
    const Value* cf = w.getProperty(part, "CFrame");
    CHECK(cf && cf->as<CFrame>() && near(cf->as<CFrame>()->position.x, 9) &&
          near(cf->as<CFrame>()->position.z, 7));
    CHECK(vm.runChunk("game.Workspace.Base.Color = Color3.new(0, 0, 1)", err));
    const Value* col = w.getProperty(part, "Color");
    CHECK(col && col->as<Vec3>() && near(col->as<Vec3>()->z, 1));
    // Honest errors: unknown member, read-only ClassName.
    CHECK(!vm.runChunk("return game.Workspace.Base.Nope", err) && !err.empty());
    CHECK(!vm.runChunk("game.Workspace.Base.ClassName = 'MeshPart'", err) && !err.empty());
}

static void testCharacterController() {
    struct State {
        bool served = false;
        uint64_t root = 0; float pos[3] = {0,0,0}; double rot[9] = {0};
        double vel[3] = {0,0,0}; int grounded = -1, hstate = -1, poses = 0;
        std::string hum, rootWire; uint32_t queuedState = 0; int queued = 0;
    };
    static State* st = nullptr;
    State local; st = &local;
    BridgeApi api;
    api.create = [] { return static_cast<void*>(st); };
    api.join = [](void*, uint64_t, int, const char*, const char*) { return 0; };
    api.running = [](void*) { return 1; };
    api.takeRedirect = [](void*, uint64_t*, int*, char**) { return 0; };
    api.freeString = [](char* p) { std::free(p); };
    api.requestStop = [](void*) {};
    api.destroy = [](void*) {};
    api.takeChunkJson = [](void*, int) {
        if (st->served) return static_cast<char*>(nullptr);
        st->served = true;
        return strdup(R"JSON({"actions":[
          {"kind":"create","id":"2:1","node":{"id":"2:1","class_name":"DataModel","name":"Place","parent":null}},
          {"kind":"create","id":"2:2","node":{"id":"2:2","class_name":"Workspace","name":"Workspace","parent":"2:1","properties":{"Gravity":196.2}}},
          {"kind":"create","id":"2:3","node":{"id":"2:3","class_name":"Part","name":"Floor","parent":"2:2","properties":{"Size":{"$vector3":[40,1,40]},"CFrame":{"$cframe":{"position":[0,-0.5,0],"rotation_id":2}}}}},
          {"kind":"create","id":"2:4","node":{"id":"2:4","class_name":"Players","name":"Players","parent":"2:1","properties":{"LocalPlayer":{"$ref":"2:5"}}}},
          {"kind":"create","id":"2:5","node":{"id":"2:5","class_name":"Player","name":"Player1","parent":"2:4","properties":{"Character":{"$ref":"2:6"}}}},
          {"kind":"create","id":"2:6","node":{"id":"2:6","class_name":"Model","name":"Character","parent":"2:5","properties":{"PrimaryPart":{"$ref":"2:7"}}}},
          {"kind":"create","id":"2:7","node":{"id":"2:7","class_name":"Part","name":"HumanoidRootPart","parent":"2:6","properties":{"CFrame":{"$cframe":{"position":[0,3,0],"rotation_id":2}},"Size":{"$vector3":[2,2,1]}}}},
          {"kind":"create","id":"2:8","node":{"id":"2:8","class_name":"Humanoid","name":"Humanoid","parent":"2:6","properties":{"WalkSpeed":16,"JumpHeight":7.2}}}
        ],"completed":true})JSON");
    };
    api.setCharacterPose = [](void*, uint64_t root, const float* p, const double* r,
                              const double* v, int grounded, int hs) {
        st->root = root; st->grounded = grounded; st->hstate = hs; ++st->poses;
        for (int i = 0; i < 3; ++i) { st->pos[i] = p[i]; st->vel[i] = v[i]; }
        for (int i = 0; i < 9; ++i) st->rot[i] = r[i];
        return root == 0 ? 0 : 1;
    };
    api.queueHumanoidState = [](void*, const char* hum, const char* root, uint32_t state) {
        st->hum = hum ? hum : ""; st->rootWire = root ? root : "";
        st->queuedState = state; ++st->queued; return 0;
    };
    RoveBridgeTransport tr(api);
    PlayerSession session(tr);
    std::string err;
    CHECK(session.joinPlace(123, err));
    session.frame();
    CHECK(session.world().size() >= 8);
    auto res0 = resolveLocalCharacter(session.world());
    CHECK(res0.has_value());
    InstanceId rootId = res0 ? res0->root : 0;
    InstanceId humId = res0 ? res0->humanoid : 0;
    CHECK(res0 && near(res0->walkSpeed, 16.0) && near(res0->gravity, 196.2));
    CHECK(session.poseRootKey(rootId) == std::optional<uint64_t>((2ULL << 32) | 7ULL));
    CHECK(session.wireIdFor(humId) == std::optional<std::string>("2:8"));
    const double dt = 1.0 / 60.0;
    CharacterController ctl;
    auto r1 = ctl.step(session, Vec3{0, 0, -1}, false, dt);
    CHECK(r1.resolved && r1.grounded && r1.state == 8);
    CHECK(r1.poseSent && r1.stateQueued);
    CHECK(local.root == ((2ULL << 32) | 7ULL) && local.queued == 1 && local.queuedState == 8);
    CHECK(local.hum == "2:8" && local.rootWire == "2:7");
    CHECK(near(local.pos[1], 3.0, 1e-4) && near(local.pos[2], -16.0 / 60.0, 1e-4));
    CHECK(near(local.vel[2], -16.0, 1e-6) && near(local.vel[1], 0.0));
    const Value* cfv = session.world().getProperty(rootId, "CFrame");
    CHECK(cfv && cfv->as<CFrame>() && near(cfv->as<CFrame>()->position.z, -16.0 / 60.0));
    CHECK(near(ctl.focusPosition().y, 5.0) && near(ctl.focusPosition().z, -16.0 / 60.0));
    int posesBefore = local.poses;
    auto r2 = ctl.step(session, Vec3{}, false, dt);
    CHECK(r2.grounded && r2.state == 8 && !r2.stateQueued);
    CHECK(local.poses == posesBefore + 1 && local.queued == 1);
    auto r3 = ctl.step(session, Vec3{1, 0, 0}, false, dt);
    CHECK(near(r3.position.x, 16.0 / 60.0));
    CHECK(near(local.rot[2], -1.0) && near(local.rot[6], 1.0) && near(local.rot[0], 0.0));
    double takeoff = std::sqrt(2.0 * 196.2 * 7.2);
    auto r4 = ctl.step(session, Vec3{}, true, dt);
    CHECK(!r4.grounded && r4.state == 3 && r4.stateQueued);
    CHECK(near(r4.position.y, 3.0 + takeoff * dt));
    CHECK(near(local.vel[1], takeoff, 1e-6) && local.hstate == 3 && local.grounded == 0);
    CHECK(local.queued == 2 && local.queuedState == 3);
    bool landed = false;
    CharacterController::Result rl;
    for (int i = 0; i < 240; ++i) {
        rl = ctl.step(session, Vec3{}, false, dt);
        if (rl.grounded) { landed = true; break; }
    }
    CHECK(landed && near(rl.position.y, 3.0) && rl.state == 8);
    CHECK(local.queued == 4 && local.queuedState == 8);  // Jumping->Freefall->Running all queued
    CHECK(session.world().setProperty(humId, "MoveDirection", Value(Vec3{0, 0, -1})));
    double zBefore = rl.position.z, xBefore = rl.position.x;
    auto r5 = ctl.step(session, Vec3{1, 0, 0}, false, dt);
    CHECK(near(r5.position.z, zBefore - 16.0 / 60.0) && near(r5.position.x, xBefore));
    CHECK(session.world().setProperty(humId, "MoveDirection", Value(Vec3{0, 0, 0})));
    CHECK(session.world().setProperty(rootId, "CFrame", Value(CFrame::identity({100, 10, 0}))));
    auto r6 = ctl.step(session, Vec3{}, false, dt);
    CHECK(r6.resolved && !r6.grounded && r6.state == 5 && r6.stateQueued);
    CHECK(near(r6.position.x, 100.0) && near(r6.position.y, 10.0));
    CHECK(local.queued == 5 && local.queuedState == 5);
    auto r7 = ctl.step(session, Vec3{}, false, dt);
    CHECK(r7.position.y < 10.0 && r7.state == 5);
    FakeTransport idle;
    PlayerSession empty(idle);
    CharacterController ctl2;
    auto r8 = ctl2.step(empty, Vec3{0, 0, -1}, true, dt);
    CHECK(!r8.resolved && !r8.poseSent && !r8.stateQueued);
    tr.disconnect();
    st = nullptr;
}

static void testUDim2WireAndGuiBuilder() {
    // $udim2 nested {$udim:[scale,offset]}, {x,y} named, $vector2 anchor.
    ReplicationJsonConverter conv;
    Batch batch;
    std::string err;
    const char* chunk = R"JSON({"actions":[
      {"kind":"create","id":"2:1","node":{"id":"2:1","class_name":"DataModel","name":"Place","parent":null}},
      {"kind":"create","id":"2:2","node":{"id":"2:2","class_name":"Players","name":"Players","parent":"2:1","properties":{"LocalPlayer":{"$ref":"2:3"}}}},
      {"kind":"create","id":"2:3","node":{"id":"2:3","class_name":"Player","name":"P1","parent":"2:2"}},
      {"kind":"create","id":"2:4","node":{"id":"2:4","class_name":"PlayerGui","name":"PlayerGui","parent":"2:3"}},
      {"kind":"create","id":"2:5","node":{"id":"2:5","class_name":"ScreenGui","name":"Gui","parent":"2:4",
        "properties":{"IgnoreGuiInset":true}}},
      {"kind":"create","id":"2:6","node":{"id":"2:6","class_name":"TextButton","name":"ShopButton","parent":"2:5",
        "properties":{
          "Position":{"$udim2":[{"$udim":[0.5,0]},{"$udim":[0.5,0]}]},
          "Size":{"$udim2":{"x":{"scale":0,"offset":120},"y":{"$udim":[0,40]}}},
          "AnchorPoint":{"$vector2":[0.5,0.5]},
          "Text":"Shop","BackgroundColor3":{"$color3":[0.1,0.2,0.3]}}}}
    ],"completed":true})JSON";
    CHECK(conv.convertChunk(chunk, batch, err));
    World w;
    ReplicationApplier applier(w);
    CHECK(applier.applyBatch(batch));
    InstanceId btn = conv.mappedId("2:6");
    const Value* pos = w.getProperty(btn, "Position");
    CHECK(pos && pos->as<UDim2Value>() && near(pos->as<UDim2Value>()->x.scale, 0.5));
    const Value* sz = w.getProperty(btn, "Size");
    CHECK(sz && sz->as<UDim2Value>() && near(sz->as<UDim2Value>()->x.offset, 120.0) &&
          near(sz->as<UDim2Value>()->y.offset, 40.0));
    const Value* ap = w.getProperty(btn, "AnchorPoint");
    CHECK(ap && ap->as<Vector2Value>() && near(ap->as<Vector2Value>()->x, 0.5));
    CHECK(conv.stats().unconvertedValues == 0);
    // Gui builder: IgnoreGuiInset root is NOT started below the top bar,
    // the centered 120x40 button is hit at viewport center.
    GuiScreen gui;
    gui.viewport = {0, 0, 800, 450};
    CHECK(gui.rebuildFromWorld(w));
    gui.layout();
    const GuiElement* hit = gui.hitTest(400, 225);
    CHECK(hit && hit->id == btn && hit->text == "Shop");
    CHECK(gui.hitTest(10, 10) == nullptr);
    std::vector<const GuiElement*> drawEls;
    gui.collectDrawElements(drawEls);
    CHECK(drawEls.size() >= 2);  // ScreenGui root + button
}

static void testLuauSignalsScriptsMultiTouch() {
    World w;
    InstanceId dm = w.create("DataModel", "Place");
    InstanceId playersSvc = w.create("Players", "Players", dm);
    InstanceId player = w.create("Player", "P1", playersSvc);
    InstanceId pg = w.create("PlayerGui", "PlayerGui", player);
    InstanceId sg = w.create("ScreenGui", "Gui", pg);
    InstanceId btn = w.create("TextButton", "Buy", sg);
    w.setProperty(btn, "Text", Value(std::string("Buy")));
    // ModuleScript + LocalScript sources for require/runWorldScripts.
    InstanceId mod = w.create("ModuleScript", "Counter", pg);
    w.setProperty(mod, "Source", Value(std::string("local M = {n = 0}\nfunction M.inc() M.n = M.n + 1 end\nreturn M")));
    InstanceId ls = w.create("LocalScript", "Boot", pg);
    w.setProperty(ls, "Source", Value(std::string(
        "local m = require(script.Parent.Counter)\n"
        "m.inc()\n"
        "script.Parent.Gui.Buy.Activated:Connect(function(input)\n"
        "  script.Parent.Gui.Buy.Text = 'clicked ' .. tostring(input.Position.X)\n"
        "end)\n"
        "local c2 = script.Parent.Gui.Buy.MouseButton1Click:Connect(function() end)\n"
        "c2:Disconnect()\n")));
    NativeLuauVm vm;
    vm.attachWorld(w);
    std::string err;
    double v = 0;
    // UDim2/Vector2/Enum bindings.
    CHECK(vm.runChunkNumber("return UDim2.new(0.5, 10, 0, 20).X.Offset", v, err) && near(v, 10));
    CHECK(vm.runChunkNumber("return UDim2.fromScale(1, 0.5).Y.Scale", v, err) && near(v, 0.5));
    CHECK(vm.runChunkNumber("return Vector2.new(3, 4).Magnitude", v, err) && near(v, 5));
    CHECK(vm.runChunkNumber(
        "return Enum.UserInputType.Touch == Enum.UserInputType.Touch and Enum.UserInputType.Touch.Name == 'Touch' and 1 or 0",
        v, err) && near(v, 1));
    CHECK(vm.runChunkNumber(
        "return Enum.ContextActionResult.Pass ~= Enum.ContextActionResult.Sink and 1 or 0", v, err) && near(v, 1));
    // GetService synthesis and its signals + Instance.new.
    CHECK(vm.runChunkNumber(
        "local u = game:GetService('UserInputService')\nreturn u.ClassName == 'UserInputService' and 1 or 0", v, err) && near(v, 1));
    CHECK(vm.runChunkNumber(
        "local f = Instance.new('Frame', workspace)\nreturn f:IsA('GuiObject') and f.Parent == workspace and 1 or 0", v, err) && near(v, 1));
    // Script runner: require(ModuleScript) + Activated:Connect wiring.
    CHECK(vm.runWorldScripts(err));
    CHECK(vm.runWorldScripts(err));  // second call: nothing reruns
    vm.fireActivated(btn, 123, 45);
    const Value* txt = w.getProperty(btn, "Text");
    CHECK(txt && txt->as<std::string>() && *txt->as<std::string>() == "clicked 123");
    // require returns the same cached table (n survives).
    CHECK(vm.runChunkNumber(
        "local m = require(game.Players.P1.PlayerGui.Counter)\nreturn m.n", v, err) && near(v, 1));
    // Multi-touch: joystick (left) and look (right) held simultaneously;
    // a second left Down falls through instead of stealing the stick.
    OrbitCamera cam;
    GuiScreen emptyGui;
    emptyGui.viewport = {0, 0, 800, 450};
    InputRouter router(cam, &emptyGui, 800, 450);
    router.onTouch(TouchEvent{TouchEvent::Type::Down, 1, 100, 300});
    CHECK(router.joystickActive && !router.looking);
    router.onTouch(TouchEvent{TouchEvent::Type::Down, 2, 120, 320});  // left again: look fallback
    CHECK(router.joystickActive && router.looking);
    router.onTouch(TouchEvent{TouchEvent::Type::Move, 1, 100, 240});  // stick up
    Vec3 dir = router.moveDirection();
    CHECK(dir.length() > 0.5);
    router.onTouch(TouchEvent{TouchEvent::Type::Move, 2, 700, 300});  // look drag still works
    CHECK(router.cameraDragSamples >= 1);
    router.onTouch(TouchEvent{TouchEvent::Type::Up, 1, 100, 240});
    CHECK(!router.joystickActive && router.looking);
    router.onTouch(TouchEvent{TouchEvent::Type::Up, 2, 700, 300});
    CHECK(!router.looking);
}

static void testCFrameVectorAndPlayerModule() {
    NativeLuauVm vm;
    std::string err;
    double v = 0;
    CHECK(vm.runChunkNumber("local a = Vector3.new(1,2,3) * Vector3.new(2,3,4)\nreturn a.X + a.Y + a.Z", v, err) && near(v, 20));
    CHECK(vm.runChunkNumber("local a = Vector3.new(2,6,12) / Vector3.new(2,3,4)\nreturn a.X + a.Y + a.Z", v, err) && near(v, 6));
    CHECK(vm.runChunkNumber("local a = Vector3.new(2,6,12) / 2\nreturn a.X + a.Y + a.Z", v, err) && near(v, 10));
    CHECK(vm.runChunkNumber("return Vector3.new(1,2,3):Dot(Vector3.new(4,5,6))", v, err) && near(v, 32));
    CHECK(vm.runChunkNumber("local c = Vector3.new(1,0,0):Cross(Vector3.new(0,1,0))\nreturn c.X + c.Y + c.Z", v, err) && near(v, 1));
    CHECK(vm.runChunkNumber("local c = Vector3.new(0,0,0):Lerp(Vector3.new(10,20,30), 0.5)\nreturn c.X + c.Y + c.Z", v, err) && near(v, 30));
    CHECK(vm.runChunkNumber("return Vector3.zero.X + Vector3.one.Y + Vector3.xAxis.Z + Vector3.yAxis.Y + Vector3.zAxis.Z", v, err) && near(v, 3));
    CHECK(vm.runChunkNumber("local a = Vector3.FromAxis(Enum.Axis.Y)\nlocal b = Vector3.fromNormalId(Enum.NormalId.Left)\nreturn a.Y + b.X", v, err) && near(v, 0));
    CHECK(vm.runChunkNumber("local m = Vector3.min(Vector3.new(1,5,3), Vector3.new(4,2,0))\nlocal n = Vector3.max(Vector3.new(1,5,3), Vector3.new(4,2,0))\nreturn m.X + m.Y + m.Z + n.X + n.Y + n.Z", v, err) && near(v, 1 + 2 + 0 + 4 + 5 + 3));
    CHECK(vm.runChunkNumber("local c = CFrame.new(Vector3.new(1,2,3))\nreturn c.Position.X + c.p.Y + c.Z", v, err) && near(v, 6));
    CHECK(vm.runChunkNumber("local c = CFrame.new(Vector3.new(0,0,0), Vector3.new(0,0,-5))\nreturn c.LookVector.Z", v, err) && near(v, -1));
    CHECK(vm.runChunkNumber("local c = CFrame.new(1,2,3, 0,0,0,1)\nreturn c.Position.X + c.LookVector.Z + c.RightVector.X", v, err) && near(v, 1 - 1 + 1));
    CHECK(vm.runChunkNumber("local c = CFrame.new(1,2,3, 1,0,0, 0,1,0, 0,0,1)\nreturn c.Position.Y + c.RightVector.X + c.UpVector.Y + c.ZVector.Z", v, err) && near(v, 2 + 1 + 1 + 1));
    CHECK(vm.runChunkNumber("return CFrame.Angles(0.3,0.5,0.7):FuzzyEq(CFrame.fromEulerAnglesXYZ(0.3,0.5,0.7)) and CFrame.fromEulerAngles(0.3,0.5,0.7):FuzzyEq(CFrame.fromEulerAnglesXYZ(0.3,0.5,0.7)) and 1 or 0", v, err) && near(v, 1));
    CHECK(vm.runChunkNumber("local x,y,z = CFrame.fromEulerAnglesYXZ(0.3,0.5,0.7):ToEulerAnglesYXZ()\nreturn (math.abs(x-0.3)<1e-4 and math.abs(y-0.5)<1e-4 and math.abs(z-0.7)<1e-4) and 1 or 0", v, err) && near(v, 1));
    CHECK(vm.runChunkNumber("local a = CFrame.fromOrientation(0.3,0.5,0.7)\nlocal b = CFrame.fromEulerAnglesYXZ(0.3,0.5,0.7)\nreturn a:FuzzyEq(b) and 1 or 0", v, err) && near(v, 1));
    CHECK(vm.runChunkNumber("local t = {CFrame.lookAt(Vector3.zero, Vector3.new(0,-1,0)):GetComponents()}\nlocal want = {0,1,0,0,0,1,1,0,0}\nlocal ok = true\nfor i=1,9 do if math.abs(t[i+3]-want[i])>1e-4 then ok=false end end\nreturn ok and 1 or 0", v, err) && near(v, 1));
    CHECK(vm.runChunkNumber("local c = CFrame.lookAlong(Vector3.new(1,2,3), Vector3.new(0,0,-5))\nreturn c.Position.X + c.Position.Y + c.Position.Z + c.LookVector.Z", v, err) && near(v, 5));
    CHECK(vm.runChunkNumber("local c = CFrame.new(1,0,0) * CFrame.new(0,2,0)\nreturn c.Position.X + c.Position.Y + c.Position.Z", v, err) && near(v, 3));
    CHECK(vm.runChunkNumber("local c = CFrame.new(1,2,3) + Vector3.new(10,0,-3)\nreturn c.Position.X + c.Position.Z", v, err) && near(v, 11));
    CHECK(vm.runChunkNumber("local cf = CFrame.fromEulerAnglesXYZ(0.2,-0.4,0.9) + Vector3.new(3,4,5)\nreturn (cf * cf:Inverse()):FuzzyEq(CFrame.identity) and 1 or 0", v, err) && near(v, 1));
    CHECK(vm.runChunkNumber("local c = (CFrame.new(5,5,5)).Rotation\nreturn c.Position.X + c.Position.Y + c.Position.Z", v, err) && near(v, 0));
    CHECK(vm.runChunkNumber("local c = CFrame.new(1,2,3)\nlocal p = c:PointToWorldSpace(Vector3.new(1,1,1))\nlocal q = c:PointToObjectSpace(Vector3.new(2,3,4))\nreturn p.X + p.Y + p.Z + q.X + q.Y + q.Z", v, err) && near(v, 12));
    CHECK(vm.runChunkNumber("local c = CFrame.fromMatrix(Vector3.new(1,2,3), Vector3.xAxis, Vector3.yAxis)\nreturn c.Position.X + c.ZVector.Z + c.RightVector.X", v, err) && near(v, 3));
    CHECK(vm.runChunkNumber("return select('#', CFrame.new(1,2,3):GetComponents())", v, err) && near(v, 12));
    // PlayerModule loader (m10): minimal replicated-style world.
    World w;
    InstanceId dm = w.create("DataModel", "Place");
    InstanceId wsId = w.create("Workspace", "Workspace", dm);
    InstanceId camId = w.create("Camera", "Camera", wsId);
    w.setProperty(camId, "CFrame", Value(CFrame::identity({0, 5, 10})));
    w.setProperty(wsId, "CurrentCamera", Value(RefValue{camId}));
    InstanceId playersId = w.create("Players", "Players", dm);
    InstanceId playerId = w.create("Player", "P1", playersId);
    w.setProperty(playersId, "LocalPlayer", Value(RefValue{playerId}));
    InstanceId pgId = w.create("PlayerGui", "PlayerGui", playerId);
    (void)pgId;
    CHECK(installPlayerModuleScripts(w));
    CHECK(!installPlayerModuleScripts(w));  // idempotent
    NativeLuauVm vm2;
    vm2.attachWorld(w);
    bool ok = vm2.runWorldScripts(err);
    if (!ok) std::printf("PlayerModule loader error: %s\n", err.c_str());
    CHECK(ok);
    CHECK(vm2.runChunkNumber("return workspace.CurrentCamera ~= nil and 1 or 0", v, err) && near(v, 1));
    vm2.stepFrame(1.0 / 60.0, 1.0 / 60.0);
    CHECK(vm2.runChunkNumber("return workspace.CurrentCamera ~= nil and 1 or 0", v, err) && near(v, 1));
}

// ---------- assets: refs, OBJ, SolidMesh order, procedural, DDS BC1 ----------
static void putU32(std::vector<uint8_t>& b, uint32_t v) {
    b.push_back(static_cast<uint8_t>(v)); b.push_back(static_cast<uint8_t>(v >> 8));
    b.push_back(static_cast<uint8_t>(v >> 16)); b.push_back(static_cast<uint8_t>(v >> 24));
}
static void putU64(std::vector<uint8_t>& b, uint64_t v) {
    putU32(b, static_cast<uint32_t>(v)); putU32(b, static_cast<uint32_t>(v >> 32));
}
static void putF32(std::vector<uint8_t>& b, float f) {
    uint32_t u = 0; std::memcpy(&u, &f, 4); putU32(b, u);
}
static void putVec3s(std::vector<uint8_t>& b, const std::vector<std::array<float, 3>>& vs) {
    putU64(b, vs.size());
    for (auto& v : vs) { putF32(b, v[0]); putF32(b, v[1]); putF32(b, v[2]); }
}
static void putDeltaList(std::vector<uint8_t>& b, const std::vector<uint32_t>& vals) {
    putU64(b, vals.size());
    int64_t prev = 0;
    for (size_t i = 0; i < vals.size(); ++i) {
        int64_t d = (i == 0) ? static_cast<int64_t>(vals[i]) : static_cast<int64_t>(vals[i]) - prev;
        prev = vals[i];
        // Single-byte delta: reader does int8(byte<<1)>>1, so byte == d
        // for the small non-negative deltas used in this fixture.
        b.push_back(static_cast<uint8_t>(d & 0x7f));
    }
}
static void testAssets() {
    // parseAssetRef
    auto r1 = parseAssetRef("rbxassetid://12345");
    CHECK(r1 && r1->id == 12345 && !r1->version.has_value() && r1->valid());
    auto r2 = parseAssetRef("rbxassetid://999?version=7");
    CHECK(r2 && r2->id == 999 && r2->version.has_value() && *r2->version == 7);
    auto r3 = parseAssetRef("12345");
    CHECK(r3 && r3->id == 12345);
    CHECK(!parseAssetRef("rbxassetid://0").has_value());
    CHECK(!parseAssetRef("rbxasset://123").has_value());
    CHECK(!parseAssetRef("hello").has_value());
    CHECK(!parseAssetRef("").has_value());
    CHECK(parseAssetRef("rbxassetid://42").has_value() &&
          parseAssetRef("rbxassetid://42")->canonicalKey() == "rbxassetid://42");

    // OBJ triangle with vt/vn, normalized positions, flipped v uv.
    {
        const char* obj =
            "v 0 0 0\n"
            "v 2 0 0\n"
            "v 0 2 0\n"
            "vt 0 0\n"
            "vt 1 0\n"
            "vt 0 1\n"
            "vn 0 0 1\n"
            "f 1/1/1 2/2/1 3/3/1\n";
        std::vector<uint8_t> bytes(obj, obj + std::strlen(obj));
        MeshData m; std::string err;
        CHECK(parseMesh(bytes, m, err));
        CHECK(m.vertexCount() == 3);
        CHECK(m.hasUvs);
        if (m.positions.size() >= 3 && m.uvs.size() >= 6) {
            CHECK(near(m.positions[0], -0.5) && near(m.positions[1], -0.5) && near(m.positions[2], 0));
            CHECK(near(m.uvs[0], 0) && near(m.uvs[1], 1.0));
            CHECK(near(m.uvs[2], 1.0) && near(m.uvs[3], 1.0));
            CHECK(near(m.uvs[4], 0) && near(m.uvs[5], 0.0));
        } else { CHECK(false); }
        CHECK(near(m.extent.x, 2.0) && near(m.center.x, 1.0));
        CHECK(m.colors.empty());
    }

    // SolidMesh fixture in Rust order: positions, normals, UVs, colours.
    // Pins UV-before-colour: distinct payloads would garble if swapped.
    {
        std::vector<uint8_t> b;
        const char* hdr = "SolidMesh";
        for (int i = 0; i < 9; ++i) b.push_back(static_cast<uint8_t>(hdr[i]));
        putU32(b, 0);  // version
        putVec3s(b, {{0, 0, 0}, {2, 0, 0}, {0, 2, 0}});          // positions
        putVec3s(b, {{0, 0, 1}, {0, 0, 1}, {0, 0, 1}});          // normals
        putU64(b, 3);                                            // uv count
        putF32(b, 0.25f); putF32(b, 0.75f);
        putF32(b, 0.5f);  putF32(b, 0.5f);
        putF32(b, 1.0f);  putF32(b, 0.0f);
        putVec3s(b, {{1, 0, 0}, {0, 1, 0}, {0, 0, 1}});          // colours
        putDeltaList(b, {0, 1, 2});  // pi
        putDeltaList(b, {0, 0, 0});  // ni
        putDeltaList(b, {0, 1, 2});  // ui
        putDeltaList(b, {0, 1, 2});  // ci
        MeshData m; std::string err;
        CHECK(parseMesh(b, m, err));
        if (!err.empty()) std::printf("  solidmesh err: %s\n", err.c_str());
        CHECK(m.vertexCount() == 3);
        CHECK(m.hasUvs);
        if (m.uvs.size() >= 6) {
            CHECK(near(m.uvs[0], 0.25) && near(m.uvs[1], 0.75));
            CHECK(near(m.uvs[2], 0.5) && near(m.uvs[3], 0.5));
            CHECK(near(m.uvs[4], 1.0) && near(m.uvs[5], 0.0));
        } else { CHECK(false); }
        CHECK(m.colors.size() == 3);
        if (m.colors.size() == 3) {
            CHECK(near(m.colors[0][0], 1.0) && near(m.colors[0][1], 0.0) && near(m.colors[0][2], 0.0));
            CHECK(near(m.colors[1][0], 0.0) && near(m.colors[1][1], 1.0) && near(m.colors[1][2], 0.0));
            CHECK(near(m.colors[2][0], 0.0) && near(m.colors[2][1], 0.0) && near(m.colors[2][2], 1.0));
        }
        CHECK(near(m.positions[0], -0.5) && near(m.extent.x, 2.0));
    }

    // Procedural shapes: already normalized unit geometry.
    {
        MeshData block = proceduralGeometry(ShapeKind::Block);
        CHECK(block.vertexCount() == 36);
        CHECK(near(block.extent.x, 1.0) && near(block.center.x, 0.0));
        CHECK(block.hasUvs && block.colors.empty());
        MeshData wedge = proceduralGeometry(ShapeKind::Wedge);
        CHECK(wedge.vertexCount() == 24);
        CHECK(!proceduralGeometry(ShapeKind::Ball).empty());
        CHECK(!proceduralGeometry(ShapeKind::Cylinder).empty());
        CHECK(!proceduralGeometry(ShapeKind::CornerWedge).empty());
    }

    // Synthetic DDS DXT1/BC1 4x4, all indices 0 -> c0 colour (red 0xF800).
    {
        std::vector<uint8_t> dds(128 + 8, 0);
        std::memcpy(dds.data(), "DDS ", 4);
        auto put32 = [&](size_t off, uint32_t v) { std::memcpy(dds.data() + off, &v, 4); };
        put32(4, 124); put32(12, 4); put32(16, 4);
        put32(80, 0x4);  // FOURCC flag
        dds[84] = 'D'; dds[85] = 'X'; dds[86] = 'T'; dds[87] = '1';
        put32(88, 0);
        // BC1 block: c0=0xF800 (red), c1=0x07E0 (green), indices = 0.
        dds[128] = 0x00; dds[129] = 0xF8; dds[130] = 0xE0; dds[131] = 0x07;
        ImageData img; std::string err;
        CHECK(decodeTexture(dds, img, err));
        CHECK(img.width == 4 && img.height == 4 && img.rgba.size() == 64);
        if (img.rgba.size() == 64) {
            CHECK(img.rgba[0] == 255 && img.rgba[1] == 0 && img.rgba[2] == 0 && img.rgba[3] == 255);
            size_t o = 15 * 4;
            CHECK(img.rgba[o] == 255 && img.rgba[o + 1] == 0 && img.rgba[o + 2] == 0);
        }
    }
    // Truncated DDS fails honestly.
    {
        std::vector<uint8_t> tiny = {'D', 'D', 'S', ' '};
        ImageData img; std::string err;
        CHECK(!decodeTexture(tiny, img, err));
    }
}

int main() {
    testPlaceId(); testWorld(); testReplication(); testJoinTarget();
    testCamera(); testGuiAndInput(); testRenderList(); testHonestStubs();
    testBridgeAndTeleport(); testBridgeTransportFakeApi();
    testReplicationJson(); testBridgeChunkPoll();
    testConverterReverseAndPoseKey(); testBridgeUplinkFakeApi(); testPlaceEntry(); testLuauVm(); testLuauInstanceBridge(); testCharacterController(); testUDim2WireAndGuiBuilder(); testLuauSignalsScriptsMultiTouch(); testCFrameVectorAndPlayerModule(); testAssets();
    std::printf("\n%d passed, %d failed\n", g_pass, g_fail);
    return g_fail == 0 ? 0 : 1;
}

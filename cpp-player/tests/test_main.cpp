// Host tests for the focused C++ player core (milestone m1).
// Plain asserts, no framework: every check prints PASS/FAIL and the
// process exits non-zero on any failure.
#include "roveplayer/camera.hpp"
#include "roveplayer/gui.hpp"
#include "roveplayer/input.hpp"
#include "roveplayer/instance.hpp"
#include "roveplayer/join_target.hpp"
#include "roveplayer/place_id.hpp"
#include "roveplayer/render_list.hpp"
#include "roveplayer/replication.hpp"
#include "roveplayer/transport.hpp"
#include "roveplayer/bridge.hpp"
#include "roveplayer/session.hpp"
#include "roveplayer/vm.hpp"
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

int main() {
    testPlaceId(); testWorld(); testReplication(); testJoinTarget();
    testCamera(); testGuiAndInput(); testRenderList(); testHonestStubs();
    testBridgeAndTeleport(); testBridgeTransportFakeApi();
    std::printf("\n%d passed, %d failed\n", g_pass, g_fail);
    return g_fail == 0 ? 0 : 1;
}

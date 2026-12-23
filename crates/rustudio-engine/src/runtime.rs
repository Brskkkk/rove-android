//! The Luau runtime: runs Script / LocalScript / ModuleScript sources against
//! the play DataModel. Behaviour follows Roblox's public engine reference
//! (create.roblox.com/docs/reference/engine); estimates are listed in
//! docs/MECHANICS.md.
//!
//! The play `Document` lives inside [`World`] (Lua app data) while Lua runs
//! and is handed back to the editor between frames. Scripts run as Luau
//! coroutines; `task.wait`, `Signal:Wait` and `WaitForChild` yield the running
//! coroutine and the scheduler here resumes it later.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use glam::Vec3;
use mlua::thread::ThreadStatus;
use mlua::{
    AnyUserData, FromLua, Function, Lua, MetaMethod, MultiValue, Table, Thread, UserData,
    UserDataFields, UserDataMethods, Value, Variadic,
};
use rbx_dom_weak::types::{
    Attributes, Color3, Color3uint8, Content, ContentId, Enum, Ref, UDim, UDim2, Variant,
    VariantType, Vector2, Vector3,
};
use rbx_dom_weak::{ustr, InstanceBuilder};
use rbx_reflection::{DataType, PropertyKind, PropertyTag, Scriptability};

use rustudio_core::log::Level;
use rustudio_core::doc::{self, Document};
use crate::ltypes::*;
use rustudio_core::math::Xform;
use rustudio_core::mech;

#[path = "runtime_signals.rs"]
pub mod signal_timing;

#[path = "runtime_ext.rs"]
pub mod ext;
#[path = "stubs.rs"]
pub mod stubs;
#[path = "editable.rs"]
pub mod editable;
#[path = "domains/mod.rs"]
pub mod domains;
#[path = "security.rs"]
pub mod security;
#[path = "runtime_routes.rs"]
mod routes;
#[path = "content_wait.rs"]
pub(crate) mod content_wait;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    /// F5: player, character, LocalScripts.
    Play,
    /// F8: server scripts and physics only.
    Run,
    /// The edit DataModel: only plugins run (src/plugin_host); RunService
    /// answers Studio's edit values (IsEdit, IsClient and IsServer true).
    Edit,
    /// A **networked client**, as the Roblox player is: no local server
    /// DataModel, no server `Script`s, no locally spawned character. The
    /// DataModel is the replicated one, the character is the one the server
    /// makes, and `RunService:IsServer()` is false on both sides because there
    /// is only one.
    ///
    /// This exists because `Play` is Play *Solo*: it copies the edit DataModel
    /// into a local server, runs that server's scripts and spawns a character
    /// from the place's own SpawnLocation. A person who joined someone else's
    /// place is not running that place — the server is — and a local copy of it
    /// is a second world that nothing replicates to.
    Client,
}

/// Which DataModel a runtime drives in a Play session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Server,
    Client,
}

impl Side {
    pub fn label(self) -> &'static str {
        match self {
            Side::Server => "Server",
            Side::Client => "Client",
        }
    }
}

/// A server-side change the client copy must receive.
#[derive(Debug, Clone, PartialEq)]
pub enum RepOp {
    Prop(Ref, String),
    /// One attribute changed or cleared on the server: replicated by name so
    /// client-local attributes survive server attribute changes.
    Attr(Ref, String),
    /// One CollectionService tag added or removed on the server: replicated by
    /// tag so client-local tags survive server tag changes.
    Tag(Ref, String),
    Name(Ref),
    Parent(Ref),
    /// Physics moved a part: its CFrame is copied without Changed events
    /// (Roblox doesn't fire Changed for physics movement).
    Moved(Ref),
    /// Instance:Destroy() of the instance and its subtree, sent once (Studio's
    /// DestroyInstance item); the client destroys its copy.
    Destroy(Ref),
    Persistence(Ref, Ref, bool),
}

/// A Lua value that can cross between the server and client VMs (functions
/// and coroutines can't, as in Roblox).
#[derive(Debug, Clone)]
pub enum Xfer {
    Nil,
    Bool(bool),
    Num(f64),
    Str(Vec<u8>),
    Table(Vec<(Xfer, Xfer)>),
    Inst(Ref),
    V3(Vec3),
    V2(glam::Vec2),
    Ray(LRay),
    CF(Xform),
    C3([f32; 3]),
    Brick(rbx_dom_weak::types::BrickColor),
    UDim(LUDim),
    UDim2(LUDim2),
    EnumItem(LEnumItem),
    /// A Luau buffer (copied, as Roblox copies buffers across remotes).
    Buffer(Vec<u8>),
}

#[derive(Debug, Clone)]
pub enum RightGripProp {
    C0(rbx_dom_weak::types::CFrame),
    C1(rbx_dom_weak::types::CFrame),
    Part0(Ref),
    Part1(Ref),
    Enabled(bool),
}

#[derive(Debug, Clone)]
pub enum RemoteKind {
    /// FireServer (→ OnServerEvent) or FireClient/FireAllClients (→ OnClientEvent).
    Event,
    /// InvokeServer with a reply id.
    Invoke(u64),
    /// The server's answer to an invoke: (id, ok).
    Reply(u64, bool),
    /// A live client's answer to a server's `InvokeClient` (`OnClientInvoke`):
    /// `(wire_request_id, ok)` on `RemoteMsg::inst`. Play Solo uses `Reply`.
    ClientReply(i32, bool),
    /// Local live Tool parent change; not a RemoteEvent.
    ToolParent(Ref),
    /// Native Humanoid.ServerEquipTool for a received Workspace tool.
    ServerEquipTool(Ref),
    /// Native Tool Activated / Deactivated for the locally equipped Tool.
    ToolSignal(bool),
    /// Client-created `RightGrip` Weld for the local live character; replicated
    /// via `ID_DATA` NewInstance so the server welds `Handle` to the hand.
    RightGripCreate {
        tool: Ref,
        hand: Ref,
        handle: Ref,
        c0: rbx_dom_weak::types::CFrame,
        c1: rbx_dom_weak::types::CFrame,
    },
    /// Property edit (`C0`, `C1`, `Part0`, `Part1`, `Enabled`) on a client-created
    /// replicated `RightGrip` Weld.
    RightGripProp(RightGripProp),
    /// Removal of a client-created replicated `RightGrip` Weld.
    RightGripRemove,
}

/// A remote call waiting to be delivered to the other side.
#[derive(Debug, Clone)]
pub struct RemoteMsg {
    /// The remote instance, as a ref in the sender's DataModel.
    pub inst: Ref,
    pub kind: RemoteKind,
    pub args: Vec<Xfer>,
}

/// Everything Lua callbacks touch, stored as Lua app data.
pub struct World {
    /// A privileged DataModel:Shutdown call asks the host to end Play.
    pub shutdown_requested: bool,
    /// A Roblox CoreScript reset (`Humanoid.Health = 0` or `Character:BreakJoints()`
    /// on `Players.LocalPlayer.Character`) asks a live client host to send the
    /// native server reset request.
    pub reset_requested: bool,
    pub doc: Option<Document>,
    pub mode: RunMode,
    pub side: Side,
    /// True when a separate client exists (Play); remotes are delivered.
    pub has_peer: bool,
    /// Server changes waiting to replicate to the client.
    pub rep: Vec<RepOp>,
    pub stream_requests: Vec<crate::replicate::StreamRequest>,
    pub persistent_players: HashMap<Ref, HashSet<Ref>>,
    /// Remote calls waiting to cross to the other side.
    pub outbox: Vec<RemoteMsg>,
    /// Client-created `RightGrip` Welds on the local live character whose
    /// lifecycle and property changes replicate over `ID_DATA`.
    pub replicated_right_grips: HashSet<Ref>,
    pub time: f64,
    /// Workspace.DistributedGameTime: the frame's simulated time, taken as
    /// the frame passes PreSimulation (see Runtime::step). A script write
    /// parks its value here until the next step's advance overwrites it.
    pub dgt: f64,
    /// Waits and delays also come due by wall time, as Roblox's scheduler
    /// counts them: Roblox caps the game's frame step at 1/15 s (time(),
    /// animations) but not waits (Studio 0.746 at 4 fps: delay(1) fired at
    /// time() +0.27). Play sets it; off for fixed-step (deterministic) runs.
    pub realtime: bool,
    /// Signal fires waiting to be dispatched: (instance, event, args, last
    /// connection id at fire time, deferred re-entrancy depth). Handlers
    /// connected later don't get it.
    events: Vec<(Ref, String, Vec<Value>, u64, u32)>,
    /// Fires whose handlers run before the triggering engine call returns
    /// (Workspace.SignalBehavior Immediate): see `signal_timing`.
    now: Vec<(Ref, String, Vec<Value>, u64)>,
    /// The place's Workspace.SignalBehavior, read when the world is made.
    pub signal_mode: signal_timing::SignalMode,
    /// Re-entrancy depth fires made now get (set while a deferred event's
    /// handlers run).
    defer_depth: u32,
    /// Id of the newest connection / waiter.
    conn_seq: u64,
    /// Instances were reparented, created or destroyed.
    pub structure_changed: bool,
    /// **Has the client finished receiving the place?** `DataModel:IsLoaded()`
    /// and `DataModel.Loaded` are what a loading screen waits on, and both were
    /// a constant `true`: a join under a `LoadingScript` therefore dismissed its
    /// own loading screen on the first frame, before the map had arrived, and a
    /// place's own `game.Loaded:Wait()` returned immediately for a world that was
    /// still streaming. Set by the join when the initial patch has settled, and
    /// for anything that is not a live client, loaded from the start (an edit
    /// DataModel and Play Solo's copies are complete the instant they exist).
    pub loaded: bool,
    /// A request from the place to remove the default GUI; separate from the
    /// notification that the platform's GUI was removed.
    pub loading_screen_requested: bool,
    pub loading_screen_removed: bool,
    pub destroyed: HashSet<Ref>,
    pub output: Vec<(Level, String)>,
    /// Velocities read from physics (AssemblyLinearVelocity).
    pub velocities: rustc_hash::FxHashMap<Ref, Vec3>,
    /// Velocities scripts asked for.
    pub velocity_requests: Vec<(Ref, Vec3)>,
    /// Humanoids that died this frame.
    pub died: Vec<Ref>,
    /// Players that asked for a new character (Player:LoadCharacter).
    pub load_character: Vec<Ref>,
    /// Player:Kick messages from this VM's scripts. Per VM, so a kick a
    /// stopping session makes (PlayerRemoving → a save library's session end
    /// → Kick) can't reach the next Play's player.
    pub kicks: Vec<String>,
    /// game:BindToClose callbacks (server), with their registrant's identity.
    pub close_callbacks: Vec<(Function, u8)>,
    /// The DataModel is closing (Stop): BindToClose callbacks are running.
    pub closing: bool,
    /// The BindToClose threads begin_close started.
    pub close_threads: Vec<Thread>,
    /// How this Play session's player arrived (a play-testing teleport's
    /// data: Player:GetJoinData); None for a Play joined without one.
    pub teleport_arrival: Option<crate::play_teleport::Arrival>,
    /// Player.Character set by a server script this frame (player, model;
    /// a none model for nil): Play's session makes it the character
    /// (play.rs `adopt_character`), as Roblox treats the write as a spawn.
    pub character_set: Vec<(Ref, Ref)>,
    /// KeyCode names held down (UserInputService:IsKeyDown).
    pub keys_down: HashSet<String>,
    /// Enum.CoreGuiType names turned off by StarterGui:SetCoreGuiEnabled.
    pub core_gui_off: HashSet<String>,
    /// StarterGui:SetCore("TopbarEnabled", false) hid Roblox's top bar
    /// (the menu button and the chat button over the game view).
    pub topbar_off: bool,
    /// The free area published by the active top-bar CoreScript.
    pub topbar_inset: Option<LRect>,
    /// Current Enum.HumanoidStateType name per Humanoid (Humanoid:GetState).
    pub humanoid_states: HashMap<Ref, &'static str>,
    /// Humanoid:SetStateEnabled(state, false) per Humanoid (state names).
    pub states_disabled: HashMap<Ref, HashSet<String>>,
    /// PhysicsService collision groups: one table per Play session, shared
    /// by the server and client runtimes and the physics (replicated in Roblox).
    pub groups: rustudio_core::collision_groups::Shared,
    /// The signed-in person's avatar (Players:GetHumanoidDescriptionFromUserId
    /// for their user id, as a signed-in Studio answers), and the
    /// HumanoidDescriptions made from it (CreateHumanoidModelFromDescription
    /// dresses those models with its clothing, face and accessories).
    pub avatar: Option<crate::avatar::AvatarLook>,
    pub avatar_descs: HashSet<Ref>,
    /// Instances with at least one connection or waiter (fires on others are dropped early).
    pub listening: rustc_hash::FxHashSet<Ref>,
    /// Event names ever connected to (or waited on) per instance, mirrored from
    /// `Signals::note_name` as interned `Ustr`s so `World::fire` can drop an
    /// unlistened *event* on a listened *instance* before copying its name or
    /// queueing it. Kept after disconnect (a conservative superset of
    /// `is_listened`, including retired `AncestryChanged` handlers); removed
    /// with the instance in `collect`.
    listened_events: rustc_hash::FxHashMap<Ref, rustc_hash::FxHashSet<rbx_dom_weak::Ustr>>,
    /// A HandleAdornment / HandlesBase mouse event has ever had a connection
    /// or waiter. Monotonic like `listened_events`: lets GuiInput bypass its
    /// per-frame 3D adornment hit tests in ordinary places with no such events.
    adorn_events_seen: bool,
    /// Instances something ever connected to (or waited on) for a touch event
    /// (`TOUCH_EVENTS`): Studio gives such a part a TouchTransmitter and only then
    /// tests its overlaps; a Humanoid here wants its limbs' touches (Humanoid.Touched).
    /// Kept after a disconnect (testing a pair nobody hears changes nothing).
    pub touch_refs: rustc_hash::FxHashSet<Ref>,
    /// Bumped when `touch_refs` grows.
    pub touch_rev: u64,
    /// Something connected to (or waits on) game.ItemChanged: every
    /// property change then becomes a Changed fire and an ItemChanged
    /// (services' `on_fire`). Set on connect, recomputed once a frame
    /// (services `step`), so the DataModel merely being listened to (for
    /// DescendantAdded, say) costs property writes nothing.
    pub item_changed: bool,
    /// Native class filters on game.DescendantAdded / DescendantRemoving
    /// for engine domains (`class_signals`): (classes, class -> matches).
    pub class_watches: Vec<(Vec<String>, HashMap<rbx_dom_weak::Ustr, bool>)>,
    /// Engine requests scripts made this frame, handled by the play session.
    pub requests: ext::Requests,
    /// What the play session tells scripts about the mouse, sounds, etc.
    pub input: ext::Inputs,
    /// Scripts that have run on this side (each starts once).
    pub started: HashSet<Ref>,
    /// Unparented instances the collector (`Runtime::collect`) looks at:
    /// freed with their subtree once no Lua value of any of them is left.
    pub orphans: HashSet<Ref>,
    /// Instances freed so far (`collect`), for RUSTUDIO_MEMSTATS.
    pub freed: u64,
    /// Scripts parented (or enabled) where Roblox runs them, started at the next dispatch.
    pub to_start: Vec<Ref>,
    /// While Play replicates a new character (client): its LocalScripts go to
    /// `held` instead of `to_start`, for Play to start after CharacterAdded and
    /// the new GUI's scripts, in Studio's order.
    pub hold_character_scripts: bool,
    pub held: Vec<Ref>,
    /// Terrain edited by scripts this frame (Terrain:Fill…): its voxels,
    /// written back to SmoothGrid once per step (runtime_ext::flush_terrain).
    pub terrain_edit: Option<(Ref, rustudio_core::terrain::Voxels)>,
    /// GuiBase2d AbsolutePosition / AbsoluteSize / AbsoluteRotation as
    /// scripts last saw them (read, or told by a change), and the Camera's
    /// ViewportSize: what `ext::fire_layout_changes` compares the new layout
    /// with.
    pub abs_seen: HashMap<Ref, ext::AbsBox>,
    pub scroll_seen: HashMap<Ref, ([f32; 2], [f32; 2])>,
    pub viewport_seen: Option<[f32; 2]>,
    /// Physical display size in millimetres last observed by `fire_layout_changes`.
    pub mm_seen: Option<[f32; 2]>,
    /// Hardware device safe insets last observed by `fire_layout_changes`.
    pub safe_seen: Option<[f32; 4]>,
    /// GUI instances with live connections or waiters.
    pub gui_listening: rustc_hash::FxHashSet<Ref>,
    pub layout_listening: rustc_hash::FxHashSet<Ref>,
    /// Newly listened GUI objects and the listened objects drawn last pass.
    pub listen_new: rustc_hash::FxHashSet<Ref>,
    pub abs_laid: rustc_hash::FxHashSet<Ref>,
    /// Inputs from the last content-size pass for each listened layout.
    pub(crate) layout_content: rustc_hash::FxHashMap<Ref, ext::ContentDependencies>,
    /// What scripts changed since the drawn layout was handed over (Studio
    /// lays a GUI object out when it is read, so a box read right after a
    /// script moved or resized it is the new one): the journal position read
    /// up to, and the objects whose box (or text) may differ from the drawn
    /// one (`ext::abs_now`). `abs_all`: the journal lost track, all may.
    pub abs_scan: u64,
    pub abs_dirty: rustc_hash::FxHashSet<Ref>,
    pub abs_all: bool,
    pub(crate) layout_dirty: rustc_hash::FxHashSet<Ref>,
    pub(crate) read_layout: rustc_hash::FxHashMap<Ref, ext::ReadLayout>,
    /// The collector (`Runtime::collect`): how many unparented instances
    /// were left watched after its last pass, and whether that pass saw new
    /// ones or freed any (`Runtime::gc_step` works faster then).
    pub orphans_seen: usize,
    pub gc_busy: bool,
    /// Where in the watched list the collector's next pass starts: each pass
    /// stops at its budget, and the next goes on from there.
    pub gc_cursor: usize,
    /// Unparented targets kept alive by Instance `Variant::Ref` properties
    /// (e.g. `VRInventorySelector.SelectionImageObject = selectorImage`).
    // Indexed by owner so collecting an unrelated instance takes one lookup.
    prop_ref_edges: HashMap<Ref, Vec<(rbx_dom_weak::Ustr, Ref)>>,
    pub prop_ref_counts: HashMap<Ref, usize>,
    /// Inverse of `prop_ref_edges`: target → the instances holding a Ref
    /// property to it, so `collect` can tell an edge from the DataModel (or a
    /// Lua-held template) apart from a cycle inside the unreachable subtree
    /// itself (a detached rig's own RootJoint / RightGrip welds).
    prop_ref_sources: HashMap<Ref, Vec<Ref>>,
    /// Roblox's CoreScripts and CorePackages put in this DataModel
    /// (`Runtime::start_core_scripts`): the modules' bytecode by instance
    /// and the CoreScripts by name.
    pub core_scripts: rustudio_core::core_scripts::Installed,
}

impl World {
    /// Whether a script at its current place runs on this side, as Roblox
    /// decides: Scripts (Legacy / Server) under Workspace or
    /// ServerScriptService on the server; LocalScripts under the player's
    /// PlayerGui, Backpack, PlayerScripts, Character or ReplicatedFirst, and
    /// RunContext Client Scripts anywhere, on the client.
    pub fn runs_here(&self, r: Ref) -> bool {
        let d = self.d();
        let Some(i) = d.dom.get_by_ref(r) else {
            return false;
        };
        let enabled = !matches!(d.prop(r, "Disabled"), Some(Variant::Bool(true)))
            && !matches!(d.prop(r, "Enabled"), Some(Variant::Bool(false)));
        // A client side only runs scripts in a mode that has one: `Play` runs a
        // client beside the server, and `Client` *is* a client (a native one,
        // attached to a remote server). Anything else on a client side is a
        // leftover and starts nothing.
        if !enabled
            || !matches!(self.mode, RunMode::Play | RunMode::Client)
                && self.side == Side::Client
        {
            return false;
        }
        // In edit mode no place script runs; the plugin host starts plugin
        // scripts itself (src/plugin_host).
        if self.mode == RunMode::Edit {
            return false;
        }
        let ctx = rustudio_render::scene::enum_u32(d.prop(r, "RunContext")).unwrap_or(0);
        let root = d.dom.root_ref();
        let under = |class: &str| {
            d.find_child(root, class)
                .is_some_and(|s| d.is_ancestor(s, r))
        };
        match (self.side, i.class.as_str()) {
            // Legacy Scripts also run in a player's Backpack and PlayerGui
            // (tools; StarterGui's server Scripts, as in Studio).
            (Side::Server, "Script") => {
                // RunContext Server: wherever it is (Studio's own
                // StarterPlayer.PlayerModule.InputSetup runs in StarterPlayer),
                // but not in ServerStorage or as a template the engine
                // copies to players.
                let server_anywhere = ctx == 1 && !under("ServerStorage") && {
                    let mut p = i.parent();
                    let mut template = false;
                    while let Some(a) = d.dom.get_by_ref(p) {
                        if matches!(a.class.as_str(), "StarterPlayerScripts" | "StarterCharacterScripts" | "StarterGui" | "StarterPack") {
                            template = true;
                            break;
                        }
                        p = a.parent();
                    }
                    !template
                };
                server_anywhere
                    || ctx != 2
                    && (under("Workspace")
                        || under("ServerScriptService")
                        || d.find_child(root, "Players").is_some_and(|ps| {
                            d.dom.get_by_ref(ps).is_some_and(|pi| {
                                pi.children().iter().any(|p| {
                                    ["Backpack", "PlayerGui"].iter().any(|c| {
                                        d.find_child(*p, c).is_some_and(|f| d.is_ancestor(f, r))
                                    })
                                })
                            })
                        }))
            }
            (Side::Client, "Script") => {
                if ctx != 2 || under("ServerScriptService") || under("ServerStorage") {
                    return false;
                }
                let mut p = i.parent();
                let mut template = false;
                while let Some(a) = d.dom.get_by_ref(p) {
                    if matches!(a.class.as_str(), "StarterPlayerScripts" | "StarterCharacterScripts" | "StarterGui" | "StarterPack") {
                        template = true;
                        break;
                    }
                    p = a.parent();
                }
                !template
            }
            (Side::Client, "LocalScript") => {
                let lp =
                    d.find_child(root, "Players")
                        .and_then(|p| match d.prop(p, "LocalPlayer") {
                            Some(Variant::Ref(lp)) if d.exists(lp) => Some(lp),
                            _ => None,
                        });
                let in_player = lp.is_some_and(|lp| {
                    ["PlayerGui", "Backpack", "PlayerScripts"]
                        .iter()
                        .any(|c| d.find_child(lp, c).is_some_and(|f| d.is_ancestor(f, r)))
                });
                let in_character = lp
                    .and_then(|lp| match d.prop(lp, "Character") {
                        Some(Variant::Ref(c)) if d.exists(c) => Some(c),
                        _ => None,
                    })
                    .is_some_and(|c| d.is_ancestor(c, r));
                in_player || in_character || under("ReplicatedFirst")
            }
            _ => false,
        }
    }

    /// The LocalPlayer's Character ref (client), if present in the document.
    fn local_character(&self) -> Option<Ref> {
        let d = self.d();
        let root = d.dom.root_ref();
        d.find_child(root, "Players")
            .and_then(|p| match d.prop(p, "LocalPlayer") {
                Some(Variant::Ref(lp)) if d.exists(lp) => Some(lp),
                _ => None,
            })
            .and_then(|lp| match d.prop(lp, "Character") {
                Some(Variant::Ref(c)) if d.exists(c) => Some(c),
                _ => None,
            })
    }

    /// Whether `r` is in the LocalPlayer's Character (client).
    fn in_local_character(&self, r: Ref) -> bool {
        let d = self.d();
        self.local_character().is_some_and(|c| d.is_ancestor(c, r))
    }

    /// Queues scripts at and under `r` that now run here.
    fn queue_scripts(&mut self, r: Ref) {
        let refs: Vec<Ref> = self.d().dom.descendants_of(r).map(|i| i.referent()).collect();
        self.queue_subtree_scripts(&refs);
    }

    fn queue_subtree_scripts(&mut self, refs: &[Ref]) {
        for &s in refs {
            if !self.started.contains(&s)
                && self
                    .d()
                    .class_of(s)
                    .is_some_and(|c| c == "Script" || c == "LocalScript")
                && self.runs_here(s)
            {
                if self.hold_character_scripts && self.in_local_character(s) {
                    self.held.push(s);
                } else {
                    self.to_start.push(s);
                }
            }
        }
    }
}

struct Timer {
    at: f64,
    started: f64,
    /// Wall-clock start: a wait returns the larger of the simulated and the
    /// real elapsed time, so it agrees with os.clock across frame hitches
    /// (Play caps dt at mech::MAX_FRAME_DT, so time() lags the wall clock then).
    wall: Instant,
    thread: Thread,
    args: Option<Vec<Value>>,
    legacy: bool,
    scheduled_step: u64,
}

#[derive(Default)]
struct Sched {
    timers: Vec<Timer>,
    ready: VecDeque<Timer>,
    deferred: VecDeque<(Thread, Vec<Value>)>,
    step: u64,
}

// Public Windows Studio uses 0.1 / 60 seconds by default.
// Studio turns that interval into a deadline for the legacy queue.
const LEGACY_TIMER_BUDGET: Duration = Duration::from_nanos(1_666_667);
/// Modern task timers get a deadline of their own: a join's backlog of due
/// `task.wait` resumes froze the frame for over a second (`rt_timers` read
/// 1322 ms/frame in the join window). The rest runs next frame — `timers`
/// is re-sorted into `ready` (legacy first, then due time) every step, so
/// pushing back keeps the order. Deterministic runs (`fixed_step`, the sim
/// clock) stay unbudgeted.
const TIMER_BUDGET: Duration = Duration::from_millis(20);

impl Sched {
    fn schedule(&mut self, now: f64, delay: f64, thread: Thread, args: Option<Vec<Value>>, legacy: bool) {
        let minimum = if legacy { mech::WAIT_MIN_S } else { 0.0 };
        self.timers.push(Timer {
            at: now + delay.max(minimum),
            started: now,
            wall: rustudio_core::sim_clock::now(),
            thread,
            args,
            legacy,
            scheduled_step: self.step,
        });
    }
}

struct Conn {
    id: u64,
    func: Function,
    owner: Option<Ref>,
    once: bool,
    /// The connecting thread's identity: handlers run at it (security.rs).
    ident: u8,
    /// Inherited Actor context (`ExtraSpace->actor` in 0.751) captured at connect time.
    actor: Option<Ref>,
}

/// Maximum pre-connect invocations buffered per `(RemoteEvent, event)` before
/// dropping and warning once (matches Roblox's RemoteEvent invocation queue).
const REMOTE_QUEUE_LIMIT: usize = 256;

fn is_remote_event_signal(name: &str) -> bool {
    matches!(name, "OnClientEvent" | "OnServerEvent")
}

#[derive(Default)]
struct Signals {
    // (Fx hashing: every fire on a listened instance looks these up.)
    conns: rustc_hash::FxHashMap<(Ref, String), Vec<Conn>>,
    waiters: rustc_hash::FxHashMap<(Ref, String), Vec<(u64, Thread)>>,
    next_id: u64,
    /// Destroy disconnects these handlers from future fires. Events queued
    /// before the cutoff can still deliver through the retired connections
    /// (notably AncestryChanged, and prompt removal notifications emitted
    /// while Destroy tears the instance down).
    destroyed_events: rustc_hash::FxHashMap<(Ref, String), (u64, Vec<Conn>)>,
    /// Signal names indexed by instance so Destroy and GUI listener cleanup
    /// can look up handlers without walking the other instances' signals.
    conn_names: rustc_hash::FxHashMap<Ref, Vec<String>>,
    /// Active and queued retired handlers by their callback's script.
    /// Destroy can stop a script without inspecting other scripts' callbacks.
    script_connections: rustc_hash::FxHashMap<Ref, rustc_hash::FxHashMap<(Ref, String), usize>>,
    /// Pre-connect invocations queued for reliable `RemoteEvent`s while no
    /// listener or waiter is attached to `OnClientEvent` / `OnServerEvent`.
    remote_queue: rustc_hash::FxHashMap<(Ref, String), VecDeque<Vec<Value>>>,
    remote_queue_warned: rustc_hash::FxHashSet<(Ref, String)>,
}

impl Signals {
    fn note_name(&mut self, r: Ref, name: &str) {
        let names = self.conn_names.entry(r).or_default();
        if !names.iter().any(|n| n == name) {
            names.push(name.to_owned());
        }
    }

    fn note_connection(&mut self, key: &(Ref, String), owner: Option<Ref>) {
        if let Some(owner) = owner {
            let keys = self.script_connections.entry(owner).or_default();
            *keys.entry(key.clone()).or_default() += 1;
        }
    }

    fn forget_connection(&mut self, key: &(Ref, String), owner: Option<Ref>) {
        let Some(owner) = owner else { return };
        if let Some(keys) = self.script_connections.get_mut(&owner) {
            if let Some(count) = keys.get_mut(key) {
                *count -= 1;
                if *count == 0 {
                    keys.remove(key);
                }
            }
            if keys.is_empty() {
                self.script_connections.remove(&owner);
            }
        }
    }

    fn remove_connections(&mut self, key: &(Ref, String), retired: bool, mut remove: impl FnMut(&Conn) -> bool) -> bool {
        let list = if retired {
            self.destroyed_events.get_mut(key).map(|(_, list)| list)
        } else {
            self.conns.get_mut(key)
        };
        let Some(list) = list else { return false };
        let before = list.len();
        let mut owners = Vec::new();
        list.retain(|conn| {
            if !remove(conn) {
                return true;
            }
            if let Some(owner) = conn.owner {
                owners.push(owner);
            }
            false
        });
        let became_empty = before != 0 && list.is_empty();
        for owner in owners {
            self.forget_connection(key, Some(owner));
        }
        became_empty
    }

    fn has_listener(&self, r: Ref) -> bool {
        self.conn_names.get(&r).is_some_and(|names| {
            names.iter().any(|name| {
                let key = (r, name.clone());
                self.conns.get(&key).is_some_and(|v| !v.is_empty())
                    || self.waiters.get(&key).is_some_and(|v| !v.is_empty())
            })
        })
    }
}

fn retire_destroyed(lua: &Lua) {
    if !matches!(lua.try_app_data_ref::<World>(), Ok(Some(w)) if w.now.is_empty() && w.events.is_empty()) {
        return;
    }
    if let Ok(Some(mut s)) = lua.try_app_data_mut::<Signals>() {
        if s.destroyed_events.is_empty() { return; }
        for (key, (_, list)) in std::mem::take(&mut s.destroyed_events) {
            for conn in list {
                s.forget_connection(&key, conn.owner);
            }
        }
    }
}

fn prune_layout_listener(lua: &Lua, r: Ref) {
    if let Ok(mut w) = world(lua) {
        if (w.gui_listening.contains(&r) || w.layout_listening.contains(&r))
            && signals(lua).is_ok_and(|s| !s.has_listener(r))
        {
            w.forget_layout_listener(r);
        }
    }
}


#[derive(Default)]
pub struct Cache {
    /// Instance → its slot in `weak`. The userdata lives in `weak`, a Lua
    /// table with weak values, so an instance's Lua value is collected once
    /// no script can reach it (a strong map here kept every instance ever
    /// touched alive: the power-up weapon's tracers grew RSS without bound).
    slots: rustc_hash::FxHashMap<Ref, i64>,
    next_slot: i64,
    weak: Option<Table>,
    /// Instances given a new Lua value since the last `collect`.
    fresh: Vec<Ref>,
    /// "slot:event" → the event's state table, weak-valued (see `signal`).
    sigs: Option<Table>,
    /// The prelude's Signal methods (every event object's).
    sig_methods: Option<Table>,
    /// Method functions by descriptor (base class, name), as Studio's
    /// bridge caches them: `Part.IsA == game.IsA`.
    methods: HashMap<(&'static str, &'static str), Function>,
    /// Rust methods that run as Lua instead (media's *Async ones yield a
    /// frame after answering): name → the Lua function, called with self.
    pub overrides: HashMap<&'static str, Function>,
    /// Instance callback writes (OnInvoke, OnServerInvoke, OnClientInvoke),
    /// paired with the thread identity that assigned them (so a CoreScript
    /// callback like TextChannel.OnIncomingMessage runs with Core capabilities
    /// even when triggered by a game script's SendAsync).
    callbacks: HashMap<(Ref, String), (Function, u8)>,
}

struct Budget {
    start: Option<Instant>,
    /// This resume ran out of time. Every call and loop edge then errors
    /// (the interrupt stays armed) until the resume ends, so a pcall that
    /// catches the timeout can't keep the thread spinning: the next edge
    /// outside it errors again and the thread unwinds.
    timed_out: bool,
    /// ScriptContext:SetTimeout override (seconds); None = the setting.
    timeout: Option<f64>,
    /// Live player sessions (`RunMode::Client`) need extra headroom over
    /// Studio's 10s infinite-loop debugger cutoff when large scripts boot.
    client_mode: bool,
}

pub(crate) fn set_script_timeout(lua: &Lua, seconds: f64) {
    if let Some(mut b) = lua.app_data_mut::<Budget>() {
        b.timeout = Some(seconds);
    }
}

/// Runs blocking work (a download a Roblox call would yield for, e.g.
/// InsertService:LoadAsset) outside the running script's timeout budget.
pub(crate) fn outside_budget<T>(lua: &Lua, f: impl FnOnce() -> T) -> T {
    let t0 = Instant::now();
    let r = f();
    if let Some(mut b) = lua.app_data_mut::<Budget>() {
        if let Some(start) = b.start.as_mut() {
            *start += t0.elapsed();
        }
    }
    r
}

pub struct Runtime {
    pub lua: Lua,
    shared: Table,
    /// This VM's lua_Callbacks (the watchdog arms its interrupt).
    callbacks: usize,
    /// Last `rustudio_core::heap::memory_pressure_epoch()` handled by this VM.
    gc_pressure_epoch: std::sync::atomic::AtomicU64,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        interrupt_watchdog::unregister(self.callbacks);
        crate::script_profiler::detach(self.callbacks);
    }
}

/// Luau calls the interrupt callback at every call and loop edge while one is
/// set. The timeout check needs it only now and then, so the callback stays
/// unset and a watchdog thread sets it every WATCHDOG_MS; the callback unsets
/// itself when it runs. (Before, mlua's interrupt wrapper ran on every edge:
/// a large share of tight Luau loops.) Luau supports setting it from another
/// thread; Roblox arms its script timeout the same way.
mod interrupt_watchdog {
    use std::sync::Mutex;
    type Slot = *mut Option<mlua::InterruptProc>;
    const WATCHDOG_MS: u64 = 100;
    // (slot address doubles as the per-VM key; proc as usize is Send)
    static VMS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
    static STARTED: std::sync::Once = std::sync::Once::new();

    /// Takes the installed interrupt off `slot` and arms it periodically.
    pub fn register(slot: Slot) {
        if slot.is_null() {
            return;
        }
        let proc = unsafe { (*slot).take() };
        let Some(proc) = proc else { return };
        VMS.lock().unwrap().push((slot as usize, proc as usize));
        STARTED.call_once(|| {
            std::thread::Builder::new()
                .name("lua-watchdog".into())
                .spawn(|| loop {
                    std::thread::sleep(std::time::Duration::from_millis(WATCHDOG_MS));
                    for &(slot, proc) in VMS.lock().unwrap().iter() {
                        // SAFETY: registered VMs are alive until unregister,
                        // which takes this lock first.
                        unsafe {
                            std::ptr::write_volatile(
                                slot as Slot,
                                Some(std::mem::transmute::<usize, mlua::InterruptProc>(proc)),
                            )
                        };
                    }
                })
                .ok();
        });
    }

    pub fn disarm(slot: usize) {
        if slot != 0 {
            unsafe { std::ptr::write_volatile(slot as Slot, None) };
        }
    }

    /// Arms `slot`'s interrupt now (a timed-out resume: every edge checks).
    pub fn rearm(slot: usize) {
        let vms = VMS.lock().unwrap();
        if let Some(&(_, proc)) = vms.iter().find(|e| e.0 == slot) {
            unsafe {
                std::ptr::write_volatile(
                    slot as Slot,
                    Some(std::mem::transmute::<usize, mlua::InterruptProc>(proc)),
                )
            };
        }
    }

    pub fn unregister(slot: usize) {
        VMS.lock().unwrap().retain(|e| e.0 != slot);
    }
}

// ------------------------------------------------------------- utilities

pub(crate) fn flush_immediate(lua: &Lua) {
    signal_timing::flush_immediate(lua);
}

pub(crate) fn fire_filtered(lua: &Lua, r: Ref, name: &str, args: &[Value], core_only: bool) {
    signal_timing::deliver_filtered(lua, r, name, args, core_only);
}

/// Fixed-step runs (a World that is not `realtime`, i.e. RUSTUDIO_FIXED_DT Play):
/// a wall-clock epoch time (tick(), GetServerTimeNow) as a fixed epoch plus game
/// time, so scripts that read it behave the same on every run. None otherwise.
pub(crate) fn fixed_epoch_time(lua: &Lua) -> Option<f64> {
    const EPOCH: f64 = 1_767_225_600.0; // 2026-01-01 00:00 UTC
    let w = lua.app_data_ref::<World>()?;
    (!w.realtime && fixed_dt_env()).then(|| EPOCH + w.time)
}

/// RUSTUDIO_FIXED_DT is set (test runs).
fn fixed_dt_env() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTUDIO_FIXED_DT").is_some_and(|v| !v.is_empty()))
}

pub fn world(lua: &Lua) -> mlua::Result<mlua::AppDataRefMut<'_, World>> {
    lua.app_data_mut::<World>()
        .ok_or_else(|| rt_err("the play session has ended"))
}

/// A Roblox CoreScript (e.g. `SettingsHub`'s `ResetCharacter` callback) resets
/// the local character in a live game by writing `Humanoid.Health = 0` or
/// calling `Character:BreakJoints()`. In a live client, local property writes
/// do not replicate to the server, so record the intent for the host to send
/// `Humanoid.ServerResetCharacter()` + `NetworkHumanoidState = Dead`.
pub(crate) fn maybe_mark_core_character_reset(
    lua: &Lua,
    w: &mut World,
    target: Ref,
    is_humanoid: bool,
) {
    if w.mode != RunMode::Client || security::current(lua) < security::CORE {
        return;
    }
    let Some(character) = w.local_character() else {
        return;
    };
    let matches = if is_humanoid {
        w.d()
            .dom
            .get_by_ref(target)
            .is_some_and(|i| i.parent() == character)
    } else {
        target == character
    };
    if matches {
        w.reset_requested = true;
    }
}

fn cache(lua: &Lua) -> mlua::Result<mlua::AppDataRefMut<'_, Cache>> {
    lua.app_data_mut::<Cache>()
        .ok_or_else(|| rt_err("runtime cache missing"))
}

fn sched(lua: &Lua) -> mlua::Result<mlua::AppDataRefMut<'_, Sched>> {
    lua.app_data_mut::<Sched>()
        .ok_or_else(|| rt_err("scheduler missing"))
}

fn signals(lua: &Lua) -> mlua::Result<mlua::AppDataRefMut<'_, Signals>> {
    lua.app_data_mut::<Signals>()
        .ok_or_else(|| rt_err("signals missing"))
}

impl World {
    pub fn new(doc: Document, mode: RunMode) -> Self {
        World {
            signal_mode: signal_timing::SignalMode::of(&doc),
            doc: Some(doc),
            shutdown_requested: false,
            reset_requested: false,
            mode,
            side: Side::Server,
            has_peer: false,
            rep: Vec::new(),
            stream_requests: Vec::new(),
            persistent_players: HashMap::new(),
            outbox: Vec::new(),
            replicated_right_grips: HashSet::new(),
            time: 0.0,
            dgt: 0.0,
            realtime: false,
            events: Vec::new(),
            now: Vec::new(),
            defer_depth: 0,
            conn_seq: 0,
            structure_changed: false,
            // Loaded by default: only a live client is still arriving. The
            // join clears this when it starts the session (`Runtime::begin_loading`)
            // and sets it with `finish_loading` when the initial patch settles.
            loaded: true,
            loading_screen_requested: false,
            loading_screen_removed: false,
            destroyed: HashSet::new(),
            output: Vec::new(),
            velocities: Default::default(),
            velocity_requests: Vec::new(),
            died: Vec::new(),
            load_character: Vec::new(),
            kicks: Vec::new(),
            close_callbacks: Vec::new(),
            closing: false,
            close_threads: Vec::new(),
            teleport_arrival: None,
            character_set: Vec::new(),
            keys_down: HashSet::new(),
            core_gui_off: HashSet::new(),
            topbar_off: false,
            topbar_inset: None,
            humanoid_states: HashMap::new(),
            states_disabled: HashMap::new(),
            groups: rustudio_core::collision_groups::shared(),
            avatar: None,
            avatar_descs: HashSet::new(),
            listening: Default::default(),
            listened_events: Default::default(),
            adorn_events_seen: false,
            touch_refs: Default::default(),
            touch_rev: 0,
            item_changed: false,
            class_watches: Vec::new(),
            abs_seen: HashMap::new(),
            scroll_seen: HashMap::new(),
            viewport_seen: None,
            mm_seen: None,
            safe_seen: None,
            gui_listening: Default::default(),
            layout_listening: Default::default(),
            listen_new: Default::default(),
            abs_laid: Default::default(),
            layout_content: Default::default(),
            abs_scan: 0,
            abs_dirty: Default::default(),
            abs_all: true,
            layout_dirty: Default::default(),
            read_layout: Default::default(),
            orphans_seen: 0,
            gc_busy: true,
            gc_cursor: 0,
            prop_ref_edges: HashMap::new(),
            prop_ref_counts: HashMap::new(),
            prop_ref_sources: HashMap::new(),
            core_scripts: Default::default(),
            requests: Default::default(),
            input: Default::default(),
            started: HashSet::new(),
            orphans: HashSet::new(),
            freed: 0,
            to_start: Vec::new(),
            hold_character_scripts: false,
            held: Vec::new(),
            terrain_edit: None,
        }
    }

    pub fn d(&self) -> &Document {
        self.doc
            .as_ref()
            .expect("play document present while Lua runs")
    }

    pub fn dm(&mut self) -> &mut Document {
        self.doc
            .as_mut()
            .expect("play document present while Lua runs")
    }

    /// The host window's hardware safe-area insets (left, top, right,
    /// bottom in viewport points); zeros where the host has none.
    pub fn device_safe_insets(&self) -> [f32; 4] {
        crate::gui::device_safe_insets()
    }

    pub fn topbar_inset(&self, width: f32) -> LRect {
        if self.mode == RunMode::Edit {
            return LRect { min: glam::Vec2::ZERO, max: glam::Vec2::ZERO };
        }
        self.topbar_inset.unwrap_or_else(|| {
            let chat = self.side != Side::Client || !self.core_gui_off.contains("Chat");
            crate::gui::fallback_topbar_inset(width, chat)
        })
    }

    /// Notes a server change for replication (clients don't replicate back).
    pub fn record(&mut self, op: RepOp) {
        if self.side == Side::Server && self.has_peer {
            self.rep.push(op);
        }
    }

    /// A connection or waiter on `r`'s event `name`: a touch event marks `r` as
    /// wanting its overlaps tested (`touch_refs`).
    pub fn note_touch_interest(&mut self, r: Ref, name: &str) {
        if TOUCH_EVENTS.contains(&name) && self.touch_refs.insert(r) {
            self.touch_rev += 1;
        }
    }

    /// Mirrors `Signals::note_name`: a connection or waiter attached to `(r, name)`.
    pub(crate) fn note_event_name(&mut self, r: Ref, name: &str) {
        let adorn_event = matches!(
            name,
            "MouseEnter" | "MouseLeave" | "MouseButton1Down" | "MouseButton1Up" | "MouseDrag"
        );
        let on_adorn = adorn_event
            && self.d().class_of(r).is_some_and(|class| {
                doc::is_a(&class, "HandleAdornment") || doc::is_a(&class, "HandlesBase")
            });
        self.listened_events
            .entry(r)
            .or_default()
            .insert(ustr(name));
        self.adorn_events_seen |= on_adorn;
    }

    /// Whether GuiInput's 3D adornment event path has ever been requested.
    pub(crate) fn adorn_events_seen(&self) -> bool {
        self.adorn_events_seen
    }

    /// Whether any connection or waiter ever attached to `(r, name)` on this
    /// VM. Allocation-free (`Ustr::from_existing` + pointer equality).
    pub fn hears(&self, r: Ref, name: &str) -> bool {
        self.listened_events.get(&r).is_some_and(|names| {
            rbx_dom_weak::Ustr::from_existing(name).is_some_and(|u| names.contains(&u))
        })
    }

    /// `hears(r, "{prefix}{prop}")` without allocating the combined event name
    /// (`Changed:Foo`, `AttributeChanged:Bar`, `TagAdded:Baz`).
    pub(crate) fn hears_suffixed(&self, r: Ref, prefix: &str, prop: &str) -> bool {
        self.listened_events.get(&r).is_some_and(|names| {
            names.iter().any(|n| n.as_str().strip_prefix(prefix) == Some(prop))
        })
    }

    fn note_listener(&mut self, r: Ref, seed_box: bool) {
        let first = self.listening.insert(r);
        if self.destroyed.contains(&r) {
            return;
        }
        if self.gui_listening.contains(&r) {
            if seed_box {
                ext::seed_unlaid(self, r);
            }
            return;
        }
        if self.layout_listening.contains(&r) {
            return;
        }
        let Some(class) = self.d().class_of(r) else { return };
        if doc::is_a(&class, "GuiBase2d") {
            self.gui_listening.insert(r);
            if first && seed_box {
                ext::seed_unlaid(self, r);
            }
            if self.side == Side::Client || self.mode == RunMode::Edit {
                self.listen_new.insert(r);
            }
        } else if doc::is_a(&class, "UIGridStyleLayout") {
            self.layout_listening.insert(r);
        }
    }

    fn forget_layout_listener(&mut self, r: Ref) {
        self.gui_listening.remove(&r);
        self.layout_listening.remove(&r);
        self.layout_content.remove(&r);
        self.listen_new.remove(&r);
        self.abs_laid.remove(&r);
    }

    /// Queue a native Tool action only for a received Tool in our character.
    pub(crate) fn queue_live_tool_signal(&mut self, tool: Ref, active: bool) {
        let d = self.d();
        if self.mode != RunMode::Client || !d.replicated_peer.contains_key(&tool)
            || d.class_of(tool).as_deref() != Some("Tool") { return; }
        let player = d.find_child(d.dom.root_ref(), "Players").and_then(|ps| match d.prop(ps, "LocalPlayer") {
            Some(Variant::Ref(p)) if d.exists(p) => Some(p), _ => None,
        });
        let character = player.and_then(|p| match d.prop(p, "Character") {
            Some(Variant::Ref(c)) if d.exists(c) => Some(c), _ => None,
        });
        if character.is_some_and(|c| d.dom.get_by_ref(tool).is_some_and(|i| i.parent() == c)) {
            self.outbox.push(RemoteMsg { inst: tool, kind: RemoteKind::ToolSignal(active), args: Vec::new() });
        }
    }

    pub fn fire(&mut self, r: Ref, name: &str, args: Vec<Value>) {
        // Before the listener check, never after: `on_fire` is engine work for
        // a property change or a tag (`ItemChanged`, tag signals), not delivery
        // to a script's handler. Skipping it for an instance nobody connected
        // to would silently change what every script sees.
        rustudio_core::telemetry::fired(name);
        if name == "Changed" || name.starts_with("Tag") {
            domains::services::on_fire(self, r, name, &args);
        }
        // Nobody connected to anything on this instance: nothing to queue.
        // Now, before the name is copied: this is the common case for the
        // engine's own per-frame fires over a whole world (roughly a fifth of
        // every `fire` call in the last capture queued nothing).
        if !self.listening.contains(&r) {
            rustudio_core::bench::add("fire_unlistened", 1.0, 1);
            return;
        }
        // Connected to *something* is not connected to *this*: a place that
        // listens to `Changed` on a part is in `listening`, and its Touched,
        // ChildAdded and AttributeChanged fires would each copy their name and
        // queue a `Value` vector that `deliver_immediate` would then drop.
        // `listened_events` is a conservative superset of `is_listened` (kept
        // across disconnects and Destroy's retired handlers),
        // so a miss here could not have run a handler or waiter.
        if !self.hears(r, name) {
            rustudio_core::bench::add("fire_listened_instance", 1.0, 1);
            return;
        }
        // One `defers` call, not two: it reads the mode and inspects the args.
        let deferred = self.signal_mode.defers(name, &args);
        let (conn_seq, depth) = (self.conn_seq, self.defer_depth);
        // The name is copied once, here, as it must be (the queue outlives the
        // caller's borrow) — but only for a fire that is actually queued. It
        // used to be formatted for every fire that reached this point.
        let name = name.to_string();
        if deferred {
            self.events.push((r, name, args, conn_seq, depth));
        } else {
            self.now.push((r, name, args, conn_seq));
        }
    }

    /// Queues a native frame hook right behind the frame event `after`, in
    /// the same queue (immediate or deferred) whether or not anything
    /// listens; `signal_timing` runs it at that point.
    pub fn queue_hook(&mut self, r: Ref, after: &str, hook: &str, dt: Value) {
        if self.signal_mode.defers(after, &[]) {
            self.events.push((r, hook.to_string(), vec![dt], self.conn_seq, self.defer_depth));
        } else {
            self.now.push((r, hook.to_string(), vec![dt], self.conn_seq));
        }
    }

    pub fn full_name(&self, r: Ref) -> String {
        let d = self.d();
        let root = d.dom.root_ref();
        let mut parts = Vec::new();
        let mut cur = r;
        while let Some(i) = d.dom.get_by_ref(cur) {
            if cur == root {
                break;
            }
            parts.push(i.name.clone());
            cur = i.parent();
            if cur.is_none() {
                break;
            }
        }
        parts.reverse();
        parts.join(".")
    }
}

/// RUSTUDIO_MEMSTATS=1: a line of memory / instance / frame counters every
/// 5 s of Play on stderr (src/play.rs collect_garbage).
pub fn memstats_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTUDIO_MEMSTATS").is_some())
}

/// The Lua value for an instance (one userdata per instance, so `==` and
/// table keys work as in Roblox).
pub fn inst_value(lua: &Lua, r: Ref) -> mlua::Result<Value> {
    if r.is_none() {
        return Ok(Value::Nil);
    }
    if domains::assets_cloud::scene::access_blocked(lua,r){
        return Err(rt_err("The current thread cannot access 'RealtimeMedia' (lacking capability InternalTest)"));
    }
    let mut c = cache(lua)?;
    let slot = c.instance_slot(r);
    let Some(weak) = c.weak.as_ref() else {
        return new_inst_ud(lua, r).map(Value::UserData);
    };
    if let Value::UserData(u) = weak.raw_get::<Value>(slot)? {
        return Ok(Value::UserData(u));
    }
    let u = new_inst_ud(lua, r)?;
    weak.raw_set(slot, u.clone())?;
    // A new Lua value (Instance.new, Clone, or one Lua let go of before): the
    // collector looks at it if it's unparented then.
    c.fresh.push(r);
    Ok(Value::UserData(u))
}

pub(crate) fn cached_instance(lua: &Lua, r: Ref) -> Option<Value> {
    let cache = lua.app_data_ref::<Cache>()?;
    let value = cache.weak.as_ref()?.raw_get::<Value>(*cache.slots.get(&r)?).ok()?;
    (!value.is_nil()).then_some(value)
}

/// An Instance's userdata, or an `LObj` for engine objects that aren't
/// Instances (Logger, EditableImage, EditableMesh…: Studio's typeof says
/// "Object" for them).
fn new_inst_ud(lua: &Lua, r: Ref) -> mlua::Result<AnyUserData> {
    if instance_is_object(lua, r) {
        lua.create_userdata(LObj(r))
    } else {
        lua.create_userdata(LInst(r))
    }
}

fn instance_is_object(lua: &Lua, r: Ref) -> bool {
    lua
        .app_data_ref::<World>()
        .and_then(|w| w.doc.as_ref().and_then(|d| d.class_of(r)))
        .is_some_and(|class| !is_instance_class(class))
}

impl Cache {
    fn instance_slot(&mut self, r: Ref) -> i64 {
        *self.slots.entry(r).or_insert_with(|| {
            self.next_slot += 1;
            self.next_slot
        })
    }
}

/// Whether Studio's API has `class` under Instance (unknown classes are).
fn is_instance_class(class: rbx_dom_weak::Ustr) -> bool {
    thread_local! {
        static CACHE: std::cell::RefCell<rustc_hash::FxHashMap<rbx_dom_weak::Ustr, bool>> = Default::default();
    }
    CACHE.with(|c| {
        *c.borrow_mut().entry(class).or_insert_with(|| {
            let name = class.as_str();
            match rustudio_core::api::get() {
                Some(api) if api.classes.contains_key(name) => api.is_a(name, "Instance"),
                _ => true,
            }
        })
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LInst(pub Ref);

/// A non-Instance engine object: an `LInst` in all but its typeof.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LObj(pub Ref);

impl FromLua for LInst {
    fn from_lua(v: Value, _: &Lua) -> mlua::Result<Self> {
        opt_inst(&v)
            .map(LInst)
            .ok_or_else(|| rt_err(format!("Instance expected, got {}", v.type_name())))
    }
}

pub fn opt_inst(v: &Value) -> Option<Ref> {
    match v {
        Value::UserData(u) => match u.borrow::<LInst>() {
            Ok(r) => Some(r.0),
            Err(_) => u.borrow::<LObj>().ok().map(|r| r.0),
        },
        _ => None,
    }
}

pub fn opt_ud<T: Clone + 'static>(v: &Value) -> Option<T> {
    if let Some(x) = crate::ltypes::vec_any::<T>(v) {
        return Some(x);
    }
    match v {
        Value::UserData(u) => u.borrow::<T>().ok().map(|r| (*r).clone()),
        _ => None,
    }
}

macro_rules! inst_userdata {
    ($ty:ty, $type_name:literal) => {
impl UserData for $ty {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", $type_name);
        // The bridge's C functions (crates/rustudio-engine/src/cmeta.rs, RE-BRIDGE.md): unnamed,
        // shared by every Instance; the metatable is locked (lock_bridge).
        f.add_meta_field_with("__namecall", |lua| {
            lua.named_registry_value::<Function>("rs_inst_namecall")
        });
        f.add_meta_field_with("__index", |lua| {
            lua.named_registry_value::<Function>("rs_inst_index")
        });
        f.add_meta_field_with("__newindex", |lua| {
            lua.named_registry_value::<Function>("rs_inst_newindex")
        });
    }

    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::ToString, |lua, this, ()| {
            Ok(world(lua)?
                .d()
                .dom
                .get_by_ref(this.0)
                .map(|i| i.name.clone())
                .unwrap_or_default())
        });
        m.add_meta_method(MetaMethod::Eq, |_, this, o: Value| {
            Ok(opt_inst(&o) == Some(this.0))
        });
    }
}
    };
}
inst_userdata!(LInst, "Instance");
inst_userdata!(LObj, "Object");

/// An `RBXScriptConnection`.
#[derive(Debug, Clone)]
struct LConn {
    key: (Ref, String),
    id: u64,
}

impl UserData for LConn {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "RBXScriptConnection");
        // C functions, as Studio's: self is checked first
        // on reads, the key first on writes.
        f.add_meta_field_with("__index", |lua| {
            crate::cmeta::cached(lua, "rs_conn_index", |lua| {
                let inner = lua.create_function(|lua, (this, key): (AnyUserData, String)| {
                    let this = this.borrow::<LConn>()?.clone();
                    match key.as_str() {
                        "Connected" => Ok(Value::Boolean(
                            signals(lua)?
                                .conns
                                .get(&this.key)
                                .is_some_and(|v| v.iter().any(|c| c.id == this.id)),
                        )),
                        // (`disconnect` is the deprecated spelling Animate
                        // still uses.) A new function each read, as Studio's.
                        "Disconnect" | "disconnect" => {
                            let check = lua.create_function(|lua, this: AnyUserData| {
                                let this = this.borrow::<LConn>()?.clone();
                                {
                                    let mut s = signals(lua)?;
                                    s.remove_connections(&this.key, false, |c| c.id == this.id);
                                    s.remove_connections(&this.key, true, |c| c.id == this.id);
                                }
                                prune_layout_listener(lua, this.key.0);
                                Ok(true)
                            })?;
                            Ok(Value::Function(crate::cmeta::method(
                                lua,
                                &key,
                                Some(check),
                                None,
                                Some("RBXScriptConnection"),
                            )?))
                        }
                        _ => Err(rt_err(format!("{key} is not a valid member of RBXScriptConnection"))),
                    }
                })?;
                crate::cmeta::wrap_meta(lua, inner, false, &CONN_INDEX)
            })
        });
        f.add_meta_field_with("__newindex", |lua| {
            crate::cmeta::cached(lua, "rs_conn_newindex", |lua| {
                let inner = lua.create_function(|_, (_, key): (Value, String)| {
                    Err::<(), _>(rt_err(format!("{key} is not a valid member of RBXScriptConnection")))
                })?;
                crate::cmeta::wrap_meta(lua, inner, false, &CONN_NEWINDEX)
            })
        });
    }

    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::ToString, |_, _, ()| Ok("Connection"));
    }
}

const CONN_INDEX: crate::cmeta::Spec =
    crate::cmeta::Spec { self_types: &[c"RBXScriptConnection"], key_first: false };
const CONN_NEWINDEX: crate::cmeta::Spec =
    crate::cmeta::Spec { self_types: &[c"RBXScriptConnection"], key_first: true };

// ------------------------------------------------------- class knowledge

/// Events the runtime knows (the reflection database lists only properties).
fn event_exists(class: &str, name: &str) -> bool {
    let is = |b: &str| doc::is_a(class, b);
    match name {
        "Changed" | "ChildAdded" | "ChildRemoved" | "DescendantAdded" | "DescendantRemoving"
        | "AncestryChanged" | "Destroying" | "AttributeChanged" => true,
        "Touched" | "TouchEnded" => is("BasePart"),
        "Heartbeat" | "Stepped" | "RenderStepped" | "PreSimulation" | "PostSimulation"
        | "PreRender" | "PreAnimation" => class == "RunService",
        "PlayerAdded" | "PlayerRemoving" => class == "Players",
        "CharacterAdded" | "CharacterRemoving" => class == "Player",
        "Died" | "HealthChanged" | "Jumping" | "StateChanged" | "Running" | "FreeFalling" => {
            class == "Humanoid"
        }
        "Event" => class == "BindableEvent",
        "OnServerEvent" | "OnClientEvent" => is("BaseRemoteEvent"),
        "InputBegan" | "InputEnded" => class == "UserInputService",
        _ => false,
    }
}

/// (method, class that has it), implemented in Rust.
const METHODS: &[(&str, &str)] = &[
    ("FindFirstChild", "Instance"),
    ("FindFirstChildOfClass", "Instance"),
    ("FindFirstChildWhichIsA", "Instance"),
    ("FindFirstAncestor", "Instance"),
    ("FindFirstAncestorOfClass", "Instance"),
    ("FindFirstAncestorWhichIsA", "Instance"),
    ("FindFirstDescendant", "Instance"),
    ("GetChildren", "Instance"),
    ("GetDescendants", "Instance"),
    ("IsA", "Instance"),
    ("IsDescendantOf", "Instance"),
    ("IsAncestorOf", "Instance"),
    ("Clone", "Instance"),
    ("Destroy", "Instance"),
    ("Remove", "Instance"),
    ("ClearAllChildren", "Instance"),
    ("GetFullName", "Instance"),
    ("GetAxis", "Attachment"),
    ("GetSecondaryAxis", "Attachment"),
    ("GetAttribute", "Instance"),
    ("SetAttribute", "Instance"),
    ("GetAttributes", "Instance"),
    ("GetPropertyChangedSignal", "Instance"),
    ("GetAttributeChangedSignal", "Instance"),
    ("GetService", "DataModel"),
    ("FindService", "DataModel"),
    ("GetPivot", "PVInstance"),
    ("PivotTo", "PVInstance"),
    ("SetPrimaryPartCFrame", "Model"),
    ("GetPrimaryPartCFrame", "Model"),
    ("MoveTo", "Model"),
    ("GetMass", "BasePart"),
    ("ApplyImpulse", "BasePart"),
    ("TakeDamage", "Humanoid"),
    ("GetState", "Humanoid"),
    ("Fire", "BindableEvent"),
    ("FireServer", "BaseRemoteEvent"),
    ("FireClient", "BaseRemoteEvent"),
    ("FireAllClients", "BaseRemoteEvent"),
    ("GetPlayers", "Players"),
    ("GetPlayerFromCharacter", "Players"),
    ("LoadCharacter", "Player"),
    ("IsClient", "RunService"),
    ("IsServer", "RunService"),
    ("IsStudio", "RunService"),
    ("IsRunning", "RunService"),
    ("IsRunMode", "RunService"),
    ("IsEdit", "RunService"),
    ("IsKeyDown", "UserInputService"),
];

/// Methods written in Lua because they yield (see PRELUDE).
const LUA_METHODS: &[(&str, &str)] = &[
    ("WaitForChild", "Instance"),
    ("Invoke", "BindableFunction"),
    ("InvokeServer", "RemoteFunction"),
    ("InvokeClient", "RemoteFunction"),
];

/// Property lookup through the class chain; aliases resolve to their
/// canonical property. Returns (canonical name, type, read-only).
/// The reflected property `name` of `class` is no member for scripts
/// (Scriptability::None, or tagged NotScriptable: Instance.Attributes and
/// Tags are Custom + NotScriptable): Studio's `inst.name` finds a child.
pub(super) fn prop_hidden_from_scripts(class: &str, name: &str) -> bool {
    let db = doc::db();
    let Some(c) = db.classes.get(class) else { return false };
    db.superclasses_iter(c)
        .find_map(|cls| cls.properties.get(name))
        .is_some_and(|p| {
            !matches!(p.kind, PropertyKind::Alias { .. })
                && (matches!(p.scriptability, Scriptability::None) || p.tags.contains(&PropertyTag::NotScriptable))
        })
}

pub(crate) fn prop_desc(class: &str, name: &str) -> Option<(&'static str, DataType<'static>, bool)> {
    // Sound.Pitch is a deprecated alias of PlaybackSpeed in Roblox, but the
    // reflection database lists it as its own property (RbxCharacterSounds sets it).
    if name == "Pitch" && class == "Sound" {
        return prop_desc(class, "PlaybackSpeed");
    }
    // Camera.CoordinateFrame is a legacy alias of Camera.CFrame (used by
    // classic CameraScript, RbxStamper, etc.), absent from rbx_reflection_database.
    if name == "CoordinateFrame" && class == "Camera" {
        return prop_desc(class, "CFrame");
    }
    let db = doc::db();
    let c = db.classes.get(class)?;
    for cls in db.superclasses_iter(c) {
        if let Some(p) = cls.properties.get(name) {
            if let PropertyKind::Alias { alias_for } = &p.kind {
                return prop_desc(class, alias_for);
            }
            let read_only = p.tags.contains(&PropertyTag::ReadOnly)
                || matches!(p.scriptability, Scriptability::Read | Scriptability::None);
            return Some((p.name, p.data_type.clone(), read_only));
        }
    }
    None
}

// ------------------------------------------------------- value conversion

pub fn variant_to_lua(lua: &Lua, v: &Variant, enum_name: Option<&str>) -> mlua::Result<Value> {
    let u = |x| -> mlua::Result<Value> { Ok(Value::UserData(x)) };
    Ok(match v {
        Variant::Bool(b) => Value::Boolean(*b),
        Variant::Int32(i) => Value::Number(*i as f64),
        Variant::Int64(i) => Value::Number(*i as f64),
        Variant::Float32(f) => Value::Number(*f as f64),
        Variant::Float64(f) => Value::Number(*f),
        Variant::String(s) => Value::String(lua.create_string(s)?),
        // rbx-dom reads string attributes (and some string properties) from
        // binary places as BinaryString: to scripts they are strings.
        Variant::BinaryString(b) => Value::String(lua.create_string(AsRef::<[u8]>::as_ref(b))?),
        Variant::ContentId(c) => Value::String(lua.create_string(c.as_str())?),
        Variant::Content(c) => editable::content_value(lua, c)?,
        Variant::Vector3(v) => LVector3(Vec3::new(v.x, v.y, v.z)).into_value(),
        Variant::Vector2(v) => u(lua.create_userdata(LVector2(glam::Vec2::new(v.x, v.y)))?)?,
        Variant::CFrame(cf) => LCFrame(Xform::from_cframe(cf)).into_lua(lua)?,
        Variant::Color3(c) => u(lua.create_userdata(LColor3([c.r, c.g, c.b]))?)?,
        Variant::Color3uint8(c) => u(lua.create_userdata(LColor3([
            c.r as f32 / 255.0,
            c.g as f32 / 255.0,
            c.b as f32 / 255.0,
        ]))?)?,
        Variant::BrickColor(b) => u(lua.create_userdata(LBrickColor(*b))?)?,
        Variant::UDim(x) => u(lua.create_userdata(LUDim {
            scale: x.scale,
            offset: x.offset,
        })?)?,
        Variant::UDim2(x) => u(lua.create_userdata(LUDim2 {
            x: LUDim {
                scale: x.x.scale,
                offset: x.x.offset,
            },
            y: LUDim {
                scale: x.y.scale,
                offset: x.y.offset,
            },
        })?)?,
        Variant::Enum(e) => match enum_name.and_then(|n| LEnumItem::from_value(n, e.to_u32())) {
            Some(item) => crate::ltypes::enum_value(lua, item)?,
            None => Value::Number(e.to_u32() as f64),
        },
        Variant::EnumItem(e) => match LEnumItem::from_value(&e.ty, e.value) {
            Some(item) => crate::ltypes::enum_value(lua, item)?,
            None => Value::Number(e.value as f64),
        },
        Variant::Ref(r) => inst_value(lua, *r)?,
        Variant::Font(f) => Value::UserData(lua.create_userdata(LFont(f.clone()))?),
        other => crate::ltypes::variant_to_datatype(lua, other)?.unwrap_or(Value::Nil),
    })
}

fn bad_assign(prop: &str, expected: &str, got: &Value) -> mlua::Error {
    rt_err(format!(
        "Unable to assign property {prop}. {expected} expected, got {}",
        crate::cmeta::type_name(got)
    ))
}

/// A Lua string as text for a property, attribute, name or string
/// argument. Roblox takes any bytes there (a script's `string.sub` can cut a
/// name mid-character); rustudio's properties hold UTF-8, so the bytes that
/// aren't are left out (estimate: what is read back never grows past what
/// was set, so a shorten-until-it-fits loop still ends).
pub fn lua_text(s: &mlua::String) -> String {
    let b = s.as_bytes();
    match std::str::from_utf8(&b) {
        Ok(t) => t.to_owned(),
        Err(_) => b.utf8_chunks().map(|c| c.valid()).collect(),
    }
}

/// Studio packs Color3uint8 using a truncating signed conversion, then keeps
/// the low byte. Values outside the signed conversion range produce zero.
fn pack_color3uint8(c: Color3) -> Color3uint8 {
    let channel = |value: f32| {
        let scaled = value * 255.0;
        if (-2_147_483_648.0..2_147_483_648.0).contains(&scaled) {
            scaled as i32 as u8
        } else {
            0
        }
    };
    Color3uint8::new(channel(c.r), channel(c.g), channel(c.b))
}

/// Converts a Lua value to a property's type. `existing` keeps the stored
/// representation (Color3uint8 vs Color3).
fn lua_to_variant(
    prop: &str,
    v: &Value,
    ty: VariantType,
    enum_name: Option<&str>,
    existing: Option<&Variant>,
) -> mlua::Result<Variant> {
    // A numeric string converts, as Luau's tonumber (Place B's
    // `Code.Value = "042917"` on an IntValue; Studio takes it).
    let number = || {
        num(v)
            .or_else(|| match v {
                Value::String(s) => s.to_str().ok().and_then(|s| {
                    let t = s.trim();
                    // A ContentId string naming an asset id (`HumanoidDescription`'s
                    // animation ids reach UniversalApp's avatar code as
                    // `rbxassetid://…` strings; Studio takes them).
                    let t = t.strip_prefix("rbxassetid://").unwrap_or(t).trim();
                    // UniversalApp clears equipped ids by assigning "" (its
                    // LuauForge description mirror); for the animation-id
                    // properties that is 0, Studio's "none".
                    let anim_prop = matches!(prop,
                        "IdleAnimation" | "WalkAnimation" | "RunAnimation" | "JumpAnimation"
                        | "FallAnimation" | "ClimbAnimation" | "SwimAnimation" | "MoodAnimation");
                    if t.is_empty() && anim_prop {
                        Some(0.0)
                    } else {
                        t.parse::<f64>().ok()
                    }
                }),
                _ => None,
            })
            .ok_or_else(|| bad_assign(prop, "number", v))
    };
    Ok(match ty {
        // Any value converts by Luau truthiness, as in Roblox (`Visible = 0`
        // shows the frame): Place D's second admin script binds a number state to
        // Visible, and Studio takes it (round 26).
        VariantType::Bool => Variant::Bool(!matches!(v, Value::Nil | Value::Boolean(false))),
        VariantType::Int32 => Variant::Int32(number()? as i32),
        VariantType::Int64 => Variant::Int64(number()? as i64),
        VariantType::Float32 => Variant::Float32(number()? as f32),
        VariantType::Float64 => Variant::Float64(number()?),
        VariantType::String => match v {
            Value::String(s) => Variant::String(lua_text(s)),
            Value::Number(n) => Variant::String(n.to_string()),
            Value::Integer(n) => Variant::String(n.to_string()),
            _ => return Err(bad_assign(prop, "string", v)),
        },
        VariantType::ContentId => match v {
            Value::String(s) => Variant::ContentId(ContentId::from(lua_text(s))),
            Value::UserData(_) if opt_ud::<editable::LContent>(v).is_some() => Variant::ContentId(ContentId::from(
                opt_ud::<editable::LContent>(v).and_then(|c| c.0.as_uri().map(str::to_string)).unwrap_or_default(),
            )),
            _ => return Err(bad_assign(prop, "string", v)),
        },
        VariantType::Content => match v {
            Value::String(s) => Variant::Content(Content::from(lua_text(s))),
            Value::Nil => Variant::Content(Content::none()),
            Value::UserData(_) if opt_ud::<editable::LContent>(v).is_some() => {
                opt_ud::<editable::LContent>(v).map(|c| c.variant()).unwrap_or(Variant::Content(Content::none()))
            }
            _ => return Err(bad_assign(prop, "string", v)),
        },
        VariantType::Vector3 => {
            let p = opt_ud::<LVector3>(v).ok_or_else(|| bad_assign(prop, "Vector3", v))?;
            Variant::Vector3(Vector3::new(p.0.x, p.0.y, p.0.z))
        }
        VariantType::Vector2 => {
            let p = opt_ud::<LVector2>(v).ok_or_else(|| bad_assign(prop, "Vector2", v))?;
            Variant::Vector2(Vector2::new(p.0.x, p.0.y))
        }
        VariantType::CFrame => {
            let c = opt_ud::<LCFrame>(v).ok_or_else(|| bad_assign(prop, "CFrame", v))?;
            Variant::CFrame(c.0.orthonormalized().to_cframe())
        }
        VariantType::Color3 | VariantType::Color3uint8 => {
            let c = opt_ud::<LColor3>(v).ok_or_else(|| bad_assign(prop, "Color3", v))?;
            let c3 = Color3::new(c.0[0], c.0[1], c.0[2]);
            if ty == VariantType::Color3uint8 || matches!(existing, Some(Variant::Color3uint8(_))) {
                Variant::Color3uint8(pack_color3uint8(c3))
            } else {
                Variant::Color3(c3)
            }
        }
        VariantType::BrickColor => Variant::BrickColor(
            opt_ud::<LBrickColor>(v)
                .ok_or_else(|| bad_assign(prop, "BrickColor", v))?
                .0,
        ),
        VariantType::UDim => {
            let x = opt_ud::<LUDim>(v).ok_or_else(|| bad_assign(prop, "UDim", v))?;
            Variant::UDim(UDim::new(x.scale, x.offset))
        }
        VariantType::UDim2 => {
            let x = opt_ud::<LUDim2>(v).ok_or_else(|| bad_assign(prop, "UDim2", v))?;
            Variant::UDim2(UDim2::new(
                UDim::new(x.x.scale, x.x.offset),
                UDim::new(x.y.scale, x.y.offset),
            ))
        }
        VariantType::Enum => {
            let ename = enum_name.unwrap_or("");
            let value = match v {
                Value::UserData(_) => {
                    let item =
                        opt_ud::<LEnumItem>(v).ok_or_else(|| bad_assign(prop, "EnumItem", v))?;
                    if !ename.is_empty() && item.enum_type != ename {
                        return Err(rt_err(format!(
                            "Unable to assign property {prop}. Enum.{ename} expected, got Enum.{}",
                            item.enum_type
                        )));
                    }
                    item.value
                }
                Value::Number(n) => *n as u32,
                // A whole number reaches here as an integer (`TopSurface = 0`).
                Value::Integer(n) => *n as u32,
                Value::String(s) => LEnumItem::from_name(ename, &s.to_str()?)
                    .map(|i| i.value)
                    .ok_or_else(|| bad_assign(prop, "EnumItem", v))?,
                _ => return Err(bad_assign(prop, "EnumItem", v)),
            };
            Variant::Enum(Enum::from_u32(value))
        }
        VariantType::Font => Variant::Font(
            opt_ud::<LFont>(v)
                .ok_or_else(|| bad_assign(prop, "Font", v))?
                .0,
        ),
        VariantType::Ref => match v {
            Value::Nil => Variant::Ref(Ref::none()),
            // Luau's own argument error, at the assigning line (`p.Parent
            // = 3`, Studio probes 4): the value is the metamethod's #3.
            _ => Variant::Ref(opt_inst(v).ok_or_else(|| {
                crate::cmeta::located(format!(
                    "invalid argument #3 (Instance expected, got {})",
                    crate::cmeta::type_name(v)
                ))
            })?),
        },
        // `part.CustomPhysicalProperties = nil` is how a script goes back to
        // the material's physics in Roblox (the property reads nil then);
        // the stored value is PhysicalProperties::Default.
        VariantType::PhysicalProperties if matches!(v, Value::Nil) => {
            Variant::PhysicalProperties(rbx_types::PhysicalProperties::Default)
        }
        other => match crate::ltypes::datatype_to_variant(v) {
            Some(var) => var,
            None if matches!(v, Value::Nil) => {
                return Err(bad_assign(prop, &format!("{other:?}"), v))
            }
            None => {
                return Err(rt_err(format!(
                "Unable to assign property {prop}: {other:?} values can't be set from scripts yet"
            )))
            }
        },
    })
}

// ------------------------------------------------------------ index / set

fn inst_meta(lua: &Lua, r: Ref) -> mlua::Result<(String, String, Ref)> {
    let w = world(lua)?;
    let i = w
        .d()
        .dom
        .get_by_ref(r)
        .ok_or_else(|| rt_err("attempt to use an Instance that no longer exists"))?;
    Ok((i.class.to_string(), i.name.clone(), i.parent()))
}

/// An instance's class and parent, without copying its name.
pub fn inst_class(lua: &Lua, r: Ref) -> mlua::Result<(rbx_dom_weak::Ustr, Ref)> {
    let w = world(lua)?;
    let i = w
        .d()
        .dom
        .get_by_ref(r)
        .ok_or_else(|| rt_err("attempt to use an Instance that no longer exists"))?;
    Ok((i.class, i.parent()))
}

/// What `inst.key` is for a class, as far as it depends only on the class:
/// worked out once per (class, key) instead of scanning the method tables
/// (with an IsA per entry) on every property read.
#[derive(Clone, Copy)]
enum Disp {
    Callback,
    /// (name, base class): a method written in Lua.
    LuaMethod(&'static str, &'static str),
    /// (name, base class): a method implemented in Rust.
    Method(&'static str, &'static str),
    Event,
    Other,
}

fn disp(class: rbx_dom_weak::Ustr, key: &str) -> Disp {
    thread_local! {
        static CACHE: std::cell::RefCell<rustc_hash::FxHashMap<rbx_dom_weak::Ustr, rustc_hash::FxHashMap<Box<str>, Disp>>> =
            Default::default();
    }
    if let Some(d) = CACHE.with(|c| c.borrow().get(&class).and_then(|m| m.get(key).copied())) {
        return d;
    }
    let d = (|| {
        if rustudio_core::api::get()
            .and_then(|a| a.lookup(&class, key))
            .is_some_and(|(_, m)| m.kind == rustudio_core::api::Kind::Callback)
        {
            return Disp::Callback;
        }
        // Old scripts use deprecated spellings (findFirstChild, clone, remove…).
        let method = ext::canonical(key).unwrap_or(key);
        let domain_lua_methods = domains::lua_methods();
        for (m, base) in LUA_METHODS.iter().chain(ext::LUA_METHODS).chain(domain_lua_methods) {
            if *m == method && doc::is_a(&class, base) {
                return Disp::LuaMethod(m, base);
            }
        }
        let domain_methods = domains::methods();
        for (m, base) in METHODS.iter().chain(ext::METHODS).chain(editable::METHODS).chain(domain_methods) {
            if *m == method && doc::is_a(&class, base) {
                return Disp::Method(m, base);
            }
        }
        if event_exists(&class, key) || ext::event_exists(&class, key) || domains::event_exists(&class, key) {
            return Disp::Event;
        }
        Disp::Other
    })();
    CACHE.with(|c| c.borrow_mut().entry(class).or_default().insert(key.into(), d));
    d
}

/// Whether `name` is a core and/or an extension method of `class` (cached).
fn method_owner(class: rbx_dom_weak::Ustr, name: &str) -> (bool, bool) {
    thread_local! {
        static CACHE: std::cell::RefCell<rustc_hash::FxHashMap<rbx_dom_weak::Ustr, rustc_hash::FxHashMap<Box<str>, (bool, bool)>>> =
            Default::default();
    }
    if let Some(v) = CACHE.with(|c| c.borrow().get(&class).and_then(|m| m.get(name).copied())) {
        return v;
    }
    let core = METHODS.iter().any(|(m, b)| *m == name && doc::is_a(&class, b));
    let domain_methods = domains::methods();
    let extended = ext::METHODS.iter().chain(editable::METHODS).chain(domain_methods).any(|(m, b)| *m == name && doc::is_a(&class, b));
    CACHE.with(|c| c.borrow_mut().entry(class).or_default().insert(name.into(), (core, extended)));
    (core, extended)
}

/// The self of a member function call: an Instance that has the method
/// `name` of `base`, else Studio's `Expected ':' not '.' calling member
/// function X` (no position), checked before any argument.
fn member_self(lua: &Lua, args: &MultiValue, base: &str, name: &str) -> mlua::Result<Ref> {
    let expected = || rt_err(format!("Expected ':' not '.' calling member function {name}"));
    let this = opt_inst(&arg(args, 0)).ok_or_else(expected)?;
    let class = inst_class(lua, this)?.0;
    if !doc::is_a(&class, base) {
        return Err(expected());
    }
    Ok(this)
}

/// Argument checks a Lua-written method makes before it runs, as Studio's
/// reflected arguments (WaitForChild(nil): `Argument 1 missing or nil`).
fn lua_method_args(name: &str, args: &MultiValue) -> mlua::Result<()> {
    if name == "WaitForChild" && arg(args, 1).is_nil() {
        return Err(rt_err("Argument 1 missing or nil"));
    }
    Ok(())
}

/// A method's function, one per descriptor (base, name) per VM as in
/// Studio: a C function named after the method (crates/rustudio-engine/src/cmeta.rs).
fn method_fn(lua: &Lua, name: &'static str, base: &'static str) -> mlua::Result<Function> {
    if let Some(f) = cache(lua)?.methods.get(&(base, name)) {
        return Ok(f.clone());
    }
    let over = cache(lua)?.overrides.get(name).cloned();
    if let Some(imp) = over {
        let check = lua.create_function(move |lua, args: MultiValue| {
            checked(lua, member_self(lua, &args, base, name).map(|_| MultiValue::new()))
        })?;
        let f = crate::cmeta::method(lua, name, Some(check), Some(imp), None)?;
        cache(lua)?.methods.insert((base, name), f.clone());
        return Ok(f);
    }
    let raw = lua.create_function(move |lua, args: MultiValue| {
        crate::lua_bridge::site(lua, "call", name);
        let r = rustudio_core::bench::api_timed("call", name, || {
            checked(lua, member_self(lua, &args, base, name).and_then(|_| call_method(lua, name, args)))
        });
        signal_timing::flush_immediate(lua);
        r
    })?;
    let f = crate::cmeta::method(lua, name, Some(raw), None, None)?;
    cache(lua)?.methods.insert((base, name), f.clone());
    Ok(f)
}

/// A Lua-written method's function: a named C function that checks self
/// and the arguments, then calls the Lua implementation (which may yield)
/// through a continuation.
fn lua_method_fn(lua: &Lua, name: &'static str, base: &'static str) -> mlua::Result<Function> {
    if let Some(f) = cache(lua)?.methods.get(&(base, name)) {
        return Ok(f.clone());
    }
    let check = lua.create_function(move |lua, args: MultiValue| {
        checked(
            lua,
            member_self(lua, &args, base, name)
                .and_then(|_| lua_method_args(name, &args))
                .map(|_| MultiValue::new()),
        )
    })?;
    let imp: Option<Function> = lua_methods(lua)?.get(name)?;
    let f = crate::cmeta::method(lua, name, Some(check), imp, None)?;
    cache(lua)?.methods.insert((base, name), f.clone());
    Ok(f)
}

/// The prelude's `__rs_lua_methods` (kept in the registry: inside a
/// callback, `lua.globals()` can be a script's environment).
fn lua_methods(lua: &Lua) -> mlua::Result<Table> {
    lua.named_registry_value("rs_lua_methods")
}

/// `X is not a valid member of Class "Full.Name"` (the DataModel by its
/// name: `… of DataModel "Game"`).
fn not_member(lua: &Lua, r: Ref, class: &str, key: &str) -> mlua::Error {
    let full = match world(lua) {
        Ok(w) => {
            let full = w.full_name(r);
            if full.is_empty() {
                w.d().dom.get_by_ref(r).map(|i| i.name.clone()).unwrap_or_default()
            } else {
                full
            }
        }
        Err(_) => String::new(),
    };
    rt_err(format!("{key} is not a valid member of {class} \"{full}\""))
}

/// `inst:name(...)` (the Instance `__namecall`, crates/rustudio-engine/src/cmeta.rs): the
/// method's results, or the Lua function to call for a Lua-written one.
/// Only methods are callable: properties, events, children and unknown
/// names are `not a valid member`.
fn namecall(lua: &Lua, name: &str, atom: i32, args: MultiValue) -> mlua::Result<MultiValue> {
    let this = opt_inst(&arg(&args, 0)).ok_or_else(|| rt_err("Instance expected"))?;
    let class_u = inst_class(lua, this)?.0;
    rustudio_core::telemetry::touch(class_u.as_str(), name);
    let rt = routes::route(class_u, name, atom);
    // Capability gates (security.rs) answer for restricted members first,
    // as they do for reads.
    if rt.restricted {
        match security::index_hook(lua, this, name) {
            Ok(None) => {}
            Ok(Some(Value::Function(f))) => return Ok(MultiValue::from_iter([Value::Function(f)])),
            Ok(Some(_)) => return checked(lua, Err(not_member(lua, this, class_u.as_str(), name))),
            Err(e) => return checked(lua, Err(e)),
        }
    }
    match rt.disp {
        Disp::Method(m, _) => {
            if rt.overridable {
                if let Some(f) = cache(lua)?.overrides.get(m) {
                    return Ok(MultiValue::from_iter([Value::Function(f.clone())]));
                }
            }
            crate::lua_bridge::site(lua, "call", m);
            let r = rustudio_core::bench::api_timed("call", m, || {
                checked(lua, call_method_routed(lua, m, args, this, class_u, &rt.method))
            });
            signal_timing::flush_immediate(lua);
            r
        }
        Disp::LuaMethod(m, _) => {
            if let Err(e) = lua_method_args(m, &args) {
                return checked(lua, Err(e));
            }
            let f: Option<Function> = lua_methods(lua)?.get(m)?;
            match f {
                Some(f) => Ok(MultiValue::from_iter([Value::Function(f)])),
                None => checked(lua, Ok(MultiValue::new())),
            }
        }
        Disp::Callback | Disp::Event => checked(lua, Err(not_member(lua, this, class_u.as_str(), name))),
        Disp::Other => {
            if !matches!(name, "Name" | "name" | "ClassName" | "className" | "Parent" | "parent") {
                // A member only index knows (stubs, gated members): its
                // function, or its failure (a capability refusal).
                match index(lua, this, name) {
                    Ok(Value::Function(f)) => return Ok(MultiValue::from_iter([Value::Function(f)])),
                    Err(e) => return checked(lua, Err(e)),
                    Ok(_) => {}
                }
            }
            checked(lua, Err(not_member(lua, this, class_u.as_str(), name)))
        }
    }
}

/// Marks a stack-trace line (Studio's blue "Stack Begin" … "Stack End"
/// after an error); not shown.
pub const STACK_MARK: char = '\u{2063}';

/// "Full.Name" and line of an error message's "Full.Name:line: ..." prefix.
pub fn error_origin(msg: &str) -> Option<(&str, u32)> {
    let mut it = msg.splitn(3, ':');
    let path = it.next()?;
    let line = it.next()?.trim().parse().ok()?;
    it.next()?;
    (!path.is_empty() && !path.contains(' ')).then_some((path, line))
}

/// The cause of an error, without location or traceback.
pub fn error_message(e: &mlua::Error) -> String {
    let m = raw_error_message(e);
    match m.strip_prefix(crate::cmeta::LOCATED) {
        Some(rest) => rest.to_string(),
        None => m,
    }
}

/// `error_message`, keeping cmeta's LOCATED mark for the C bridge.
fn raw_error_message(e: &mlua::Error) -> String {
    match e {
        mlua::Error::RuntimeError(m) => m.lines().next().unwrap_or("").to_string(),
        mlua::Error::SyntaxError { message, .. } => {
            message.lines().next().unwrap_or("").to_string()
        }
        mlua::Error::CallbackError { cause, .. } => raw_error_message(cause),
        mlua::Error::WithContext { cause, .. } => raw_error_message(cause),
        other => other.to_string().lines().next().unwrap_or("").to_string(),
    }
}

/// `(true, results...)` or `(false, message)` for the Lua shims to rethrow.
/// `checked` for one result, without building a MultiValue (the bridge's
/// hot paths: Instance __index / __newindex).
fn checked1(lua: &Lua, r: mlua::Result<Value>) -> mlua::Result<(bool, Value)> {
    Ok(match r {
        Ok(v) => (true, v),
        Err(e) => (false, Value::String(lua.create_string(raw_error_message(&e))?)),
    })
}

fn checked(lua: &Lua, r: mlua::Result<MultiValue>) -> mlua::Result<MultiValue> {
    let mut out = MultiValue::new();
    match r {
        Ok(vals) => {
            out.push_back(Value::Boolean(true));
            out.extend(vals);
        }
        Err(e) => {
            out.push_back(Value::Boolean(false));
            out.push_back(Value::String(lua.create_string(raw_error_message(&e))?));
        }
    }
    Ok(out)
}

/// For engine domains that keep up with a few classes in the DataModel:
/// signals on `game` that fire like DescendantAdded / DescendantRemoving,
/// but only for instances that are one of `classes` (IsA), decided here
/// instead of in a Lua handler per instance (a 20k-part model arriving ran
/// four such handlers 20k times each: most of a client bulk reparent).
pub fn class_signals(lua: &Lua, classes: Vec<String>) -> mlua::Result<(Value, Value)> {
    let (root, id) = {
        let mut w = world(lua)?;
        w.class_watches.push((classes, HashMap::new()));
        (w.d().dom.root_ref(), w.class_watches.len() - 1)
    };
    Ok((
        signal(lua, root, &format!("ClassAdded:{id}"))?,
        signal(lua, root, &format!("ClassRemoving:{id}"))?,
    ))
}

// Bounded, narrowly scoped trace for the supplied place's loading gate.
fn trace_server_loaded(value: Option<&Variant>) {
    static READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if n <= 3 || n.is_power_of_two() {
        let state = match value { None => "absent", Some(Variant::Bool(true)) => "true", Some(Variant::Bool(false)) => "false", Some(_) => "non_boolean" };
        log::info!("Live loading gate: Workspace ServerLoaded read {n} times, state={state}");
    }
}

/// Whether `r` has a connection or a waiter on `event` (true when the
/// signal tables are busy: then the fire is made and sorted out later).
/// The events a part's touches fire (play.rs `fire_touches`, rig.rs
/// `fire_humanoid_touched`): connecting to one is what makes Studio test the part's
/// overlaps (its TouchTransmitter).
pub const TOUCH_EVENTS: [&str; 4] = ["Touched", "TouchEnded", "LocalSimulationTouched", "StoppedTouching"];

pub(crate) fn hears(lua: &Lua, r: Ref, event: &str) -> bool {
    let Ok(Some(s)) = lua.try_app_data_ref::<Signals>() else {
        return true;
    };
    let key = (r, event.to_string());
    s.conns.get(&key).is_some_and(|v| !v.is_empty()) || s.waiters.get(&key).is_some_and(|v| !v.is_empty())
}

/// The class watches (`class_signals`) that instance `d` is one of.
fn class_watch_hits(w: &mut World, d: Ref) -> Vec<usize> {
    let Some(class) = w.d().class_of(d) else { return Vec::new() };
    let mut out = Vec::new();
    for (i, (classes, cache)) in w.class_watches.iter_mut().enumerate() {
        let hit = *cache
            .entry(class)
            .or_insert_with(|| classes.iter().any(|c| doc::is_a(&class, c)));
        if hit {
            out.push(i);
        }
    }
    out
}

fn signal(lua: &Lua, r: Ref, name: &str) -> mlua::Result<Value> {
    // A new signal object on every read, as Studio's (Studio probes
    // RBXScriptSignal.values: two reads are `==` but not rawequal). They
    // share one state table per (instance, event) while Lua holds any of
    // them, kept in a weak-valued table: the state holds its instance, so a
    // strong cache kept every instance whose events were ever read alive
    // for good. Connections live in `Signals`.
    let (key, sigs, methods) = {
        let c = cache(lua)?;
        let slot = c.slots.get(&r).copied().unwrap_or_default();
        (format!("{slot}:{name}"), c.sigs.clone(), c.sig_methods.clone())
    };
    let Some(sigs) = sigs else {
        let make: Function = lua.globals().get("__rs_new_signal")?;
        return make.call((inst_value(lua, r)?, name));
    };
    use crate::ltypes::LSignal;
    if let (Value::Table(data), Some(methods)) = (sigs.raw_get::<Value>(key.as_str())?, methods) {
        return Ok(Value::UserData(lua.create_userdata(LSignal::new(data, methods))?));
    }
    let make: Function = lua.globals().get("__rs_new_signal")?;
    let t: AnyUserData = make.call((inst_value(lua, r)?, name))?;
    {
        let s = t.borrow::<LSignal>()?;
        sigs.raw_set(key, s.data().clone())?;
        let methods = s.methods().clone();
        cache(lua)?.sig_methods = Some(methods);
    }
    Ok(Value::UserData(t))
}

/// `inst.key` from a script (the Instance `__index`): the capability
/// gates first (security.rs), for members a rule names, then `index`.
fn index_entry(lua: &Lua, r: Ref, key: &str, atom: i32) -> mlua::Result<Value> {
    let (class_u, parent) = inst_class(lua, r)?;
    let rt = routes::route(class_u, key, atom);
    if rt.restricted {
        if let Some(v) = security::index_hook(lua, r, key)? {
            return Ok(v);
        }
    }
    index_routed(lua, r, key, class_u, parent, rt)
}

/// `index_entry` for the C `__index` (runtime_routes.rs `fast_index`):
/// a plain member (name, class name, parent, a stored reflected property
/// no handler computes) is read in one borrow. Also says whether the read
/// was quiet (no handler ran: no signal flush needed).
/// A fast read's answer: a value, or an instance (pushed from the
/// instance cache without an mlua value when it has one).
pub(crate) enum Fv {
    V(Value),
    Inst(Ref),
    /// A new array of these instances (GetChildren).
    Insts(Vec<Ref>),
    OneChild(Ref),
    NoChildren,
    /// A string, pushed as is.
    Str(String),
    Static(&'static str),
    /// A new CFrame, pushed without a registry reference.
    CFrame(Xform),
}

fn index_entry_fast(lua: &Lua, r: Ref, key: &str, atom: i32) -> (mlua::Result<Fv>, bool) {
    enum Got {
        Name(String),
        Class,
        Parent(Ref),
        Position(Vec3),
        Stored(Variant, Option<&'static str>),
        Default(Variant, Option<&'static str>, rbx_dom_weak::Ustr),
        Full(Ref),
    }
    let got = (|| -> mlua::Result<(rbx_dom_weak::Ustr, routes::Route, Got)> {
        let w = world(lua)?;
        let i = w
            .d()
            .dom
            .get_by_ref(r)
            .ok_or_else(|| rt_err("attempt to use an Instance that no longer exists"))?;
        let class_u = i.class;
        let rt = routes::route(class_u, key, atom);
        let got = if rt.child_only {
            let stored = rbx_dom_weak::Ustr::from_existing(key).is_some_and(|k| i.properties.contains_key(&k));
            if stored {
                Got::Full(i.parent())
            } else {
                let d = w.d();
                match d.find_child_named_where(r, key, |child| !hidden_child(lua, d, r, child)) {
                    Some(c) => Got::Parent(c),
                    None => Got::Full(i.parent()),
                }
            }
        } else if key == "Position" && rt.core_special && rt.domains == 0 && !rt.ext
            && !rt.restricted && doc::is_a(class_u.as_str(), "BasePart")
        {
            thread_local!(static CFRAME_KEY: rbx_dom_weak::Ustr = ustr("CFrame"));
            let cf_key = CFRAME_KEY.with(|k| *k);
            let pos = match i.properties.get(&cf_key) {
                Some(Variant::CFrame(cf)) => Vec3::new(cf.position.x, cf.position.y, cf.position.z),
                _ => match w.d().prop_key(r, cf_key) {
                    Some(Variant::CFrame(cf)) => Vec3::new(cf.position.x, cf.position.y, cf.position.z),
                    _ => Vec3::ZERO,
                },
            };
            Got::Position(pos)
        } else if !rt.plain {
            Got::Full(i.parent())
        } else {
            match rt.special {
                routes::Special::Name => Got::Name(i.name.clone()),
                routes::Special::ClassName => Got::Class,
                routes::Special::Parent => Got::Parent(i.parent()),
                _ => match rt.prop {
                    Some(p) => match i.properties.get(&p.canon) {
                        // An unset object property yields to a same-named
                        // child (prop_get_plain): the full path.
                        Some(Variant::Ref(x)) if x.is_none() => Got::Full(i.parent()),
                        Some(Variant::Ref(x)) => Got::Parent(*x),
                        Some(v) => Got::Stored(v.clone(), p.enum_name),
                        // The class default (prop_get_plain's answer when it
                        // isn't an object property, which may yield to a
                        // child of the same name).
                        None => match w.d().prop_key(r, p.canon) {
                            Some(v) if !matches!(v, Variant::Ref(_)) => Got::Default(v, p.enum_name, p.canon),
                            _ => Got::Full(i.parent()),
                        },
                    },
                    None => Got::Full(i.parent()),
                },
            }
        };
        Ok((class_u, rt, got))
    })();
    let (class_u, rt, got) = match got {
        Ok(x) => x,
        Err(e) => return (Err(e), false),
    };
    let quiet = rt.quiet;
    let v = match got {
        Got::Full(parent) => {
            if rt.restricted {
                match security::index_hook(lua, r, key) {
                    Ok(Some(v)) => return (Ok(Fv::V(v)), false),
                    Ok(None) => {}
                    Err(e) => return (Err(e), false),
                }
            }
            return (index_routed(lua, r, key, class_u, parent, rt).map(Fv::V), quiet);
        }
        Got::Name(name) => {
            rustudio_core::telemetry::touch(class_u.as_str(), key);
            return (Ok(Fv::Str(name)), quiet);
        }
        Got::Class => {
            rustudio_core::telemetry::touch(class_u.as_str(), key);
            return (Ok(Fv::Static(class_u.as_str())), quiet);
        }
        Got::Position(pos) => {
            rustudio_core::telemetry::touch(class_u.as_str(), key);
            return (Ok(Fv::V(LVector3(pos).into_value())), true);
        }
        Got::Stored(Variant::String(s), _) => {
            rustudio_core::telemetry::touch(class_u.as_str(), key);
            return (Ok(Fv::Str(s)), quiet);
        }
        Got::Parent(p) => {
            rustudio_core::telemetry::touch(class_u.as_str(), key);
            return (Ok(Fv::Inst(p)), quiet);
        }
        Got::Stored(Variant::CFrame(cf), _) => {
            rustudio_core::telemetry::touch(class_u.as_str(), key);
            return (Ok(Fv::CFrame(Xform::from_cframe(&cf))), quiet);
        }
        Got::Stored(v, en) => {
            rustudio_core::telemetry::touch(class_u.as_str(), key);
            variant_to_lua(lua, &v, en)
        }
        Got::Default(v, en, canon) => {
            rustudio_core::telemetry::touch(class_u.as_str(), key);
            crate::lua_bridge::default_read(lua, class_u.as_str(), canon.as_str());
            variant_to_lua(lua, &v, en)
        }
    };
    (v.map(Fv::V), quiet)
}

/// The cached userdata of instance `r` (the instance cache's weak table
/// slot), if it has one and access isn't blocked (else None: `inst_value`).
pub(crate) fn cached_inst_slot(lua: &Lua, r: Ref) -> Option<i64> {
    if domains::assets_cloud::scene::access_blocked(lua, r) {
        return None;
    }
    lua.app_data_ref::<Cache>()?.slots.get(&r).copied()
}

/// An argument of a native method, read off the Lua stack.
pub(crate) enum NArg<'a> {
    Nil,
    Bool(bool),
    Str(&'a str, i32),
    Inst(Ref),
    /// Anything else (the general dispatcher converts it).
    Other,
}

fn child_result(children: &[Ref]) -> Fv {
    match children {
        [] => Fv::NoChildren,
        [child] => Fv::OneChild(*child),
        children => Fv::Insts(children.to_vec()),
    }
}

/// Studio-style typed thunks for the hottest core methods, called from the
/// C `__namecall` with their arguments straight off the stack
/// (runtime_routes.rs `fast_namecall`): only when the method's route shows
/// the core implementation answers (no domain, no override, no gate) and
/// the arguments are the plain types it takes; else None, and the general
/// dispatcher runs. Answers as `call_method` would, and whether it was
/// quiet (nothing fired).
pub(crate) fn native_call(lua: &Lua, r: Ref, name: &str, atom: i32, args: &[NArg]) -> Option<mlua::Result<(Fv, bool)>> {
    let w = world(lua).ok()?;
    let instance = w.d().dom.get_by_ref(r)?;
    let class_u = instance.class;
    let rt = routes::route(class_u, name, atom);
    let Disp::Method(m, _) = rt.disp else { return None };
    if rt.restricted || rt.overridable || rt.method.domains != 0 {
        return None;
    }
    let class = class_u.as_str();
    let str1 = || match args.first() {
        Some(NArg::Str(s, _)) => Some(*s),
        _ => None,
    };
    if m == "GetChildren" && rt.method.core && (args.is_empty() || matches!(args, [NArg::Nil])) {
        let hide_core = w.d().dom.root_ref() == r && security::hides_core_services(lua);
        let value = if hide_core {
            let d = w.d();
            let kids: Vec<Ref> = instance
                .children()
                .iter()
                .copied()
                .filter(|c| d.dom.get_by_ref(*c).is_none_or(|i| !security::is_hidden_service_class(&i.class)))
                .collect();
            child_result(&kids)
        } else {
            child_result(instance.children())
        };
        rustudio_core::telemetry::touch(class, name);
        return Some(Ok((value, true)));
    }
    // The same list as the general GetDescendants (call_method), pushed
    // as an Instance array through the weak cache instead of an mlua table
    // built one inst_value at a time.
    if m == "GetDescendants" && rt.method.core && (args.is_empty() || matches!(args, [NArg::Nil])) {
        let d = w.d();
        let refs: Vec<Ref> = if d.dom.root_ref() == r && security::hides_core_services(lua) {
            descendants_skip_hidden(d, r)
        } else {
            d.dom.descendants_of(r).map(|i| i.referent()).filter(|x| *x != r).collect()
        };
        rustudio_core::telemetry::touch(class, name);
        return Some(Ok((child_result(&refs), true)));
    }
    if rt.method.core && class_u == "Players" {
        let d = w.d();
        match (m, args) {
            ("GetPlayers", []) => {
                let mut players = instance.children().iter().copied()
                    .filter(|r| d.class_of(*r).is_some_and(|class| class == "Player"));
                let value = match (players.next(), players.next()) {
                    (Some(first), Some(second)) => Fv::Insts([first, second].into_iter().chain(players).collect()),
                    (Some(player), None) => Fv::OneChild(player),
                    _ => Fv::NoChildren,
                };
                rustudio_core::telemetry::touch(class, name);
                return Some(Ok((value, true)));
            }
            ("GetPlayerFromCharacter", [NArg::Inst(character)]) => {
                let player = instance.children().iter().copied().find(|r| {
                    matches!(d.prop(*r, "Character"), Some(Variant::Ref(model)) if model == *character)
                });
                rustudio_core::telemetry::touch(class, name);
                return Some(Ok((Fv::Inst(player.unwrap_or_else(Ref::none)), true)));
            }
            _ => {}
        }
    }
    if rt.method.core && matches!(m, "FindFirstChild" | "FindFirstChildWhichIsA")
        && matches!(args.get(1), None | Some(NArg::Nil | NArg::Bool(false)))
    {
        let key = str1()?;
        let d = w.d();
        let visible = |child| !hidden_child(lua, d, r, child);
        let child = if m == "FindFirstChild" {
            d.find_child_named_where(r, key, visible)
        } else {
            d.find_child_which_is_a(r, key, visible)
        };
        let aliased = m == "FindFirstChild" && child.is_none()
            && d.dom.root_ref() == r && mech::service_class_for_name(key).is_some();
        if !aliased {
            rustudio_core::telemetry::touch(class, name);
            return Some(Ok((Fv::Inst(child.unwrap_or_else(Ref::none)), true)));
        }
    }
    if m == "GetAttribute" && rt.method.core {
        let name = str1()?;
        static ATTRS: std::sync::LazyLock<rbx_dom_weak::Ustr> = std::sync::LazyLock::new(|| ustr("Attributes"));
        let value = match instance.properties.get(&*ATTRS) {
            Some(Variant::Attributes(attributes)) => attributes.get(name),
            _ => None,
        };
        if !cfg!(feature = "public-release") && class == "Workspace" && name == "ServerLoaded" {
            trace_server_loaded(value);
        }
        rustudio_core::telemetry::touch(class, m);
        return Some(match value {
            None => Ok((Fv::V(Value::Nil), true)),
            Some(Variant::Float64(value)) => Ok((Fv::V(Value::Number(*value)), true)),
            Some(Variant::Bool(value)) => Ok((Fv::V(Value::Boolean(*value)), true)),
            Some(value) => {
                let value = value.clone();
                drop(w);
                variant_to_lua(lua, &value, None).map(|value| (Fv::V(value), true))
            }
        });
    }
    drop(w);
    if !rt.method.core {
        if m == "GetTagged" && rt.method.extended {
            let tag = str1()?;
            rustudio_core::telemetry::touch(class, name);
            return Some(ext::tagged(lua, tag).map(|refs| (Fv::Insts(refs), true)));
        }
        return None;
    }
    let out = match m {
        "IsA" => {
            let Some(NArg::Str(base, atom)) = args.first() else { return None };
            Ok((Fv::V(Value::Boolean(routes::is_a(class_u, base, *atom))), true))
        }
        "FindFirstChild" => {
            let n = str1()?;
            let rec = match args.get(1) {
                None | Some(NArg::Nil) => false,
                Some(NArg::Bool(b)) => *b,
                _ => return None,
            };
            let found = if rec {
                find_descendant(lua, r, |i| i.name == n)
            } else {
                find_named_child(lua, r, n)
            };
            found.map(|f| (Fv::Inst(f.unwrap_or_else(Ref::none)), true))
        }
        "FindFirstChildOfClass" => {
            let c = str1()?;
            find_class_child(lua, r, c).map(|f| (Fv::Inst(f.unwrap_or_else(Ref::none)), true))
        }
        "FindFirstAncestorOfClass" => {
            let c = str1()?;
            find_ancestor(lua, r, |i| i.class == c).map(|f| (Fv::Inst(f.unwrap_or_else(Ref::none)), true))
        }
        "IsDescendantOf" => {
            let other = match args.first() {
                None | Some(NArg::Nil) => None,
                Some(NArg::Inst(o)) => Some(*o),
                _ => return None,
            };
            let w = world(lua).ok()?;
            Ok((Fv::V(Value::Boolean(other.is_some_and(|o| w.d().is_ancestor(o, r)))), true))
        }
        "GetService" | "FindService" => {
            let c = str1()?;
            if security::service_hidden(lua, c) {
                Ok((Fv::V(Value::Nil), true))
            } else {
                // (A service that exists is found without side effects:
                // nothing to flush after it.)
                let existing = world(lua).ok().and_then(|w| {
                    let d = w.d();
                    d.find_child(d.dom.root_ref(), c)
                });
                match existing {
                    Some(f) if !service_studio_only(lua, c) => Ok((Fv::Inst(f), true)),
                    _ => get_service(lua, c, m == "GetService").map(|f| (Fv::Inst(f.unwrap_or_else(Ref::none)), false)),
                }
            }
        }
        _ => return None,
    };
    rustudio_core::telemetry::touch(class, name);
    Some(out)
}

/// `inst.Parent = p` from the C `__newindex` when no domain or
/// runtime_ext takes Parent for the class (else None: the full path):
/// assigning the parent it has is a no-op, answered in one borrow.
/// Returns whether the write was quiet (nothing changed or fired).
fn parent_write(lua: &Lua, r: Ref, key: &str, atom: i32, p: Ref) -> Option<mlua::Result<bool>> {
    let (class_u, same) = {
        let w = world(lua).ok()?;
        let i = w.d().dom.get_by_ref(r)?;
        (i.class, i.parent() == p)
    };
    let rt = routes::route(class_u, key, atom);
    if !rt.plain_parent_write {
        return None;
    }
    rustudio_core::telemetry::touch(class_u.as_str(), key);
    // Domains whose newindex names Parent (testing's debugger objects) are
    // asked first, as in `newindex_routed`.
    if rt.ni_domains != 0 {
        let class = class_u.as_str();
        let taken = inst_value(lua, p)
            .and_then(|v| domains::newindex_masked(lua, r, class, key, &v, rt.ni_domains));
        match taken {
            Ok(false) => {}
            Ok(true) => return Some(Ok(false)),
            Err(e) => return Some(Err(e)),
        }
    }
    if same {
        return Some(Ok(true));
    }
    Some(set_parent(lua, r, p).map(|_| false))
}

/// Numeric Light.Brightness assignments use the usual property store and
/// change delivery, with no Lua value conversion or second World borrow.
fn brightness_write(lua: &Lua, r: Ref, atom: i32, value: f32) -> Option<mlua::Result<bool>> {
    let w = world(lua).ok()?;
    let instance = w.d().dom.get_by_ref(r)?;
    let class = instance.class.as_str();
    if !matches!(class, "PointLight" | "SpotLight" | "SurfaceLight") {
        return None;
    }
    let route = routes::route(instance.class, "Brightness", atom);
    let info = route.set?;
    if route.restricted
        || route.ni_domains != 0
        || route.ni_ext
        || info.read_only
        || info.acts
        || !matches!(info.ty, Some((VariantType::Float32, _)))
    {
        return None;
    }
    rustudio_core::telemetry::touch(class, "Brightness");
    let key = info.canon.as_str();
    crate::lua_bridge::plain_write(lua, class, key);
    let value = Variant::Float32(mech::setter_clamp(class, key, value).unwrap_or(value));
    let no_dispatch = w.now.is_empty();
    if instance.properties.get(&info.canon) == Some(&value) {
        return Some(Ok(no_dispatch));
    }
    let quiet = no_dispatch && !w.listening.contains(&r) && !w.item_changed && !rustudio_core::telemetry::on();
    Some(store_prop_in_world(lua, w, r, info.canon, value, true, false).map(|_| quiet))
}

/// Apply the native ProximityPromptService setter's integer cap on either
/// property-write path. `MaxPromptsVisible` deliberately keeps its raw value.
fn clamp_prompt_service_write(class: &str, canon: &str, value: &mut Variant) {
    if class == "ProximityPromptService" && canon == "MaxIndicatorsVisible" {
        if let Variant::Int32(n) = value {
            *n = (*n).clamp(0, 64);
        }
    }
}

/// A written value read straight off the Lua stack (`typed_write`).
#[derive(Clone, Copy)]
pub(crate) enum FastVal {
    Num(f64),
    Bool(bool),
    Vec3(Vec3),
    CFrame(Xform),
    Vec2(glam::Vec2),
    Color3([f32; 3]),
    UDim(LUDim),
    UDim2(LUDim2),
}

fn joint_pose_property(class: &str, name: &str) -> bool {
    // WeldConstraint is a Constraint, not a JointInstance, so
    // `poses_immediately` turns its class away — and it never has C0/C1:
    // the wire and the files carry State, CFrame0 and Part0Internal
    // (Studio raises State and CFrame0 together when a weld activates),
    // and each of them re-poses the parts the weld holds.
    if class == "WeldConstraint" {
        return matches!(
            name,
            "Enabled" | "Part0" | "Part1" | "Part0Internal" | "Part1Internal" | "CFrame0" | "State"
        );
    }
    match name {
        "Anchored" => doc::is_a(class, "BasePart"),
        "C0" | "C1" | "Enabled" | "Part0" | "Part1" => domains::world::part::poses_immediately(class),
        _ => false,
    }
}

fn camera_zoom_opposite(class: &str, property: &str) -> Option<&'static str> {
    match (class, property) {
        ("Player" | "StarterPlayer", "CameraMinZoomDistance") => Some("CameraMaxZoomDistance"),
        ("Player" | "StarterPlayer", "CameraMaxZoomDistance") => Some("CameraMinZoomDistance"),
        _ => None,
    }
}

/// `inst.key = value` for a reflected property stored as given: no domain,
/// runtime_ext or capability rule takes the member, it isn't one of
/// newindex_routed's own (Name, Parent, Attachment / BasePart frames, a
/// script's Enabled / Disabled, Humanoid.Health, FontSize), and `value`
/// is already the property's type. The value is converted, clamped and
/// stored as `newindex_routed` does, without making an mlua `Value` or
/// looking the World up again; an unchanged value is not stored again
/// (it fires nothing either way). Some(quiet): done (quiet: nothing can
/// have been fired); None: take the full path.
pub(crate) fn typed_write(lua: &Lua, r: Ref, key: &str, atom: i32, val: FastVal) -> Option<mlua::Result<bool>> {
    if domains::route_check_on() {
        return None;
    }
    let w = world(lua).ok()?;
    let instance = w.d().dom.get_by_ref(r)?;
    let class_u = instance.class;
    let route = routes::route(class_u, key, atom);
    let info = route.set?;
    if route.restricted
        || route.ni_domains != 0
        || route.ni_ext
        || route.special != routes::Special::None
        || route.set_attachment
        || info.read_only
        // (sets all four corner radii too: newindex_routed)
        || class_u == "UICorner"
    {
        return None;
    }
    let class = class_u.as_str();
    if route.set_part {
        // BasePart.Position (newindex_routed's set_part): the part moves,
        // keeping its turn; stored as its CFrame. Only when nothing hears
        // Changed (that path fires Position after CFrame).
        let FastVal::Vec3(v) = val else { return None };
        if key != "Position" || w.listening.contains(&r) || w.item_changed || rustudio_core::telemetry::on() {
            return None;
        }
        static CFRAME: std::sync::LazyLock<rbx_dom_weak::Ustr> = std::sync::LazyLock::new(|| ustr("CFrame"));
        let rot = match w.d().prop_key(r, *CFRAME) {
            Some(Variant::CFrame(cf)) => Xform::from_cframe(&cf).rot,
            _ => glam::Mat3::IDENTITY,
        };
        let value = Variant::CFrame(Xform { pos: v, rot }.to_cframe());
        rustudio_core::telemetry::touch(class, key);
        let no_dispatch = w.now.is_empty();
        if instance.properties.get(&*CFRAME) == Some(&value) {
            return Some(Ok(no_dispatch));
        }
        return Some(store_prop_in_world(lua, w, r, *CFRAME, value, true, false).map(|_| no_dispatch));
    }
    let canon = info.canon.as_str();
    if key == "FontSize" || canon == "Disabled" || (matches!(canon, "Health" | "MaxHealth") && class == "Humanoid")
        // Tool.Grip must go through store_prop_key, which also updates the
        // held RightGrip.C1. The typed fast path bypasses that side effect.
        || (canon == "Grip" && doc::is_a(class, "Tool"))
        || camera_zoom_opposite(class, canon).is_some()
    {
        return None;
    }
    let (ty, _) = info.ty?;
    let mut value = match (ty, val) {
        (VariantType::Float32, FastVal::Num(n)) => {
            let f = n as f32;
            Variant::Float32(mech::setter_clamp(class, canon, f).unwrap_or(f))
        }
        (VariantType::Float64, FastVal::Num(n)) => Variant::Float64(n),
        (VariantType::Int32, FastVal::Num(n)) => Variant::Int32(n as i32),
        (VariantType::Int64, FastVal::Num(n)) => Variant::Int64(n as i64),
        (VariantType::Bool, FastVal::Bool(b)) => Variant::Bool(b),
        (VariantType::Vector3, FastVal::Vec3(v)) => Variant::Vector3(Vector3::new(v.x, v.y, v.z)),
        (VariantType::CFrame, FastVal::CFrame(x)) => Variant::CFrame(x.orthonormalized().to_cframe()),
        (VariantType::Vector2, FastVal::Vec2(v)) => Variant::Vector2(Vector2::new(v.x, v.y)),
        (VariantType::Color3 | VariantType::Color3uint8, FastVal::Color3(c)) => {
            // (As lua_to_variant: a property stored as Color3uint8 stays
            // one.)
            let c3 = Color3::new(c[0], c[1], c[2]);
            let uint8 = ty == VariantType::Color3uint8
                || match instance.properties.get(&info.canon) {
                    Some(v) => matches!(v, Variant::Color3uint8(_)),
                    None => matches!(w.d().prop_key(r, info.canon), Some(Variant::Color3uint8(_))),
                };
            if uint8 {
                Variant::Color3uint8(pack_color3uint8(c3))
            } else {
                Variant::Color3(c3)
            }
        }
        (VariantType::UDim, FastVal::UDim(x)) => Variant::UDim(UDim::new(x.scale, x.offset)),
        (VariantType::UDim2, FastVal::UDim2(x)) => {
            Variant::UDim2(UDim2::new(UDim::new(x.x.scale, x.x.offset), UDim::new(x.y.scale, x.y.offset)))
        }
        _ => return None,
    };
    clamp_prompt_service_write(class, canon, &mut value);
    rustudio_core::telemetry::touch(class, key);
    if !info.acts {
        crate::lua_bridge::plain_write(lua, class, canon);
    }
    let no_dispatch = w.now.is_empty();
    if instance.properties.get(&info.canon) == Some(&value) {
        return Some(Ok(no_dispatch));
    }
    // A part's CFrame carries its assembly (carry_assembly, after the store).
    let carry = if canon == "CFrame" && w.mode != RunMode::Edit && doc::is_a(class, "BasePart") {
        match instance.properties.get(&info.canon) {
            Some(Variant::CFrame(cf)) => Some(Xform::from_cframe(cf)),
            _ => return None,
        }
    } else {
        None
    };
    let quiet = no_dispatch && !w.listening.contains(&r) && !w.item_changed && !rustudio_core::telemetry::on();
    // Nothing to fire or record for the change history: the value goes
    // into its slot in place (store_prop_in_world's changed path with no
    // listener, outside Edit; ScreenGui's twinned inset properties excepted).
    let camwrite_old = if canon == "CFrame" && class_u == "Camera" {
        match instance.properties.get(&info.canon) {
            Some(Variant::CFrame(cf)) => Some(Xform::from_cframe(cf).pos),
            _ => None,
        }
    } else {
        None
    };
    let mut w = w;
    if quiet && w.mode != RunMode::Edit && class_u != "ScreenGui"
        && canon != "CanvasPosition"
        && !joint_pose_property(class, canon) && store_in_place(&mut w, r, info.canon, &value)
    {
        if canon == "CFrame" && class_u == "Camera" {
            if let Variant::CFrame(cf) = &value {
                camwrite_diag(lua, w.d(), r, camwrite_old, Xform::from_cframe(cf).pos, false);
            }
        }
        if carry.is_some() {
            drop(w);
            return Some(carry_assembly(lua, r, carry).map(|_| true));
        }
        return Some(Ok(true));
    }
    let done = store_prop_in_world(lua, w, r, info.canon, value, true, false).map(|_| quiet);
    if done.is_ok() && carry.is_some() {
        return Some(carry_assembly(lua, r, carry).map(|_| quiet));
    }
    Some(done)
}

/// Replaces a property's stored (or class-shared) value with `value`,
/// known to differ, and marks it as `store_prop_in_world` would; false
/// (nothing done) when the instance has no value for it at all.
fn store_in_place(w: &mut World, r: Ref, key: rbx_dom_weak::Ustr, value: &Variant) -> bool {
    let d = w.dm();
    let Some(slot) = d.dom.get_by_ref_mut(r).and_then(|i| i.properties.get_mut(&key)) else {
        return false;
    };
    *slot = value.clone();
    d.mark_prop(r, key);
    if w.side == Side::Server && w.has_peer {
        w.record(RepOp::Prop(r, key.as_str().to_string()));
    }
    true
}

/// `inst.key = value` from a script (the Instance `__newindex`): the
/// capability gates for members a rule names, then `newindex`.
fn newindex_entry(lua: &Lua, r: Ref, key: &str, value: Value, atom: i32) -> mlua::Result<()> {
    let (class_u, _) = inst_class(lua, r)?;
    let rt = routes::route(class_u, key, atom);
    if rt.restricted {
        security::newindex_hook(lua, r, key)?;
    }
    // A plugin writing a script's source asks the store's permission check
    // (Studio's script-injection permission for installed plugins).
    // (Unanswered: the write is held until the prompt's answer.)
    if key == "Source" && security::current(lua) == security::PLUGIN_IDENT {
        if domains::hold_source_write(lua, r, &value)? {
            return Ok(());
        }
    }
    newindex_routed(lua, r, key, value, class_u, rt)
}

fn index(lua: &Lua, r: Ref, key: &str) -> mlua::Result<Value> {
    let (class_u, parent) = inst_class(lua, r)?;
    index_routed(lua, r, key, class_u, parent, routes::route(class_u, key, -1))
}

fn index_routed(
    lua: &Lua,
    r: Ref,
    key: &str,
    class_u: rbx_dom_weak::Ustr,
    parent: Ref,
    rt: routes::Route,
) -> mlua::Result<Value> {
    let class: &str = class_u.as_str();
    rustudio_core::telemetry::touch(class, key);
    match rt.special {
        routes::Special::None => {}
        routes::Special::Name => {
            let w = world(lua)?;
            let name = w.d().dom.get_by_ref(r).map(|i| i.name.as_str()).unwrap_or("");
            return Ok(Value::String(lua.create_string(name)?));
        }
        routes::Special::ClassName => return Ok(Value::String(lua.create_string(class)?)),
        routes::Special::Parent => return inst_value(lua, parent),
        routes::Special::ScriptEnabled => return Ok(Value::Boolean(script_enabled_here(lua, r)?)),
    }
    match rt.disp {
        // Callbacks can only be set by game scripts: Studio's __index (Luau
        // bridge) refuses to read one, set or not. CoreScripts
        // (RobloxScriptSecurity) may read callbacks like TextChatService's
        // OnChatWindowAdded / OnBubbleAdded to invoke developer hooks.
        Disp::Callback => {
            if security::current(lua) >= security::CORE {
                return Ok(cache(lua)?
                    .callbacks
                    .get(&(r, key.to_string()))
                    .map(|(f, _)| Value::Function(f.clone()))
                    .unwrap_or(Value::Nil));
            }
            return Err(rt_err(format!(
                "{key} is a callback member of {class}; you can only set the callback value, get is not available"
            )));
        }
        Disp::LuaMethod(method, base) => return Ok(Value::Function(lua_method_fn(lua, method, base)?)),
        Disp::Method(method, base) => return Ok(Value::Function(method_fn(lua, method, base)?)),
        Disp::Event => {
            crate::lua_bridge::event_used(lua, class, key);
            return signal(lua, r, key);
        }
        Disp::Other => {}
    }
    // Only the handlers that can answer this member (runtime_routes.rs).
    if rt.domains != 0 || domains::route_check_on() {
        if let Some(v) = domains::prop_get_masked(lua, r, class, key, rt.domains)? {
            return Ok(v);
        }
    }
    if rt.ext {
        if let Some(v) = ext::prop_get(lua, r, class, key)? {
            return Ok(v);
        }
    } else if domains::route_check_on() {
        if let Ok(Some(_)) | Err(_) = ext::prop_get(lua, r, class, key) {
            eprintln!("ROUTE MISS ext answers {class}.{key}");
        }
    }
    if let Some(v) = prop_get_routed(lua, r, class, key, rt.core_special, rt.prop)? {
        return Ok(v);
    }
    // Old lowercase spellings (sound:play, player:isFriendsWith) reach the
    // real capitalised member before any stub of the deprecated name; only
    // the ones Roblox has (in the API dump): `frame.transparency` is a child
    // named "transparency" there (VFX Suite's buttons), not Transparency.
    let api_alias = |c: &str| rustudio_core::api::get().map_or(true, |a| a.lookup(c, key).is_some());
    if let Some(cap) = capitalized(key).filter(|c| real_member(&class, c) && api_alias(&class)) {
        return index(lua, r, &cap);
    }
    // UICorner's per-corner radii (in the API dump; the reflection database
    // predates them): a corner nothing set reads the corner radius.
    if class == "UICorner" && UICORNER_RADII.contains(&key) {
        let v = {
            let w = world(lua)?;
            w.d().prop(r, key).or_else(|| w.d().prop(r, "CornerRadius"))
        };
        return match v {
            Some(v) => variant_to_lua(lua, &v, None),
            None => Ok(Value::Nil),
        };
    }
    // A member rustudio has no behaviour for yet still exists (crates/rustudio-engine/src/stubs.rs);
    // members come before children, as in Roblox.
    if let Some(v) = stubs::index(lua, r, &class, key)? {
        return Ok(v);
    }
    if let Some(c) = find_named_child(lua, r, key)? {
        return inst_value(lua, c);
    }
    // Lowercase member reads also fall back after an exact child lookup
    // (e.g. TextBox.text). Do not case-fold child names: Roblox's lookup of
    // `folder.thing` must not find a child named `Thing`.
    if let Some(cap) = capitalized(key).filter(|cap| {
        real_member(class, cap)
            || rustudio_core::api::get().is_some_and(|api| api.lookup(class, cap).is_some())
    }) {
        if let Ok(v) = index(lua, r, &cap) {
            return Ok(v);
        }
    }
    crate::lua_bridge::gap(lua, "missing", &class, key);
    Err(not_member(lua, r, &class, key))
}

/// Whether rustudio itself implements `name` on `class` (a method, an event
/// or a reflected property), as opposed to answering it with a stub.
fn real_member(class: &str, name: &str) -> bool {
    let domain_lua_methods = domains::lua_methods();
    let domain_methods = domains::methods();
    LUA_METHODS
        .iter()
        .chain(ext::LUA_METHODS)
        .chain(domain_lua_methods)
        .chain(METHODS.iter())
        .chain(ext::METHODS)
        .chain(editable::METHODS).chain(domain_methods)
        .any(|(m, base)| *m == name && doc::is_a(class, base))
        || event_exists(class, name)
        || ext::event_exists(class, name)
        || domains::event_exists(class, name)
        || prop_desc(class, name).is_some()
}

/// "parent" → "Parent" for keys starting lowercase.
fn capitalized(key: &str) -> Option<String> {
    let mut c = key.chars();
    let first = c.next()?;
    first
        .is_ascii_lowercase()
        .then(|| first.to_ascii_uppercase().to_string() + c.as_str())
}

fn part_xform(lua: &Lua, r: Ref) -> mlua::Result<Xform> {
    Ok(match world(lua)?.d().prop(r, "CFrame") {
        Some(Variant::CFrame(cf)) => Xform::from_cframe(&cf),
        _ => Xform {
            pos: Vec3::ZERO,
            rot: glam::Mat3::IDENTITY,
        },
    })
}

/// An Attachment's frame in its part (CFrame) and the part's frame in the
/// world (identity when it isn't on a part yet, as in Roblox).
fn attachment_frames(lua: &Lua, r: Ref) -> mlua::Result<(Xform, Xform)> {
    let w = world(lua)?;
    let d = w.d();
    let local = match d.prop(r, "CFrame") {
        Some(Variant::CFrame(cf)) => Xform::from_cframe(&cf),
        _ => Xform {
            pos: Vec3::ZERO,
            rot: glam::Mat3::IDENTITY,
        },
    };
    let part = rustudio_core::attachment::parent(d, r, true).unwrap_or(Xform {
        pos: Vec3::ZERO, rot: glam::Mat3::IDENTITY,
    });
    Ok((local, part))
}

fn compose(a: &Xform, b: &Xform) -> Xform {
    Xform {
        pos: a.apply(b.pos),
        rot: a.rot * b.rot,
    }
}

fn prop_get(lua: &Lua, r: Ref, class: &str, key: &str) -> mlua::Result<Option<Value>> {
    let rt = routes::route(ustr(class), key, -1);
    prop_get_routed(lua, r, class, key, rt.core_special, rt.prop)
}

/// The core read: computed frames and the like (`special`), else the
/// stored or default value of the reflected property `prop`.
fn prop_get_routed(
    lua: &Lua,
    r: Ref,
    class: &str,
    key: &str,
    special: bool,
    prop: Option<routes::PropInfo>,
) -> mlua::Result<Option<Value>> {
    if special {
        if let Some(v) = prop_get_special(lua, r, class, key)? {
            return Ok(Some(v));
        }
    }
    prop_get_plain(lua, r, class, key, prop)
}

fn prop_get_special(lua: &Lua, r: Ref, class: &str, key: &str) -> mlua::Result<Option<Value>> {
    if class == "Bone" && matches!(key, "TransformedCFrame" | "TransformedWorldCFrame") {
        let d = world(lua)?;
        let xf = if key == "TransformedCFrame" { rustudio_core::attachment::local(d.d(), r, true) }
            else { rustudio_core::attachment::world(d.d(), r, true).unwrap_or(rustudio_core::attachment::local(d.d(), r, true)) };
        return Ok(Some(LCFrame(xf).into_lua(lua)?));
    }
    if doc::is_a(class, "Attachment")
        && matches!(
            key,
            "WorldCFrame" | "WorldPosition" | "WorldOrientation" | "Position" | "Orientation"
            | "Axis" | "SecondaryAxis" | "WorldAxis" | "WorldSecondaryAxis"
        )
    {
        let (local, part) = attachment_frames(lua, r)?;
        let worldf = compose(&part, &local);
        let v = match key {
            "WorldCFrame" => {
                return Ok(Some(crate::ltypes::LCFrame(worldf).into_lua(lua)?))
            }
            "WorldPosition" => worldf.pos,
            "WorldOrientation" => worldf.orientation_deg(),
            "Position" => local.pos,
            "Axis" => local.rot.x_axis,
            "SecondaryAxis" => local.rot.y_axis,
            "WorldAxis" => worldf.rot.x_axis,
            "WorldSecondaryAxis" => worldf.rot.y_axis,
            _ => local.orientation_deg(),
        };
        return Ok(Some(LVector3(v).into_value()));
    }
    if doc::is_a(class, "BasePart") {
        match key {
            "Position" | "Orientation" | "Rotation" => {
                let xf = part_xform(lua, r)?;
                let v = if key == "Position" {
                    xf.pos
                } else {
                    xf.orientation_deg()
                };
                return Ok(Some(LVector3(v).into_value()));
            }
            "BrickColor" => {
                let rgb = match world(lua)?.d().prop(r, "Color") {
                    Some(Variant::Color3uint8(c)) => [c.r, c.g, c.b],
                    Some(Variant::Color3(c)) => {
                        let c = Color3uint8::from(c);
                        [c.r, c.g, c.b]
                    }
                    _ => [163, 162, 165],
                };
                return Ok(Some(Value::UserData(
                    lua.create_userdata(LBrickColor(nearest_brick(rgb)))?,
                )));
            }
            "AssemblyLinearVelocity" => {
                let v = world(lua)?
                    .velocities
                    .get(&r)
                    .copied()
                    .unwrap_or(Vec3::ZERO);
                return Ok(Some(LVector3(v).into_value()));
            }
            "Velocity" => {
                let (v, doc_id) = {
                    let w = world(lua)?;
                    (
                        w.velocities.get(&r).copied().unwrap_or(Vec3::ZERO),
                        w.d().id,
                    )
                };
                let (spin, com) = rustudio_physics::physics::live::with_stats(doc_id, |s| {
                    s.spin.get(&r).copied()
                })
                .flatten()
                .unwrap_or((Vec3::ZERO, Vec3::ZERO));
                let pt_v = if spin != Vec3::ZERO {
                    let pos = part_xform(lua, r)?.pos;
                    v + spin.cross(pos - com)
                } else {
                    v
                };
                return Ok(Some(LVector3(pt_v).into_value()));
            }
            _ => {}
        }
    }
    Ok(None)
}

fn prop_get_plain(
    lua: &Lua,
    r: Ref,
    class: &str,
    key: &str,
    prop: Option<routes::PropInfo>,
) -> mlua::Result<Option<Value>> {
    // (set_callback keeps only these)
    if matches!(key, "OnInvoke" | "OnServerInvoke" | "OnClientInvoke") {
        if let Some((f, _)) = cache(lua)?.callbacks.get(&(r, key.to_string())) {
            return Ok(Some(Value::Function(f.clone())));
        }
    }
    // A property scripts can't see (reflection NotScriptable, e.g.
    // Instance.Attributes): a child of that name answers, as in Studio.
    // A game's `require(Packages.Attributes)` got nil here and its
    // whole player setup failed (2026-11-21).
    if prop.is_some() && prop_hidden_from_scripts(class, key) && find_named_child(lua, r, key)?.is_some() {
        return Ok(None);
    }
    let (enum_name, value, defaulted) = match prop {
        Some(p) => {
            let (stored, v) = {
                let w = world(lua)?;
                let d = w.d();
                // (ScreenGui's IgnoreGuiInset / ScreenInsets are one value: doc.rs)
                let derived = |i: &rbx_dom_weak::Instance| {
                    i.class == "ScreenGui" && matches!(p.canon.as_str(), "IgnoreGuiInset" | "ScreenInsets")
                };
                match d.dom.get_by_ref(r).filter(|i| !derived(i)).and_then(|i| i.properties.get(&p.canon)) {
                    Some(v) => (true, Some(v.clone())),
                    None => (false, d.prop_key(r, p.canon)),
                }
            };
            (p.enum_name, v, (!stored).then_some(p.canon.as_str()))
        }
        None => {
            let v = world(lua)?
                .d()
                .dom
                .get_by_ref(r)
                // (A name never interned is no instance's property: don't
                // intern every child name a script indexes.)
                .and_then(|i| i.properties.get(&rbx_dom_weak::Ustr::from_existing(key)?).cloned());
            match v {
                // A stored non-reflected value (the file's own data) never
                // hides a child of that name (see `prop_hidden_from_scripts`).
                Some(_) if find_named_child(lua, r, key)?.is_some() => return Ok(None),
                Some(v) => (None, Some(v), None),
                // A class newer than the reflection database: Studio's
                // measured constructor value where there is one
                // (doc::constructor_default), else the stub's.
                None => match doc::class_default(class, key) {
                    Some(v) => (None, Some(v), None),
                    None => return Ok(None),
                },
            }
        }
    };
    // An unset object property (game.Workspace, workspace.Terrain, …) yields
    // to a child of the same name, which is what those properties point at.
    if matches!(value, None | Some(Variant::Ref(_)))
        && value
            .as_ref()
            .is_none_or(|v| matches!(v, Variant::Ref(x) if x.is_none()))
    {
        let child = {
            let w = world(lua)?;
            let d = w.d();
            let cap = capitalized(key);
            d.dom.get_by_ref(r).and_then(|i| {
                i.children().iter().copied().find(|c| {
                    d.dom
                        .get_by_ref(*c)
                        .is_some_and(|ci| ci.name == key || Some(&ci.name) == cap.as_ref())
                })
            })
        };
        if let Some(c) = child {
            return Ok(Some(inst_value(lua, c)?));
        }
    }
    // Answered from the reflection default: a gap if Roblox computes it.
    if let Some(canon) = defaulted {
        crate::lua_bridge::default_read(lua, class, canon);
    }
    match value {
        Some(v) => Ok(Some(variant_to_lua(lua, &v, enum_name)?)),
        // Known to the reflection database but with no default there: the
        // stub's typed default (false, 0, Enum.X.Default…) rather than nil.
        // (An unset object property is nil in Roblox too: not a stub.)
        None if stubs::typed_default(class, key) => match stubs::default_value(lua, r, class, key)? {
            Some(v) => Ok(Some(v)),
            None => Ok(Some(Value::Nil)),
        },
        None => Ok(Some(Value::Nil)),
    }
}

pub fn set_parent(lua: &Lua, r: Ref, new_parent: Ref) -> mlua::Result<()> {
    set_parent_opts(lua, r, new_parent, true, true, domains::world::part::EnterPose::Full)
}

fn set_parent_opts(lua: &Lua, r: Ref, new_parent: Ref, replicate: bool, stop_scripts: bool, pose: domains::world::part::EnterPose) -> mlua::Result<()> {
    let (old, descendants, lost, snaps, enters_ws, stopped, gripped, ungripped, edit_sound) = {
        let mut w = world(lua)?;
        let old = w
            .d()
            .dom
            .get_by_ref(r)
            .map(|i| i.parent())
            .unwrap_or_else(Ref::none);
        // Assigning the existing parent is a no-op, including nil after
        // Destroy(). Index cleanup repeats Parent=nil on stripped book parts.
        if old == new_parent {
            return Ok(());
        }
        if w.destroyed.contains(&r) {
            let name = w
                .d()
                .dom
                .get_by_ref(r)
                .map(|i| i.name.clone())
                .unwrap_or_default();
            return Err(rt_err(format!(
                "The Parent property of {name} is locked, current parent: NULL, new parent {}",
                w.full_name(new_parent)
            )));
        }
        if r == w.d().dom.root_ref() {
            return Err(rt_err("The Parent property of game is locked"));
        }
        if new_parent.is_some() {
            if new_parent == r || w.d().is_ancestor(r, new_parent) {
                return Err(rt_err(
                    "Attempt to set parent of an Instance to itself or one of its descendants",
                ));
            }
            if w.d().dom.get_by_ref(new_parent).is_none() {
                return Err(rt_err("The new parent no longer exists"));
            }
        }
        let was_in = w.mode == RunMode::Edit && w.d().records_change(r);
        let in_ws = |d: &Document, p: Ref| p.is_some() && d.workspace().is_some_and(|ws| p == ws || d.is_ancestor(ws, p));
        let enters_ws = w.mode != RunMode::Edit && !in_ws(w.d(), old) && in_ws(w.d(), new_parent);
        let lost = primary_parts_leaving(&w, r, old, new_parent);
        let root = w.d().dom.root_ref();
        if replicate && w.mode != RunMode::Edit && (w.side == Side::Client || !w.has_peer)
            && w.d().is_ancestor(root, r) && new_parent != root && !w.d().is_ancestor(root, new_parent)
        {
            let removed: Vec<_> = w.d().dom.descendants_of(r)
                .filter_map(|instance| crate::audio_scene::on_remove(w.d(), instance.referent(), w.input.sound_listener))
                .collect();
            w.requests.removed_sounds.extend(removed);
        }
        if old.is_some() && w.d().class_of(r).is_some_and(|c| doc::is_a(&c, "GuiBase2d") || doc::is_a(&c, "UIComponent")) {
            ext::invalidate_layout_parent(&mut w, old);
        }
        // A network client may reparent its own received Tool between its
        // Backpack and character. Keep this in the same ordered outbox as
        // remote calls, and never echo a parent received from the server.
        if w.mode == RunMode::Client && pose == domains::world::part::EnterPose::Full
            && w.d().replicated_peer.contains_key(&r)
            && w.d().class_of(r).is_some_and(|c| c == "Tool")
        {
            let d = w.d();
            let player = d.find_child(d.dom.root_ref(), "Players").and_then(|p| match d.prop(p, "LocalPlayer") {
                Some(Variant::Ref(p)) if d.exists(p) => Some(p), _ => None,
            });
            let character = player.and_then(|p| match d.prop(p, "Character") {
                Some(Variant::Ref(c)) if d.exists(c) => Some(c), _ => None,
            });
            let backpack = player.and_then(|p| d.find_child(p, "Backpack"));
            let allowed = |p| Some(p) == character || Some(p) == backpack;
            if allowed(old) && allowed(new_parent) {
                w.outbox.push(RemoteMsg { inst: r, kind: RemoteKind::ToolParent(new_parent), args: Vec::new() });
            }
        }
        // When a client-replicated RightGrip leaves the local character (or is
        // unparented / destroyed), remove it from the server too (or cancel its
        // unsent create if it was torn down on the same frame).
        if w.mode == RunMode::Client && w.replicated_right_grips.contains(&r) {
            let stays_in_local_character = new_parent.is_some()
                && local_player_character(w.d())
                    .is_some_and(|c| new_parent == c || w.d().is_ancestor(c, new_parent));
            if !stays_in_local_character {
                queue_or_cancel_right_grip_remove(&mut w, r);
            }
        }
        w.dm().dom.transfer_within(r, new_parent);
        if new_parent.is_none() {
            w.orphans.insert(r);
        }
        if w.mode == RunMode::Edit {
            let is_in = w.d().records_change(r);
            if was_in || is_in {
                let c = if is_in && !was_in {
                    doc::Change::Enter { r, old, new: new_parent }
                } else {
                    doc::Change::Parent { r, old, new: new_parent }
                };
                w.dm().note_script_change(c);
            }
        }
        if replicate {
            w.record(RepOp::Parent(r));
        }
        w.dm().mark_tree(r);
        // An Explosion going into the Workspace goes off.
        if w.d().class_of(r).is_some_and(|c| c == "Explosion")
            && w.d().workspace().is_some_and(|ws| w.d().is_ancestor(ws, r))
        {
            w.requests.explosions.push(r);
        }
        w.structure_changed = true;
        let descendants: Vec<Ref> = w.d().dom.descendants_of(r).map(|i| i.referent()).collect();
        // Scripts arriving where they run start (next dispatch), as in Roblox.
        if new_parent.is_some() {
            w.queue_subtree_scripts(&descendants);
        }
        let snaps = if enters_ws {
            let (snaps, activated) = weld_snaps(w.d(), &descendants);
            for (weld, rel) in activated {
                log_weld_offset(w.d(), weld, "weld_snaps (entered Workspace)", &rel);
                set_weld_offset(w.dm(), weld, Some(rel));
            }
            snaps
        } else {
            Vec::new()
        };
        // A legacy Script moved from Workspace into ReplicatedStorage
        // stops. LocalScripts also stop on leaving a runnable container.
        let stopped = if stop_scripts && w.mode != RunMode::Edit {
            descendants.iter().copied().filter(|d| {
                w.started.contains(d) && !w.runs_here(*d)
            }).collect()
        } else {
            HashSet::new()
        };
        let edit_sound = w.mode == RunMode::Edit && w.d().class_of(r).as_deref() == Some("Sound");
        let gripped = if w.mode != RunMode::Edit { crate::tool_grip::gripped_tools(w.d(), r, enters_ws) } else { Vec::new() };
        let ungripped = if w.mode != RunMode::Edit { crate::tool_grip::ungripped_welds(w.d(), r, old) } else { Vec::new() };
        (old, descendants, lost, snaps, enters_ws, stopped, gripped, ungripped, edit_sound)
    };
    for (model, pivot) in lost {
        store_prop(lua, model, "PrimaryPart", Variant::Ref(Ref::none()))?;
        store_prop(lua, model, "WorldPivotData", Variant::OptionalCFrame(Some(pivot.to_cframe())))?;
    }
    for (part, xf) in snaps {
        store_prop(lua, part, "CFrame", Variant::CFrame(xf.to_cframe()))?;
    }
    if enters_ws {
        let mut w = world(lua)?;
        let moves = domains::world::part::entering_joint_moves(w.d(), &descendants, pose);
        apply_assembly_pose(&mut w, moves);
    }
    fire_parent_signals(lua, r, old, new_parent, descendants)?;
    if edit_sound {
        domains::media::touch_sound(lua, r)?;
    }
    // After the hierarchy signals (Studio: an AncestryChanged handler on the Tool still
    // reads CanCollide true; EquipTool has returned with it false): the queued
    // Immediate fires run first.
    if !gripped.is_empty() || !ungripped.is_empty() {
        signal_timing::flush_immediate(lua);
    }
    for weld in ungripped {
        let still_exists = world(lua).is_ok_and(|w| w.d().exists(weld));
        if still_exists {
            set_parent_opts(lua, weld, Ref::none(), replicate, false, domains::world::part::EnterPose::Full)?;
        }
    }
    for candidate in gripped {
        ensure_grip_for_candidate(lua, candidate, replicate)?;
    }
    if !stopped.is_empty() {
        signal_timing::flush_immediate(lua);
        stop_code_of(lua, &stopped);
    }
    Ok(())
}

fn local_player_character(d: &Document) -> Option<Ref> {
    let players = d.find_child(d.dom.root_ref(), "Players")?;
    let player = match d.prop(players, "LocalPlayer") {
        Some(Variant::Ref(p)) if d.exists(p) => p,
        _ => return None,
    };
    match d.prop(player, "Character") {
        Some(Variant::Ref(c)) if d.exists(c) => Some(c),
        _ => None,
    }
}

fn is_local_live_character_grip(w: &World, g: &crate::tool_grip::GrippedTool) -> bool {
    if w.mode != RunMode::Client {
        return false;
    }
    let d = w.d();
    let Some(character) = local_player_character(d) else {
        return false;
    };
    d.dom.get_by_ref(g.tool).is_some_and(|i| i.parent() == character)
        && d.is_ancestor(character, g.hand)
        && d.replicated_peer.contains_key(&g.tool)
        && d.replicated_peer.contains_key(&g.hand)
        && d.replicated_peer.contains_key(&g.handle)
}

fn queue_or_cancel_right_grip_remove(w: &mut World, weld: Ref) {
    if !w.replicated_right_grips.remove(&weld) {
        return;
    }
    let mut had_unsent_create = false;
    w.outbox.retain(|m| {
        if m.inst != weld {
            return true;
        }
        match m.kind {
            RemoteKind::RightGripCreate { .. } => {
                had_unsent_create = true;
                false
            }
            RemoteKind::RightGripProp(_) => false,
            _ => true,
        }
    });
    if !had_unsent_create {
        w.outbox.push(RemoteMsg {
            inst: weld,
            kind: RemoteKind::RightGripRemove,
            args: Vec::new(),
        });
    }
}

fn cframe_nearly_eq(a: rbx_dom_weak::types::CFrame, b: rbx_dom_weak::types::CFrame) -> bool {
    const EPS: f32 = 1e-5;
    (a.position.x - b.position.x).abs() <= EPS
        && (a.position.y - b.position.y).abs() <= EPS
        && (a.position.z - b.position.z).abs() <= EPS
        && (a.orientation.x.x - b.orientation.x.x).abs() <= EPS
        && (a.orientation.x.y - b.orientation.x.y).abs() <= EPS
        && (a.orientation.x.z - b.orientation.x.z).abs() <= EPS
        && (a.orientation.y.x - b.orientation.y.x).abs() <= EPS
        && (a.orientation.y.y - b.orientation.y.y).abs() <= EPS
        && (a.orientation.y.z - b.orientation.y.z).abs() <= EPS
        && (a.orientation.z.x - b.orientation.z.x).abs() <= EPS
        && (a.orientation.z.y - b.orientation.z.y).abs() <= EPS
        && (a.orientation.z.z - b.orientation.z.z).abs() <= EPS
}

fn ensure_grip_for_candidate(
    lua: &Lua,
    candidate: crate::tool_grip::GrippedTool,
    replicate: bool,
) -> mlua::Result<()> {
    // Immediate hierarchy listeners can move the Tool or replace its Handle
    // before this deferred grip work runs. Re-read the current hierarchy;
    // never weld a stale Handle to a character the Tool has already left.
    let current = {
        let w = world(lua)?;
        crate::tool_grip::gripped_tools(w.d(), candidate.tool, false)
            .into_iter()
            .find(|g| g.hand == candidate.hand && g.handle == candidate.handle)
    };
    let Some(g) = current else { return Ok(()); };
    if g.turn_off_collide {
        store_prop(lua, g.handle, "CanCollide", Variant::Bool(false))?;
    }
    let existing = {
        let w = world(lua)?;
        let d = w.d();
        d.dom.get_by_ref(g.hand).and_then(|h| {
            h.children().iter().copied().find(|c| {
                d.dom.get_by_ref(*c).is_some_and(|i| {
                    i.name == "RightGrip"
                        && doc::is_a(&i.class, "Weld")
                        && matches!(d.prop(*c, "Part1"), Some(Variant::Ref(p1)) if p1 == g.handle)
                })
            })
        })
    };
    if let Some(weld) = existing {
        let is_server_owned = world(lua)?.d().replicated_peer.contains_key(&weld);
        if !is_server_owned {
            store_prop(lua, weld, "Part0", Variant::Ref(g.hand))?;
            store_prop(lua, weld, "C0", Variant::CFrame(g.c0))?;
            store_prop(lua, weld, "C1", Variant::CFrame(g.c1))?;
        }
    } else {
        let weld = {
            let mut w = world(lua)?;
            let b = rbx_dom_weak::InstanceBuilder::new("Weld")
                .with_name("RightGrip")
                .with_property("Part0", Variant::Ref(g.hand))
                .with_property("Part1", Variant::Ref(g.handle))
                .with_property("C0", Variant::CFrame(g.c0))
                .with_property("C1", Variant::CFrame(g.c1));
            let root = w.d().dom.root_ref();
            let wref = w.dm().dom.insert(root, b);
            w.dm().dom.transfer_within(wref, Ref::none());
            w.orphans.insert(wref);
            // Queue wire creation BEFORE parenting so Immediate ChildAdded
            // handlers that edit C1 or destroy RightGrip stay ordered after
            // RightGripCreate (or cancel it before flush).
            if is_local_live_character_grip(&w, &g) {
                w.replicated_right_grips.insert(wref);
                w.outbox.push(RemoteMsg {
                    inst: wref,
                    kind: RemoteKind::RightGripCreate {
                        tool: g.tool,
                        hand: g.hand,
                        handle: g.handle,
                        c0: g.c0,
                        c1: g.c1,
                    },
                    args: Vec::new(),
                });
            }
            wref
        };
        set_parent_opts(lua, weld, g.hand, replicate, false, domains::world::part::EnterPose::Full)?;
    }
    Ok(())
}


/// **The offset a template WeldConstraint takes when a Motor6D already says
/// where its Part1 sits.** A game's saw arrives as one model: a Motor6D from the
/// hand to its blade, and a WeldConstraint from the hand to the saw's Root that
/// the wire cannot tell from a never-activated template (the wire replicates
/// neither `State` nor an identity `CFrame0`). Taking `Part0⁻¹ · Part1` from the
/// frames of the moment compares the *locally animated* hand with a Root the
/// server placed against the hand it had then, so the saw is baked in rotated
/// by however far the arm has swung since (measured, 2026-12-15 logs:
/// `Right Arm -> Root offset=(-0.268,-1.081,-1.513) rot=57.1deg`, where the
/// game's own `SetPrimaryPartCFrame(Right_Arm.CFrame)` makes it identity).
///
/// The Motor6D is authored and does not depend on the pose of the moment:
/// `Part1 = Part0 · C0 · Transform · C1⁻¹`. The weld and the motor hold one
/// rigid cluster, so the weld's offset is the motor's rest relation followed by
/// the cluster's own layout, which came in from the server in one piece:
/// `(C0 · Transform · C1⁻¹) · (Q⁻¹ · Part1)`.
///
/// The motor's `Part0` / `Part1` often arrive a packet *after* the weld enters
/// (the log shows `Motor6D BuzzSaw: - -> -` while the weld takes its offset), so
/// an unresolved motor is read by its frames alone: if some part that arrived
/// with the weld sits against Part1 exactly where the motor's rest frame puts
/// its Part1 against its Part0, that part is the blade and the hand is Part1:
/// the offset is identity. `None` when no motor says anything, and the caller
/// takes the live frames.
fn motor_closed_weld_offset(d: &Document, p0: Ref, p1: Ref, subtree: &[Ref]) -> Option<Xform> {
    let inside: HashSet<Ref> = subtree.iter().copied().collect();
    if !inside.contains(&p1) {
        return None;
    }
    let ident = Xform { pos: Vec3::ZERO, rot: glam::Mat3::IDENTITY };
    let cf_of = |x: Ref, k: &str| match d.prop(x, k) {
        Some(Variant::CFrame(c)) => Some(Xform::from_cframe(&c)),
        _ => None,
    };
    let end = |m: Ref, k: &str| match d.prop(m, k) {
        Some(Variant::Ref(r)) if r.is_some() && d.exists(r) => Some(r),
        _ => None,
    };
    let p1_at = cf_of(p1, "CFrame")?;
    for m in subtree {
        let Some(i) = d.dom.get_by_ref(*m) else { continue };
        if i.class != "Motor6D" || !rustudio_core::body::joint_enabled(d, *m) {
            continue;
        }
        let c0 = cf_of(*m, "C0").unwrap_or(ident);
        let c1 = cf_of(*m, "C1").unwrap_or(ident);
        let t = cf_of(*m, "Transform").unwrap_or(ident);
        // Part0 → Part1 as the motor holds it; from Part1's side it is inverted.
        let rest = compose(&c0, &compose(&t, &c1.inverse()));
        // (the motor's rest from the weld's Part0 to the far end, and the far end if it is set)
        let (p0_to_q, far) = match (end(*m, "Part0"), end(*m, "Part1")) {
            (Some(a), Some(b)) if a == p0 => (rest, Some(b)),
            (Some(a), Some(b)) if b == p0 => (rest.inverse(), Some(a)),
            (Some(_), Some(_)) => continue,
            (Some(a), None) if a == p0 => (rest, None),
            (Some(_), None) => continue,
            (None, far) => (rest, far),
        };
        match far {
            Some(q) => {
                if q == p0 || q == p1 || !inside.contains(&q) {
                    continue;
                }
                let Some(q_at) = cf_of(q, "CFrame") else { continue };
                return Some(compose(&p0_to_q, &compose(&q_at.inverse(), &p1_at)));
            }
            None => {
                for q in subtree {
                    if *q == p0 || *q == p1 || !d.class_of(*q).is_some_and(|c| doc::is_a(&c, "BasePart")) {
                        continue;
                    }
                    let Some(q_at) = cf_of(*q, "CFrame") else { continue };
                    let off = compose(&p0_to_q, &compose(&q_at.inverse(), &p1_at));
                    if off.pos.length() < 5e-3 && off.rot.abs_diff_eq(glam::Mat3::IDENTITY, 1e-3) {
                        return Some(ident);
                    }
                }
            }
        }
    }
    None
}

/// Parts of `r`'s tree that its saved WeldConstraints place as it enters the
/// Workspace, and the welds of the tree that take their offset now. A
/// WeldConstraint keeps its offset (the hidden CFrame0 = Part0⁻¹ · Part1,
/// saved and cloned with it) and the assembly is built from it: a part a
/// script moved while the tree was out of the Workspace goes back where its
/// weld holds it. A game's lantern clones its
/// LanternAssets, sets every part's CFrame to the tool's Handle and only
/// then parents it; in Roblox the lantern still comes out whole. Parts
/// outside the tree stay put and the tree's parts are placed outward from
/// them (else from the first weld's Part0).
///
/// The offset is only there once the weld has been active (`weld_offset`):
/// a weld made outside the Workspace (a game's hunter rigs, built in
/// ReplicatedStorage) is saved with State 1 and an identity CFrame0, and
/// takes its parts' offset as it enters the Workspace (Studio 0.747,
/// measured in Studio). Snapping those to identity pulled every welded
/// trim of a cloned rig into its limb.
fn weld_snaps(d: &Document, subtree: &[Ref]) -> (Vec<(Ref, Xform)>, Vec<(Ref, Xform)>) {
    let cf = |x: Ref| match d.prop(x, "CFrame") {
        Some(Variant::CFrame(c)) => Some(Xform::from_cframe(&c)),
        _ => None,
    };
    let part = |x: Option<Variant>| match x {
        Some(Variant::Ref(p)) if p.is_some() && d.class_of(p).is_some_and(|c| doc::is_a(&c, "BasePart")) => Some(p),
        _ => None,
    };
    // (Part0, Part1, Part0⁻¹ · Part1) for each enabled weld between live parts.
    let mut welds: Vec<(Ref, Ref, Xform)> = Vec::new();
    let mut activated: Vec<(Ref, Xform)> = Vec::new();
    for x in subtree {
        let Some(i) = d.dom.get_by_ref(*x) else { continue };
        if i.class != "WeldConstraint" || !rustudio_core::body::joint_enabled(d, *x) {
            continue;
        }
        if let Some((p0, p1)) = rustudio_core::body::joint_parts(d, *x) {
            // (a weld to a part outside the Workspace holds nothing: a clone's weld to
            // its template's part, still in ReplicatedStorage)
            let live = |p: Ref| part(Some(Variant::Ref(p))).is_some() && d.workspace().is_some_and(|ws| d.is_ancestor(ws, p));
            if p0 == p1 || !live(p0) || !live(p1) {
                continue;
            }
            match weld_offset(d, *x) {
                Some(off) => welds.push((p0, p1, off)),
                None => {
                    let (Some(a), Some(b)) = (cf(p0), cf(p1)) else { continue };
                    // A Motor6D from Part0 into this subtree decides first:
                    // the live frames would bake in the hand's pose of the moment.
                    let rel = motor_closed_weld_offset(d, p0, p1, subtree)
                        .unwrap_or_else(|| compose(&a.inverse(), &b));
                    activated.push((*x, rel));
                    welds.push((p0, p1, rel));
                }
            }
        }
    }
    if welds.is_empty() {
        return (Vec::new(), activated);
    }
    let inside: HashSet<Ref> = subtree.iter().copied().collect();
    welds.sort_by_key(|(a, b, _)| (format!("{a:?}"), format!("{b:?}")));
    let mut at: HashMap<Ref, Xform> = HashMap::new();
    let mut queue: VecDeque<Ref> = VecDeque::new();
    for (p0, p1, _) in &welds {
        for p in [*p0, *p1] {
            if !inside.contains(&p) && !at.contains_key(&p) {
                if let Some(x) = cf(p) {
                    at.insert(p, x);
                    queue.push_back(p);
                }
            }
        }
    }
    let mut out = Vec::new();
    let inv = |x: &Xform| Xform { rot: x.rot.transpose(), pos: -(x.rot.transpose() * x.pos) };
    loop {
        while let Some(p) = queue.pop_front() {
            let px = at[&p];
            for (p0, p1, off) in &welds {
                let (q, step) = if *p0 == p {
                    (*p1, *off)
                } else if *p1 == p {
                    (*p0, inv(off))
                } else {
                    continue;
                };
                if at.contains_key(&q) {
                    continue;
                }
                let want = compose(&px, &step);
                at.insert(q, want);
                queue.push_back(q);
                if let Some(cur) = cf(q) {
                    if (cur.pos - want.pos).length() > 1e-3 || !cur.rot.abs_diff_eq(want.rot, 1e-4) {
                        out.push((q, want));
                    }
                }
            }
        }
        // A tree of its own: placed from its first weld's Part0, which stays.
        let Some(start) = welds.iter().map(|w| w.0).find(|p| !at.contains_key(p)) else { break };
        let Some(x) = cf(start) else { break };
        at.insert(start, x);
        queue.push_back(start);
    }
    (out, activated)
}

/// A WeldConstraint's offset (`Part0⁻¹ · Part1`) if it has one: see
/// `rustudio_core::body::weld_offset` for Roblox's `State` / `CFrame0` and
/// wire default-elision rules (`State = 3` and `CFrame0 = Identity` are
/// constructor defaults omitted on the live wire; unactivated templates carry
/// `State = 1`).
pub(crate) fn weld_offset(d: &Document, j: Ref) -> Option<Xform> {
    rustudio_core::body::weld_offset(d, j)
}

/// **Take a WeldConstraint's offset before the solver can move its parts.**
///
/// A weld with no stored offset holds the relative pose its parts have at the
/// moment it becomes active — the `Weld` equivalent `C0 = Part0.CFrame⁻¹ ·
/// Part1.CFrame` with an identity `C1` (`body::weld_live_offset`). Taken after
/// the solver has stepped unanchored parts apart, that pose is the *fallen*
/// one, and the weld then locks the parts together where they fell. So the
/// offset is taken on the document as the frame settled it, before the physics
/// step: `pose_streamed_enter` and `set_parent_opts` do it for a subtree that
/// enters whole, and the live client retries every offset-less weld of its
/// marks (plus the ones whose other endpoint had not arrived yet) here.
///
/// A weld outside the Workspace, or whose parts are not both in it, keeps no
/// offset; it takes one from the frame that brings the joint and both parts in.
/// Returns how many were taken.
pub fn activate_weld_offsets(d: &mut Document, candidates: &[Ref]) -> usize {
    let mut taken = 0;
    for &j in candidates {
        if d.class_of(j).as_deref() != Some("WeldConstraint")
            || !rustudio_core::body::joint_enabled(d, j)
            || rustudio_core::body::weld_offset(d, j).is_some()
        {
            continue;
        }
        let Some((p0, p1)) = rustudio_core::body::joint_parts(d, j) else { continue };
        let live = |p: Ref| {
            let mut cur = p;
            while let Some(i) = d.dom.get_by_ref(cur) {
                if matches!(i.class.as_str(), "Workspace" | "WorldModel") {
                    return true;
                }
                cur = i.parent();
            }
            false
        };
        if p0 == p1 || !live(j) || !live(p0) || !live(p1) {
            continue;
        }
        let Some(rel) = rustudio_core::body::weld_live_offset(d, j) else { continue };
        log_weld_offset(d, j, "activate_weld_offsets", &rel);
        set_weld_offset(d, j, Some(rel));
        taken += 1;
    }
    if taken > 0 {
        rustudio_core::bench::add("weld_activated_before_step", taken as f64, 1);
    }
    taken
}

/// Diagnostic: says which path took a WeldConstraint's offset, between which
/// parts, and how far it is from identity. A weld whose parts were placed by a
/// script on one frame and posed by an animation on another takes an offset
/// that is not the one the script meant; the line shows the path, the parts and
/// the rotation baked in so a run can tell the paths apart. Capped, because a
/// big place activates thousands of welds as it streams in.
fn log_weld_offset(d: &Document, j: Ref, source: &str, rel: &Xform) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static LOGGED: AtomicUsize = AtomicUsize::new(0);
    if LOGGED.fetch_add(1, Ordering::Relaxed) >= 400 {
        return;
    }
    let name = |r: Ref| d.dom.get_by_ref(r).map(|i| i.name.clone()).unwrap_or_else(|| "?".into());
    let (a, b) = rustudio_core::body::joint_parts(d, j).unwrap_or((Ref::none(), Ref::none()));
    let trace = rel.rot.x_axis.x + rel.rot.y_axis.y + rel.rot.z_axis.z;
    let angle = ((trace - 1.0) * 0.5).clamp(-1.0, 1.0).acos().to_degrees();
    // What the weld arrived with: Studio's client builds a weld holding State 3
    // and an identity CFrame0, so an absent State and an absent CFrame0 would be
    // an active weld at identity, and only State 1 asks for a new offset.
    let (state, cf0) = d
        .dom
        .get_by_ref(j)
        .map(|i| {
            let state = match i.properties.get(&ustr("State")) {
                Some(Variant::Int32(s)) => s.to_string(),
                Some(_) => "other".to_string(),
                None => "absent".to_string(),
            };
            let cf0 = if i.properties.contains_key(&ustr("CFrame0")) { "present" } else { "absent" };
            (state, cf0)
        })
        .unwrap_or_else(|| ("?".to_string(), "?"));
    // Where the parts actually were when the offset was taken: a capture
    // from a stale or not-yet-placed pose reads sane as an offset but locks
    // the weld to where the parts fell/were built, which is the cutscene
    // camera-rig failure these lines are used to chase.
    let at = |r: Ref| match d.prop(r, "CFrame") {
        Some(Variant::CFrame(c)) => format!("({:.2},{:.2},{:.2})", c.position.x, c.position.y, c.position.z),
        _ => "?".to_string(),
    };
    log::info!(
        "Live: weld offset taken by {source}: {} -> {} offset=({:.3},{:.3},{:.3}) rot={:.1}deg state={state} cframe0={cf0} part0_at={} part1_at={}",
        name(a), name(b), rel.pos.x, rel.pos.y, rel.pos.z, angle, at(a), at(b)
    );
}

/// Records a WeldConstraint's offset (`Some`: CFrame0 and State bit 2, as
/// Studio does when the weld becomes active) or forgets it (`None`: the
/// weld takes a new one when it next becomes active).
fn set_weld_offset(d: &mut Document, j: Ref, rel: Option<Xform>) {
    let enabled = rustudio_core::body::joint_enabled(d, j);
    let Some(i) = d.dom.get_by_ref_mut(j) else { return };
    let bit0 = i32::from(enabled);
    match rel {
        Some(x) => {
            i.properties.insert(ustr("CFrame0"), Variant::CFrame(x.to_cframe()));
            // A WeldConstraint's hold is the Weld-equivalent offset Part0⁻¹ ·
            // Part1, and `CFrame1` is not part of it; a wire may still have
            // carried one, so a re-derivation writes the canonical identity
            // half rather than leaving a stray frame beside the new offset.
            i.properties.insert(ustr("CFrame1"), Variant::CFrame(rbx_dom_weak::types::CFrame::identity()));
            i.properties.insert(ustr("State"), Variant::Int32(bit0 | 2));
        }
        None => {
            i.properties.insert(ustr("State"), Variant::Int32(bit0));
            i.properties.remove(&ustr("CFrame0"));
            i.properties.remove(&ustr("CFrame1"));
        }
    }
    // These writes participate in the document journal, so Physics::sync
    // (which runs after the pre-step activation pass) observes the saved hold
    // rather than lazily caching a pose from after the parts have moved.
    for name in ["CFrame0", "CFrame1", "State"] {
        d.mark_prop(j, ustr(name));
    }
}

/// A script set a WeldConstraint's Part0, Part1 or Enabled: Studio takes the
/// offset again from where its parts are if the weld is active now, and
/// otherwise when it next enters the Workspace (a weld re-enabled while out
/// of the Workspace took the parts' new offset there).
fn weld_rejoined(w: &mut World, j: Ref) {
    let d = w.d();
    let live = |p: Ref| d.workspace().is_some_and(|ws| d.is_ancestor(ws, p));
    let cf = |x: Ref| match d.prop(x, "CFrame") {
        Some(Variant::CFrame(c)) => Some(Xform::from_cframe(&c)),
        _ => None,
    };
    let rel = if w.mode != RunMode::Edit && live(j) && rustudio_core::body::joint_enabled(d, j) {
        rustudio_core::body::joint_parts(d, j)
            .filter(|(a, b)| a != b && live(*a) && live(*b))
            .and_then(|(a, b)| Some(compose(&cf(a)?.inverse(), &cf(b)?)))
    } else {
        None
    };
    // A re-derivation that discards a non-identity offset is the local
    // script case rewriting what the wire delivered; the counter says how
    // often it happens (wire sets must not reach here at all). The old
    // offset is read through `weld_offset`, the same reading the rig uses.
    if let Some(old) = rustudio_core::body::weld_offset(d, j) {
        let identity = old.pos.length() < 1e-6 && old.rot.abs_diff_eq(glam::Mat3::IDENTITY, 1e-6);
        let kept = rel.is_some_and(|r| (r.pos - old.pos).length() < 1e-6 && r.rot.abs_diff_eq(old.rot, 1e-6));
        if !identity && !kept {
            rustudio_core::bench::add("weld_rejoin_clobber", 1.0, 1);
        }
    }
    if let Some(r) = &rel {
        log_weld_offset(w.d(), j, "weld_rejoined (script set Part0/Part1/Enabled)", r);
    }
    set_weld_offset(w.dm(), j, rel);
}

/// The Models (among `old` and its ancestors) whose PrimaryPart leaves them
/// when `r` moves from `old` to `new_parent`, each with the pivot it had.
/// Studio (checked in a Studio-11-15, execute_luau in Edit):
/// destroying the PrimaryPart, or parenting it out of the model, sets
/// Model.PrimaryPart to nil at once (the model in the DataModel or not), and
/// the model's pivot stays where the part's pivot was: GetPivot and
/// WorldPivot both read the old PrimaryPart.CFrame · PivotOffset after, so a
/// later PivotTo measures from there. A game's teleport menu
/// clones its sky box, destroys the box's Center (its PrimaryPart) and then
/// PivotTo's the box onto the camera every frame.
fn primary_parts_leaving(w: &World, r: Ref, old: Ref, new_parent: Ref) -> Vec<(Ref, Xform)> {
    let d = w.d();
    let mut out = Vec::new();
    let mut cur = old;
    while cur.is_some() {
        let Some(i) = d.dom.get_by_ref(cur) else { break };
        let pp = if doc::is_a(&i.class, "Model") {
            match d.prop(cur, "PrimaryPart") {
                Some(Variant::Ref(pp)) => pp,
                _ => Ref::none(),
            }
        } else {
            Ref::none()
        };
        {
            if pp.is_some()
                && (pp == r || d.is_ancestor(r, pp))
                && !(new_parent == cur || d.is_ancestor(cur, new_parent))
            {
                let pivot = match d.prop(pp, "CFrame") {
                    Some(Variant::CFrame(cf)) => {
                        let off = match d.prop(pp, "PivotOffset") {
                            Some(Variant::CFrame(o)) => Xform::from_cframe(&o),
                            _ => Xform { pos: Vec3::ZERO, rot: glam::Mat3::IDENTITY },
                        };
                        compose(&Xform::from_cframe(&cf), &off)
                    }
                    _ => model_pivot(w, cur),
                };
                out.push((cur, pivot));
            }
        }
        cur = i.parent();
    }
    out
}

/// The signals of `r` having moved from `old` to `new_parent` (already done
/// in the DOM): ChildRemoved / ChildAdded, DescendantRemoving / Added on
/// the ancestors that listen, CollectionService's tag signals, Changed
/// ("Parent") and AncestryChanged. Also used for edits made outside Lua
/// (the editor, undo, Team Create) that the plugin host passes on.
pub fn fire_parent_signals(
    lua: &Lua,
    r: Ref,
    old: Ref,
    new_parent: Ref,
    descendants: Vec<Ref>,
) -> mlua::Result<()> {
    fire_parent_signals_opts(lua, r, old, new_parent, descendants, true)
}

/// DescendantRemoving alone, on `old`'s listening ancestors for `r` and its
/// `descendants` (`r` still in place): the plugin host fires it before it
/// takes an instance the editor removed out of the tree again, so handlers
/// read its Parent as Studio's do (Immediate signals).
pub fn fire_descendant_removing(lua: &Lua, old: Ref, descendants: &[Ref]) -> mlua::Result<()> {
    let chain: Vec<Ref> = {
        let w = world(lua)?;
        let d = w.d();
        let mut out = Vec::new();
        let mut cur = old;
        while cur.is_some() {
            out.push(cur);
            cur = d.dom.get_by_ref(cur).map(|i| i.parent()).unwrap_or_else(Ref::none);
        }
        out.into_iter().filter(|a| w.listening.contains(a) && hears(lua, *a, "DescendantRemoving")).collect()
    };
    for a in chain {
        for d in descendants {
            let v = inst_value(lua, *d)?;
            world(lua)?.fire(a, "DescendantRemoving", vec![v]);
        }
    }
    Ok(())
}

/// `fire_parent_signals`, DescendantRemoving left out when `removing` is
/// false (already fired by `fire_descendant_removing`).
pub fn fire_parent_signals_opts(
    lua: &Lua,
    r: Ref,
    old: Ref,
    new_parent: Ref,
    descendants: Vec<Ref>,
    removing: bool,
) -> mlua::Result<()> {
    // The ancestor chains the subtree left and joined, and whether each
    // reaches the DataModel: tagged instances entering or leaving it fire
    // CollectionService's InstanceAdded / InstanceRemoved signals (Roblox
    // does this for parenting, cloning in and replication, not only AddTag).
    let chain = |w: &World, from: Ref| -> (Vec<Ref>, bool) {
        let d = w.d();
        let root = d.dom.root_ref();
        let mut out = Vec::new();
        let mut cur = from;
        while cur.is_some() {
            out.push(cur);
            if cur == root {
                return (out, true);
            }
            cur = d.dom.get_by_ref(cur).map(|i| i.parent()).unwrap_or_else(Ref::none);
        }
        (out, false)
    };
    let (old_chain, was_in) = chain(&*world(lua)?, old);
    let (new_chain, now_in) = chain(&*world(lua)?, new_parent);
    // Tagged instances in the moved subtree, when it crossed the DataModel's edge.
    let tagged_moved: Vec<(Ref, Vec<String>)> = if was_in != now_in {
        let w = world(lua)?;
        let key = ustr("Tags");
        descendants
            .iter()
            .filter_map(|d| match w.d().dom.get_by_ref(*d)?.properties.get(&key) {
                Some(Variant::Tags(t)) if t.iter().next().is_some() => {
                    Some((*d, t.iter().map(|s| s.to_string()).collect()))
                }
                _ => None,
            })
            .collect()
    } else {
        Vec::new()
    };
    let cs = if tagged_moved.is_empty() {
        None
    } else {
        get_service(lua, "CollectionService", false)?
    };
    // DescendantAdded / DescendantRemoving fire on every ancestor for the
    // moved instance and each of its descendants, as in Roblox. Values are
    // only made for ancestors someone listens to (maps move thousands).
    let mut values: HashMap<Ref, Value> = HashMap::new();
    let mut value_of = |d: Ref| -> mlua::Result<Value> {
        if let Some(v) = values.get(&d) {
            return Ok(v.clone());
        }
        let v = inst_value(lua, d)?;
        values.insert(d, v.clone());
        Ok(v)
    };
    // Only ancestors with a connection or waiter on that very event: `game`
    // always has some (engine domains), and a 20k-part model made 20k
    // DescendantRemoving fires there for nobody.
    let listening = |chain: &[Ref], event: &str| -> mlua::Result<Vec<Ref>> {
        let w = world(lua)?;
        Ok(chain
            .iter()
            .copied()
            .filter(|a| w.listening.contains(a) && hears(lua, *a, event))
            .collect())
    };
    let old_listen = if removing { listening(&old_chain, "DescendantRemoving")? } else { Vec::new() };
    let new_listen = listening(&new_chain, "DescendantAdded")?;
    let mut fires: Vec<(Ref, &'static str, Value)> = Vec::new();
    for a in &old_listen {
        for d in &descendants {
            fires.push((*a, "DescendantRemoving", value_of(*d)?));
        }
    }
    let mut add_fires: Vec<(Ref, &'static str, Value)> = Vec::new();
    for a in &new_listen {
        for d in &descendants {
            add_fires.push((*a, "DescendantAdded", value_of(*d)?));
        }
    }
    let mut tag_fires: Vec<(Ref, String, Value)> = Vec::new();
    if let Some(cs) = cs {
        let ev = if now_in { "TagAdded:" } else { "TagRemoved:" };
        for (d, tags) in &tagged_moved {
            for t in tags {
                tag_fires.push((cs, format!("{ev}{t}"), value_of(*d)?));
            }
        }
    }
    // Class watches (`class_signals`): DescendantRemoving / Added on game
    // for the instances of the watched classes only.
    let mut watch_out: Vec<(Ref, String, Value)> = Vec::new();
    let mut watch_in: Vec<(Ref, String, Value)> = Vec::new();
    let watched = !world(lua)?.class_watches.is_empty();
    if watched && (was_in || now_in) {
        let root = world(lua)?.d().dom.root_ref();
        for d in &descendants {
            let hits = class_watch_hits(&mut *world(lua)?, *d);
            for i in hits {
                if was_in {
                    watch_out.push((root, format!("ClassRemoving:{i}"), value_of(*d)?));
                }
                if now_in {
                    watch_in.push((root, format!("ClassAdded:{i}"), value_of(*d)?));
                }
            }
        }
    }
    // AncestryChanged runs children first, with siblings in tree order.
    // Skip the traversal entirely when the subtree has no listeners.
    let ancestry = {
        let w = world(lua)?;
        if descendants.iter().any(|d| w.listening.contains(d) && hears(lua, *d, "AncestryChanged")) {
            let mut targets = Vec::new();
            let mut stack = vec![(r, false)];
            while let Some((d, visited)) = stack.pop() {
                if visited {
                    if w.listening.contains(&d) && hears(lua, d, "AncestryChanged") {
                        targets.push(d);
                    }
                } else {
                    stack.push((d, true));
                    if let Some(i) = w.d().dom.get_by_ref(d) {
                        stack.extend(i.children().iter().rev().map(|&c| (c, false)));
                    }
                }
            }
            targets
        } else {
            Vec::new()
        }
    };
    let (needs_child, needs_property) = {
        let w = world(lua)?;
        (
            !ancestry.is_empty() || w.listening.contains(&old) || w.listening.contains(&new_parent),
            w.item_changed || w.listening.contains(&r),
        )
    };
    let me = if needs_child { value_of(r)? } else { Value::Nil };
    let pname = if needs_property { Value::String(lua.create_string("Parent")?) } else { Value::Nil };
    let parent = if ancestry.is_empty() { Value::Nil } else { inst_value(lua, new_parent)? };
    let mut w = world(lua)?;
    if old.is_some() {
        w.fire(old, "ChildRemoved", vec![me.clone()]);
        for (a, name, v) in fires {
            w.fire(a, name, vec![v]);
        }
        for (a, name, v) in watch_out {
            w.fire(a, &name, vec![v]);
        }
    }
    if new_parent.is_some() {
        w.fire(new_parent, "ChildAdded", vec![me.clone()]);
        for (a, name, v) in add_fires {
            w.fire(a, name, vec![v]);
        }
        for (a, name, v) in watch_in {
            w.fire(a, &name, vec![v]);
        }
    }
    for (cs, name, v) in tag_fires {
        w.fire(cs, &name, vec![v]);
    }
    w.fire(r, "Changed", vec![pname]);
    w.fire(r, "Changed:Parent", vec![]);
    for d in ancestry {
        w.fire(d, "AncestryChanged", vec![me.clone(), parent.clone()]);
    }
    Ok(())
}

/// UICorner's per-corner radii (API dump): top left, top right, bottom
/// left, bottom right.
pub const UICORNER_RADII: [&str; 4] = ["TopLeftRadius", "TopRightRadius", "BottomLeftRadius", "BottomRightRadius"];

pub(crate) fn store_prop(lua: &Lua, r: Ref, name: &str, v: Variant) -> mlua::Result<()> {
    store_prop_key(lua, r, ustr(name), v)
}

/// A replicated Ref whose instance was still in flight when it was copied
/// (`replicate::flush_refs`): both sides arrived from the server, which
/// already posed them. Posing the joint here walked the whole assembly for
/// every weld of a streaming map (a Play load freeze).
pub(crate) fn store_prop_arrived(lua: &Lua, r: Ref, name: &str, v: Variant) -> mlua::Result<()> {
    store_prop_in_world(lua, world(lua)?, r, ustr(name), v, false, true)
}

/// A property set arriving on the live wire: pose it like any other change
/// (the server's part poses are authority), but never re-derive a
/// WeldConstraint's offset from it. Part0, Part1 and Enabled from the wire
/// arrive beside the server's own CFrame0 and State, and Studio's property
/// setters do not rewrite those — only activation does. Re-deriving here
/// replaced the delivered offset with the client's current part frames,
/// which at join are the creation poses: every weld in the world held
/// nothing.
pub(crate) fn store_prop_wire(lua: &Lua, r: Ref, name: &str, v: Variant) -> mlua::Result<()> {
    store_prop_in_world(lua, world(lua)?, r, ustr(name), v, true, true)
}

/// `store_prop` by an interned name.
fn store_prop_key(lua: &Lua, r: Ref, key: rbx_dom_weak::Ustr, v: Variant) -> mlua::Result<()> {
    // Classic gear animates Tool.Grip while held. Keep the grip weld's C1
    // in step; direct edits to RightGrip.C1 remain independently observable.
    let grip = if key.as_str() == "Grip" {
        if let Variant::CFrame(cf) = &v { Some(*cf) } else { None }
    } else { None };
    store_prop_in_world(lua, world(lua)?, r, key, v, true, false)?;
    if let Some(cf) = grip {
        let weld = {
            let w = world(lua)?;
            if w.d().class_of(r).is_some_and(|c| doc::is_a(&c, "Tool")) {
                crate::tool_grip::right_grip_of(w.d(), r)
            } else { None }
        };
        if let Some(weld) = weld {
            store_prop_key(lua, weld, ustr("C1"), Variant::CFrame(cf))?;
        }
    }
    Ok(())
}

/// TEMPORARY DIAGNOSTIC (remove after the cutscene investigation): sampled
/// log of writes to a Camera's CFrame — the writing script, whether the
/// write arrived on the wire, and old->new positions. Distinguishes
/// "the script writes falling values" from "something overwrites the
/// script's value between the write and the next CAMDIAG dump".
fn camwrite_diag(
    lua: &Lua,
    doc: &Document,
    r: Ref,
    old: Option<glam::Vec3>,
    new: glam::Vec3,
    wire: bool,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n % 15 != 0 || n >= 9000 {
        return;
    }
    let writer = running_script(lua)
        .and_then(|sr| doc.dom.get_by_ref(sr))
        .map(|i| i.name.to_string())
        .unwrap_or_else(|| "?".to_string());
    let fmt = |p: glam::Vec3| format!("({:.2},{:.2},{:.2})", p.x, p.y, p.z);
    log::info!(
        "CAMWRITE n={} writer={} wire={} old={} new={}",
        n,
        writer,
        wire,
        old.map(fmt).unwrap_or_else(|| "?".to_string()),
        fmt(new),
    );
    let _ = r;
}

fn store_prop_in_world(
    lua: &Lua,
    mut w: mlua::AppDataRefMut<'_, World>,
    r: Ref,
    key: rbx_dom_weak::Ustr,
    v: Variant,
    pose_joints: bool,
    wire: bool,
) -> mlua::Result<()> {
    let name = key.as_str();
    if name == "Contents" {
        domains::players_chat::loc::bump_contents_gen();
    }
    if name == "CFrame" && w.d().class_of(r).is_some_and(|c| c == "Camera") {
        let old = match w.d().prop_key(r, key) {
            Some(Variant::CFrame(cf)) => Some(Xform::from_cframe(&cf).pos),
            _ => None,
        };
        if let Variant::CFrame(cf) = &v {
            camwrite_diag(lua, w.d(), r, old, Xform::from_cframe(cf).pos, wire);
        }
    }
    // A plugin's change of the edit DataModel goes into ChangeHistoryService
    // (doc_history.rs; Source is the script editor's own undo, as Studio's).
    let before = (w.mode == RunMode::Edit && name != "Source" && w.d().records_change(r))
        .then(|| w.d().dom.get_by_ref(r).map(|i| i.properties.clone()))
        .flatten();
    let old_frame = if w.mode != RunMode::Edit && matches!(name, "C0" | "C1") {
        w.d().prop_key(r, key)
    } else {
        None
    };
    let mut v = v;
    if name == "CanvasPosition" {
        if let Variant::Vector2(cp) = v {
            let is_sf = w.d().class_of(r).is_some_and(|c| c == "ScrollingFrame");
            if is_sf {
                let (cs, acs) = {
                    let d = w.d();
                    let cs = match d.prop(r, "CanvasSize") {
                        Some(Variant::UDim2(u)) => {
                            [u.x.scale, u.x.offset as f32, u.y.scale, u.y.offset as f32]
                        }
                        _ => [0.0, 0.0, 2.0, 0.0],
                    };
                    let acs = rustudio_render::scene::enum_u32(d.prop(r, "AutomaticCanvasSize"))
                        .unwrap_or(0);
                    (cs, acs)
                };
                let clamped = if let Some(b) = w.input.gui_layout.get(&r).copied() {
                    b.canvas_for(cs).or(b.canvas).map(|canvas| {
                        let win = b.window.unwrap_or(b.size);
                        let max_x = (canvas[0] - win[0]).max(0.0);
                        let max_y = (canvas[1] - win[1]).max(0.0);
                        rbx_dom_weak::types::Vector2::new(
                            cp.x.clamp(0.0, max_x),
                            cp.y.clamp(0.0, max_y),
                        )
                    })
                } else {
                    let ab = ext::abs_now(&mut w, r);
                    if ab.size[0] > 0.0 || ab.size[1] > 0.0 {
                        let nx = if acs & 1 != 0 {
                            cp.x.max(0.0)
                        } else {
                            let max_x = ((cs[0] * ab.size[0] + cs[1]).max(ab.size[0]) - ab.size[0]).max(0.0);
                            cp.x.clamp(0.0, max_x)
                        };
                        let ny = if acs & 2 != 0 {
                            cp.y.max(0.0)
                        } else {
                            let max_y = ((cs[2] * ab.size[1] + cs[3]).max(ab.size[1]) - ab.size[1]).max(0.0);
                            cp.y.clamp(0.0, max_y)
                        };
                        Some(rbx_dom_weak::types::Vector2::new(nx, ny))
                    } else {
                        None
                    }
                };
                if let Some(c) = clamped {
                    v = Variant::Vector2(c);
                }
            }
        }
    }
    let weld_old_enabled = (name == "Enabled" && w.d().class_of(r).is_some_and(|c| c == "WeldConstraint"))
        .then(|| rustudio_core::body::joint_enabled(w.d(), r));
    let weld_old_end = (matches!(name, "Part0" | "Part1") && w.d().class_of(r).is_some_and(|c| c == "WeldConstraint"))
        .then(|| w.d().prop(r, name));
    let (changed, cleared_ref_key) = {
        let Some(inst) = w.dm().dom.get_by_ref_mut(r) else {
            return Err(rt_err("the Instance no longer exists"));
        };
        let mut cleared_ref_key: Option<rbx_dom_weak::Ustr> = None;
        let (old, unset) = if inst.class == "WeldConstraint"
            && matches!(name, "Part0" | "Part1")
            && weld_old_end.as_ref().is_some_and(|was| was.as_ref() == Some(&v))
        {
            // Studio's Part0/Part1 setters return immediately when assigned
            // the same part (`if (result != a2)`): do not shadow or strip
            // Part0Internal/Part1Internal on a no-op write.
            (Some(v.clone()), false)
        } else {
            let old = inst.properties.insert(key, v.clone());
            let unset = old.is_none();
            if inst.class == "WeldConstraint" {
                match (name, &v) {
                    ("Enabled", Variant::Bool(b)) => {
                        // Keep State bit 0 in step with Enabled so `joint_enabled`
                        // (which gives canonical State precedence) sees the write
                        // immediately in `weld_rejoined` and Play Solo replication.
                        if let Some(Variant::Int32(s)) = inst.properties.get_mut(&ustr("State")) {
                            *s = (*s & !1) | i32::from(*b);
                        }
                    }
                    ("State", _) => {
                        inst.properties.remove(&ustr("Enabled"));
                    }
                    ("Part0", _) => {
                        let k = ustr("Part0Internal");
                        if inst.properties.remove(&k).is_some() {
                            cleared_ref_key = Some(k);
                        }
                    }
                    ("Part1", _) => {
                        let k = ustr("Part1Internal");
                        if inst.properties.remove(&k).is_some() {
                            cleared_ref_key = Some(k);
                        }
                    }
                    ("Part0Internal", _) => {
                        let k = ustr("Part0");
                        if inst.properties.remove(&k).is_some() {
                            cleared_ref_key = Some(k);
                        }
                    }
                    ("Part1Internal", _) => {
                        let k = ustr("Part1");
                        if inst.properties.remove(&k).is_some() {
                            cleared_ref_key = Some(k);
                        }
                    }
                    _ => {}
                }
            }
            (old, unset)
        };
        if let Some((twin, tv)) = doc::screen_insets_twin(inst.class.as_str(), name, &v) {
            inst.properties.insert(ustr(twin), tv);
        }
        // A legacy asset id and its Content twin are one property in Roblox
        // (Texture / TextureContent …): keep the twin in step, or readers that
        // take the twin first see a stale value or the class default (every
        // Place A Vfx emitter, made with Instance.new and then given Texture, drew
        // the default sparkle from TextureContent's default).
        if let Some(twin) = doc::content_twin(name) {
            let uri = rustudio_render::scene::content_string(Some(v.clone())).unwrap_or_default();
            let c = if uri.is_empty() {
                rbx_dom_weak::types::Content::none()
            } else {
                rbx_dom_weak::types::Content::from_uri(uri)
            };
            inst.properties.insert(ustr(twin), Variant::Content(c));
        } else if name.ends_with("Content") {
            for legacy in doc::content_legacy_names(name) {
                inst.properties.remove(&ustr(legacy));
            }
        }
        let changed = if let (Some(was), Variant::Bool(now)) = (weld_old_enabled, &v) {
            (was != *now, false)
        } else if let Some(was) = weld_old_end {
            (was.as_ref() != Some(&v), was.is_none())
        } else {
            (old.as_ref() != Some(&v), unset)
        };
        (changed, cleared_ref_key)
    };
    let target = match &v {
        Variant::Ref(target) if target.is_some() => Some(*target),
        _ => None,
    };
    set_prop_ref_edge(&mut w, r, key, target);
    if let Some(cleared) = cleared_ref_key {
        set_prop_ref_edge(&mut w, r, cleared, None);
    }
    // A property never set reads its default: writing that same value
    // changes nothing and fires nothing (Studio: Anchored = false on a new
    // Part fires no Changed, captures/misc2.txt).
    let changed = match changed {
        (true, true) => {
            let d = w.d();
            let class = d.class_of(r);
            let dflt = class.and_then(|c| doc::studio_default(c.as_str(), name).or_else(|| {
                let db = doc::db();
                db.classes.get(c.as_str()).and_then(|cd| db.find_default_property(cd, name).cloned())
            }));
            dflt.as_ref() != Some(&v)
        }
        (c, _) => c,
    };
    if let Some(before) = before {
        note_prop_changes(&mut w, r, &before);
    }
    if changed {
        w.dm().mark_prop(r, key);
        // (The record only when a peer takes it: no name copied per write
        // on a client or in Edit.)
        if w.side == Side::Server && w.has_peer {
            w.record(RepOp::Prop(r, name.to_string()));
        }
        // Weld replication evidence for the report: what the wire delivered
        // (state_int32 says whether State decoded as an Int32, which is the
        // type the offset's active bit reads) and what the pose walk did
        // with it.
        if w.d().class_of(r).is_some_and(|c| c == "WeldConstraint") {
            match name {
                "State" => {
                    rustudio_core::bench::add("weld_set_state", 1.0, 1);
                    if matches!(&v, Variant::Int32(_)) {
                        rustudio_core::bench::add("weld_state_int32", 1.0, 1);
                    }
                }
                "CFrame0" => rustudio_core::bench::add("weld_set_cframe0", 1.0, 1),
                "Part0" | "Part1" | "Part0Internal" | "Part1Internal" => {
                    rustudio_core::bench::add("weld_set_endpoints", 1.0, 1);
                }
                "Enabled" => rustudio_core::bench::add("weld_set_enabled", 1.0, 1),
                _ => {}
            }
        }
        // Script sets only: a wire set must not re-derive the offset (see
        // `store_prop_wire`).
        if !wire && matches!(name, "Part0" | "Part1" | "Enabled") && w.d().class_of(r).is_some_and(|c| c == "WeldConstraint") {
            weld_rejoined(&mut w, r);
        }
        // Replicate local edits to client-created RightGrip welds over ID_DATA.
        if w.mode == RunMode::Client && !wire && w.replicated_right_grips.contains(&r) {
            let prop = match (name, &v) {
                ("C0", Variant::CFrame(cf))
                    if !matches!(&old_frame, Some(Variant::CFrame(prev)) if cframe_nearly_eq(*prev, *cf)) =>
                {
                    Some(RightGripProp::C0(*cf))
                }
                ("C1", Variant::CFrame(cf))
                    if !matches!(&old_frame, Some(Variant::CFrame(prev)) if cframe_nearly_eq(*prev, *cf)) =>
                {
                    Some(RightGripProp::C1(*cf))
                }
                ("Part0", Variant::Ref(p)) => Some(RightGripProp::Part0(*p)),
                ("Part1", Variant::Ref(p)) => Some(RightGripProp::Part1(*p)),
                ("Enabled", Variant::Bool(b)) => Some(RightGripProp::Enabled(*b)),
                _ => None,
            };
            if let Some(prop) = prop {
                w.outbox.push(RemoteMsg {
                    inst: r,
                    kind: RemoteKind::RightGripProp(prop),
                    args: Vec::new(),
                });
            }
        }
        if pose_joints
            && w.mode != RunMode::Edit
            && matches!(
                name,
                "Anchored" | "C0" | "C1" | "Enabled" | "Part0" | "Part1" | "CFrame0" | "State" | "Part0Internal" | "Part1Internal"
            )
            && w.d().class_of(r).is_some_and(|class| joint_pose_property(class.as_str(), name))
        {
            let moves = domains::world::part::joint_property_moves(w.d(), r, name, old_frame.as_ref());
            if w.d().class_of(r).is_some_and(|c| c == "WeldConstraint") {
                rustudio_core::bench::add("weld_pose_writes", moves.len() as f64, 1);
            }
            apply_assembly_pose(&mut w, moves);
        }
        // (Physics sees the change through the document's marks.)
        // A part's Size changes its mass: Studio fires Changed for Size,
        // then AssemblyMass, then Mass (checks/plugins/services/captures/
        // misc2.txt `part.size.changed`).
        let class = if name == "Size" || name == "Value" { w.d().class_of(r) } else { None };
        let mass_changed = name == "Size" && class.is_some_and(|c| doc::is_a(&c, "BasePart"));
        // Nobody listening to this instance or to game.ItemChanged
        // (services' on_fire), telemetry off: both fires below would do nothing.
        if !w.listening.contains(&r) && !w.item_changed && !rustudio_core::telemetry::on() {
            return Ok(());
        }
        let want_suffixed = rustudio_core::telemetry::on() || w.hears_suffixed(r, "Changed:", name);
        // Changed's argument: the property name, or a ValueBase's new value.
        let value_changed = name == "Value" && class.is_some_and(|c| doc::is_a(&c, "ValueBase"));
        let want_changed = w.item_changed || rustudio_core::telemetry::on() || w.hears(r, "Changed");
        drop(w);
        let pname = if want_changed {
            if value_changed {
                Some(variant_to_lua(lua, &v, None)?)
            } else {
                Some(Value::String(lua.create_string(name)?))
            }
        } else {
            None
        };
        let mut w = world(lua)?;
        if let Some(pname) = pname {
            w.fire(r, "Changed", vec![pname]);
        }
        if want_suffixed {
            w.fire(r, &format!("Changed:{name}"), vec![]);
        }
        if mass_changed {
            for k in ["AssemblyMass", "Mass"] {
                if want_changed {
                    w.fire(r, "Changed", vec![Value::String(lua.create_string(k)?)]);
                }
                if rustudio_core::telemetry::on() || w.hears_suffixed(r, "Changed:", k) {
                    w.fire(r, &format!("Changed:{k}"), vec![]);
                }
            }
        }
    }
    Ok(())
}

/// Changed(key) and Changed:key on `r` for a property set through another
/// (Position through CFrame), made only when something could hear them:
/// a connection on `r`, game.ItemChanged, or telemetry.
fn fire_changed(lua: &Lua, r: Ref, key: &str) -> mlua::Result<()> {
    let (want_changed, want_suffixed) = {
        let w = world(lua)?;
        if !w.listening.contains(&r) && !w.item_changed && !rustudio_core::telemetry::on() {
            return Ok(());
        }
        (
            w.item_changed || rustudio_core::telemetry::on() || w.hears(r, "Changed"),
            rustudio_core::telemetry::on() || w.hears_suffixed(r, "Changed:", key),
        )
    };
    let pname = if want_changed {
        Some(Value::String(lua.create_string(key)?))
    } else {
        None
    };
    let mut w = world(lua)?;
    if let Some(pname) = pname {
        w.fire(r, "Changed", vec![pname]);
    }
    if want_suffixed {
        w.fire(r, &format!("Changed:{key}"), vec![]);
    }
    Ok(())
}

/// After a script moved part `r` from `before` (CFrame, PivotTo): the rest
/// of its assembly moves with it at once, keeping its offsets, as in
/// Studio, where a read of a welded part right after the write already
/// sees it moved (an FPS view model sets its AnimBase from the camera,
/// then reads the Grip and AimPart it carries to aim down the sights; a
/// read a frame stale left the sights half way). The offsets are the
/// parts' current ones: a Motor6D.Transform set since the last step
/// isn't in them yet (Studio's neither). Play / Run only; parts outside
/// Workspace aren't joined (Studio leaves them where they are).
fn carry_assembly(lua: &Lua, r: Ref, before: Option<Xform>) -> mlua::Result<()> {
    let Some(before) = before else { return Ok(()) };
    let mut w = world(lua)?;
    if w.mode == RunMode::Edit {
        return Ok(());
    }
    let moves = {
        let d = w.d();
        let after = match d.prop(r, "CFrame") {
            Some(Variant::CFrame(cf)) => Xform::from_cframe(&cf),
            _ => return Ok(()),
        };
        if after == before {
            return Ok(());
        }
        let carried = domains::world::part::with_graph(d, |g| g.carried_by_move(d, r));
        if carried.is_empty() {
            return Ok(());
        }
        let delta = cf_mul(&after, &cf_inv(&before));
        let moves: Vec<(Ref, Xform)> = carried
            .into_iter()
            .filter_map(|q| match d.prop(q, "CFrame") {
                Some(Variant::CFrame(cf)) => Some((
                    q,
                    cf_mul(&delta, &Xform::from_cframe(&cf)).orthonormalized(),
                )),
                _ => None,
            })
            .collect();
        moves
    };
    apply_assembly_pose(&mut w, moves);
    Ok(())
}

fn apply_assembly_pose(w: &mut World, moves: Vec<(Ref, Xform)>) {
    static CFRAME: std::sync::LazyLock<rbx_dom_weak::Ustr> = std::sync::LazyLock::new(|| ustr("CFrame"));
    for (q, pose) in moves {
        let v = Variant::CFrame(pose.to_cframe());
        if !store_in_place(w, q, *CFRAME, &v) {
            if let Some(i) = w.dm().dom.get_by_ref_mut(q) {
                i.properties.insert(*CFRAME, v);
            }
            w.dm().mark_prop(q, *CFRAME);
            if w.side == Side::Server && w.has_peer {
                w.record(RepOp::Prop(q, "CFrame".to_string()));
            }
        }
    }
}

/// The change history's record of a script's property write: every
/// property of `r` that differs from `before` (the written one and its
/// twins).
pub(crate) fn note_prop_changes(w: &mut World, r: Ref, before: &rbx_dom_weak::PropMap) {
    let Some(inst) = w.d().dom.get_by_ref(r) else { return };
    let mut changes = Vec::new();
    for (k, nv) in inst.properties.iter() {
        if before.get(k) != Some(nv) {
            changes.push(doc::Change::Prop { r, name: *k, old: before.get(k).cloned(), new: Some(nv.clone()) });
        }
    }
    for (k, ov) in before.iter() {
        if !inst.properties.contains_key(k) {
            changes.push(doc::Change::Prop { r, name: *k, old: Some(ov.clone()), new: None });
        }
    }
    for c in changes {
        w.dm().note_script_change(c);
    }
}

/// A script's write of one property the runtime makes directly (Tags…),
/// `old` its value before: into the change history as `store_prop` does.
pub(crate) fn note_script_prop(w: &mut World, r: Ref, key: rbx_dom_weak::Ustr, old: Option<Variant>) {
    if w.mode != RunMode::Edit || !w.d().records_change(r) {
        return;
    }
    let new = w.d().dom.get_by_ref(r).and_then(|i| i.properties.get(&key).cloned());
    if new != old {
        w.dm().note_script_change(doc::Change::Prop { r, name: key, old, new });
    }
}

/// Sets or clears one attribute on `r`, preserving all other attributes,
/// firing `AttributeChanged` / `AttributeChanged:{name}`, and recording a
/// per-attribute replication op on the server.
fn set_attr(lua: &Lua, r: Ref, name: &str, var: Option<Variant>) -> mlua::Result<()> {
    let mut w = world(lua)?;
    let key = ustr("Attributes");
    let old_prop = {
        let Some(inst) = w.dm().dom.get_by_ref_mut(r) else {
            return Err(rt_err("the Instance no longer exists"));
        };
        let empty = Attributes::new();
        let old = match inst.properties.get(&key) {
            Some(Variant::Attributes(a)) => a,
            _ => &empty,
        };
        // The value it already has: nothing changes and nothing fires
        // (Roblox fires AttributeChanged only on a change).
        if old.get(name) == var.as_ref() {
            return Ok(());
        }
        // Rebuild without the key, then add the new value (nil clears it).
        let mut attrs = Attributes::new();
        for (k, v) in old.iter() {
            if k.as_str() != name {
                attrs.insert(k.clone(), v.clone());
            }
        }
        if let Some(var) = var {
            attrs.insert(name.to_string(), var);
        }
        inst.properties.insert(key, Variant::Attributes(attrs))
    };
    note_script_prop(&mut w, r, key, old_prop);
    w.dm().mark_prop(r, key);
    w.record(RepOp::Attr(r, name.to_string()));
    if !w.listening.contains(&r) && !rustudio_core::telemetry::on() {
        return Ok(());
    }
    let want_attr = rustudio_core::telemetry::on() || w.hears(r, "AttributeChanged");
    let want_suffixed = rustudio_core::telemetry::on() || w.hears_suffixed(r, "AttributeChanged:", name);
    drop(w);
    let an = if want_attr {
        Some(Value::String(lua.create_string(name)?))
    } else {
        None
    };
    let mut w = world(lua)?;
    if let Some(an) = an {
        w.fire(r, "AttributeChanged", vec![an]);
    }
    if want_suffixed {
        w.fire(r, &format!("AttributeChanged:{name}"), vec![]);
    }
    Ok(())
}

pub(crate) fn set_callback(lua: &Lua, r: Ref, key: &str, value: Value) -> mlua::Result<()> {
    let ident = security::current(lua);
    let mut c = cache(lua)?;
    match value {
        Value::Function(f) => {
            c.callbacks.insert((r, key.to_string()), (f, ident));
        }
        _ => {
            c.callbacks.retain(|k, _| !(k.0 == r && k.1 == key));
        }
    }
    Ok(())
}

fn newindex(lua: &Lua, r: Ref, key: &str, value: Value) -> mlua::Result<()> {
    let (class_u, _) = inst_class(lua, r)?;
    newindex_routed(lua, r, key, value, class_u, routes::route(class_u, key, -1))
}

/// `inst.key = value` with the member's route (runtime_routes.rs): only
/// the domains that can take the write are asked.
fn newindex_routed(
    lua: &Lua,
    r: Ref,
    key: &str,
    value: Value,
    class_u: rbx_dom_weak::Ustr,
    rt: routes::Route,
) -> mlua::Result<()> {
    let class: &str = class_u.as_str();
    rustudio_core::telemetry::touch(class, key);
    // UICorner's per-corner radii are stored like any property (Foundation's
    // StyleSheets round with them: `.radius-circle ::UICorner` sets all four
    // to $RadiusCircle); CornerRadius sets all four (estimate: the API dump
    // has it NotReplicated beside them, an alias).
    if class == "UICorner" && (UICORNER_RADII.contains(&key) || key == "CornerRadius") {
        let x = opt_ud::<LUDim>(&value).ok_or_else(|| bad_assign(key, "UDim", &value))?;
        let u = Variant::UDim(UDim::new(x.scale, x.offset));
        let keys: &[&str] = if key == "CornerRadius" { &["CornerRadius", "TopLeftRadius", "TopRightRadius", "BottomLeftRadius", "BottomRightRadius"] } else { std::slice::from_ref(&key) };
        for k in keys {
            store_prop(lua, r, k, u.clone())?;
            fire_changed(lua, r, k)?;
        }
        return Ok(());
    }
    if (rt.ni_domains != 0 || domains::route_check_on())
        && domains::newindex_masked(lua, r, class, key, &value, rt.ni_domains)?
    {
        return Ok(());
    }
    if (rt.ni_ext || domains::route_check_on()) && ext::newindex(lua, r, class, key, &value)? {
        if !rt.ni_ext {
            eprintln!("ROUTE MISS ext takes {class}.{key} =");
        }
        return Ok(());
    }
    // Workspace.DistributedGameTime: Studio's setter coerces what is not a
    // number to 0 ("x" and true read back 0) where a plain double property
    // rejects the assignment, and the value lives in World::dgt, which the
    // frame step overwrites each frame -- a plain store reads back the
    // step's value, not the write's. Nil falls through to the generic
    // path (which rejects it, as a double must). Changed fires from
    // store_prop.
    if class == "Workspace" && key == "DistributedGameTime" && !value.is_nil() {
        let x = match &value {
            Value::Number(n) => *n,
            Value::Integer(n) => *n as f64,
            Value::String(s) => s
                .to_str()
                .ok()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .unwrap_or(0.0),
            _ => 0.0,
        };
        world(lua)?.dgt = x;
        store_prop(lua, r, "DistributedGameTime", Variant::Float64(x))?;
        return Ok(());
    }
    // The old FontSize enum ("Size28", Enum.FontSize.Size28) is TextSize in
    // Roblox: setting one sets the other.
    if key == "FontSize" && matches!(class, "TextLabel" | "TextButton" | "TextBox") {
        let name = match &value {
            Value::String(s) => s.to_str()?.to_string(),
            v => opt_ud::<LEnumItem>(v)
                .map(|e| e.name)
                .ok_or_else(|| bad_assign("FontSize", "EnumItem", v))?,
        };
        let px = name
            .strip_prefix("Size")
            .and_then(|n| n.parse::<f64>().ok())
            .ok_or_else(|| rt_err(&format!("Invalid value \"{name}\" for enum FontSize")))?;
        return newindex(lua, r, "TextSize", Value::Number(px));
    }
    // Player.Character = model (a server script, Play): Roblox treats it as
    // a spawn — the old character's CharacterRemoving, then it goes, Changed,
    // CharacterAdded for the new one on both sides, the camera and the
    // controller on it (play.rs `adopt_character` does the rest from
    // `character_set`; the property replicates with the client's
    // CharacterAdded there, so the model's LocalScripts start after it as
    // after a spawn). The write of a model that is already the character
    // changes nothing, as in Roblox.
    if key == "Character" && class == "Player" {
        let m = match &value {
            Value::Nil => Ref::none(),
            v => opt_inst(v).ok_or_else(|| bad_assign("Character", "Instance", v))?,
        };
        let (play_server, old) = {
            let w = world(lua)?;
            let old = match w.d().prop(r, "Character") {
                Some(Variant::Ref(o)) if o.is_some() && w.d().exists(o) => o,
                _ => Ref::none(),
            };
            (w.mode != RunMode::Edit && w.side == Side::Server, old)
        };
        if play_server {
            if old == m {
                return Ok(());
            }
            let old_v = inst_value(lua, old)?;
            let pname = Value::String(lua.create_string("Character")?);
            let mut w = world(lua)?;
            if let Some(i) = w.dm().dom.get_by_ref_mut(r) {
                i.properties.insert(ustr("Character"), Variant::Ref(m));
            }
            w.dm().mark_prop(r, ustr("Character"));
            if old.is_some() {
                w.fire(r, "CharacterRemoving", vec![old_v]);
            }
            w.fire(r, "Changed", vec![pname]);
            w.fire(r, "Changed:Character", vec![]);
            w.character_set.push((r, m));
            return Ok(());
        }
    }
    if matches!(rt.disp, Disp::Callback) {
        return set_callback(lua, r, key, value);
    }
    match key {
        "Name" => {
            let s = match &value {
                Value::String(s) => lua_text(s),
                // Both backends can represent integral Luau numbers as
                // Value::Integer. They must follow the same coercion as Number.
                Value::Integer(n) => n.to_string(),
                Value::Number(n) => n.to_string(),
                _ => return Err(bad_assign("Name", "string", &value)),
            };
            let pname = Value::String(lua.create_string("Name")?);
            let mut w = world(lua)?;
            let rec = w.mode == RunMode::Edit && w.d().records_change(r);
            if let Some(i) = w.dm().dom.get_by_ref_mut(r) {
                let old = std::mem::replace(&mut i.name, s.clone());
                if rec && old != s {
                    w.dm().note_script_change(doc::Change::Name { r, old, new: s });
                }
            }
            w.dm().mark_prop(r, ustr("Name"));
            w.fire(r, "Changed", vec![pname]);
            w.fire(r, "Changed:Name", vec![]);
            w.record(RepOp::Name(r));
            return Ok(());
        }
        "Parent" => {
            let p = match &value {
                Value::Nil => Ref::none(),
                // Luau's argument error at the assigning line.
                v => opt_inst(v).ok_or_else(|| {
                    crate::cmeta::located(format!(
                        "invalid argument #3 (Instance expected, got {})",
                        crate::cmeta::type_name(v)
                    ))
                })?,
            };
            return set_parent(lua, r, p);
        }
        "ClassName" => {
            return Err(rt_err(
                "Unable to assign property ClassName. Property is read only",
            ))
        }
        "OnInvoke" | "OnServerInvoke" | "OnClientInvoke" => {
            return set_callback(lua, r, key, value)
        }
        // Script.Enabled is Disabled turned round: places save Disabled, and
        // that is what decides whether it runs. Place B Newer's
        // MusicSystemInitializer parents ModernMusicGui and then sets its
        // Handler's Enabled (saved Disabled); rustudio kept that in a stub
        // and the Handler never ran.
        "Enabled" if matches!(class, "Script" | "LocalScript") => {
            let on = !matches!(value, Value::Nil | Value::Boolean(false));
            store_prop(lua, r, "Disabled", Variant::Bool(!on))?;
            if !on {
                stop_script(lua, r);
            }
            {
                let mut w = world(lua)?;
                if let Some(i) = w.dm().dom.get_by_ref_mut(r) {
                    i.properties.remove(&ustr("Enabled"));
                }
                w.fire(r, "Changed", vec![Value::String(lua.create_string("Enabled")?)]);
                w.fire(r, "Changed:Enabled", vec![]);
            }
            if on {
                start_if_enabled(lua, r)?;
            }
            return Ok(());
        }
        _ => {}
    }
    // Attachment world placement: stored as CFrame relative to the part (or
    // as given while it isn't on a part, like Roblox).
    if rt.set_attachment && key == "Position" {
        // (Only its own frame's turn is kept: the part's frame isn't needed.)
        let v = opt_ud::<LVector3>(&value).ok_or_else(|| bad_assign(key, "Vector3", &value))?.0;
        let rot = match world(lua)?.d().prop(r, "CFrame") {
            Some(Variant::CFrame(cf)) => Xform::from_cframe(&cf).rot,
            _ => glam::Mat3::IDENTITY,
        };
        store_prop(lua, r, "CFrame", Variant::CFrame(Xform { pos: v, rot }.to_cframe()))?;
        return fire_changed(lua, r, key);
    }
    if rt.set_attachment {
        let (local, part) = attachment_frames(lua, r)?;
        let worldf = compose(&part, &local);
        let new_local = match key {
            "WorldCFrame" => {
                let cf =
                    opt_ud::<LCFrame>(&value).ok_or_else(|| bad_assign(key, "CFrame", &value))?;
                compose(&part.inverse(), &cf.0)
            }
            _ => {
                let v = opt_ud::<LVector3>(&value)
                    .ok_or_else(|| bad_assign(key, "Vector3", &value))?
                    .0;
                match key {
                    "WorldPosition" => compose(
                        &part.inverse(),
                        &Xform {
                            pos: v,
                            rot: worldf.rot,
                        },
                    ),
                    "WorldOrientation" => {
                        compose(&part.inverse(), &Xform::from_orientation_deg(worldf.pos, v))
                    }
                    "Position" => Xform {
                        pos: v,
                        rot: local.rot,
                    },
                    // Axis / SecondaryAxis turn the attachment (Studio 0.747,
                    // checks/humanoid-physics/measure/attachment-axis.md):
                    // Axis becomes the X axis, the old secondary axis is
                    // made perpendicular to it (the old Z axis kept when
                    // they are parallel); SecondaryAxis keeps X and takes
                    // its part perpendicular to X (ignored when parallel);
                    // Z = X × Y. A zero vector changes nothing. They were
                    // read as an Orientation here, so a PrismaticConstraint
                    // a script aimed with Axis = (0, 1, 0) slid along X.
                    "Axis" | "WorldAxis" | "SecondaryAxis" | "WorldSecondaryAxis" => {
                        let world_key = key.starts_with("World");
                        let v = if world_key { part.rot.transpose() * v } else { v };
                        let (x0, y0, z0) = (local.rot.x_axis, local.rot.y_axis, local.rot.z_axis);
                        let rot = if v.length_squared() < 1e-12 {
                            local.rot
                        } else if key.ends_with("SecondaryAxis") {
                            let y = v - x0 * v.dot(x0);
                            if y.length_squared() < 1e-10 {
                                local.rot
                            } else {
                                let y = y.normalize();
                                glam::Mat3::from_cols(x0, y, x0.cross(y))
                            }
                        } else {
                            let x = v.normalize();
                            let y = y0 - x * y0.dot(x);
                            let y = if y.length_squared() < 1e-10 { z0.cross(x) } else { y };
                            let y = y.normalize();
                            glam::Mat3::from_cols(x, y, x.cross(y))
                        };
                        Xform { pos: local.pos, rot }
                    }
                    _ => Xform::from_orientation_deg(local.pos, v),
                }
            }
        };
        store_prop(lua, r, "CFrame", Variant::CFrame(new_local.to_cframe()))?;
        return fire_changed(lua, r, key);
    }
    if rt.set_part {
        match key {
            "Position" | "Orientation" | "Rotation" => {
                let v =
                    opt_ud::<LVector3>(&value).ok_or_else(|| bad_assign(key, "Vector3", &value))?;
                let xf = part_xform(lua, r)?;
                let nx = if key == "Position" {
                    Xform {
                        pos: v.0,
                        rot: xf.rot,
                    }
                } else {
                    Xform::from_orientation_deg(xf.pos, v.0)
                };
                store_prop(lua, r, "CFrame", Variant::CFrame(nx.to_cframe()))?;
                return fire_changed(lua, r, key);
            }
            "BrickColor" => {
                let b = opt_ud::<LBrickColor>(&value)
                    .ok_or_else(|| bad_assign(key, "BrickColor", &value))?;
                return store_prop(lua, r, "Color", Variant::Color3uint8(b.0.to_color3uint8()));
            }
            "AssemblyLinearVelocity" | "Velocity" => {
                let v =
                    opt_ud::<LVector3>(&value).ok_or_else(|| bad_assign(key, "Vector3", &value))?;
                let mut w = world(lua)?;
                w.velocities.insert(r, v.0);
                w.velocity_requests.push((r, v.0));
                return Ok(());
            }
            _ => {}
        }
    }
    let Some(info) = rt.set else {
        if let Some(cap) = capitalized(key)
            .filter(|c| prop_desc(class, c).is_some() || c == "Parent" || c == "Name")
        {
            return newindex(lua, r, &cap, value);
        }
        if stubs::assign(lua, r, class, key, &value)? {
            return Ok(());
        }
        crate::lua_bridge::gap(lua, "missing", class, key);
        let full = world(lua)?.full_name(r);
        return Err(rt_err(format!(
            "{key} is not a valid member of {class} \"{full}\""
        )));
    };
    let canon = info.canon.as_str();
    if info.read_only {
        // Properties that are only NotScriptable (Scriptability::None, not
        // PropertyTag::ReadOnly — e.g. TextBox.OverlayNativeInput used by
        // CoreScripts' ReportAbuse page) are writable by RobloxScript.
        let core_ok = security::current(lua) >= security::CORE && {
            let db = doc::db();
            db.classes
                .get(class)
                .and_then(|c| db.superclasses_iter(c).find_map(|cls| cls.properties.get(canon)))
                .is_some_and(|p| {
                    !p.tags.contains(&PropertyTag::ReadOnly)
                        && matches!(p.scriptability, Scriptability::None)
                })
        };
        if !core_ok {
            return Err(rt_err(format!(
                "Unable to assign property {key}. Property is read only"
            )));
        }
    }
    if !info.acts {
        crate::lua_bridge::plain_write(lua, class, canon);
    }
    let Some((ty, enum_name)) = info.ty else {
        return Err(rt_err(format!("Unable to assign property {key}")));
    };
    // (Only a Color3 conversion looks at what is stored now.)
    let existing = if matches!(ty, VariantType::Color3 | VariantType::Color3uint8) {
        world(lua)?.d().prop_key(r, info.canon)
    } else {
        None
    };
    let mut v = if class == "Workspace" && canon == "DistributedGameTime" && !value.is_nil() {
        // DistributedGameTime's setter coerces what is not a number to 0
        // (measured: "x" and true both read back 0), where a plain double
        // property rejects the assignment.
        Variant::Float64(match &value {
            Value::Number(n) => *n,
            Value::Integer(n) => *n as f64,
            Value::String(s) => s
                .to_str()
                .ok()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .unwrap_or(0.0),
            _ => 0.0,
        })
    } else {
        lua_to_variant(key, &value, ty, enum_name, existing.as_ref())?
    };
    // ProximityPromptService's indicator setter clamps to [0, 64]. The
    // full-prompt cap deliberately keeps the raw integer.
    clamp_prompt_service_write(class, canon, &mut v);
    // Studio's own setters clamp these (mech::setter_clamp, with addresses).
    if let Variant::Float32(f) = v {
        if let Some(c) = mech::setter_clamp(class, canon, f) {
            v = Variant::Float32(c);
        }
    }
    // A write to either zoom limit is bounded by the other limit.
    if let (Some(opposite), Variant::Float32(distance)) = (camera_zoom_opposite(class, canon), &v) {
        let w = world(lua)?;
        if let Some(bound) = rustudio_render::scene::f32_of(w.d().prop(r, opposite)) {
            v = Variant::Float32(if canon == "CameraMinZoomDistance" {
                distance.min(bound)
            } else {
                distance.max(bound)
            });
        }
    }
    if class == "Humanoid" && canon == "Health" {
        let max = match world(lua)?.d().prop(r, "MaxHealth") {
            Some(Variant::Float32(m)) => m,
            _ => 100.0,
        };
        let old = match existing {
            Some(Variant::Float32(h)) => h,
            _ => 100.0,
        };
        let new = match v {
            Variant::Float32(h) => h.clamp(0.0, max),
            _ => old,
        };
        store_prop(lua, r, canon, Variant::Float32(new))?;
        let mut w = world(lua)?;
        if new <= 0.0 {
            maybe_mark_core_character_reset(lua, &mut w, r, true);
        }
        w.fire(r, "HealthChanged", vec![Value::Number(new as f64)]);
        if new <= 0.0 && old > 0.0 {
            w.fire(r, "Died", vec![]);
            w.died.push(r);
        }
        return Ok(());
    }
    // MaxHealth lowered under Health: Health follows it (Roblox keeps
    // Health within [0, MaxHealth], HealthChanged fires for the cut).
    if class == "Humanoid" && canon == "MaxHealth" {
        if let Variant::Float32(max) = v {
            let health = match world(lua)?.d().prop(r, "Health") {
                Some(Variant::Float32(h)) => h,
                _ => 100.0,
            };
            store_prop(lua, r, canon, Variant::Float32(max))?;
            if health > max {
                store_prop(lua, r, "Health", Variant::Float32(max))?;
                let mut w = world(lua)?;
                w.fire(r, "HealthChanged", vec![Value::Number(max as f64)]);
                if max <= 0.0 && health > 0.0 {
                    w.fire(r, "Died", vec![]);
                    w.died.push(r);
                }
            }
            return Ok(());
        }
    }
    if class == "Workspace" && canon == "DistributedGameTime" {
        if let Variant::Float64(x) = v {
            world(lua)?.dgt = x;
        }
    }
    let enabling = canon == "Disabled"
        && matches!(v, Variant::Bool(false))
        && matches!(class, "Script" | "LocalScript");
    let disabling = canon == "Disabled"
        && matches!(v, Variant::Bool(true))
        && matches!(class, "Script" | "LocalScript");
    let carry = canon == "CFrame" && doc::is_a(class, "BasePart");
    let before = if carry { part_xform(lua, r).ok() } else { None };
    store_prop_key(lua, r, info.canon, v)?;
    if carry {
        carry_assembly(lua, r, before)?;
    }
    if enabling {
        start_if_enabled(lua, r)?;
    }
    if disabling {
        stop_script(lua, r);
    }
    Ok(())
}

/// The script a function was written in: its environment's `script`.
fn script_of_function(f: &Function) -> Option<Ref> {
    f.environment().and_then(|e| e.raw_get::<Value>("script").ok()).as_ref().and_then(opt_inst)
}

/// The script of the running code: the `script` of the nearest Lua
/// function on the current thread's stack that has one (plugin_host's
/// printidentity asset id).
pub fn running_script(lua: &Lua) -> Option<Ref> {
    for level in 0..32 {
        // `lua_function`, not `function`: a Rust-originated call (a host
        // store with only C frames on the stack) has frames with no Lua
        // function, and `function()` panics on those (mlua backend).
        match lua.inspect_stack(level, |d| {
            d.lua_function().and_then(|f| script_of_function(&f))
        }) {
            Some(Some(r)) => return Some(r),
            Some(None) => {}
            None => break,
        }
    }
    None
}

/// A task's entry function precedes its first Lua stack frame. debug.info
/// on a task.delay or task.defer thread therefore sees no script until it runs.
fn unstarted_script(lua: &Lua, th: &Thread) -> Option<Ref> {
    if th.status() != ThreadStatus::Resumable {
        return None;
    }
    // SAFETY: the live Thread belongs to this Lua VM. A new Luau coroutine
    // has status OK and keeps its entry function in the first stack slot.
    let function = unsafe {
        let thread = th.state();
        if mlua::ffi::lua_status(thread) != mlua::ffi::LUA_OK
            || mlua::ffi::lua_type(thread, 1) != mlua::ffi::LUA_TFUNCTION
        {
            return None;
        }
        lua.exec_raw::<Function>((), |state| mlua::ffi::lua_xpush(thread, state, 1)).ok()?
    };
    script_of_function(&function)
}

/// A running Script / LocalScript is disabled: it ends, as in Roblox. Its
/// connections are disconnected and its threads (waiting on a signal, in
/// task.wait / task.delay / task.defer) never resume. Enabled again it runs
/// from the top. (A character's Animate script disabled by a game stops
/// playing its walk and run tracks: measured in Studio 0.747, the default
/// rig then stands in its joints' own pose while it moves.)
fn stop_script(lua: &Lua, r: Ref) {
    let was_running = world(lua).is_ok_and(|mut w| w.started.remove(&r));
    if !was_running {
        return;
    }
    // (lists taken out while Lua's debug.info runs)
    stop_script_callbacks(lua, &HashSet::from([r]), false);
}

/// Whether any Lua frame of a suspended thread matches `pred` on its script
/// ref (ModuleScripts included: a thread that yields inside a required
/// module's function has the module's frame on top and its caller below).
fn thread_runs(lua: &Lua, th: &Thread, mut pred: impl FnMut(Ref) -> bool) -> bool {
    use mlua::ffi;
    // Inspect the suspended stack directly. Calling debug.info, converting its
    // result into a Function and looking up its environment for every frame
    // dominated teardown in clients with many unrelated waiting scripts.
    let thread = th.state();
    let owners = unsafe {
        // Both states belong to this Lua VM. Protect stack growth just as
        // Luau's debug.info does for inspection of another coroutine.
        lua.exec_raw::<MultiValue>((), |state| {
            ffi::luaL_checkstack(state, 67, c"inspect suspended scripts".as_ptr());
            if thread != state {
                ffi::lua_rawcheckstack(thread, 1);
            }
            let mut frame = std::mem::zeroed::<ffi::lua_Debug>();
            for level in 0..64 {
                if ffi::lua_getinfo(thread, level, c"f".as_ptr(), &mut frame) == 0 {
                    break;
                }
                if thread != state {
                    ffi::lua_xmove(thread, state, 1);
                }
                if ffi::lua_iscfunction(state, -1) != 0 {
                    ffi::lua_pop(state, 1);
                    continue;
                }
                // Replace the frame function with its environment's script,
                // keeping only userdata for the normal Instance type check.
                ffi::lua_getfenv(state, -1);
                ffi::lua_rawgetfield(state, -1, c"script".as_ptr());
                if ffi::lua_type(state, -1) == ffi::LUA_TUSERDATA {
                    ffi::lua_replace(state, -3);
                    ffi::lua_pop(state, 1);
                } else {
                    ffi::lua_pop(state, 3);
                }
            }
        })
    }
    .unwrap_or_default();
    owners.iter().filter_map(opt_inst).any(&mut pred) || unstarted_script(lua, th).is_some_and(pred)
}

/// Whether any Lua frame of a suspended thread runs code of one of `set`'s
/// scripts.
fn thread_runs_any(lua: &Lua, th: &Thread, set: &HashSet<Ref>) -> bool {
    thread_runs(lua, th, |r| set.contains(&r))
}

/// Ends every thread and connection running code of `set`'s scripts,
/// wherever it yields (an unloaded plugin: Studio stops all of its code,
/// including threads parked inside its ModuleScripts).
fn stop_code_of(lua: &Lua, set: &HashSet<Ref>) {
    if set.is_empty() {
        return;
    }
    let _scope = rustudio_core::bench::scope("stop_script_subtree");
    if let Ok(mut w) = world(lua) {
        for r in set {
            w.started.remove(r);
        }
    }
    stop_script_callbacks(lua, set, true);
}

fn stop_script_callbacks(lua: &Lua, set: &HashSet<Ref>, include_retired: bool) {
    let (mut waiters, mut changed) = {
        let Ok(mut s) = signals(lua) else { return };
        let keys: rustc_hash::FxHashSet<_> = set.iter()
            .filter_map(|r| s.script_connections.get(r))
            .flat_map(|keys| keys.keys().cloned())
            .collect();
        let mut changed = Vec::new();
        for key in keys {
            let remove = |c: &Conn| c.owner.is_some_and(|r| set.contains(&r));
            if s.remove_connections(&key, false, remove) {
                changed.push(key.0);
            }
            if include_retired {
                s.remove_connections(&key, true, remove);
            }
        }
        (std::mem::take(&mut s.waiters), changed)
    };
    for (key, list) in &mut waiters {
        let before = list.len();
        list.retain(|(_, th)| !thread_runs_any(lua, th, set));
        if before != 0 && list.is_empty() {
            changed.push(key.0);
        }
    }
    if let Some(mut s) = lua.app_data_mut::<Signals>() {
        for (k, mut v) in std::mem::take(&mut s.waiters) {
            waiters.entry(k).or_default().append(&mut v);
        }
        s.waiters = waiters;
    }
    for r in changed {
        prune_layout_listener(lua, r);
    }
    retain_scheduled(lua, |th| !thread_runs_any(lua, th, set));
    retain_invokes(lua, |th| !thread_runs_any(lua, th, set));
}

fn retain_invokes(lua: &Lua, mut keep: impl FnMut(&Thread) -> bool) {
    let mut waiting = match lua.app_data_mut::<Invokes>() {
        Some(mut inv) => std::mem::take(&mut inv.waiting),
        None => return,
    };
    waiting.retain(|_, th| keep(th));
    if let Some(mut inv) = lua.app_data_mut::<Invokes>() {
        for (k, v) in std::mem::take(&mut inv.waiting) {
            waiting.insert(k, v);
        }
        inv.waiting = waiting;
    }
}

fn retain_scheduled(lua: &Lua, mut keep: impl FnMut(&Thread) -> bool) {
    let (mut timers, mut ready, mut deferred) = match lua.app_data_mut::<Sched>() {
        Some(mut s) => (
            std::mem::take(&mut s.timers),
            std::mem::take(&mut s.ready),
            std::mem::take(&mut s.deferred),
        ),
        None => return,
    };
    timers.retain(|t| keep(&t.thread));
    ready.retain(|t| keep(&t.thread));
    deferred.retain(|(th, _)| keep(th));
    if let Some(mut s) = lua.app_data_mut::<Sched>() {
        timers.append(&mut s.timers);
        ready.append(&mut s.ready);
        deferred.append(&mut s.deferred);
        s.timers = timers;
        s.ready = ready;
        s.deferred = deferred;
    }
}

/// Whether a script is enabled: not Disabled (and no saved Enabled false).
fn script_enabled_here(lua: &Lua, r: Ref) -> mlua::Result<bool> {
    let w = world(lua)?;
    let d = w.d();
    Ok(!matches!(d.prop(r, "Disabled"), Some(Variant::Bool(true)))
        && !matches!(d.prop(r, "Enabled"), Some(Variant::Bool(false))))
}

/// A script that hasn't run starts (next dispatch) when it's enabled where
/// it runs, as in Roblox.
fn start_if_enabled(lua: &Lua, r: Ref) -> mlua::Result<()> {
    let mut w = world(lua)?;
    if !w.started.contains(&r) && w.runs_here(r) {
        w.to_start.push(r);
    }
    Ok(())
}

// ---------------------------------------------------------------- methods

fn arg(args: &MultiValue, i: usize) -> Value {
    args.get(i).cloned().unwrap_or(Value::Nil)
}

fn arg_str(args: &MultiValue, i: usize, what: &str) -> mlua::Result<String> {
    match arg(args, i) {
        // Studio's reflected string argument converts what it can
        // (GetService(true) is `'true' is not a valid Service name`,
        // GetService({}) `'{}' …`); only nil is missing.
        Value::String(s) => Ok(lua_text(&s)),
        Value::Number(n) => Ok(n.to_string()),
        Value::Integer(n) => Ok(n.to_string()),
        Value::Boolean(b) => Ok(b.to_string()),
        Value::Nil => Err(rt_err(format!("Argument {i} missing or nil"))),
        Value::Table(t) if t.is_empty() => Ok("{}".into()),
        v => {
            let _ = what;
            Err(rt_err(format!("Unable to cast {} to string", crate::cmeta::type_name(&v))))
        }
    }
}

/// Descendants of `root` (DataModel), skipping hidden core services (`CoreGui`,
/// `CorePackages`) and their subtrees so game scripts never see or walk them.
fn descendants_skip_hidden(d: &Document, root: Ref) -> Vec<Ref> {
    let mut out = Vec::new();
    let Some(top) = d.dom.get_by_ref(root) else { return out };
    for &c in top.children() {
        let Some(ci) = d.dom.get_by_ref(c) else { continue };
        if security::is_hidden_service_class(&ci.class) {
            continue;
        }
        for desc in d.dom.descendants_of(c) {
            out.push(desc.referent());
        }
    }
    out
}

fn children_of(lua: &Lua, r: Ref) -> mlua::Result<Vec<Ref>> {
    let w = world(lua)?;
    let d = w.d();
    let hide_core = d.dom.root_ref() == r && security::hides_core_services(lua);
    Ok(d.dom
        .get_by_ref(r)
        .map(|i| {
            if hide_core {
                i.children()
                    .iter()
                    .copied()
                    .filter(|c| d.dom.get_by_ref(*c).is_none_or(|ci| !security::is_hidden_service_class(&ci.class)))
                    .collect()
            } else {
                i.children().to_vec()
            }
        })
        .unwrap_or_default())
}

fn list(lua: &Lua, refs: Vec<Ref>) -> mlua::Result<Table> {
    if domains::assets_cloud::scene::any_access_blocked(lua, &refs) {
        return Err(rt_err("The current thread cannot access 'RealtimeMedia' (lacking capability InternalTest)"));
    }
    let t = lua.create_table_with_capacity(refs.len(), 0)?;
    let mut c = cache(lua)?;
    let weak = c.weak.clone();
    for (i, r) in refs.into_iter().enumerate() {
        if r.is_none() {
            t.raw_set(i + 1, Value::Nil)?;
            continue;
        }
        let slot = c.instance_slot(r);
        let val = match weak.as_ref() {
            Some(weak) => match weak.raw_get::<Value>(slot)? {
                Value::UserData(u) => Value::UserData(u),
                _ => {
                    let u = new_inst_ud(lua, r)?;
                    weak.raw_set(slot, u.clone())?;
                    c.fresh.push(r);
                    Value::UserData(u)
                }
            },
            None => Value::UserData(new_inst_ud(lua, r)?),
        };
        t.raw_set(i + 1, val)?;
    }
    Ok(t)
}

fn find_descendant(
    lua: &Lua,
    r: Ref,
    pred: impl Fn(&rbx_dom_weak::Instance) -> bool,
) -> mlua::Result<Option<Ref>> {
    let w = world(lua)?;
    let d = w.d();
    Ok(if d.dom.root_ref() == r && security::hides_core_services(lua) {
        let Some(top) = d.dom.get_by_ref(r) else { return Ok(None) };
        top.children().iter().copied().find_map(|c| {
            let ci = d.dom.get_by_ref(c)?;
            if security::is_hidden_service_class(&ci.class) { return None; }
            d.dom.descendants_of(c).find(|i| pred(i)).map(|i| i.referent())
        })
    } else {
        d.dom.descendants_of(r).skip(1).find(|i| pred(i)).map(|i| i.referent())
    })
}

/// Open debug.profilebegin markers per thread (by pointer), for the current
/// resumption only: Studio's profiler stack doesn't survive a yield.
#[derive(Default)]
struct ProfileDepth(HashMap<usize, u32>);

fn find_class_child(lua: &Lua, r: Ref, class: &str) -> mlua::Result<Option<Ref>> {
    let w = world(lua)?;
    let d = w.d();
    Ok(d.find_child(r, class).filter(|&child| !hidden_child(lua, d, r, child)))
}

fn hidden_child(lua: &Lua, d: &Document, parent: Ref, child: Ref) -> bool {
    d.dom.root_ref() == parent && security::hides_core_services(lua)
        && d.class_of(child).is_some_and(|class| security::is_hidden_service_class(&class))
}

/// A child of `r` by name (`inst.Name`, FindFirstChild, WaitForChild).
/// The DataModel's services answer to the Name Roblox's instance has
/// where that differs from the class, too: RunService is "Run Service"
/// there, and a game's modules read `game["Run Service"]` (rustudio names
/// its services by class: crates/rustudio-core/src/doc.rs
/// default_instance_name; mech::service_class_for_name lists the aliases).
fn find_named_child(lua: &Lua, r: Ref, name: &str) -> mlua::Result<Option<Ref>> {
    if let Some(c) = find_named_child_plain(lua, r, name)? {
        return Ok(Some(c));
    }
    if world(lua)?.d().dom.root_ref() != r {
        return Ok(None);
    }
    let Some(service) = mech::service_class_for_name(name) else {
        return Ok(None);
    };
    if security::service_hidden(lua, service) {
        return Ok(None);
    }
    // (made if no script asked for it yet, as `game:GetService` does: the
    // service is always there on Roblox)
    get_service(lua, service, true)
}

fn find_named_child_plain(lua: &Lua, r: Ref, name: &str) -> mlua::Result<Option<Ref>> {
    let w = world(lua)?;
    let d = w.d();
    Ok(d.find_child_named_where(r, name, |child| !hidden_child(lua, d, r, child)))
}

fn find_ancestor(
    lua: &Lua,
    r: Ref,
    pred: impl Fn(&rbx_dom_weak::Instance) -> bool,
) -> mlua::Result<Option<Ref>> {
    let w = world(lua)?;
    let d = w.d();
    let mut cur = d
        .dom
        .get_by_ref(r)
        .map(|i| i.parent())
        .unwrap_or_else(Ref::none);
    while let Some(i) = d.dom.get_by_ref(cur) {
        if pred(i) {
            return Ok(Some(cur));
        }
        cur = i.parent();
    }
    Ok(None)
}

fn opt_ref_value(lua: &Lua, r: Option<Ref>) -> mlua::Result<Value> {
    match r {
        Some(r) => inst_value(lua, r),
        None => Ok(Value::Nil),
    }
}

/// The services `get_service` answers nil for whether or not they exist.
fn service_studio_only(lua: &Lua, class: &str) -> bool {
    // Studio-only services: GetService / FindService give game scripts nil
    // (measured in Studio, checks/parity/testing.md).
    // (Plugins see them: measured, StudioService's Parent is the edit
    // DataModel.)
    (matches!(
        class,
        "DebuggerManager" | "StudioService" | "DraggerService" | "LiveSyncService" | "TestCoordinatorService"
    ) && security::current(lua) == security::GAME)
    // Studio's edit DataModel hides StudioPublishService from user plugins and
    // game scripts, while
    // built-in Studio plugins (PublishPlaceAs, identity 6) read it directly.
        || (class == "StudioPublishService"
            && !matches!(security::current(lua), security::BUILTIN_PLUGIN | security::CORE))
}

fn get_service(lua: &Lua, class: &str, create: bool) -> mlua::Result<Option<Ref>> {
    if service_studio_only(lua, class) {
        return Ok(None);
    }
    let mut w = world(lua)?;
    let root = w.d().dom.root_ref();
    if let Some(r) = w.d().find_child(root, class) {
        return Ok(Some(r));
    }
    // Studio 0.744's classes (its API dump): a name it doesn't have is not a
    // valid Service name (FeatureMatchingService, measured), whatever the
    // reflection database (another version) says.
    let api_class = rustudio_core::api::get().map(|a| a.classes.get(class));
    if matches!(api_class, Some(None)) && !rustudio_core::mech::is_client_service(class) {
        return Err(rt_err(format!("'{class}' is not a valid Service name")));
    }
    if !doc::is_service(class) {
        // Any other class answers nil (Studio probes 6, every library row:
        // AnimationTrack, WorldRoot, Terrain, RealtimeMedia…); one that can
        // be created is created first, so Player wants WritePlayer
        // (library.Player.Move).
        let known = doc::db().classes.contains_key(class) || matches!(api_class, Some(Some(_)));
        if !known {
            return Err(rt_err(format!("'{class}' is not a valid Service name")));
        }
        if doc::is_script_creatable(class) {
            drop(w);
            security::check_create(lua, class)?;
        }
        return Ok(None);
    }
    if !create {
        return Ok(None);
    }
    let r = w
        .dm()
        .dom
        .insert(root, InstanceBuilder::new(class).with_name(class));
    w.dm().mark_tree(r);
    w.structure_changed = true;
    Ok(Some(r))
}

/// A model's pivot: its PrimaryPart, else the centre of its parts.
/// When this process started (os.clock's origin, as in Studio).
/// RUSTUDIO_GAME_CLOCK: virtual script time spent this frame (os.clock calls), and what
/// one call costs (10 µs).
static GAME_CLOCK_SPENT: std::sync::Mutex<f64> = std::sync::Mutex::new(0.0);
const GAME_CLOCK_CALL: f64 = 1e-5;

/// RUSTUDIO_GAME_CLOCK: the script time spent since the last call, in whole periods of a
/// `hz` display (a frame's time is whole display periods), and starts the next frame's
/// count. A frame whose scripts spun on os.clock for 0.083 s steps 5 periods more.
pub fn take_game_clock_spent(hz: f32) -> f32 {
    let mut e = GAME_CLOCK_SPENT.lock().unwrap_or_else(|e| e.into_inner());
    let n = (*e * hz as f64).round();
    *e = 0.0;
    (n / hz as f64) as f32
}

pub fn process_start() -> Instant {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *START.get_or_init(Instant::now)
}

fn model_pivot(w: &World, r: Ref) -> Xform {
    document_model_pivot(w.d(), r)
}

pub(crate) fn document_model_pivot(d: &Document, r: Ref) -> Xform {
    // Roblox: the PrimaryPart's pivot (CFrame · PivotOffset), else the
    // model's own WorldPivotData, else the centre of its parts' bounds.
    if let Some(Variant::Ref(pp)) = d.prop(r, "PrimaryPart") {
        if let Some(Variant::CFrame(cf)) = d.prop(pp, "CFrame") {
            let off = match d.prop(pp, "PivotOffset") {
                Some(Variant::CFrame(o)) => Xform::from_cframe(&o),
                _ => Xform {
                    pos: Vec3::ZERO,
                    rot: glam::Mat3::IDENTITY,
                },
            };
            return compose(&Xform::from_cframe(&cf), &off);
        }
    }
    if let Some(Variant::OptionalCFrame(Some(cf))) = d
        .dom
        .get_by_ref(r)
        .and_then(|i| i.properties.get(&ustr("WorldPivotData")).cloned())
    {
        return Xform::from_cframe(&cf);
    }
    // Studio's fallback: the centre
    // of the parts' boxes (each part's half size through |R|), measured in
    // the world frame when there is no PrimaryPart (identity rotation).
    let (mut mn, mut mx) = (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN));
    let mut any = false;
    for i in d.dom.descendants_of(r) {
        if doc::is_a(&i.class, "BasePart") {
            if let Some(Variant::CFrame(cf)) = d.prop(i.referent(), "CFrame") {
                let xf = Xform::from_cframe(&cf);
                let half = match d.prop(i.referent(), "Size") {
                    Some(Variant::Vector3(s)) => Vec3::new(s.x, s.y, s.z) * 0.5,
                    _ => Vec3::ZERO,
                };
                let m = xf.rot;
                let ext = Vec3::new(
                    m.x_axis.x.abs() * half.x + m.y_axis.x.abs() * half.y + m.z_axis.x.abs() * half.z,
                    m.x_axis.y.abs() * half.x + m.y_axis.y.abs() * half.y + m.z_axis.y.abs() * half.z,
                    m.x_axis.z.abs() * half.x + m.y_axis.z.abs() * half.y + m.z_axis.z.abs() * half.z,
                );
                mn = mn.min(xf.pos - ext);
                mx = mx.max(xf.pos + ext);
                any = true;
            }
        }
    }
    Xform {
        pos: if any { (mn + mx) * 0.5 } else { Vec3::ZERO },
        rot: glam::Mat3::IDENTITY,
    }
}

fn primary_part_frame(lua: &Lua, model: Ref, method: &str) -> mlua::Result<(Ref, Xform)> {
    let w = world(lua)?;
    let d = w.d();
    if let Some(Variant::Ref(part)) = d.prop(model, "PrimaryPart") {
        if let Some(Variant::CFrame(frame)) = d.prop(part, "CFrame") {
            return Ok((part, Xform::from_cframe(&frame)));
        }
    }
    Err(rt_err(format!(
        "Model:{method}() failed because no PrimaryPart has been set, or the PrimaryPart no longer exists. Please set Model.PrimaryPart before using this."
    )))
}

// BasePart pivot-offset handling adapted from GoyDevv/Rustudio-Android
// (MIT; see licenses/GoyDevv-Rustudio-Android-MIT.txt).
fn part_pivot_offset(lua: &Lua, r: Ref) -> mlua::Result<Xform> {
    let w = world(lua)?;
    Ok(match w.d().prop(r, "PivotOffset") {
        Some(Variant::CFrame(offset)) => Xform::from_cframe(&offset),
        _ => Xform { pos: Vec3::ZERO, rot: glam::Mat3::IDENTITY },
    })
}

fn pivot_to(lua: &Lua, r: Ref, target: Xform) -> mlua::Result<()> {
    let (class, _, _) = inst_meta(lua, r)?;
    if doc::is_a(&class, "BasePart") {
        let before = part_xform(lua, r).ok();
        let offset = part_pivot_offset(lua, r)?;
        let frame = cf_mul(&target, &cf_inv(&offset));
        store_prop(lua, r, "CFrame", Variant::CFrame(frame.to_cframe()))?;
        return carry_assembly(lua, r, before);
    }
    move_model(lua, r, target, None, doc::is_a(&class, "Model"))
}

fn move_model(lua: &Lua, r: Ref, target: Xform, primary: Option<(Ref, Xform)>, is_model: bool) -> mlua::Result<()> {
    let (pivot, parts) = {
        let w = world(lua)?;
        let pivot = primary.map_or_else(|| model_pivot(&w, r), |(_, frame)| frame);
        let parts: Vec<(Ref, Xform)> = w
            .d()
            .dom
            .descendants_of(r)
            .filter(|i| doc::is_a(&i.class, "BasePart"))
            .filter_map(|i| match w.d().prop(i.referent(), "CFrame") {
                Some(Variant::CFrame(cf)) => Some((i.referent(), Xform::from_cframe(&cf))),
                _ => None,
            })
            .collect();
        (pivot, parts)
    };
    let delta = cf_mul(&target, &cf_inv(&pivot));
    for (part, frame) in parts {
        let moved = if primary.is_some_and(|(root, _)| part == root) {
            // The legacy method targets the part's CFrame directly.
            // Composing a delta and its inverse perturbs the target and
            // makes repeated exact spawn-frame checks fail.
            target
        } else {
            cf_mul(&delta, &frame).orthonormalized()
        };
        store_prop(lua, part, "CFrame", Variant::CFrame(moved.to_cframe()))?;
    }
    // Roblox: after PivotTo the model's pivot *is* the target (GetPivot
    // returns it). With a PrimaryPart that follows from the part having
    // moved; without one the pivot is the model's own WorldPivotData, so it
    // moves too (a model that had none, pivoting on its parts' bounds, gets
    // one). Left behind, every PivotTo measured its delta from the stale
    // pivot: a game's teleport menu PivotTo's its sky box (a
    // Model, no PrimaryPart) onto the camera every RenderStepped and the
    // box ran off by the same offset each frame (-89600 studs in 6 s), so
    // its Beam sky never showed.
    let primary_moves = {
        let w = world(lua)?;
        let d = w.d();
        matches!(d.prop(r, "PrimaryPart"), Some(Variant::Ref(pp))
            if pp.is_some() && matches!(d.prop(pp, "CFrame"), Some(Variant::CFrame(_))))
    };
    if !primary_moves && is_model {
        store_prop(lua, r, "WorldPivotData", Variant::OptionalCFrame(Some(target.to_cframe())))?;
    }
    Ok(())
}

/// Instance:Destroy(), as Studio's `Instance::destroy`: the
/// instance's Parent goes nil (and locks), then each descendant's in turn,
/// a parent before its children, then the connections go. An immediate
/// ancestry handler can inspect the intermediate tree. Otherwise the
/// descendants are detached in bulk, with fires made only for listeners.
fn destroy_inst(lua: &Lua, r: Ref) -> mlua::Result<()> {
    if r == world(lua)?.d().dom.root_ref() {
        return Err(rt_err("game cannot be destroyed"));
    }
    // Destroying what is already destroyed (a descendant of a destroyed
    // instance, as Place D's preview strip loop over GetDescendants does) is a
    // no-op in Roblox, not the locked-Parent error.
    if world(lua)?.destroyed.contains(&r) {
        return Ok(());
    }
    {
        let mut w = world(lua)?;
        w.fire(r, "Destroying", vec![]);
        // One replicated op for the subtree: Studio's server sends one
        // DestroyInstance item and the client runs Destroy on its copy
        // (DeserializedDestroyInstanceItem),
        // not an unparent per descendant. Recorded before the Parent op so
        // the client still has the pair when it gets here.
        w.record(RepOp::Destroy(r));
    }
    set_parent_opts(lua, r, Ref::none(), true, false, domains::world::part::EnterPose::Full)?;
    let immediate = {
        let mut w = world(lua)?;
        if w.mode == RunMode::Edit {
            w.dm().note_script_destroyed(r);
        }
        w.signal_mode == signal_timing::SignalMode::Immediate
            && w.d().dom.descendants_of(r).any(|i| {
                let d = i.referent();
                w.listening.contains(&d) && hears(lua, d, "AncestryChanged")
            })
    };
    if immediate {
        // Let handlers inspect the root's Parent change while its children
        // are still attached, even if the root is the only listener.
        world(lua)?.destroyed.insert(r);
        signal_timing::flush_immediate(lua);
    }
    let observable_descendants = immediate && {
        let w = world(lua)?;
        w.d().dom.descendants_of(r).skip(1).any(|i| {
            let d = i.referent();
            w.listening.contains(&d) && hears(lua, d, "AncestryChanged")
        })
    };
    let order = if observable_descendants {
        let mut order = Vec::new();
        let mut stack: Vec<_> = children_of(lua, r)?.into_iter().rev().map(|d| (d, r)).collect();
        while let Some((d, p)) = stack.pop() {
            let mut w = world(lua)?;
            if !w.d().dom.get_by_ref(d).is_some_and(|i| i.parent() == p) {
                continue;
            }
            if let Some(quiet) = detach_quiet_leaf_prefix(lua, &mut w, p, d) {
                order.extend(quiet.into_iter().map(|child| (child, p)));
                continue;
            }
            w.fire(d, "Destroying", vec![]);
            drop(w);
            set_parent_opts(lua, d, Ref::none(), false, false, domains::world::part::EnterPose::Full)?;
            world(lua)?.destroyed.insert(d);
            signal_timing::flush_immediate(lua);
            order.push((d, p));
            stack.extend(children_of(lua, d)?.into_iter().rev().map(|c| (c, d)));
        }
        order
    } else {
        // Descendant Destroying is queued before replaying the detach signals.
        {
            let mut w = world(lua)?;
            let heard: Vec<Ref> = w
                .d()
                .dom
                .descendants_of(r)
                .map(|i| i.referent())
                .filter(|d| *d != r && w.listening.contains(d) && hears(lua, *d, "Destroying"))
                .collect();
            for d in heard {
                w.fire(d, "Destroying", vec![]);
            }
        }
        detach_descendants(lua, r)?
    };
    // A destroyed MeshPart made from an EditableMesh leaves the link table.
    editable::forget_parts(std::iter::once(r).chain(order.iter().map(|x| x.0)));
    // Any client-replicated RightGrip inside a bulk-destroyed subtree (such as
    // Right Arm or Character) must leave the active set and replicate removal.
    {
        let mut w = world(lua)?;
        if w.mode == RunMode::Client && !w.replicated_right_grips.is_empty() {
            for d in std::iter::once(r).chain(order.iter().map(|x| x.0)) {
                queue_or_cancel_right_grip_remove(&mut w, d);
            }
        }
    }
    // The GUI domain drops its references to exactly these (input_prune).
    let destroyed_refs: Vec<Ref> = std::iter::once(r).chain(order.iter().map(|x| x.0)).collect();
    domains::gui_input::note_destroyed(lua, destroyed_refs.iter().copied());
    // Mark the subtree before running prompt-removal handlers: a handler that
    // calls Destroy again must take the existing no-op path.
    {
        let mut w = world(lua)?;
        w.destroyed.insert(r);
        w.destroyed.extend(order.iter().map(|x| x.0));
    }
    // Prompt removal is part of Destroy, not a later frame's housekeeping.
    // Run it while the destroyed prompt's own connections still exist. In a
    // deferred place the retired connections below deliver these queued fires
    // at the normal resumption point; in an immediate place flush them now.
    let prompt_removed = match domains::gui_input::remove_destroyed_prompts(lua, &destroyed_refs) {
        Ok(removed) => removed,
        Err(e) => {
            report(lua, &e);
            false
        }
    };
    if prompt_removed {
        signal_timing::flush_immediate(lua);
    }
    // Connections go only when something in the subtree has any (a walk of
    // every connection in the DataModel otherwise: 125 us per Destroy in
    // Place E, 1.6 ms in a live Place A match, whose effect parts and
    // tracers have none).
    let (listened, stopped_scripts, prompt_listened) = {
        let mut w = world(lua)?;
        let stopped_scripts = destroyed_refs
            .iter()
            .copied()
            .filter(|x| w.started.contains(x))
            .collect();
        let listened: Vec<_> = destroyed_refs
            .iter()
            .copied()
            .filter(|x| w.listening.contains(x))
            .collect();
        let prompt_listened: HashSet<Ref> = listened
            .iter()
            .copied()
            .filter(|x| w.d().class_of(*x).as_deref() == Some("ProximityPrompt"))
            .collect();
        for &x in &listened {
            w.forget_layout_listener(x);
            w.abs_seen.remove(&x);
            w.scroll_seen.remove(&x);
        }
        (listened, stopped_scripts, prompt_listened)
    };
    if !listened.is_empty() {
        let mut s = signals(lua)?;
        let cutoff = s.next_id;
        let mut retired_events = false;
        for &x in &listened {
            let Some(mut names) = s.conn_names.remove(&x) else { continue };
            names.retain(|name| {
                if name == "Destroying" {
                    return true;
                }
                let key = (x, name.clone());
                if let Some(v) = s.conns.remove(&key) {
                    // AncestryChanged already has this pre-Destroy delivery
                    // rule. Prompt hold-end/hidden fires need the same rule:
                    // Destroy emits them before disconnecting, but a deferred
                    // place delivers them after this teardown.
                    let retire = name == "AncestryChanged"
                        || (prompt_listened.contains(&x)
                            && matches!(
                                name.as_str(),
                                "PromptButtonHoldEnded" | "TriggerEnded" | "PromptHidden" | "IndicatorHidden"
                            ));
                    if retire && !v.is_empty() {
                        if let Some((_, old)) = s.destroyed_events.insert(key.clone(), (cutoff, v)) {
                            for conn in old {
                                s.forget_connection(&key, conn.owner);
                            }
                        }
                        retired_events = true;
                    } else {
                        for conn in v {
                            s.forget_connection(&key, conn.owner);
                        }
                    }
                }
                false
            });
            if !names.is_empty() {
                s.conn_names.insert(x, names);
            }
        }
        if retired_events {
            // Fires queued before this point keep their old sequence. Any
            // later fire gets a new one and cannot resurrect retired handlers.
            s.next_id += 1;
            world(lua)?.conn_seq = s.next_id;
        }
    }
    if let Ok(mut s) = signals(lua) {
        if !s.remote_queue.is_empty() || !s.remote_queue_warned.is_empty() {
            for x in std::iter::once(r).chain(order.iter().map(|x| x.0)) {
                for ev in ["OnClientEvent", "OnServerEvent"] {
                    let key = (x, ev.to_string());
                    s.remote_queue.remove(&key);
                    s.remote_queue_warned.remove(&key);
                }
            }
        }
    }
    // A running Script destroyed with its model also loses its connections
    // on surviving objects, such as RunService, and its scheduled threads.
    // A ModuleScript may be shared by other live scripts.
    stop_code_of(lua, &stopped_scripts);
    Ok(())
}

/// Batches silent siblings between immediate callbacks. Removing each leaf
/// from the front of a large child list would repeatedly shift the list.
fn detach_quiet_leaf_prefix(lua: &Lua, w: &mut World, parent: Ref, first: Ref) -> Option<Vec<Ref>> {
    if w.item_changed
        || w.listening.contains(&first)
        || w.listening.contains(&parent)
            && (hears(lua, parent, "ChildRemoved") || hears(lua, parent, "DescendantRemoving"))
    {
        return None;
    }
    let d = w.d();
    let children = d.dom.get_by_ref(parent)?.children();
    if children.first() != Some(&first) {
        return None;
    }
    let primary = d.prop(parent, "PrimaryPart");
    let count = children.iter().take_while(|&&child| {
        !w.listening.contains(&child)
            && !matches!(&primary, Some(Variant::Ref(r)) if *r == child)
            && d.dom.get_by_ref(child).is_some_and(|i| i.children().is_empty())
    }).count();
    if count == 0 {
        return None;
    }
    ext::invalidate_layout_parent(w, parent);
    let quiet = w.dm().dom.detach_children_prefix(parent, count);
    for &child in &quiet {
        w.orphans.insert(child);
        w.destroyed.insert(child);
        w.dm().mark_tree(child);
    }
    w.structure_changed = true;
    Some(quiet)
}

/// Cuts every descendant of the (already unparented) `r` loose, as
/// Studio's destroy does one `setParent(nil)` at a time, parent before
/// children: each one's ChildRemoved / DescendantRemoving go to its old
/// parent only (already out of the tree), its Changed("Parent") and the
/// AncestryChanged of it and everything under it to themselves. Fires are
/// made only where someone listens (or, for Changed, game.ItemChanged
/// does). Returns the descendants in pre-order with their old parents.
fn detach_descendants(lua: &Lua, r: Ref) -> mlua::Result<Vec<(Ref, Ref)>> {
    let (order, listens, item_changed) = {
        let mut w = world(lua)?;
        let order = w.dm().dom.detach_descendants(r);
        for (d, _) in &order {
            w.orphans.insert(*d);
            // Each one is a root of its own now: readers (scene, physics,
            // GUI) see it leave through its own mark.
            w.dm().mark_tree(*d);
        }
        if !order.is_empty() {
            w.structure_changed = true;
        }
        let listens: Vec<bool> = order
            .iter()
            .map(|(d, p)| w.listening.contains(d) || w.listening.contains(p))
            .collect();
        let item_changed = w.item_changed;
        (order, listens, item_changed)
    };
    if !item_changed && !listens.iter().any(|x| *x) {
        return Ok(order);
    }
    // Pre-order: each subtree is a contiguous run order[i..end[i]].
    let n = order.len();
    let mut end = vec![n; n];
    {
        let mut stack: Vec<usize> = Vec::new();
        for (i, (_, p)) in order.iter().enumerate() {
            while let Some(&top) = stack.last() {
                if order[top].0 == *p {
                    break;
                }
                end[top] = i;
                stack.pop();
            }
            stack.push(i);
        }
    }
    // Index the ancestry listeners in pre-order so a subtree can select
    // its listeners without scanning quiet descendants for every detach.
    let ancestry: Vec<usize> = {
        let w = world(lua)?;
        (0..n)
            .filter(|&i| w.listening.contains(&order[i].0) && hears(lua, order[i].0, "AncestryChanged"))
            .collect()
    };
    let pname = Value::String(lua.create_string("Parent")?);
    let mut values: HashMap<Ref, Value> = HashMap::new();
    let mut value_of = |d: Ref| -> mlua::Result<Value> {
        if let Some(v) = values.get(&d) {
            return Ok(v.clone());
        }
        let v = inst_value(lua, d)?;
        values.insert(d, v.clone());
        Ok(v)
    };
    for i in 0..n {
        let (d, p) = order[i];
        let start = ancestry.partition_point(|&j| j < i);
        let stop = ancestry.partition_point(|&j| j < end[i]);
        let mut targets = ancestry[start..stop].to_vec();
        if !listens[i] && !item_changed && targets.is_empty() {
            continue;
        }
        // A parent and its last child share an end index.
        targets.sort_unstable_by_key(|&j| (end[j], std::cmp::Reverse(j)));
        let child = if targets.is_empty() { Value::Nil } else { value_of(d)? };
        let (p_hears, d_hears) = {
            let w = world(lua)?;
            (w.listening.contains(&p), w.listening.contains(&d))
        };
        if p_hears && hears(lua, p, "ChildRemoved") {
            let me = value_of(d)?;
            world(lua)?.fire(p, "ChildRemoved", vec![me]);
        }
        if p_hears && hears(lua, p, "DescendantRemoving") {
            let subtree: Vec<Value> = (i..end[i]).map(|j| value_of(order[j].0)).collect::<mlua::Result<_>>()?;
            let mut w = world(lua)?;
            for v in subtree {
                w.fire(p, "DescendantRemoving", vec![v]);
            }
        }
        let mut w = world(lua)?;
        if d_hears || item_changed {
            w.fire(d, "Changed", vec![pname.clone()]);
            w.fire(d, "Changed:Parent", vec![]);
        }
        for j in targets {
            w.fire(order[j].0, "AncestryChanged", vec![child.clone(), Value::Nil]);
        }
    }
    Ok(order)
}

fn part_size(lua: &Lua, r: Ref) -> mlua::Result<Vec3> {
    Ok(match world(lua)?.d().prop(r, "Size") {
        Some(Variant::Vector3(v)) => Vec3::new(v.x, v.y, v.z),
        _ => Vec3::ONE,
    })
}

/// Studio's attribute-name check: not empty, at most 100
/// bytes (0x64), and only ASCII letters, digits, '_', '-', '.' and '/'.
fn check_attribute_name(n: &str) -> mlua::Result<()> {
    if n.is_empty() {
        return Err(rt_err("Attribute name cannot be empty"));
    }
    if n.len() > mech::ATTRIBUTE_NAME_MAX {
        return Err(rt_err(format!(
            "Attribute name exceeds {} character limit",
            mech::ATTRIBUTE_NAME_MAX
        )));
    }
    if let Some(c) = n
        .bytes()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b'/')))
    {
        return Err(rt_err(format!(
            "Attribute name contains illegal character '{}'",
            c as char
        )));
    }
    Ok(())
}

fn attribute_value(v: &Value) -> mlua::Result<Option<Variant>> {
    Ok(match v {
        Value::Nil => None,
        Value::Boolean(b) => Some(Variant::Bool(*b)),
        Value::Number(x) => Some(Variant::Float64(*x)),
        Value::Integer(i) => Some(Variant::Float64(*i as f64)),
        // An attribute string is bytes, not text: a place file stores it as
        // raw bytes (attribute type 0x02, read as BinaryString), and games
        // keep `buffer.tostring` output in one (a game's CFrame codec reads
        // a 96-byte f64 string back on the client, which Studio runs clean).
        // Text that isn't UTF-8 stays BinaryString so no byte is dropped.
        Value::String(s) => Some(match std::str::from_utf8(&s.as_bytes()) {
            Ok(t) => Variant::String(t.to_owned()),
            Err(_) => Variant::BinaryString(s.as_bytes().to_vec().into()),
        }),
        _ => {
            if let Some(e) = opt_ud::<LEnumItem>(v) {
                Some(Variant::EnumItem(rbx_dom_weak::types::EnumItem {
                    ty: e.enum_type.clone(),
                    value: e.value,
                }))
            } else if let Some(p) = opt_ud::<LVector2>(v) {
                Some(Variant::Vector2(Vector2::new(p.0.x, p.0.y)))
            } else if let Some(b) = opt_ud::<LBrickColor>(v) {
                Some(Variant::BrickColor(b.0))
            } else if let Some(u) = opt_ud::<LUDim>(v) {
                Some(Variant::UDim(UDim::new(u.scale, u.offset)))
            } else if let Some(u) = opt_ud::<LUDim2>(v) {
                Some(Variant::UDim2(UDim2::new(
                    UDim::new(u.x.scale, u.x.offset),
                    UDim::new(u.y.scale, u.y.offset),
                )))
            } else if let Some(f) = opt_ud::<LFont>(v) {
                Some(Variant::Font(f.0))
            } else if let Some(x) = crate::ltypes::datatype_to_variant(v) {
                Some(x)
            } else if let Some(p) = opt_ud::<LVector3>(v) {
                Some(Variant::Vector3(Vector3::new(p.0.x, p.0.y, p.0.z)))
            } else if let Some(c) = opt_ud::<LColor3>(v) {
                Some(Variant::Color3(Color3::new(c.0[0], c.0[1], c.0[2])))
            } else if let Some(c) = opt_ud::<LCFrame>(v) {
                Some(Variant::CFrame(c.0.to_cframe()))
            } else {
                return Err(rt_err(format!(
                    "{} is not a supported attribute type",
                    v.type_name()
                )));
            }
        }
    })
}

fn call_method(lua: &Lua, name: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let this = opt_inst(&arg(&args, 0)).ok_or_else(|| {
        rt_err(format!(
            "Expected ':' not '.' calling member function {name}"
        ))
    })?;
    let class_u = inst_class(lua, this)?.0;
    let m = routes::method_route(class_u, name);
    call_method_routed(lua, name, args, this, class_u, &m)
}

/// `call_method` with the method's route worked out (runtime_routes.rs).
fn call_method_routed(
    lua: &Lua,
    name: &str,
    args: MultiValue,
    this: Ref,
    class_u: rbx_dom_weak::Ustr,
    m: &routes::MethodRoute,
) -> mlua::Result<MultiValue> {
    // Same name, different class (Team:GetPlayers, Humanoid:MoveTo…): the extension handles it.
    let (core, extended) = (m.core, m.extended);
    let class: &str = class_u.as_str();
    // A method taken from one class and called on an instance that hasn't
    // it fails as in Roblox (an admin script's anti-kick check calls
    // `Player.Kick(workspace, …)` and expects exactly this message).
    if !core && !extended {
        return Err(rt_err(format!(
            "Expected ':' not '.' calling member function {name}"
        )));
    }
    // Domains (src/domains) may take over a core method too.
    if core && (m.domains != 0 || domains::route_check_on()) {
        if let Some(r) = domains::call_masked_check(lua, name, this, &args, m.domains, m.shadowed) {
            return r;
        }
    }
    if !core && extended {
        return Some(ext::call_routed(lua, name, this, &args, m.domains))
            .unwrap_or_else(|| stubs::unimplemented_call(lua, this, class, name));
    }
    let one = |v: Value| -> mlua::Result<MultiValue> { Ok(MultiValue::from_iter([v])) };
    let none = || -> mlua::Result<MultiValue> { Ok(MultiValue::new()) };
    match name {
        "GetAxis" | "GetSecondaryAxis" => {
            let key = if name == "GetAxis" { "Axis" } else { "SecondaryAxis" };
            one(prop_get(lua, this, &class, key)?.unwrap_or(Value::Nil))
        }
        "FindFirstChild" => {
            let n = arg_str(&args, 1, "string")?;
            let rec = matches!(arg(&args, 2), Value::Boolean(true));
            let r = if rec {
                find_descendant(lua, this, |i| i.name == n)?
            } else {
                find_named_child(lua, this, &n)?
            };
            one(opt_ref_value(lua, r)?)
        }
        "FindFirstChildOfClass" => {
            let c = arg_str(&args, 1, "string")?;
            let r = find_class_child(lua, this, &c)?;
            one(opt_ref_value(lua, r)?)
        }
        "FindFirstChildWhichIsA" => {
            let c = arg_str(&args, 1, "string")?;
            let rec = matches!(arg(&args, 2), Value::Boolean(true));
            let r = if rec {
                find_descendant(lua, this, |i| doc::is_a(&i.class, &c))?
            } else {
                let w = world(lua)?;
                w.d().find_child_which_is_a(this, &c, |child| !hidden_child(lua, w.d(), this, child))
            };
            one(opt_ref_value(lua, r)?)
        }
        "FindFirstDescendant" => {
            let n = arg_str(&args, 1, "string")?;
            let r = find_descendant(lua, this, |i| i.name == n)?;
            one(opt_ref_value(lua, r)?)
        }
        "FindFirstAncestor" => {
            let n = arg_str(&args, 1, "string")?;
            let r = find_ancestor(lua, this, |i| i.name == n)?;
            one(opt_ref_value(lua, r)?)
        }
        "FindFirstAncestorOfClass" => {
            let c = arg_str(&args, 1, "string")?;
            let r = find_ancestor(lua, this, |i| i.class == c.as_str())?;
            one(opt_ref_value(lua, r)?)
        }
        "FindFirstAncestorWhichIsA" => {
            let c = arg_str(&args, 1, "string")?;
            let r = find_ancestor(lua, this, |i| doc::is_a(&i.class, &c))?;
            one(opt_ref_value(lua, r)?)
        }
        "GetChildren" => {
            let kids = children_of(lua, this)?;
            one(Value::Table(list(lua, kids)?))
        }
        "GetDescendants" => {
            let w = world(lua)?;
            let d = w.d();
            let refs: Vec<Ref> = if d.dom.root_ref() == this && security::hides_core_services(lua) {
                descendants_skip_hidden(d, this)
            } else {
                d.dom
                    .descendants_of(this)
                    .map(|i| i.referent())
                    .filter(|r| *r != this)
                    .collect()
            };
            drop(w);
            one(Value::Table(list(lua, refs)?))
        }
        "IsA" => {
            let c = arg_str(&args, 1, "string")?;
            one(Value::Boolean(doc::is_a(&class, &c)))
        }
        "IsDescendantOf" => {
            let other = opt_inst(&arg(&args, 1));
            let w = world(lua)?;
            one(Value::Boolean(
                other.is_some_and(|o| w.d().is_ancestor(o, this)),
            ))
        }
        "IsAncestorOf" => {
            let other = opt_inst(&arg(&args, 1));
            let w = world(lua)?;
            one(Value::Boolean(
                other.is_some_and(|o| w.d().is_ancestor(this, o)),
            ))
        }
        "Clone" => {
            if matches!(
                world(lua)?.d().prop(this, "Archivable"),
                Some(Variant::Bool(false))
            ) {
                return one(Value::Nil);
            }
            // clone_within leaves the copy unparented, like Instance:Clone().
            let r = world(lua)?.dm().dom.clone_within(this);
            domains::assets_cloud::scene::track_instance(lua,r)?;
            // Descendants with Archivable = false aren't copied (Roblox).
            {
                let mut w = world(lua)?;
                let skip: Vec<Ref> = w
                    .d()
                    .dom
                    .descendants_of(r)
                    .filter(|i| {
                        i.referent() != r
                            && matches!(
                                i.properties.get(&ustr("Archivable")),
                                Some(Variant::Bool(false))
                            )
                    })
                    .map(|i| i.referent())
                    .collect();
                for x in skip {
                    if w.d().dom.get_by_ref(x).is_some() {
                        w.dm().dom.destroy(x);
                    }
                }
                w.structure_changed = true;
            }
            one(inst_value(lua, r)?)
        }
        "Destroy" => {
            destroy_inst(lua, this)?;
            none()
        }
        "Remove" => {
            set_parent(lua, this, Ref::none())?;
            none()
        }
        "ClearAllChildren" => {
            // Studio's Instance::clearAllChildren destroys the
            // last child until none is left: ChildRemoved comes newest first,
            // and each child leaves from the end of the list (no shift).
            for c in children_of(lua, this)?.into_iter().rev() {
                destroy_inst(lua, c)?;
            }
            none()
        }
        "GetFullName" => {
            // (game:GetFullName() is its Name: "Place1" in Studio's edit DataModel.)
            let s = {
                let w = world(lua)?;
                if this == w.d().dom.root_ref() {
                    w.d().dom.root().name.clone()
                } else {
                    w.full_name(this)
                }
            };
            one(Value::String(lua.create_string(&s)?))
        }
        "GetAttribute" => {
            let n = arg_str(&args, 1, "string")?;
            // Borrowed: only the one value is cloned (round 27: cloning the
            // whole map per call made GetAttribute 3.5 µs in Place A's nav build).
            let v = {
                let w = world(lua)?;
                let d = w.d();
                match d.dom.get_by_ref(this).and_then(|i| i.properties.get(&ustr("Attributes"))) {
                    Some(Variant::Attributes(a)) => a.get(n.as_str()).cloned(),
                    _ => None,
                }
            };
            if !cfg!(feature = "public-release") && n == "ServerLoaded" && world(lua).is_ok_and(|w| w.d().class_of(this).as_deref() == Some("Workspace")) {
                trace_server_loaded(v.as_ref());
            }
            one(match v {
                Some(v) => variant_to_lua(lua, &v, None)?,
                None => Value::Nil,
            })
        }
        "GetAttributes" => {
            let t = lua.create_table()?;
            if let Some(Variant::Attributes(a)) = world(lua)?.d().prop(this, "Attributes") {
                for (k, v) in a.iter() {
                    t.set(k.as_str(), variant_to_lua(lua, v, None)?)?;
                }
            }
            one(Value::Table(t))
        }
        "SetAttribute" => {
            let n = arg_str(&args, 1, "string")?;
            check_attribute_name(&n)?;
            let var = attribute_value(&arg(&args, 2))?;
            set_attr(lua, this, &n, var)?;
            none()
        }
        "GetPropertyChangedSignal" => {
            let p = arg_str(&args, 1, "string")?;
            let (class, _, _) = inst_meta(lua, this)?;
            let canon = prop_desc(&class, &p).map_or(p.as_str(), |(c, _, _)| c);
            one(signal(lua, this, &format!("Changed:{canon}"))?)
        }
        "GetAttributeChangedSignal" => {
            let p = arg_str(&args, 1, "string")?;
            one(signal(lua, this, &format!("AttributeChanged:{p}"))?)
        }
        "GetService" | "FindService" => {
            let c = arg_str(&args, 1, "string")?;
            if security::service_hidden(lua, &c) {
                return one(Value::Nil);
            }
            let r = get_service(lua, &c, name == "GetService")?;
            one(opt_ref_value(lua, r)?)
        }
        "GetPrimaryPartCFrame" => {
            let (_, frame) = primary_part_frame(lua, this, name)?;
            one(LCFrame(frame).into_lua(lua)?)
        }
        "GetPivot" => {
            let (class, _, _) = inst_meta(lua, this)?;
            let xf = if doc::is_a(&class, "BasePart") {
                compose(&part_xform(lua, this)?, &part_pivot_offset(lua, this)?)
            } else {
                model_pivot(&*world(lua)?, this)
            };
            one(LCFrame(xf).into_lua(lua)?)
        }
        "PivotTo" | "SetPrimaryPartCFrame" => {
            let cf = opt_ud::<LCFrame>(&arg(&args, 1)).ok_or_else(|| rt_err("CFrame expected"))?;
            if name == "SetPrimaryPartCFrame" {
                let primary = primary_part_frame(lua, this, name)?;
                move_model(lua, this, cf.0, Some(primary), true)?;
            } else {
                pivot_to(lua, this, cf.0)?;
            }
            none()
        }
        "MoveTo" => {
            let v = opt_ud::<LVector3>(&arg(&args, 1)).ok_or_else(|| rt_err("Vector3 expected"))?;
            let pivot = model_pivot(&*world(lua)?, this);
            pivot_to(
                lua,
                this,
                Xform {
                    pos: v.0,
                    rot: pivot.rot,
                },
            )?;
            none()
        }
        "GetMass" => {
            let s = part_size(lua, this)?;
            one(Value::Number((s.x * s.y * s.z * mech::PART_DENSITY) as f64))
        }
        "ApplyImpulse" => {
            let imp =
                opt_ud::<LVector3>(&arg(&args, 1)).ok_or_else(|| rt_err("Vector3 expected"))?;
            let s = part_size(lua, this)?;
            let mass = (s.x * s.y * s.z * mech::PART_DENSITY).max(1e-4);
            let mut w = world(lua)?;
            let v = w.velocities.get(&this).copied().unwrap_or(Vec3::ZERO);
            w.velocity_requests.push((this, v + imp.0 / mass));
            none()
        }
        "GetState" => {
            let name = world(lua)?
                .humanoid_states
                .get(&this)
                .copied()
                .unwrap_or("Running");
            match LEnumItem::from_name("HumanoidStateType", name) {
                Some(item) => one(crate::ltypes::enum_value(lua, item)?),
                None => one(Value::Nil),
            }
        }
        "TakeDamage" => {
            let dmg = num(&arg(&args, 1)).unwrap_or(0.0);
            let shielded = {
                let w = world(lua)?;
                let d = w.d();
                d.dom
                    .get_by_ref(this)
                    .map(|i| i.parent())
                    .is_some_and(|p| d.find_child(p, "ForceField").is_some())
            };
            if !shielded {
                let h = match world(lua)?.d().prop(this, "Health") {
                    Some(Variant::Float32(h)) => h as f64,
                    _ => 100.0,
                };
                newindex(lua, this, "Health", Value::Number(h - dmg))?;
            }
            none()
        }
        "Fire" => {
            let rest: Vec<Value> = args.iter().skip(1).cloned().collect();
            world(lua)?.fire(this, "Event", rest);
            none()
        }
        "FireServer" => {
            if world(lua)?.side != Side::Client {
                return Err(rt_err("FireServer can only be called from the client"));
            }
            let payload: Vec<Xfer> = args.iter().skip(1).map(|v| export(v, 0)).collect();
            let mut w = world(lua)?;
            if w.has_peer {
                w.outbox.push(RemoteMsg {
                    inst: this,
                    kind: RemoteKind::Event,
                    args: payload,
                });
            }
            none()
        }
        "FireClient" | "FireAllClients" => {
            if world(lua)?.side != Side::Server {
                return Err(rt_err(format!("{name} can only be called from the server")));
            }
            if name == "FireClient" && opt_inst(&arg(&args, 1)).is_none() {
                return Err(rt_err("FireClient: player argument must be a Player"));
            }
            // One client: FireClient(player, …) and FireAllClients(…) both reach it,
            // except FireAllClients before any Player has joined has no recipients
            // (Roblox does not replay pre-join FireAllClients to future players).
            let skip = if name == "FireClient" { 2 } else { 1 };
            let payload: Vec<Xfer> = args.iter().skip(skip).map(|v| export(v, 0)).collect();
            let mut w = world(lua)?;
            let has_recipient = if name == "FireAllClients" {
                let d = w.d();
                d.find_child(d.dom.root_ref(), "Players").is_some_and(|players| {
                    d.dom.get_by_ref(players).is_some_and(|i| {
                        i.children()
                            .iter()
                            .any(|c| d.class_of(*c).is_some_and(|k| k == "Player"))
                    })
                })
            } else {
                true
            };
            if w.has_peer && has_recipient {
                w.outbox.push(RemoteMsg {
                    inst: this,
                    kind: RemoteKind::Event,
                    args: payload,
                });
            }
            none()
        }
        "GetPlayers" => {
            let kids: Vec<Ref> = {
                let w = world(lua)?;
                let d = w.d();
                d.dom
                    .get_by_ref(this)
                    .map(|i| {
                        i.children()
                            .iter()
                            .copied()
                            .filter(|c| d.class_of(*c).is_some_and(|k| k == "Player"))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            one(Value::Table(list(lua, kids)?))
        }
        "GetPlayerFromCharacter" => {
            let ch = opt_inst(&arg(&args, 1));
            let found = {
                let w = world(lua)?;
                let d = w.d();
                ch.and_then(|ch| {
                    d.dom.get_by_ref(this)?.children().iter().copied().find(
                        |p| matches!(d.prop(*p, "Character"), Some(Variant::Ref(c)) if c == ch),
                    )
                })
            };
            one(opt_ref_value(lua, found)?)
        }
        "LoadCharacter" => {
            world(lua)?.load_character.push(this);
            none()
        }
        // Studio's edit DataModel (measured with a plugin, 0.747): IsEdit,
        // IsClient, IsServer and IsStudio true, IsRunning and IsRunMode false.
        "IsClient" => {
            let w = world(lua)?;
            one(Value::Boolean(w.side == Side::Client || w.mode == RunMode::Edit))
        }
        "IsServer" => one(Value::Boolean(world(lua)?.side == Side::Server)),
        // Studio Edit / Run / Play Solo run inside Studio (true); a joined
        // network client (RunMode::Client) is a production client (false),
        // matching `program_vm` and Roblox. Games branch on this (e.g.
        // PromptPurchase / social shop guards).
        "IsStudio" => one(Value::Boolean(world(lua)?.mode != RunMode::Client)),
        "IsRunning" => one(Value::Boolean(world(lua)?.mode != RunMode::Edit)),
        "IsRunMode" => one(Value::Boolean(world(lua)?.mode == RunMode::Run)),
        "IsEdit" => one(Value::Boolean(world(lua)?.mode == RunMode::Edit)),
        "IsKeyDown" => {
            let k = opt_ud::<LEnumItem>(&arg(&args, 1))
                .ok_or_else(|| rt_err("Enum.KeyCode expected"))?;
            one(Value::Boolean(world(lua)?.keys_down.contains(&k.name)))
        }
        _ => ext::call_routed(lua, name, this, &args, m.domains),
    }
}

// ---------------------------------------------------------------- prelude

/// Lua side of the runtime: everything that yields, plus the signal type.
const PRELUDE: &str = r##"
local rs_wait, rs_wait_signal, rs_output, rs_connect, rs_load_module, rs_index, rs_newindex, thread_actor = ...
local yield, running = coroutine.yield, coroutine.running
local actor_desync = setmetatable({}, { __mode = "k" })

-- Engine calls return (ok, ...) and errors are rethrown here without a
-- position, like Roblox's own: pcall gets "X is not a valid member of …"
-- alone (a test place warns "DataStore unavailable: You must
-- publish …"), and Output puts the script and line in the stack after it.
local function check(ok, ...)
    if ok then return ... end
    error((...), 0)
end
local function inst_index(self, key) return check(rs_index(self, key)) end
local function inst_newindex(self, key, value) check(rs_newindex(self, key, value)) end
local function wrap(f) return function(...) return check(f(...)) end end

-- A signal is a userdata over { __inst, __name } (ltypes LSignal), its
-- methods these.
local Signal = {}
-- Events whose Connect / Wait want a capability (API dump Security /
-- Capabilities, checked for the calling thread: src/security.rs).
local rs_identity, sec_event, sec_names = __rs_identity, __rs_sec_event, __rs_sec_event_names
local function gate(self, verb)
    if sec_names[self.__name] then
        local ok, e = sec_event(self.__inst, self.__name, verb)
        if not ok then error(e, 0) end
    end
end
-- Studio: a non-function still answers a (dead) Connection; the failure
-- goes to Output as an error, not to the caller (RE-DATATYPES signal.*).
local function noop() end
local function connect(self, fn, once)
    gate(self, "connect")
    if type(fn) ~= "function" then
        rs_output("error", "Attempt to connect failed: Passed value is not a function")
        local c = rs_connect(self.__inst, self.__name, noop, once, true)
        c:Disconnect()
        return c
    end
    return rs_connect(self.__inst, self.__name, fn, once, false)
end
function Signal:Connect(fn) return connect(self, fn, false) end
function Signal:Once(fn) return connect(self, fn, true) end
Signal.connect = Signal.Connect
-- ExtraSpace->actor resolution (0.751 0x101458114): check the active
-- coroutine's bound Actor first (inherited across require, task.spawn/defer/
-- delay, and signal connections), then fall back to the call stack.
local getfenv, rawget_, typeof_ = getfenv, rawget, typeof
local function actor_of_instance(inst)
    if typeof_(inst) ~= "Instance" then return nil end
    local ok, a = pcall(function() return inst:FindFirstAncestorWhichIsA("Actor") end)
    return ok and a or nil
end
local function current_actor()
    local bound = thread_actor[running()]
    if bound ~= nil then
        if bound == false then return nil end
        return bound
    end
    for level = 2, 64 do
        local ok, env = pcall(getfenv, level)
        if not ok then break end
        if type(env) == "table" then
            local s = rawget_(env, "script")
            local a = actor_of_instance(s)
            if a ~= nil then return a end
        end
    end
    return nil
end
local function caller_script_actor()
    for level = 2, 64 do
        local ok, env = pcall(getfenv, level)
        if not ok then break end
        if type(env) == "table" then
            local s = rawget_(env, "script")
            if typeof_(s) == "Instance" then
                return s, actor_of_instance(s)
            end
        end
    end
    return nil, nil
end
function Signal:ConnectParallel(fn)
    if actor_desync[running()] then
        error("Function Event.ConnectParallel is not safe to call in parallel", 0)
    end
    local actor = current_actor()
    if actor == nil then error("Scripts that connect in parallel must be rooted under an Actor.", 0) end
    local s, s_actor = caller_script_actor()
    if s ~= nil and not s:IsA("ModuleScript") and s_actor ~= actor then
        error("The currently executing script thread is not associated with the script's Actor.", 0)
    end
    return connect(self, fn, false)
end
if type(task) == "table" then
    function task.desynchronize()
        if current_actor() == nil then
            error("task.desynchronize() can only be called from inside an Actor", 0)
        end
        actor_desync[running()] = true
    end
    function task.synchronize()
        actor_desync[running()] = nil
    end
end
function Signal:Wait()
    gate(self, "wait")
    rs_wait_signal(self.__inst, self.__name, running())
    return yield()
end
Signal.wait = Signal.Wait
function __rs_new_signal(inst, name)
    return __rs_make_signal({ __inst = inst, __name = name }, Signal)
end

function task.wait(t)
    rs_wait(running(), tonumber(t) or 0, false)
    return yield()
end
function wait(t)
    rs_wait(running(), tonumber(t) or 0, true)
    local elapsed = yield()
    return elapsed, time()
end

local function fmt(...)
    local n = select("#", ...)
    local parts = table.create(n)
    for i = 1, n do parts[i] = tostring((select(i, ...))) end
    return table.concat(parts, " ")
end
function print(...)
    local src, line = debug.info(2, "sl")
    rs_output("print", fmt(...), src, line)
end
function warn(...)
    local src, line = debug.info(2, "sl")
    rs_output("warn", fmt(...), src, line)
end

-- One module cache per identity: a command-bar require (identity 1) must
-- not hand game scripts its result, and Studio runs the module again.
local loaded_by, loading_by = {}, {}
local asset_modules, asset_loading = {}, {}
local NIL_RESULT = newproxy(false) -- a module that returned nil, cached
local FAILED = newproxy(false) -- a module whose code raised
-- Require by string (Luau's require-by-string, as Studio's own messages
-- read): "./X" is a sibling of the requiring script, "../X" one level up,
-- "@self/X" its child, "@game/Service/X" from the DataModel (estimated); ".." inside a
-- path goes to the parent. Children are found, not waited for.
local function require_path(path, ctx)
    -- Studio's require raises without a position (RE-GLOBALS.md require.*).
    local function fail(why) error(string.format('error requiring "%s": %s', path, why), 0) end
    local node, rest
    local game_rest = path:match("^@game/(.*)$")
    if game_rest and game then
        -- Deferred/engine chunks have no requiring script; an absolute
        -- @game path needs none (UniversalApp's deferred bundled chunk
        -- requires `@game/CorePackages/LuauForgeChunks/bundled` this way).
        node, rest = game, game_rest
    elseif typeof(ctx) ~= "Instance" then
        fail("could not get requiring context")
    elseif path:sub(1, 2) == "./" then
        node, rest = ctx.Parent, path:sub(3)
    elseif path:sub(1, 3) == "../" then
        node, rest = ctx.Parent and ctx.Parent.Parent, path:sub(4)
    elseif path:sub(1, 1) == "@" then
        local alias
        alias, rest = path:match("^@([^/]*)/?(.*)$")
        if alias == "self" then node = ctx
        elseif alias == "game" then node = game
        else fail('could not resolve alias "' .. tostring(alias) .. '"') end
    else
        fail("require path must start with a valid prefix: ./, ../, or @")
    end
    if not node then fail("could not get parent of requiring context") end
    for comp in rest:gmatch("[^/]+") do
        if comp == ".." then
            node = node.Parent
            if not node then fail('could not get parent of component "' .. comp .. '"') end
        elseif comp ~= "." then
            local c = node:FindFirstChild(comp)
            if not c then fail('could not resolve child component "' .. comp .. '"') end
            node = c
        end
    end
    return node
end
local function require_impl(m, script)
    if type(m) == "string" then
        -- The requiring script: the calling function's environment's `script`.
        m = require_path(m, script or __rs_caller_script())
    end
    -- false is asset id 0 (measured); the client may not load assets.
    if type(m) == "boolean" then m = 0 end
    -- (The edit DataModel is client and server at once: plugins require
    -- asset modules there, as F3X does; Studio measured "function".)
    -- (IsEdit needs PluginOrOpenCloud: a game script that can't ask is not
    -- a plugin in the edit DataModel.)
    local function in_edit()
        local ok, edit = pcall(function() return game:GetService("RunService"):IsEdit() end)
        return ok and edit
    end
    if type(m) == "number" and game:GetService("RunService"):IsClient() and not in_edit() then
        error(string.format("require(assetId) cannot be called from a client.  assetId = %d", m), 0)
    end
    if type(m) == "number" then
        -- An asset id: cache the loaded MainModule per id (Studio loads and
        -- executes each asset module once per VM so multiple scripts requiring
        -- the same id share its state, even across concurrent yields).
        local id = m
        local main = asset_modules[id]
        if not main then
            if asset_loading[id] then
                while asset_loading[id] do task.wait() end
                main = asset_modules[id]
            else
                asset_loading[id] = true
                local ok, model = pcall(function()
                    return game:GetService("InsertService"):LoadAsset(id)
                end)
                local found = ok and model and model:FindFirstChild("MainModule", true)
                if found and found:IsA("ModuleScript") then
                    asset_modules[id] = found
                    main = found
                end
                asset_loading[id] = nil
            end
        end
        if not (main and main:IsA("ModuleScript")) then
            error(string.format('Downloading asset failed for asset id %d.  Is the asset id correct and is the asset type "Model"?', id), 0)
        end
        m = main
    end
    if typeof(m) ~= "Instance" or not m:IsA("ModuleScript") then
        error("Attempted to call require with invalid argument(s).", 0)
    end
    local ident = rs_identity()
    local mod_actor = actor_of_instance(m) or current_actor()
    local scope_key = mod_actor or false
    local loaded_scopes, loading_scopes = loaded_by[ident], loading_by[ident]
    if not loaded_scopes then
        loaded_scopes, loading_scopes = {}, {}
        loaded_by[ident], loading_by[ident] = loaded_scopes, loading_scopes
    end
    local loaded, loading = loaded_scopes[scope_key], loading_scopes[scope_key]
    if not loaded then
        loaded, loading = {}, {}
        loaded_scopes[scope_key], loading_scopes[scope_key] = loaded, loading
    end
    local v = loaded[m]
    if v == FAILED then error("Requested module experienced an error while loading", 0) end
    if v ~= nil then return (if v == NIL_RESULT then nil else v) end
    if loading[m] then
        -- Another script is still loading it (the module yielded): wait for
        -- that, like Roblox. The same thread asking again is a real cycle.
        if loading[m] == running() then error("Requested module was required recursively", 0) end
        while loading[m] do task.wait() end
        v = loaded[m]
        if v ~= nil and v ~= FAILED then return (if v == NIL_RESULT then nil else v) end
        error("Requested module experienced an error while loading", 0)
    end
    loading[m] = running()
    -- Compiling a streamed module can fail while its code is still missing.
    -- A failed load must not leave a permanent false recursive-require marker.
    local compiled, f = pcall(rs_load_module, m)
    if not compiled then
        loading[m] = nil
        error(f, 0)
    end
    local memoryCategory = __ac_scene_mem_begin(m)
    local th = running()
    local prev_actor = thread_actor[th]
    if mod_actor ~= nil then
        thread_actor[th] = mod_actor
    end
    local mod_tb = nil
    local res = table.pack(xpcall(f, function(err)
        mod_tb = debug.traceback(nil, 2)
        return err
    end))
    thread_actor[th] = prev_actor
    __ac_scene_mem_restore(memoryCategory)
    loading[m] = nil
    local ok, r = res[1], res[2]
    if not ok then
        -- The module's own error and stack trace go to Output; the requirer gets
        -- Studio's generic message, and so does every later require of it.
        loaded[m] = FAILED
        rs_output("module_error", tostring(r), mod_tb)
        error("Requested module experienced an error while loading", 0)
    end
    -- One value, which may be nil (a types-only module ends `return nil`);
    -- no return at all, or two values, is the error.
    if res.n ~= 2 then error("Module code did not return exactly one value", 0) end
    loaded[m] = if r == nil then NIL_RESULT else r
    return r
end
-- One require for every script, as Studio's: the requiring script for a
-- path is read from the calling function's environment by
-- __rs_caller_script (src/globals_parity.rs), not getfenv, which would clear
-- the caller's safeenv flag and with it Luau's fast paths.
function require(m) return require_impl(m, nil) end

__rs_lua_methods = {}
-- A Lua-written method called on the wrong thing fails as Roblox's own do
-- (Adonis: `RemoteFunction.InvokeServer(workspace)` must say exactly this).
-- typeof only: a script's proxy userdata must not see an __index.
function __rs_member_check(self, class, name)
    if typeof(self) ~= "Instance" or not self:IsA(class) then
        error("Expected ':' not '.' calling member function " .. name, 0)
    end
end
local member = __rs_member_check
function __rs_lua_methods.WaitForChild(self, name, timeout)
    -- Studio validates the timeout before looking anything up: a number
    -- that is not greater than 0 (0, a negative, NaN — NaN fails the
    -- comparison too) raises, even when the child is already there. A
    -- non-number timeout is no timeout at all.
    if type(timeout) == "number" and not (timeout > 0) then
        error("illegal argument #2 (timeOut must be greater than 0)", 2)
    end
    if type(timeout) ~= "number" then timeout = nil end
    local c = self:FindFirstChild(name)
    if c then return c end
    -- Studio names the instance as it was at the call (a test place's
    -- CharacterAdded handler: 'Player:WaitForChild("Torso")', unparented).
    local start, warned, full = os.clock(), false, self:GetFullName()
    -- The timeout and the warning run on the scheduler's clock
    -- (elapsedTime), widened by the CPU clock so a hitch cannot delay
    -- them past Studio's: virtual time races ahead of os.clock when the
    -- host steps frames (in tests a 0.05s timeout never fired: the
    -- poller woke every frame but the CPU clock had barely moved), and
    -- the two track each other on device.
    local vstart = elapsedTime and elapsedTime() or 0
    local function waited()
        local v = elapsedTime and elapsedTime() or vstart
        return math.max(os.clock() - start, v - vstart)
    end
    -- Studio's warning names the script line that waits, not this prelude.
    local lvl, src, line = 2, nil, nil
    repeat
        src, line = debug.info(lvl, "sl")
        lvl += 1
    until src == nil or (src ~= "[C]" and not string.find(src, "rustudio.", 1, true))
    -- The waiting thread resumes when the child is added, from that
    -- ChildAdded, so it runs before the handlers of anything added after
    -- it, as Roblox's event-driven WaitForChild does. (Polled once a frame,
    -- it ran after them: a game's tool controller equips the first tool
    -- whose handler is built; one tool's handler waits on its ToolWeld,
    -- which arrives in the batch that also brings a second tool, and the
    -- second tool was equipped instead.) A tick each frame still checks the
    -- name (a renamed child), the timeout and the warning.
    local thread, armed, waiting = coroutine.running(), false, true
    local key = tostring(name)
    local function wake()
        if armed and coroutine.status(thread) == "suspended" then
            armed = false
            task.spawn(thread)
        end
    end
    local added = self.ChildAdded:Connect(function(child)
        if child.Name == key then wake() end
    end)
    task.spawn(function()
        while waiting and coroutine.status(thread) ~= "dead" do
            task.wait()
            wake()
        end
        added:Disconnect()
    end)
    while true do
        armed = true
        coroutine.yield()
        c = self:FindFirstChild(name)
        if c then break end
        if timeout and waited() >= timeout then break end
        if not timeout and not warned and waited() >= 5 then
            warned = true
            rs_output("warn_stack", "Infinite yield possible on '" .. full .. ":WaitForChild(\"" .. tostring(name) .. "\")'", debug.traceback(nil, 2), line)
        end
    end
    waiting = false
    added:Disconnect()
    return c
end
-- Invoke before the callback exists yields until it is set: a
-- BindableFunction's Invoke "yields until the corresponding callback is
-- found" (and never resumes if none is ever set), and a RemoteFunction
-- queues invocations until OnServerInvoke / OnClientInvoke is assigned
-- (both class pages). Erroring "OnInvoke is not set" instead broke every
-- LocalScript that starts before the one that sets the callback (a
-- character's Controls script invoking a RemoteFunction-style
-- BindableFunction that a 70k-line renderer LocalScript sets up).
local function __rs_wait_callback(self, key)
    local cb = __rs_get_callback(self, key)
    while not cb do
        task.wait()
        cb = __rs_get_callback(self, key)
    end
    return cb
end
function __rs_lua_methods.Invoke(self, ...)
    member(self, "BindableFunction", "Invoke")
    local cb = __rs_wait_callback(self, "OnInvoke")
    return cb(...)
end
function __rs_lua_methods.InvokeServer(self, ...)
    member(self, "RemoteFunction", "InvokeServer")
    local cb = __rs_wait_callback(self, "OnServerInvoke")
    return cb(game:GetService("Players").LocalPlayer, ...)
end
function __rs_lua_methods.InvokeClient(self, player, ...)
    member(self, "RemoteFunction", "InvokeClient")
    error("InvokeClient can only be called from the server", 2)
end

return inst_index, inst_newindex, wrap
"##;

// ---------------------------------------------------------------- runtime

/// `getmetatable` of every bridge object answers "The metatable is locked",
/// as in Studio: one throwaway object of each type.
fn lock_bridge(lua: &Lua) -> mlua::Result<()> {
    use crate::cmeta::lock;
    lock(lua, &lua.create_userdata(LInst(Ref::none()))?)?;
    lock(lua, &lua.create_userdata(LObj(Ref::none()))?)?;
    lock(lua, &lua.create_userdata(LConn { key: (Ref::none(), String::new()), id: 0 })?)?;
    let sig: AnyUserData = lua
        .globals()
        .get::<Function>("__rs_make_signal")?
        .call((lua.create_table()?, lua.create_table()?))?;
    lock(lua, &sig)?;
    crate::ltypes::lock_enums(lua)
}

/// Turns a Lua error into one Output line: `Script.Path:line: message`.
/// Preserves short multi-line validation reasons (such as CorePackage `t`
/// schema errors) joined with ` | `, stopping before any embedded stack trace.
pub fn describe_error(e: &mlua::Error) -> String {
    fn format_lines(m: &str) -> String {
        let mut out = String::new();
        for line in m
            .lines()
            .take_while(|l| !l.trim_start().starts_with("stack traceback:"))
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(4)
        {
            if !out.is_empty() {
                out.push_str(" | ");
            }
            out.push_str(line);
            if out.len() >= 384 {
                break;
            }
        }
        out
    }
    fn cause_msg(e: &mlua::Error) -> String {
        match e {
            mlua::Error::RuntimeError(m) => format_lines(m),
            mlua::Error::SyntaxError { message, .. } => format_lines(message),
            mlua::Error::CallbackError { cause, .. } => cause_msg(cause),
            mlua::Error::WithContext { cause, .. } => cause_msg(cause),
            other => format_lines(&other.to_string()),
        }
    }
    // Errors raised from Rust callbacks are engine errors: the message
    // alone, as Studio prints "Downloading asset failed for asset id …"
    // (round 26); where it happened is the stack after it (callback_origin).
    let m = cause_msg(e);
    match m.strip_prefix(crate::cmeta::LOCATED) {
        Some(rest) => rest.to_string(),
        None => m,
    }
}

/// Where a Rust callback's error was raised: the first Lua frame of its
/// traceback.
fn callback_origin(e: &mlua::Error) -> Option<(String, u32)> {
    let mlua::Error::CallbackError { traceback, .. } = e else {
        return None;
    };
    for line in traceback.lines() {
        let tok = line.split_whitespace().next().unwrap_or("");
        if tok.is_empty() || tok.starts_with('[') || tok.starts_with("stack") {
            continue;
        }
        if let Some((src, ln)) = tok.trim_end_matches(':').rsplit_once(':') {
            if let Ok(ln) = ln.parse::<u32>() {
                if !src.starts_with("rustudio.") {
                    return Some((src.to_string(), ln));
                }
            }
        }
    }
    None
}

fn actor_ancestor(lua: &Lua, r: Ref) -> Option<Ref> {
    let w = world(lua).ok()?;
    let d = w.d();
    let mut cur = r;
    while let Some(inst) = d.dom.get_by_ref(cur) {
        let p = inst.parent();
        if p.is_none() {
            break;
        }
        if d.class_of(p).is_some_and(|c| doc::is_a(c.as_str(), "Actor")) {
            return Some(p);
        }
        cur = p;
    }
    None
}

fn current_actor_ref(lua: &Lua, fallback_script: Option<Ref>) -> Option<Ref> {
    if let Ok(tbl) = lua.named_registry_value::<Table>("rustudio_thread_actor") {
        let cur = lua.current_thread();
        if let Ok(Value::UserData(ud)) = tbl.raw_get::<Value>(cur) {
            if let Ok(inst) = ud.borrow::<LInst>() {
                if !inst.0.is_none() {
                    return Some(inst.0);
                }
            }
        }
    }
    if let Some(script) = fallback_script {
        if let Some(actor) = actor_ancestor(lua, script) {
            return Some(actor);
        }
    }
    let th_ptr = lua.current_thread().to_pointer() as usize;
    domains::assets_cloud::scene::thread_script(lua, th_ptr)
        .and_then(|script| actor_ancestor(lua, script))
}

pub(crate) fn bind_thread_actor(lua: &Lua, target: &Thread, actor: Option<Ref>) {
    let Some(actor) = actor else { return };
    if actor.is_none() {
        return;
    }
    let Ok(tbl) = lua.named_registry_value::<Table>("rustudio_thread_actor") else { return };
    if let Ok(v) = opt_ref_value(lua, Some(actor)) {
        let _ = tbl.raw_set(target.clone(), v);
    }
}

fn propagate_thread_actor(lua: &Lua, target: &Thread, fallback_script: Option<Ref>) {
    if let Ok(tbl) = lua.named_registry_value::<Table>("rustudio_thread_actor") {
        if let Ok(existing) = tbl.raw_get::<Value>(target.clone()) {
            if !existing.is_nil() {
                return;
            }
        }
    }
    bind_thread_actor(lua, target, current_actor_ref(lua, fallback_script));
}

fn thread_arg(lua: &Lua, v: Option<Value>, what: &str) -> mlua::Result<Thread> {
    match v {
        Some(Value::Function(f)) => {
            let owner = script_of_function(&f);
            let th = domains::assets_cloud::scene::create_thread(lua, f)?;
            propagate_thread_actor(lua, &th, owner);
            Ok(th)
        }
        Some(Value::Thread(t)) => {
            propagate_thread_actor(lua, &t, None);
            Ok(t)
        }
        _ => Err(rt_err(format!("{what} expects a function or thread"))),
    }
}

/// Luau feature flags Roblox ships on. The compiler flags reuse a dead
/// local's register (Luau 745); without them a big script like Place A'
/// Weapons client fails with "Out of local registers". Flags are global and
/// must be set before any VM exists or compiles, so this runs once.
pub fn luau_flags() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        for f in ["LuauCompileReuseLocalRegs", "LuauCompileReuseLowersLimit", "LuauConst2"] {
            if Lua::set_fflag(f, true).is_err() {
                eprintln!("rustudio: Luau flag {f} missing");
            }
        }
        // RUSTUDIO_LUAU_FLAGS="LuauFastpcall,LuauCostModel=false": more
        // of Luau's own feature flags (vendor/luau0-src/luau, LUAU_FASTFLAG;
        // off by default in the open-source build), to try one on a device
        // (adb shell setprop debug.rustudio.env …, docs/ANDROID.md).
        if let Ok(list) = std::env::var("RUSTUDIO_LUAU_FLAGS") {
            for item in list.split([',', ' ']).map(str::trim).filter(|s| !s.is_empty()) {
                let (name, on) = match item.split_once('=') {
                    Some((n, v)) => (n.trim(), !matches!(v.trim(), "0" | "false" | "off")),
                    None => (item, true),
                };
                if Lua::set_fflag(name, on).is_err() {
                    eprintln!("rustudio: Luau flag {name} missing (RUSTUDIO_LUAU_FLAGS)");
                }
            }
        }
    });
}

impl Runtime {
    pub fn new() -> Result<Self, String> {
        domains::plugin_api::freeze();
        luau_flags();
        let lua = Lua::new();
        // Tighten Luau's incremental GC on low-RAM devices so the Lua heap
        // stays closer to live memory instead of defaulting to 200% headroom.
        match rustudio_core::heap::memory_tier() {
            rustudio_core::heap::MemoryTier::UltraLow => lua.gc_tune(140, 250),
            rustudio_core::heap::MemoryTier::Low => lua.gc_tune(165, 220),
            _ => {}
        }
        // Scripts marked --!native (and @native functions) run as native
        // code, as in Roblox (vendor mlua state/raw.rs: other chunks are
        // interpreted). RUSTUDIO_NO_NATIVE=1: everything interpreted.
        let native_on = !std::env::var_os("RUSTUDIO_NO_NATIVE").is_some_and(|v| v != "0");
        if !native_on {
            lua.enable_jit(false);
        }
        // Their native code is built in the frames after they load
        // (native_drain), not while Play starts. RUSTUDIO_NATIVE_NOW=1: at
        // the load, as before.
        lua.set_app_data(NativeQueue {
            on: native_on && !std::env::var_os("RUSTUDIO_NATIVE_NOW").is_some_and(|v| v != "0"),
            ..Default::default()
        });
        rustudio_core::load_trace::mark("runtime: Lua made");
        // RUSTUDIO_DETERMINISTIC (test runs): Luau seeds math.random from the time and the
        // state's address; the default Animate script rolls its weighted variants with it,
        // and the chosen pose shapes the character. Seeded by creation order instead.
        if rbx_dom_weak::deterministic() {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let _ = lua.load(format!("math.randomseed({n})")).exec();
        }
        routes::install_atoms(&lua);
        rustudio_core::load_trace::mark("runtime: atoms");
        crate::globals_parity::init_vm(&lua);
        rustudio_core::load_trace::mark("runtime: globals parity");
        // Studio compiles scripts at Luau -O1 (no inlining), so Output stacks
        // keep every frame; -O2 inlined local functions out of error stacks.
        // Studio's other compile options:
        // `Vector3.new` is Luau's vector constructor (the LBF_VECTOR fastcall:
        // no call into the engine for `Vector3.new(x, y, z)` with numbers),
        // and these globals stay mutable (not cached as imports).
        // (bytecode_cache::compiler: the same settings for its cached scripts)
        lua.set_compiler(crate::bytecode_cache::compiler_for(lua.backend()));
        lua.set_app_data(Sched::default());
        lua.set_app_data(Signals::default());
        lua.set_app_data(signal_timing::Reentry::default());
        let weak = lua.create_table().map_err(|e| e.to_string())?;
        let mt = lua.create_table().map_err(|e| e.to_string())?;
        mt.raw_set("__mode", "v").map_err(|e| e.to_string())?;
        weak.set_metatable(Some(mt)).map_err(|e| e.to_string())?;
        let sigs = lua.create_table().map_err(|e| e.to_string())?;
        let sig_mt = lua.create_table().map_err(|e| e.to_string())?;
        // Luau's 's' mode shrinks sparse weak tables after collection. A
        // burst of Connect calls leaves few live signal wrappers, so later
        // GC cycles should only scan the signal states still held by Lua.
        sig_mt.raw_set("__mode", "vs").map_err(|e| e.to_string())?;
        sigs.set_metatable(Some(sig_mt)).map_err(|e| e.to_string())?;
        lua.set_app_data(Cache { weak: Some(weak), sigs: Some(sigs), ..Default::default() });
        lua.set_app_data(Budget { start: None, timed_out: false, timeout: None, client_mode: false });
        lua.set_app_data(ProfileDepth::default());
        security::install_thread_hook(&lua).map_err(|e| e.to_string())?;
        let callbacks = lua.interrupt_slot_ptr() as usize;
        lua.set_interrupt(move |lua| {
            // A resume that timed out stays interrupted at every edge.
            if lua.app_data_ref::<Budget>().is_some_and(|b| b.timed_out && b.start.is_some()) {
                return Err(rt_err("Script timeout: exhausted allowed execution time"));
            }
            // Armed by the watchdog (interrupt_watchdog): one check, then off.
            interrupt_watchdog::disarm(callbacks);
            let start = lua.app_data_ref::<Budget>().and_then(|b| b.start);
            {
                if let Some(s) = start {
                    // Studio Settings > Debugger > Script Timeout Length
                    // (0 or less: no limit; the default without the store).
                    // Live player sessions (`RunMode::Client`) give large
                    // modules (e.g. 70k-line scripts) at least 60s when not
                    // explicitly overridden by ScriptContext:SetTimeout.
                    let (override_limit, client_mode) = lua
                        .app_data_ref::<Budget>()
                        .map_or((None, false), |b| (b.timeout, b.client_mode));
                    let mut limit = override_limit.unwrap_or_else(|| {
                        domains::settings_host::num(
                            "Studio",
                            "ScriptTimeoutLength",
                            mech::SCRIPT_TIMEOUT_S as f64,
                        )
                    });
                    if override_limit.is_none() && client_mode && limit > 0.0 {
                        limit = limit.max(60.0);
                    }
                    if limit > 0.0 && s.elapsed() > Duration::from_secs_f64(limit.min(1e9)) {
                        // Name the script and line that ran too long.
                        let at = (0..32)
                            .map_while(|level| {
                                lua.inspect_stack(level, |d| {
                                    let src = d
                                        .source()
                                        .short_src
                                        .map(|s| s.trim_start_matches(['=', '@']).to_string())
                                        .unwrap_or_default();
                                    (src, d.current_line())
                                })
                            })
                            .find(|(s, _)| {
                                !s.is_empty() && !s.starts_with("rustudio.") && s != "[C]"
                            });
                        if let Some(mut b) = lua.app_data_mut::<Budget>() {
                            b.timed_out = true;
                        }
                        // Keep the interrupt armed (see Budget::timed_out).
                        interrupt_watchdog::rearm(callbacks);
                        return Err(rt_err(match at {
                            Some((s, Some(l))) => {
                                format!("{s}:{l}: Script timeout: exhausted allowed execution time")
                            }
                            Some((s, None)) => {
                                format!("{s}: Script timeout: exhausted allowed execution time")
                            }
                            None => "Script timeout: exhausted allowed execution time".to_string(),
                        }));
                    }
                }
            }
            Ok(mlua::VmState::Continue)
        });
        let shared = lua.create_table().map_err(|e| e.to_string())?;
        crate::script_profiler::attach(&lua, lua.interrupt_slot_ptr());
        interrupt_watchdog::register(lua.interrupt_slot_ptr());
        let rt = Runtime {
            lua,
            shared,
            callbacks,
            gc_pressure_epoch: std::sync::atomic::AtomicU64::new(
                rustudio_core::heap::memory_pressure_epoch(),
            ),
        };
        rustudio_core::load_trace::mark("runtime: hooks");
        rt.install().map_err(|e| describe_error(&e))?;
        rustudio_core::load_trace::mark("runtime: installed");
        Ok(rt)
    }

    fn install(&self) -> mlua::Result<()> {
        let lua = &self.lua;
        let g = lua.globals();
        install(lua, &g)?;

        let inst = lua.create_table()?;
        inst.set(
            "new",
            lua.create_function(|lua, (class, parent): (String, Value)| {
                security::check_create(lua, &class)?;
                if !doc::is_script_creatable(&class) {
                    return Err(rt_err(format!(
                        "Unable to create an Instance of type \"{class}\""
                    )));
                }
                let r = {
                    let mut w = world(lua)?;
                    // The constructor's Name (BindableEvent "Event", BloomEffect "Bloom" …).
                    let r = w.dm().dom.insert(
                        Ref::none(),
                        InstanceBuilder::new(class.as_str()).with_name(doc::default_instance_name(&class)),
                    );
                    w.structure_changed = true;
                    r
                };
                domains::assets_cloud::scene::track_instance(lua,r)?;
                if let Some(p) = opt_inst(&parent) {
                    set_parent(lua, r, p)?;
                }
                inst_value(lua, r)
            })?,
        )?;
        // Instance.fromExisting(x): a new instance of x's class with x's
        // properties (not its children), parentless (Studio: Name and
        // values kept, Parent nil).
        inst.set(
            "fromExisting",
            lua.create_function(|lua, v: Value| {
                let src = opt_inst(&v).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
                let class = world(lua)?.d().class_of(src).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
                security::check_create(lua, &class)?;
                if !doc::is_script_creatable(&class) {
                    return Err(rt_err(format!("Unable to create an Instance of type \"{class}\"")));
                }
                let r = {
                    let mut w = world(lua)?;
                    let (name, props) = {
                        let i = w.d().dom.get_by_ref(src).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
                        (i.name.clone(), i.properties.clone())
                    };
                    let b = InstanceBuilder::new(class.as_str()).with_name(name).with_prop_map(props);
                    let r = w.dm().dom.insert(Ref::none(), b);
                    w.structure_changed = true;
                    r
                };
                domains::assets_cloud::scene::track_instance(lua, r)?;
                inst_value(lua, r)
            })?,
        )?;
        g.set("Instance", inst)?;

        let task = lua.create_table()?;
        task.set(
            "spawn",
            lua.create_function(|lua, args: Variadic<Value>| {
                let mut it = args.into_iter();
                let th = thread_arg(lua, it.next(), "task.spawn")?;
                crate::script_profiler::with_entry(
                    crate::script_profiler::EntryKind::Spawn,
                    || (None, None),
                    || resume(lua, &th, it.collect()),
                );
                Ok(th)
            })?,
        )?;
        task.set(
            "defer",
            lua.create_function(|lua, args: Variadic<Value>| {
                let mut it = args.into_iter();
                let th = thread_arg(lua, it.next(), "task.defer")?;
                sched(lua)?.deferred.push_back((th.clone(), it.collect()));
                Ok(th)
            })?,
        )?;
        task.set(
            "delay",
            lua.create_function(|lua, args: Variadic<Value>| {
                let mut it = args.into_iter();
                let t = it.next().and_then(|v| num(&v)).unwrap_or(0.0);
                let th = thread_arg(lua, it.next(), "task.delay")?;
                let now = world(lua)?.time;
                sched(lua)?.schedule(now, t, th.clone(), Some(it.collect()), false);
                Ok(th)
            })?,
        )?;
        task.set(
            "cancel",
            lua.create_function(|lua, th: Thread| {
                let mut s = sched(lua)?;
                s.timers.retain(|t| t.thread != th);
                s.ready.retain(|t| t.thread != th);
                s.deferred.retain(|(t, _)| *t != th);
                Ok(())
            })?,
        )?;
        g.set("task", task)?;
        g.set(
            "spawn",
            lua.create_function(|lua, f: Function| {
                let owner = script_of_function(&f);
                let th = domains::assets_cloud::scene::create_thread(lua, f)?;
                propagate_thread_actor(lua, &th, owner);
                let now = world(lua)?.time;
                sched(lua)?.schedule(now, 0.0, th, Some(Vec::new()), true);
                Ok(())
            })?,
        )?;
        g.set(
            "delay",
            lua.create_function(|lua, (t, f): (f64, Function)| {
                let owner = script_of_function(&f);
                let th = domains::assets_cloud::scene::create_thread(lua, f)?;
                propagate_thread_actor(lua, &th, owner);
                let now = world(lua)?.time;
                sched(lua)?.schedule(now, t, th, Some(Vec::new()), true);
                Ok(())
            })?,
        )?;
        // (time() stays 0 in Studio's edit DataModel: .)
        g.set(
            "time",
            lua.create_function(|lua, ()| {
                let w = world(lua)?;
                Ok(if w.mode == RunMode::Edit { 0.0 } else { w.time })
            })?,
        )?;
        g.set(
            "elapsedTime",
            lua.create_function(|lua, ()| Ok(world(lua)?.time))?,
        )?;
        g.set(
            "tick",
            lua.create_function(|lua, ()| {
                // RUSTUDIO_FIXED_DT runs: game time from a fixed epoch; else
                // --fixed-dt's simulated clock or the wall clock (sim_clock).
                if let Some(t) = fixed_epoch_time(lua) {
                    return Ok(t);
                }
                Ok(rustudio_core::sim_clock::epoch_secs())
            })?,
        )?;
        g.set("shared", lua.create_table()?)?;

        let rs_wait = lua.create_function(|lua, (th, t, legacy): (Thread, f64, bool)| {
            let now = world(lua)?.time;
            sched(lua)?.schedule(now, t, th, None, legacy);
            Ok(())
        })?;
        let rs_wait_signal =
            lua.create_function(|lua, (inst, name, th): (LInst, String, Thread)| {
                let (id, item_changed, touch, pending) = {
                    let mut s = signals(lua)?;
                    s.next_id += 1;
                    let id = s.next_id;
                    let item_changed = name == "ItemChanged";
                    let touch = crate::runtime::TOUCH_EVENTS.contains(&name.as_str());
                    let key = (inst.0, name.clone());
                    s.note_name(inst.0, &name);
                    s.waiters.entry(key.clone()).or_default().push((id, th));
                    let pending = if is_remote_event_signal(&name) {
                        let item = s.remote_queue.get_mut(&key).and_then(VecDeque::pop_front);
                        if s.remote_queue.get(&key).is_some_and(VecDeque::is_empty) {
                            s.remote_queue.remove(&key);
                            s.remote_queue_warned.remove(&key);
                        }
                        item
                    } else {
                        None
                    };
                    (id, item_changed, touch, pending)
                };
                let mut w = world(lua)?;
                w.item_changed |= item_changed;
                w.conn_seq = id;
                if touch {
                    w.note_touch_interest(inst.0, "Touched");
                }
                w.note_event_name(inst.0, &name);
                w.note_listener(inst.0, false);
                if let Some(vals) = pending {
                    w.events.push((inst.0, name, vals, id, 0));
                }
                Ok(())
            })?;
        let rs_output = lua.create_function(
            |lua, (kind, msg, src, line): (String, mlua::LuaString, Option<mlua::LuaString>, Option<i64>)| {
                // Display text crosses here: a script may print/warn
                // binary (buffer output, a hash), and strict UTF-8
                // conversion at this sink failed whole callers with
                // "bad argument #3: ... invalid utf-8" (observed at
                // UniversalApp boot). Lossy is right for an output sink.
                let msg = msg.to_string_lossy();
                let src = src.map(|s| s.to_string_lossy());
                if kind == "module_error" {
                    let tb = src.unwrap_or_default();
                    let mut frames = Vec::new();
                    for raw in tb.lines() {
                        let t = raw.trim();
                        if t.starts_with("rustudio.") {
                            break;
                        }
                        if let Some(f) = parse_frame(t) {
                            frames.push(f);
                        }
                    }
                    report_frames(lua, &mlua::Error::RuntimeError(msg), frames);
                    return Ok(());
                }
                if kind == "warn_stack" {
                    let tb = src.unwrap_or_default();
                    let frames: Vec<_> = tb.lines().filter_map(parse_frame).collect();
                    let mut w = world(lua)?;
                    let loc = frames
                        .first()
                        .map(|(p, l, _)| format!("{p}:{l}"))
                        .unwrap_or_default();
                    let line = if loc.is_empty() { msg } else { format!("{msg}  —  {loc}") };
                    w.output.push((Level::Warn, line));
                    if !frames.is_empty() {
                        let mark = STACK_MARK;
                        w.output.push((Level::Info, format!("{mark}Stack Begin")));
                        for (path, ln, func) in &frames {
                            let text = match func {
                                Some(f) => format!("Script '{path}', Line {ln} - function {f}"),
                                None => format!("Script '{path}', Line {ln}"),
                            };
                            w.output.push((Level::Info, format!("{mark}{text}  —  {path}:{ln}")));
                        }
                        w.output.push((Level::Info, format!("{mark}Stack End")));
                    }
                    return Ok(());
                }
                let src = src.unwrap_or_default();
                let src = src.trim_start_matches(['=', '@']);
                let loc = match line {
                    Some(l) if l > 0 => format!("{src}:{l}"),
                    _ => src.to_string(),
                };
                let level = match kind.as_str() {
                    "warn" => Level::Warn,
                    "error" => Level::Error,
                    _ => Level::Info,
                };
                let line = if loc.is_empty() { msg } else { format!("{msg}  —  {loc}") };
                world(lua)?.output.push((level, line));
                Ok(())
            },
        )?;
        let rs_connect = lua.create_function(
            |lua, (inst, name, f, once, dead): (LInst, String, Function, bool, Option<bool>)| {
                let dead = dead.unwrap_or(false);
                let (id, pending) = {
                    let mut s = signals(lua)?;
                    s.next_id += 1;
                    let id = s.next_id;
                    let key = (inst.0, name.clone());
                    let list = s.conns.entry(key.clone()).or_default();
                    let first = list.is_empty();
                    let owner = script_of_function(&f);
                    let actor = current_actor_ref(lua, owner);
                    list.push(Conn { id, func: f, owner, once, ident: security::current(lua), actor });
                    s.note_connection(&key, owner);
                    if first {
                        s.note_name(inst.0, &name);
                    }
                    let pending: Vec<Vec<Value>> = if !dead && is_remote_event_signal(&name) {
                        if once {
                            let item = s.remote_queue.get_mut(&key).and_then(VecDeque::pop_front);
                            if s.remote_queue.get(&key).is_some_and(VecDeque::is_empty) {
                                s.remote_queue.remove(&key);
                                s.remote_queue_warned.remove(&key);
                            }
                            item.into_iter().collect()
                        } else {
                            s.remote_queue_warned.remove(&key);
                            s.remote_queue
                                .remove(&key)
                                .map(|q| q.into_iter().collect())
                                .unwrap_or_default()
                        }
                    } else {
                        Vec::new()
                    };
                    (id, pending)
                };
                if name == "OnClientEvent" && !pending.is_empty() {
                    log::info!("Live remote runtime: listener connected; scheduling {} buffered OnClientEvent(s)", pending.len());
                }
                if let Some(mut w) = lua.app_data_mut::<World>() {
                    w.conn_seq = id;
                    w.item_changed |= name == "ItemChanged";
                    w.note_touch_interest(inst.0, &name);
                    w.note_event_name(inst.0, &name);
                    w.note_listener(inst.0, true);
                    for vals in pending {
                        w.events.push((inst.0, name.clone(), vals, id, 0));
                    }
                }
                Ok(LConn {
                    key: (inst.0, name),
                    id,
                })
            },
        )?;
        let rs_load_module = lua.create_function(|lua, m: LInst| {
            let shared: Table = lua.named_registry_value("rustudio_shared")?;
            // Compiling and verifying large required modules (~70k lines)
            // happens inside an active coroutine; exclude compile time from
            // the running script's execution timeout budget.
            outside_budget(lua, || compile_script(lua, m.0, &shared))
        })?;
        let rs_index = lua.create_function(|lua, (this, key, atom): (LInst, mlua::LuaString, Option<i32>)| {
            let key = key.to_str()?;
            let key: &str = &key;
            crate::lua_bridge::site(lua, "index", key);
            rustudio_core::bench::api_timed("index", key, || {
                checked1(lua, index_entry(lua, this.0, key, atom.unwrap_or(-1)))
            })
            .inspect(|_| signal_timing::flush_immediate(lua))
        })?;
        let rs_newindex =
            lua.create_function(|lua, (this, key, value, atom): (LInst, mlua::LuaString, Value, Option<i32>)| {
                let key = key.to_str()?;
                let key: &str = &key;
                crate::lua_bridge::site(lua, "newindex", key);
                rustudio_core::bench::api_timed("newindex", key, || {
                    checked1(lua, newindex_entry(lua, this.0, key, value, atom.unwrap_or(-1)).map(|_| Value::Nil))
                })
                .inspect(|_| signal_timing::flush_immediate(lua))
            })?;
        lua.set_named_registry_value("rustudio_shared", self.shared.clone())?;
        // runtime_ext's warn_stack reads the output sink from here: it is
        // a prelude upvalue, never a global a script could call.
        lua.set_named_registry_value("rs_output", rs_output.clone())?;
        let (rs_index_raw, rs_newindex_raw) = (rs_index.clone(), rs_newindex.clone());
        security::install_globals(lua)?;
        let thread_actor = lua.create_table()?;
        let thread_actor_mt = lua.create_table()?;
        thread_actor_mt.set("__mode", "k")?;
        thread_actor.set_metatable(Some(thread_actor_mt))?;
        lua.set_named_registry_value("rustudio_thread_actor", thread_actor.clone())?;
        let (inst_index, inst_newindex, wrap): (Function, Function, Function) =
            lua.load(PRELUDE).set_name("=rustudio.prelude").call((
                rs_wait,
                rs_wait_signal,
                rs_output,
                rs_connect,
                rs_load_module,
                rs_index,
                rs_newindex,
                thread_actor,
            ))?;
        // Roblox's are C functions, and Adonis checks (crates/rustudio-engine/src/cmeta.rs); the
        // prelude's Lua shims stay for anything that calls them directly.
        let _ = (inst_index, inst_newindex);
        let _ = wrap;
        use crate::cmeta::INSTANCE;
        lua.set_named_registry_value(
            "rs_inst_index",
            crate::cmeta::wrap_meta_atom(lua, rs_index_raw, true, &INSTANCE, None)?,
        )?;
        lua.set_named_registry_value("rs_inst_newindex", crate::cmeta::wrap_meta_atom(lua, rs_newindex_raw, true, &INSTANCE, None)?)?;
        let rs_namecall = lua.create_function(|lua, mut args: MultiValue| {
            // The method name: a C string from lua_namecallatom, read now
            // (cmeta::namecall_fn), before anything else can run.
            let name = match args.pop_front() {
                Some(Value::LightUserData(p)) if !p.0.is_null() => {
                    unsafe { std::ffi::CStr::from_ptr(p.0 as *const std::ffi::c_char) }
                }
                _ => return checked(lua, Err(rt_err("attempt to call a nil value"))),
            };
            let atom = match args.pop_front() {
                Some(Value::Integer(a)) => a as i32,
                _ => -1,
            };
            let name = name.to_str().unwrap_or("");
            namecall(lua, name, atom, args)
        })?;
        lua.set_named_registry_value("rs_inst_namecall", crate::cmeta::namecall(lua, rs_namecall)?)?;
        lua.set_named_registry_value("rs_lua_methods", lua.globals().get::<Table>("__rs_lua_methods")?)?;
        lock_bridge(lua)?;
        // Studio's fast member reads (runtime_routes.rs), once the bridge
        // objects exist.
        if let Some((fast, data)) = routes::fast_index_fn(lua) {
            let f: Function = lua.named_registry_value("rs_inst_index")?;
            crate::cmeta::set_fast(lua, &f, fast, data)?;
        }
        if let Some((fast, data)) = routes::fast_newindex_fn(lua) {
            let f: Function = lua.named_registry_value("rs_inst_newindex")?;
            crate::cmeta::set_fast(lua, &f, fast, data)?;
        }
        if let Some((fast, data)) = routes::fast_namecall_fn(lua) {
            let f: Function = lua.named_registry_value("rs_inst_namecall")?;
            crate::cmeta::set_fast_call(lua, &f, fast, data)?;
        }

        // Engine services written in Lua (TweenService, Debris, DataStores…).
        let rs_create = lua.create_function(|lua, class: String| {
            let r = ext::create_any(lua, &class)?;
            inst_value(lua, r)
        })?;
        let rs_fire = lua.create_function(|lua, args: MultiValue| {
            let mut it = args.into_iter();
            let target = it
                .next()
                .and_then(|v| opt_inst(&v))
                .ok_or_else(|| rt_err("__rs_fire: Instance expected"))?;
            let name = match it.next() {
                Some(Value::String(s)) => s.to_str()?.to_string(),
                _ => return Err(rt_err("__rs_fire: event name expected")),
            };
            world(lua)?.fire(target, &name, it.collect());
            signal_timing::flush_immediate(lua);
            Ok(())
        })?;
        // A KeyframeSequence's poses and keyframes as library.luau's
        // parse_sequence reads them, straight from the tree: walking 84k
        // poses through the API took Place B's first spawn 1.4 s. Returns
        // (joints: name → {t, cf, style, dir} in tree order, frames:
        // {t, name, markers = {{name, value}}}, length); the caller sorts.
        g.set(
            "__rs_kfs_parts",
            lua.create_function(|lua, kfs: LInst| {
                let enum_name = |v: Option<Variant>, e: &str, dflt: &str| match v {
                    Some(Variant::Enum(x)) => LEnumItem::from_value(e, x.to_u32())
                        .map(|i| i.name)
                        .unwrap_or_else(|| dflt.to_string()),
                    _ => dflt.to_string(),
                };
                let num = |v: Option<Variant>, dflt: f64| match v {
                    Some(Variant::Float32(f)) => f as f64,
                    Some(Variant::Float64(f)) => f,
                    Some(Variant::Int32(i)) => i as f64,
                    _ => dflt,
                };
                struct PoseRow {
                    parent: String,
                    name: String,
                    t: f64,
                    cf: Variant,
                    style: String,
                    dir: String,
                }
                let (poses, keyframes) = {
                    let w = world(lua)?;
                    let d = w.d();
                    let mut poses: Vec<PoseRow> = Vec::new();
                    // (time, name, markers)
                    let mut keyframes: Vec<(f64, String, Vec<(String, String)>)> = Vec::new();
                    fn walk(
                        d: &Document,
                        parent: Ref,
                        parent_name: &str,
                        t: f64,
                        out: &mut Vec<PoseRow>,
                        row: &dyn Fn(&Document, Ref, &str, f64) -> Option<PoseRow>,
                    ) {
                        let Some(i) = d.dom.get_by_ref(parent) else { return };
                        for c in i.children() {
                            let Some(ci) = d.dom.get_by_ref(*c) else { continue };
                            if !doc::is_a(&ci.class, "Pose") {
                                continue;
                            }
                            if let Some(r) = row(d, *c, parent_name, t) {
                                out.push(r);
                            }
                            walk(d, *c, &ci.name, t, out, row);
                        }
                    }
                    let row = |d: &Document, p: Ref, parent: &str, t: f64| -> Option<PoseRow> {
                        if num(d.prop(p, "Weight"), 1.0) <= 0.0 {
                            return None;
                        }
                        Some(PoseRow {
                            parent: parent.into(),
                            name: d.dom.get_by_ref(p)?.name.clone(),
                            t,
                            cf: d
                                .prop(p, "CFrame")
                                .unwrap_or(Variant::CFrame(rbx_dom_weak::types::CFrame::identity())),
                            style: enum_name(d.prop(p, "EasingStyle"), "PoseEasingStyle", "Linear"),
                            dir: enum_name(d.prop(p, "EasingDirection"), "PoseEasingDirection", "In"),
                        })
                    };
                    if let Some(ki) = d.dom.get_by_ref(kfs.0) {
                        for k in ki.children() {
                            let Some(kk) = d.dom.get_by_ref(*k) else { continue };
                            if !doc::is_a(&kk.class, "Keyframe") {
                                continue;
                            }
                            let t = num(d.prop(*k, "Time"), 0.0);
                            walk(d, *k, "", t, &mut poses, &row);
                            let markers = kk
                                .children()
                                .iter()
                                .filter_map(|m| d.dom.get_by_ref(*m))
                                .filter(|m| doc::is_a(&m.class, "KeyframeMarker"))
                                .map(|m| {
                                    let v = match d.prop(m.referent(), "Value") {
                                        Some(Variant::String(s)) => s,
                                        _ => String::new(),
                                    };
                                    (m.name.clone(), v)
                                })
                                .collect();
                            keyframes.push((t, kk.name.clone(), markers));
                        }
                    }
                    (poses, keyframes)
                };
                let joints = lua.create_table()?;
                for p in poses {
                    let children: Table = match joints.raw_get::<Option<Table>>(p.parent.as_str())? {
                        Some(children) => children,
                        None => {
                            let children = lua.create_table()?;
                            joints.raw_set(p.parent, children.clone())?;
                            children
                        }
                    };
                    let list: Table = match children.raw_get::<Option<Table>>(p.name.as_str())? {
                        Some(l) => l,
                        None => {
                            let l = lua.create_table()?;
                            children.raw_set(p.name.as_str(), l.clone())?;
                            l
                        }
                    };
                    let e = lua.create_table()?;
                    e.raw_set("t", p.t)?;
                    e.raw_set("cf", variant_to_lua(lua, &p.cf, None)?)?;
                    e.raw_set("style", p.style)?;
                    e.raw_set("dir", p.dir)?;
                    list.raw_push(e)?;
                }
                let frames = lua.create_table()?;
                let mut length = 0.0f64;
                for (t, name, markers) in keyframes {
                    let ms = lua.create_table()?;
                    for (n, v) in markers {
                        let m = lua.create_table()?;
                        m.raw_push(n)?;
                        m.raw_push(v)?;
                        ms.raw_push(m)?;
                    }
                    let f = lua.create_table()?;
                    f.raw_set("t", t)?;
                    f.raw_set("name", name)?;
                    f.raw_set("markers", ms)?;
                    frames.raw_push(f)?;
                    length = length.max(t);
                }
                Ok((joints, frames, length))
            })?,
        )?;
        // A public asset's download state: true (on disk), false (downloading
        // in the background) or the reason it can't be had.
        g.set(
            "__rs_asset_ready",
            lua.create_function(|lua, id: f64| {
                Ok(match rustudio_core::assets::public_ready(id as u64) {
                    Some(Ok(())) => Value::Boolean(true),
                    None => Value::Boolean(false),
                    Some(Err(e)) => Value::String(lua.create_string(&e)?),
                })
            })?,
        )?;
        // debug.profilebegin (+1) / profileend (-1) for the running thread;
        // false for an end with nothing open (library.luau warns).
        g.set(
            "__rs_profile",
            lua.create_function(|lua, (delta, label): (i32, Value)| {
                if crate::script_profiler::on() {
                    if delta > 0 {
                        let label = match &label {
                            Value::String(s) => s.to_string_lossy(),
                            _ => "(unnamed)".to_string(),
                        };
                        crate::script_profiler::marker_begin(&label);
                    } else {
                        crate::script_profiler::marker_end(lua);
                    }
                }
                let th = lua.current_thread().to_pointer() as usize;
                let Some(mut p) = lua.app_data_mut::<ProfileDepth>() else {
                    return Ok(true);
                };
                let d = p.0.get(&th).copied().unwrap_or(0);
                if delta < 0 && d == 0 {
                    return Ok(false);
                }
                // Kept only while open, so the map stays small.
                match (d as i32 + delta).max(0) as u32 {
                    0 => p.0.remove(&th),
                    n => p.0.insert(th, n),
                };
                Ok(true)
            })?,
        )?;
        // MarketplaceService:GetProductInfo's record (library.luau): the
        // JSON text, false while it's being fetched, or nil and the error.
        g.set(
            "__rs_product_info",
            lua.create_function(|lua, (id, kind): (f64, String)| {
                Ok(match rustudio_core::assets::product_info(id as u64, &kind) {
                    rustudio_core::assets::Fetch::Ready(b) => (
                        Value::String(lua.create_string(&b[..])?),
                        Value::Nil,
                    ),
                    rustudio_core::assets::Fetch::Pending => (Value::Boolean(false), Value::Nil),
                    rustudio_core::assets::Fetch::Unavailable(e) => {
                        (Value::Nil, Value::String(lua.create_string(&e)?))
                    }
                })
            })?,
        )?;
        // ParticleEmitter:Emit(n) / :Clear() (n −1) for the viewport's
        // particles (crates/rustudio-render/src/effects.rs), on this DataModel.
        g.set(
            "__rs_particles",
            lua.create_function(|lua, (inst, n): (LInst, f64)| {
                let Some(id) = world(lua)?.doc.as_ref().map(|d| d.id) else {
                    return Ok(());
                };
                if n < 0.0 {
                    rustudio_render::effects::clear(id, inst.0);
                } else {
                    rustudio_render::effects::emit(id, inst.0, n.min(100_000.0) as u32);
                }
                Ok(())
            })?,
        )?;
        // PhysicsService collision groups (library.luau), in the session's
        // shared table.
        g.set(
            "__rs_cg",
            lua.create_function(|lua, (op, a, b, on): (String, Option<String>, Option<String>, Option<bool>)| {
                let shared = world(lua)?.groups.clone();
                let mut cg = shared.lock().map_err(|_| rt_err("collision groups poisoned"))?;
                let a = a.unwrap_or_default();
                let b = b.unwrap_or_default();
                Ok(match op.as_str() {
                    "register" => {
                        cg.register(&a).map_err(rt_err)?;
                        Value::Number((cg.names().len() - 1) as f64)
                    }
                    "unregister" => {
                        rustudio_core::collision_groups::check_name(&a).map_err(rt_err)?;
                        cg.unregister(&a);
                        Value::Nil
                    }
                    "rename" => {
                        rustudio_core::collision_groups::check_name(&a).map_err(rt_err)?;
                        rustudio_core::collision_groups::check_name(&b).map_err(rt_err)?;
                        cg.rename(&a, &b);
                        Value::Nil
                    }
                    "set" => {
                        // Server only while the game runs.
                        if world(lua)?.side == Side::Client {
                            return Err(rt_err("This API can only be used on the server!"));
                        }
                        cg.set_collidable_checked(&a, &b, on.unwrap_or(true)).map_err(rt_err)?;
                        Value::Nil
                    }
                    "id" => match cg.id(&a) {
                        Some(i) => Value::Number(i as f64),
                        // GetCollisionGroupId.
                        None => return Err(rt_err("Collision group not found.")),
                    },
                    "name" => {
                        // GetCollisionGroupName: ids 0..31.
                        let id = a.parse::<i64>().unwrap_or(-1);
                        if !(0..rustudio_core::collision_groups::MAX_GROUPS as i64).contains(&id) {
                            return Err(rt_err(format!(
                                "The Collision group Id must be between 0 and {}",
                                rustudio_core::collision_groups::MAX_GROUPS
                            )));
                        }
                        let n = cg.name_by_id(id as i32).unwrap_or_default();
                        Value::String(lua.create_string(n)?)
                    }
                    "collidable" => Value::Boolean(cg.collidable(&a, &b)),
                    "registered" => Value::Boolean(cg.is_registered(&a)),
                    "list" => {
                        let t = lua.create_table()?;
                        for (i, n) in cg.names().iter().enumerate() {
                            let e = lua.create_table()?;
                            e.set("name", n.as_str())?;
                            e.set("id", cg.id(n).unwrap_or(i))?;
                            e.set("mask", (cg.bits(n).1) as f64)?;
                            t.set(i + 1, e)?;
                        }
                        Value::Table(t)
                    }
                    _ => Value::Nil,
                })
            })?,
        )?;
        // A callback's function, for the engine's own invoke code (scripts
        // can't read callbacks: Studio's __index refuses, see `index`).
        g.set(
            "__rs_get_callback",
            lua.create_function(|lua, (inst, key): (LInst, String)| {
                Ok(cache(lua)?
                    .callbacks
                    .get(&(inst.0, key))
                    .map(|(f, _)| Value::Function(f.clone()))
                    .unwrap_or(Value::Nil))
            })?,
        )?;
        // Invokes a stored callback with the thread identity that assigned it,
        // returning (true, true, result) on success, (true, false, err) on error,
        // or (false) if no callback is assigned.
        g.set(
            "__rs_call_callback",
            lua.create_function(|lua, args: MultiValue| {
                let mut it = args.into_iter();
                let inst = it.next().and_then(|v| opt_inst(&v)).ok_or_else(|| rt_err("instance expected"))?;
                let key = match it.next() {
                    Some(Value::String(s)) => s.to_str()?.to_string(),
                    _ => return Err(rt_err("callback name expected")),
                };
                let entry = cache(lua)?.callbacks.get(&(inst, key)).cloned();
                let Some((f, ident)) = entry else {
                    return Ok(MultiValue::from_iter([Value::Boolean(false)]));
                };
                let call_args: MultiValue = it.collect();
                let prev = security::current(lua);
                security::set_current(lua, ident);
                let res = f.call::<Value>(call_args);
                security::set_current(lua, prev);
                match res {
                    Ok(v) => Ok(MultiValue::from_iter([Value::Boolean(true), Value::Boolean(true), v])),
                    Err(e) => Ok(MultiValue::from_iter([
                        Value::Boolean(true),
                        Value::Boolean(false),
                        Value::String(lua.create_string(error_message(&e))?),
                    ])),
                }
            })?,
        )?;
        // Context actions resume on a coroutine with the binder's identity.
        // The library captures this function before it is removed from globals.
        g.set(
            "__rs_call_action",
            lua.create_function(|lua, (ident, f, call_args): (u8, Function, MultiValue)| {
                let th = lua.create_thread(f)?;
                security::set_thread(&th, ident);
                match th.resume::<Value>(call_args) {
                    Ok(v) => Ok(MultiValue::from_iter([Value::Boolean(true), v])),
                    Err(e) => Ok(MultiValue::from_iter([
                        Value::Boolean(false),
                        Value::String(lua.create_string(error_message(&e))?),
                    ])),
                }
            })?,
        )?;
        g.set(
            "__rs_get_identity",
            lua.create_function(|lua, ()| Ok(security::current(lua) as i64))?,
        )?;
        g.set(
            "__rs_spawn_with_identity",
            lua.create_function(|lua, (name, args): (Value, MultiValue)| {
                let mut it = args.into_iter();
                let ident = match it.next() {
                    Some(Value::Integer(n)) => n as u8,
                    Some(Value::Number(n)) => n as u8,
                    _ => security::GAME,
                };
                let Some(Value::Function(f)) = it.next() else {
                    return Err(rt_err("__rs_spawn_with_identity: function expected"));
                };
                let call_args: Vec<Value> = it.collect();
                let th = lua.create_thread(f)?;
                security::set_thread(&th, ident);
                crate::script_profiler::with_entry(
                    crate::script_profiler::EntryKind::Event,
                    || {
                        let name = match name {
                            Value::String(s) => Some(format!("BindToRenderStep:{}", s.to_string_lossy())),
                            _ => Some("BindToRenderStep".to_owned()),
                        };
                        (None, name)
                    },
                    || resume(lua, &th, call_args),
                );
                Ok(())
            })?,
        )?;
        // Engine-owned values that scripts may only read (Humanoid.MoveDirection
        // from Humanoid:Move): set from the library, read-only or not.
        g.set(
            "__rs_set_raw",
            lua.create_function(|lua, (inst, key, value): (LInst, String, Value)| {
                let (class, _, _) = inst_meta(lua, inst.0)?;
                let Some((canon, dt, _)) = prop_desc(&class, &key) else {
                    return Err(rt_err(format!("{key} is not a valid member of {class}")));
                };
                let existing = world(lua)?.d().prop(inst.0, canon);
                let (ty, en) = match &dt {
                    DataType::Value(t) => (*t, None),
                    DataType::Enum(e) => (VariantType::Enum, Some(e.to_string())),
                    _ => return Err(rt_err(format!("Unable to assign property {key}"))),
                };
                let v = lua_to_variant(&key, &value, ty, en.as_deref(), existing.as_ref())?;
                store_prop(lua, inst.0, canon, v)
            })?,
        )?;
        // The device's motion sensors (src/device_sensors.rs): nil where
        // there are none, else the latest reading for UserInputService's
        // GetDeviceAcceleration / GetDeviceGravity / GetDeviceRotation and
        // the *Changed events (the library's __rs_sensor_frame).
        g.set(
            "__rs_device_sensors",
            lua.create_function(|lua, ()| {
                let Some(s) = crate::device_sensors::latest() else { return Ok(Value::Nil) };
                let t = lua.create_table()?;
                let v3 = |v: [f32; 3]| crate::ltypes::LVector3(Vec3::new(v[0], v[1], v[2])).into_value();
                t.set("acceleration", v3(s.acceleration))?;
                t.set("gravity", v3(s.gravity))?;
                t.set("gyro", v3(s.gyro))?;
                let q = glam::Quat::from_xyzw(s.rotation[0], s.rotation[1], s.rotation[2], s.rotation[3]).normalize();
                let q = if q.is_finite() { q } else { glam::Quat::IDENTITY };
                t.set("rotation", crate::ltypes::LCFrame(rustudio_core::math::Xform { pos: Vec3::ZERO, rot: glam::Mat3::from_quat(q) }))?;
                t.set("acceleration_seq", s.acceleration_seq)?;
                t.set("gravity_seq", s.gravity_seq)?;
                t.set("rotation_seq", s.rotation_seq)?;
                Ok(Value::Table(t))
            })?,
        )?;
        lua.load(include_str!("library.luau"))
            .set_name("=rustudio.library")
            .call::<()>((rs_create, rs_fire))?;
        g.set("__rs_call_action", Value::Nil)?;
        // UserGameSettings' values, for its property hooks (domains/services).
        lua.set_named_registry_value("rs_user_game_settings", g.get::<Table>("__rs_user_game_settings")?)?;
        content_wait::install(lua)?;
        editable::install(lua)?;
        domains::install(lua)?;
        crate::dtmeta::install_all(lua)?;
        security::seal(lua)?;

        // Script environments read the public globals through `shared`
        // (crates/rustudio-engine/src/globals_parity.rs: rustudio's own stay out of reach).
        let _ = g;
        crate::globals_parity::install(lua, &self.shared)?;
        Ok(())
    }

    /// Hands the play document (inside its World) to Lua for this frame.
    pub fn enter(&self, world: World) {
        let is_client = world.mode == RunMode::Client;
        if let Some(mut b) = self.lua.app_data_mut::<Budget>() {
            b.client_mode = is_client;
        }
        self.lua.set_app_data(world);
        domains::services::on_enter(&self.lua);
    }

    pub fn leave(&self) -> World {
        domains::services::on_leave(&self.lua);
        if let Some(mut b) = self.lua.app_data_mut::<Budget>() {
            b.client_mode = false;
        }
        self.lua.remove_app_data::<World>().expect("world entered")
    }

    pub fn world_mut(&self) -> Option<mlua::AppDataRefMut<'_, World>> {
        self.lua.app_data_mut::<World>()
    }

    /// Defines `game` and `workspace` once the DataModel is in place.
    pub fn bind_globals(&self) -> mlua::Result<()> {
        let lua = &self.lua;
        domains::data::bind_context(lua)?;
        let (root, ws) = {
            let w = world(lua)?;
            let d = w.d();
            (d.dom.root_ref(), d.workspace().unwrap_or_else(Ref::none))
        };
        domains::assets_cloud::scene::scan_access(lua,root)?;
        let g = lua.globals();
        g.set("game", inst_value(lua, root)?)?;
        g.set("Game", inst_value(lua, root)?)?;
        g.set("workspace", inst_value(lua, ws)?)?;
        g.set("Workspace", inst_value(lua, ws)?)?;
        // os.clock: Studio's counts from its own process start (2633 s into a
        // long session, measured; Studio clock, not the
        // machine's uptime that Luau's built-in gives on Linux). The fidelity
        // harness sets RUSTUDIO_CLOCK_BASE to Studio's reading at Play start
        // so time-driven game code (Place A's menu camera sway) runs in phase.
        let base = std::env::var("RUSTUDIO_CLOCK_BASE")
            .ok()
            .and_then(|v| v.parse::<f64>().ok());
        let since = process_start();
        // (Phase taken once: Studio's reading at Play start + time() at the
        // first call; from there it runs on the wall clock like Studio's, so
        // it advances inside a frame. Frozen at the frame's time(), Place A's
        // time-sliced map loader never yielded and hit the script timeout.)
        let offset: std::cell::Cell<Option<f64>> = std::cell::Cell::new(None);
        // RUSTUDIO_CPU_CLOCK=1 (benchmarks only): the calling thread's CPU
        // time instead, so per-call costs can be timed on a loaded machine.
        let cpu_clock = std::env::var_os("RUSTUDIO_CPU_CLOCK").is_some();
        // RUSTUDIO_INSTR_CLOCK=1 (benchmarks only): the calling thread's
        // user-space instructions retired, in billions (a loop's time per
        // call in ns reads as instructions per call): stable under load
        // (checks/call-costs).
        let instr_clock = std::env::var_os("RUSTUDIO_INSTR_CLOCK").is_some();
        // RUSTUDIO_GAME_CLOCK=1 (tests only, with RUSTUDIO_FIXED_DT): the
        // game's time, so wall-clock probes are deterministic on a loaded machine.
        let game_clock = std::env::var_os("RUSTUDIO_GAME_CLOCK").is_some() || rustudio_core::sim_clock::on();
        let clock = lua.create_function(move |lua, ()| {
            if game_clock {
                // Each call costs GAME_CLOCK_CALL of virtual script time, so a script that
                // waits by spinning on os.clock (the probes' frame cap) ends its wait, and
                // the frame it spent goes into the next frame's step (`take_game_clock_spent`).
                let mut e = GAME_CLOCK_SPENT.lock().unwrap_or_else(|e| e.into_inner());
                *e += GAME_CLOCK_CALL;
                return Ok(world(lua).map(|w| w.time).unwrap_or(0.0) + 1000.0 + *e);
            }
            if instr_clock {
                return Ok(rustudio_core::bench::instructions() as f64 * 1e-9);
            }
            // (Unix only; elsewhere the wall clock below.)
            #[cfg(unix)]
            if cpu_clock {
                let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
                unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
                return Ok(ts.tv_sec as f64 + ts.tv_nsec as f64 * 1e-9);
            }
            #[cfg(not(unix))]
            let _ = cpu_clock;
            let now = since.elapsed().as_secs_f64();
            Ok(match base {
                Some(b) => {
                    let off = offset.get().unwrap_or_else(|| {
                        let o = b + world(lua).map(|w| w.time).unwrap_or(0.0) - now;
                        offset.set(Some(o));
                        o
                    });
                    now + off
                }
                None => now,
            })
        })?;
        if let Ok(os) = g.get::<Table>("os") {
            os.set("clock", clock)?;
            // --fixed-dt: os.time() (no table) and os.date(fmt) (no time)
            // on the simulated clock.
            if rustudio_core::sim_clock::on() {
                let date: Function = os.get("date")?;
                os.set(
                    "date",
                    lua.create_function(move |_, (fmt, t): (Value, Option<f64>)| {
                        let t = t.unwrap_or_else(|| rustudio_core::sim_clock::epoch_secs().floor());
                        date.call::<mlua::MultiValue>((fmt, t))
                    })?,
                )?;
                let orig: Function = os.get("time")?;
                os.set(
                    "time",
                    lua.create_function(move |_, t: mlua::MultiValue| {
                        if t.is_empty() || matches!(t.front(), Some(Value::Nil)) {
                            Ok(Value::Number(rustudio_core::sim_clock::epoch_secs().floor()))
                        } else {
                            orig.call::<Value>(t)
                        }
                    })?,
                )?;
            }
        }
        if let Ok(co) = lua.globals().get::<Table>("coroutine") {
            let orig_create: Function = co.get("create")?;
            let orig_create2 = orig_create.clone();
            co.set(
                "create",
                lua.create_function(move |lua, f: Function| {
                    let owner = script_of_function(&f);
                    let th: Thread = orig_create.call(f)?;
                    propagate_thread_actor(lua, &th, owner);
                    Ok(th)
                })?,
            )?;
            co.set(
                "wrap",
                lua.create_function(move |lua, f: Function| {
                    let owner = script_of_function(&f);
                    let th: Thread = orig_create2.call(f)?;
                    propagate_thread_actor(lua, &th, owner);
                    lua.create_function(move |_, args: mlua::MultiValue| {
                        th.resume::<mlua::MultiValue>(args)
                    })
                })?,
            )?;
        }
        crate::globals_parity::sync(lua)?;
        crate::globals_parity::freeze_libraries(lua)?;
        Ok(())
    }

    /// Takes the CoreScripts core_scripts::install put in this side's
    /// DataModel and starts the engine's entry CoreScript, StarterScript
    /// (core_scripts.rs), which adds the others.
    pub fn start_core_scripts(&self, installed: rustudio_core::core_scripts::Installed) -> Result<(), String> {
        if let Ok(mut w) = world(&self.lua) {
            w.core_scripts = installed;
        }
        // A join that is still receiving its initial world needs the loading
        // screen. Play Solo is already loaded, and starting LoadingScript there
        // can leave its CoreGui overlay over an otherwise running playtest.
        // Likewise, do not start a stale loading screen if the core patch arrives
        // after the live world has finished loading or a ReplicatedFirst script
        // has already requested its removal before CoreScripts were started.
        if world(&self.lua).is_ok_and(|w| !w.loaded && !w.loading_screen_removed) {
            match start_core_script(&self.lua, "LoadingScript", Ref::none()) {
                Ok(_) => {}
                Err(e) => {
                    if let Ok(mut w) = world(&self.lua) {
                        w.output.push((
                            Level::Warn,
                            format!("CoreScripts: LoadingScript did not start: {}", describe_error(&e)),
                        ));
                    }
                }
            }
        }
        match start_core_script(&self.lua, "StarterScript", Ref::none()) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err("the data model patch has no StarterScript".into()),
            Err(e) => Err(describe_error(&e)),
        }
    }

    /// Starts a script Play collected, if it is still somewhere it runs, as
    /// in Roblox: Play gathers scripts first and starts them one by one, and
    /// an earlier one can unparent or clone a later one's GUI in between
    /// (Place B' button scripts then ran with script.Parent nil).
    /// One left out stays unstarted, so moving it somewhere it runs starts it.
    pub fn start_collected(&self, r: Ref) {
        if world(&self.lua).is_ok_and(|w| w.runs_here(r)) {
            self.run_script(r);
        }
    }

    /// **The client has begun receiving a place.** `IsLoaded()` is false and
    /// `Loaded` will fire when the joining session says the world has settled.
    pub fn begin_loading(&self) {
        if let Ok(mut w) = world(&self.lua) {
            w.loaded = false;
        }
    }

    /// The initial world has arrived: `DataModel.Loaded` fires and every
    /// `IsLoaded()` / `game.Loaded:Wait()` in the place answers true.
    pub fn finish_loading(&self) {
        let was = world(&self.lua).is_ok_and(|mut w| !std::mem::replace(&mut w.loaded, true));
        if !was {
            return;
        }
        if let Ok(mut w) = world(&self.lua) {
            let root = w.d().dom.root_ref();
            let replicated_first = w.d().find_child(root, "ReplicatedFirst");
            if let Some(replicated_first) = replicated_first {
                w.fire(replicated_first, "FinishedReplicating", vec![]);
            }
            if root.is_some() {
                w.fire(root, "Loaded", vec![]);
            }
        }
        self.dispatch();
    }

    /// If the default CoreGui loading screen is still enabled after the join
    /// finished, hide just that screen. Returns whether a fallback was needed.
    pub fn dismiss_stuck_loading_screen(&self) -> bool {
        let loading_gui = world(&self.lua).ok().and_then(|w| {
            let root = w.d().dom.root_ref();
            let core_gui = w.d().find_child(root, "CoreGui")?;
            // Document::find_child searches by *class*, not name. Match both
            // on direct children so an unrelated or nested GUI is never hidden.
            let gui = w.d().dom.get_by_ref(core_gui)?.children().iter().copied().find(|&r| {
                w.d().dom.get_by_ref(r).is_some_and(|i| {
                    i.name == "RobloxLoadingGui" && i.class == "ScreenGui"
                        && !matches!(w.d().prop(r, "Enabled"), Some(Variant::Bool(false)))
                })
            })?;
            Some(gui)
        });
        let Some(gui) = loading_gui else { return false };
        self.set(gui, "Enabled", Value::Boolean(false));
        self.dispatch();
        world(&self.lua).is_ok_and(|w| matches!(w.d().prop(gui, "Enabled"), Some(Variant::Bool(false))))
    }

    /// Whether this runtime's document has `r`. For a caller replaying
    /// replication that wrote the document itself: an instance created and then
    /// destroyed in the same batch has no signals left to fire.
    pub fn has(&self, r: Ref) -> bool {
        world(&self.lua).is_ok_and(|w| w.d().exists(r))
    }

    /// Queues the unstarted `Script`s and `LocalScript`s at and under `r` that
    /// run here, for the next `dispatch` (`start_if_enabled`'s rule, applied to
    /// a whole subtree).
    ///
    /// **For replication that writes the document directly.** Play Solo's
    /// replication parents each arriving instance through `set_parent`, which
    /// queues its scripts as a side effect; a live join's `Live::apply` writes
    /// the document itself, so a `LocalScript` that arrived with the world — the
    /// `Animate` and `Health` scripts in a character, a tool's, a `PlayerGui`
    /// screen's — was never started. This is the missing side effect, without
    /// the parent write that would undo the replication.
    pub fn start_scripts_in(&self, r: Ref) {
        let Ok(mut w) = world(&self.lua) else { return };
        let refs: Vec<Ref> = w.d().dom.descendants_of(r).map(|i| i.referent()).collect();
        w.queue_subtree_scripts(&refs);
    }

    /// Queue only this newly created instance. Live replication reports each
    /// create separately; scanning the final subtree for every ancestor repeats
    /// the same work. Reparenting an existing subtree still needs the full walk.
    pub fn start_created_script(&self, r: Ref) {
        if let Ok(mut w) = world(&self.lua) {
            w.queue_subtree_scripts(&[r]);
        }
    }

    /// Starts a Script or LocalScript as a new coroutine.
    pub fn run_script(&self, r: Ref) {
        self.run_script_as(r, security::GAME)
    }

    /// `run_script` at identity `ident` (plugins run at security::PLUGIN).
    pub fn run_script_as(&self, r: Ref, ident: u8) {
        let lua = &self.lua;
        // Fail closed: no security rules, no place scripts.
        if !security::rules_ready() {
            if let Ok(mut w) = world(lua) {
                if w.started.insert(r) {
                    let full = w.full_name(r);
                    w.output.push((
                        Level::Error,
                        format!("{full} did not run: rustudio's script security rules (api-dump.json) are missing or invalid. Reinstall rustudio."),
                    ));
                }
            }
            return;
        }
        // A replicated create can precede its code property. Do not mark an
        // empty placeholder as started; the live bridge retries on code updates.
        if world(lua).is_ok_and(|w| {
            w.mode == RunMode::Client
                && (w.d().replicated_peer.contains_key(&r) || w.d().live_template_scripts.contains(&r))
                && w.d().dom.get_by_ref(r).is_some_and(|i| {
                    ["Source", "Bytecode", "ScriptBytecode"].iter().all(|key| {
                        match i.properties.get(&ustr(key)) {
                            Some(Variant::String(s)) => s.is_empty(),
                            Some(Variant::BinaryString(b)) => AsRef::<[u8]>::as_ref(b).is_empty(),
                            _ => true,
                        }
                    })
                })
        }) {
            return;
        }
        if let Ok(mut w) = world(lua) {
            if !w.started.insert(r) {
                return;
            }
        }
        // Like Studio, the classic free-model "Virus" scripts don't run.
        let flagged = world(lua).ok().and_then(|w| {
            let name = w.d().dom.get_by_ref(r)?.name.to_lowercase();
            name.contains("virus").then(|| w.full_name(r))
        });
        if let Some(full) = flagged {
            if let Ok(mut w) = world(lua) {
                w.output.push((
                    Level::Warn,
                    format!("Script {full} detected as malicious.  Script will not run."),
                ));
            }
            return;
        }
        let started = compile_script(lua, r, &self.shared)
            .and_then(|f| domains::assets_cloud::scene::create_thread(lua,f))
            .inspect(|th| security::set(th, ident));
        match started {
            Ok(th) if rustudio_core::bench::lua_prof_on() => rustudio_core::bench::lua_timed(
                th.to_pointer() as usize,
                || format!("(start) {}", world(lua).map(|w| w.full_name(r)).unwrap_or_default()),
                || resume(lua, &th, vec![]),
            ),
            Ok(th) => crate::script_profiler::with_entry(
                crate::script_profiler::EntryKind::Start,
                || (Some("(main chunk)".into()), None),
                || resume(lua, &th, vec![]),
            ),
            Err(e) => {
                // A later code update can repair an incomplete streamed script.
                if let Ok(mut w) = world(lua) {
                    if w.mode == RunMode::Client
                        && (w.d().replicated_peer.contains_key(&r) || w.d().live_template_scripts.contains(&r))
                    {
                        w.started.remove(&r);
                    }
                }
                report(lua, &e);
            }
        }
    }

    /// Builds this side's world-query cache (rays, region queries) ahead of
    /// the first script query.
    pub fn warm_queries(&self) {
        ext::warm_queries(&self.lua);
    }

    pub fn queue_live_tool_signal(&self, tool: Ref, active: bool) {
        if let Some(mut w) = self.lua.app_data_mut::<World>() { w.queue_live_tool_signal(tool, active); }
    }

    pub fn fire(&self, r: Ref, name: &str, args: Vec<Value>) {
        if let Some(mut w) = self.lua.app_data_mut::<World>() {
            // A native frame step that follows this RunService event
            // (TweenService, Animator: domains::anim::hook_after).
            let hook = domains::anim::hook_after(w.side, name).map(|h| (h, args.first().cloned()));
            w.fire(r, name, args);
            if let Some((h, dt)) = hook {
                w.queue_hook(r, name, h, dt.unwrap_or(Value::Nil));
            }
        }
    }

    /// Fires a RunService event without its native frame step: Studio runs
    /// stepHumanoid between PreAnimation and the Animator (gameStep
    /// Studio), so Play queues the Animator itself (`queue_frame_hook`).
    pub fn fire_bare(&self, r: Ref, name: &str, args: Vec<Value>) {
        if let Some(mut w) = self.lua.app_data_mut::<World>() {
            w.fire(r, name, args);
        }
    }

    /// Queues the native frame step that follows `after` (the Animator after
    /// PreAnimation) at this point of the event queue.
    pub fn queue_frame_hook(&self, r: Ref, after: &str, dt: f64) {
        if let Some(mut w) = self.lua.app_data_mut::<World>() {
            if let Some(h) = domains::anim::hook_after(w.side, after) {
                w.queue_hook(r, after, h, Value::Number(dt));
            }
        }
    }

    pub fn inst(&self, r: Ref) -> Value {
        inst_value(&self.lua, r).unwrap_or(Value::Nil)
    }

    /// Re-anchors pending timers' wall-clock timestamps to now so synchronous
    /// Play bootstrap work (client CoreScripts) before frame 1 does not count
    /// as elapsed wall time against server `task.wait` / `task.delay` timers.
    pub fn reset_timer_walls(&self) {
        if let Ok(mut s) = sched(&self.lua) {
            let now = rustudio_core::sim_clock::now();
            for t in &mut s.timers {
                t.wall = now;
            }
        }
    }

    /// Advances time: resumes due waits and delays, then dispatches.
    pub fn step(&self, dt: f64) {
        let lua = &self.lua;
        let (now, realtime) = {
            let Some(mut w) = lua.app_data_mut::<World>() else {
                return;
            };
            w.time += dt;
            (w.time, w.realtime)
        };
        // DistributedGameTime takes the frame's simulated time as the frame
        // passes PreSimulation — here, before this frame's PostSimulation,
        // Heartbeat and task resumptions dispatch below; the PreAnimation /
        // Stepped / PreSimulation handlers the host already dispatched read
        // last frame's value. The server stores it (Changed fires every
        // step, a same-value write firing nothing); a client's advances
        // silently, its Changed firing only on a script write. Edit reads 0.
        {
            let mut server_ws: Option<Ref> = None;
            let mut quiet = false;
            if let Some(mut w) = lua.app_data_mut::<World>() {
                if w.mode != RunMode::Edit {
                    w.dgt = now;
                    if w.side == Side::Server {
                        let d = w.d();
                        if let Some(ws) = d.find_child(d.dom.root_ref(), "Workspace") {
                            server_ws = Some(ws);
                            // Nobody can observe the store (no Changed
                            // listener, no peer to replicate to): set the
                            // stored value directly instead of the full
                            // store path (journal mark + replication
                            // record every step). Script writes still go
                            // through store_prop and fire Changed.
                            quiet = !(w.has_peer
                                || w.item_changed
                                || w.listening.contains(&ws)
                                || w.hears_suffixed(ws, "Changed:", "DistributedGameTime")
                                || rustudio_core::telemetry::on());
                            if quiet {
                                if let Some(inst) = w.dm().dom.get_by_ref_mut(ws) {
                                    inst.properties.insert(
                                        ustr("DistributedGameTime"),
                                        Variant::Float64(now),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            if !quiet {
                if let Some(ws) = server_ws {
                    let _ = store_prop(lua, ws, "DistributedGameTime", Variant::Float64(now));
                }
            }
        }
        // RUSTUDIO_FIXED_DT Play (test runs): no wall clock in what resumes when.
        let fixed_step = !realtime && fixed_dt_env();
        if let Ok(mut s) = sched(lua) {
            s.step += 1;
        }
        native_drain(lua);
        crate::script_profiler::vm_frame(lua);
        // What the frame's scripts spent their time on, by kind (the frame
        // report shows only the enclosing p6b_rt_step otherwise): the
        // services' own steps, handlers another thread made run immediately,
        // the ready timers, and the handlers a fire or task.defer left to
        // run now. A live place's guest code is nearly all of a frame's
        // script time, and these say which part of it.
        {
            let _s = rustudio_core::bench::scope("rt_domains_step");
            let _ = domains::step(lua, dt);
        }
        // Frame signals (including the camera's RenderStepped callback) must
        // run before task.wait resumes at Heartbeat. Otherwise a script can
        // switch Custom back to Scriptable before the camera gets its frame.
        {
            let _s = rustudio_core::bench::scope("rt_dispatch1");
            // rt_dispatch1's parts: the same accumulators `dispatch` writes
            // (`dis_start`, `dis_immediate`, `dis_deferred`, `dis_events`), so
            // the coverage line can show what the 17 ms is made of instead of
            // claiming the whole of it is "dispatch".
            self.dispatch();
        }
        // Scoped in a block, not bound to the end of the function: the binding
        // used to live on through the second dispatch (rt_dispatch2) and heap
        // collection, whose time then counted inside rt_timers and pushed
        // rt_dispatch1 over its own parent's total.
        let _st = rustudio_core::bench::scope("rt_timers");
        {
            let Ok(mut s) = sched(lua) else { drop(_st); return };
            let step = s.step;
            let wall_now = realtime.then(rustudio_core::sim_clock::now);
            let Sched { timers, ready, .. } = &mut *s;
            ready.clear();
            ready.extend(timers.extract_if(.., |t| {
                t.scheduled_step < step
                    && (t.at <= now + 1e-9
                        || wall_now.is_some_and(|wall| wall.saturating_duration_since(t.wall).as_secs_f64() >= t.at - t.started))
            }));
            // The legacy resumption point has its own budget. Run it before
            // the modern task queue, which still drains in this frame.
            ready.make_contiguous().sort_by(|a, b| b.legacy.cmp(&a.legacy).then_with(|| a.at.total_cmp(&b.at)));
        }
        let started = Instant::now();
        let budgeted = !fixed_step && !rustudio_core::sim_clock::on();
        while let Some(t) = sched(lua).ok().and_then(|mut s| s.ready.pop_front()) {
            if t.legacy && budgeted && started.elapsed() >= LEGACY_TIMER_BUDGET {
                // Keep the rest for the next frame. Modern tasks are
                // in the same ready list, so cancellation can still see them.
                if let Ok(mut s) = sched(lua) {
                    s.timers.push(t);
                    while s.ready.front().is_some_and(|t| t.legacy) {
                        let next = s.ready.pop_front().unwrap();
                        s.timers.push(next);
                    }
                }
                continue;
            }
            if budgeted && !t.legacy && started.elapsed() >= TIMER_BUDGET {
                // A join's backlog of due task waits froze the frame for
                // over a second: modern timers get a deadline too, and the
                // rest runs next frame (`timers` is re-sorted into `ready`
                // every step, so pushing back keeps the order).
                if let Ok(mut s) = sched(lua) {
                    s.timers.push(t);
                    while let Some(next) = s.ready.pop_front() {
                        s.timers.push(next);
                    }
                }
                break;
            }
            let args = t
                .args
                .unwrap_or_else(|| {
                    // (RUSTUDIO_FIXED_DT runs: game time only; the wall clock would make
                    // the result depend on the machine's load. --fixed-dt: its simulated clock.)
                    let real = if fixed_step { 0.0 } else { rustudio_core::sim_clock::since(t.wall).as_secs_f64() };
                    vec![Value::Number((now - t.started).max(real))]
                });
            crate::script_profiler::with_entry(
                crate::script_profiler::EntryKind::Timer,
                || (None, None),
                || resume_thread_timed(lua, &t.thread, args),
            );
        }
        drop(_st);
        let _s2 = rustudio_core::bench::scope("rt_dispatch2");
        self.dispatch();
        drop(_s2);
        ext::flush_terrain(lua);
    }

    /// Frees unparented instances no script can reach any more, as Roblox's
    /// garbage collector does: an instance out of the DataModel goes away
    /// with its subtree once no Lua value of it or of any descendant is left
    /// (Destroy only unparents, locks Parent and drops the connections).
    /// Before this, everything ever made stayed in the DOM: the Death
    /// Machine's tracers, bullet holes and impact parts piled up for as long
    /// as Play ran (a live place, RSS past 24 GB). `pinned` keeps instances the
    /// play session still needs (replication pairs). Looks at no more than
    /// `budget` instances; returns the ones freed, after marking each in the
    /// document's journal so every reader drops it.
    pub fn collect(&self, pinned: &dyn Fn(Ref) -> bool, budget: usize) -> Vec<Ref> {
        let lua = &self.lua;
        let Some(mut c) = lua.app_data_mut::<Cache>() else {
            return Vec::new();
        };
        let Some(mut w) = lua.app_data_mut::<World>() else {
            return Vec::new();
        };
        if w.doc.is_none() {
            return Vec::new();
        }
        for r in c.fresh.drain(..) {
            if w.d().dom.get_by_ref(r).is_some_and(|i| i.parent().is_none()) {
                w.orphans.insert(r);
            }
        }
        // Many new unparented instances since the last pass: garbage is
        // being made, so the Luau collector is stepped at the fast rate
        // (`gc_step`). A trickle (a GUI script swapping a few labels) isn't.
        let arrived = w.orphans.len().saturating_sub(w.orphans_seen) >= mech::GC_BUSY_ORPHANS;
        if w.orphans.is_empty() {
            w.orphans_seen = 0;
            w.gc_busy = false;
            return Vec::new();
        }
        let root = w.d().dom.root_ref();
        let mut candidates: Vec<Ref> = w.orphans.iter().copied().collect();
        // Each pass starts where the last one stopped at its budget, so the
        // unparented instances scripts still hold (templates kept in a table)
        // can't take every pass and keep the rest from ever being looked at.
        let from = w.gc_cursor % candidates.len();
        candidates.rotate_left(from);
        w.gc_cursor = 0;
        let mut looked = 0usize;
        let mut freed: Vec<Ref> = Vec::new();
        let mut subtree = Vec::new();
        for (k, r) in candidates.into_iter().enumerate() {
            if looked >= budget {
                w.gc_cursor = from + k;
                break;
            }
            let d = w.d();
            let Some(i) = d.dom.get_by_ref(r) else {
                w.orphans.remove(&r);
                continue;
            };
            if i.parent().is_some() || r == root {
                // Back in a tree (its new root is checked if that leaves).
                w.orphans.remove(&r);
                continue;
            }
            // Stops at the first instance something still holds: usually
            // the root itself (a template a script keeps unparented), so a
            // held subtree costs one lookup, not a walk of all of it. A
            // live Place A match keeps whole map pieces this way: walking them
            // every pass was 45-70 ms twice a second.
            let lua_alive = |x: Ref| {
                c.slots.get(&x).is_some_and(|slot| {
                    // Slots contain only userdata or nil. Luau's
                    // truth test avoids rooting each checked userdata.
                    c.weak.as_ref().is_some_and(|t| t.raw_get::<bool>(*slot).unwrap_or(false))
                })
            };
            let held = |x: Ref| {
                pinned(x)
                    || lua_alive(x)
                    || prop_ref_externally_held(&w, x, r, root, pinned, &lua_alive, 16)
            };
            looked += 1;
            if held(r) {
                continue;
            }
            // The same list also queues the next nodes in breadth-first
            // order. Held roots and most transient leaf instances need
            // no traversal or per-candidate allocation.
            subtree.clear();
            subtree.push(r);
            subtree.extend_from_slice(i.children());
            let mut next = 1;
            while let Some(&x) = subtree.get(next) {
                let Some(child) = d.dom.get_by_ref(x) else {
                    subtree.truncate(next);
                    break;
                };
                looked += 1;
                if held(x) {
                    break;
                }
                subtree.extend_from_slice(child.children());
                next += 1;
            }
            if next != subtree.len() {
                continue;
            }
            w.orphans.remove(&r);
            let dm = w.dm();
            for x in &subtree {
                dm.mark_tree(*x);
            }
            dm.dom.destroy(r);
            for x in &subtree {
                if let Some(slot) = c.slots.remove(x) {
                    if let Some(t) = c.weak.as_ref() {
                        let _ = t.raw_set(slot, Value::Nil);
                    }
                }
                w.destroyed.remove(x);
                w.velocities.remove(x);
                w.humanoid_states.remove(x);
                w.states_disabled.remove(x);
                w.avatar_descs.remove(x);
                w.listening.remove(x);
                w.listened_events.remove(x);
                w.forget_layout_listener(*x);
                w.abs_seen.remove(x);
                w.scroll_seen.remove(x);
                w.started.remove(x);
                w.orphans.remove(x);
                w.input.sound_pos.remove(x);
                if let Some(edges) = w.prop_ref_edges.remove(x) {
                    for (_, target) in edges {
                        release_prop_ref(&mut w.prop_ref_counts, target);
                        remove_prop_source(&mut w.prop_ref_sources, target, *x);
                    }
                }
                w.input.sound_len.remove(x);
                w.input.sound_playing.remove(x);
                w.input.sound_paused.remove(x);
                w.input.gui_layout.remove(x);
            }
            freed.extend_from_slice(&subtree);
        }
        w.orphans_seen = w.orphans.len();
        w.gc_busy = arrived || freed.len() >= mech::GC_BUSY_ORPHANS;
        if freed.is_empty() {
            return freed;
        }
        w.freed += freed.len() as u64;
        w.structure_changed = true;
        let gone: HashSet<Ref> = freed.iter().copied().collect();
        c.callbacks.retain(|(r, _), _| !gone.contains(r));
        drop(c);
        drop(w);
        if let Some(mut s) = lua.app_data_mut::<Signals>() {
            for &r in &freed {
                let Some(names) = s.conn_names.remove(&r) else { continue };
                for name in names {
                    let key = (r, name);
                    for conn in s.conns.remove(&key).into_iter().flatten() {
                        s.forget_connection(&key, conn.owner);
                    }
                }
            }
            s.waiters.retain(|(r, _), _| !gone.contains(r));
            // Retired connections still have script-owner bookkeeping. Drain
            // the map so freed instances unregister those owners just like
            // active connections do above, while preserving other instances'
            // queued delivery.
            let retired = std::mem::take(&mut s.destroyed_events);
            for (key, (cutoff, connections)) in retired {
                if gone.contains(&key.0) {
                    for conn in connections {
                        s.forget_connection(&key, conn.owner);
                    }
                } else {
                    s.destroyed_events.insert(key, (cutoff, connections));
                }
            }
            s.remote_queue.retain(|(r, _), _| !gone.contains(r));
            s.remote_queue_warned.retain(|(r, _)| !gone.contains(r));
        }
        freed
    }

    /// Runs a full Luau garbage collection and returns freed heap pages to the OS
    /// under OS memory pressure (`onLowMemory` / low `MemAvailable`). Call on the
    /// VM-owning thread; asynchronous notifications only increment the pressure epoch.
    pub fn gc_pressure_collect(&self) {
        self.gc_pressure_epoch.store(
            rustudio_core::heap::memory_pressure_epoch(),
            std::sync::atomic::Ordering::Relaxed,
        );
        let _ = self.lua.gc_collect();
        rustudio_core::heap::trim();
    }

    /// Steps the Luau collector by this frame's share of a cycle. Roblox's
    /// collector runs all the time; Luau's runs as scripts allocate, so a
    /// quiet script could keep dead values (and the unparented instances
    /// behind them, which `collect` frees) for long. While many unparented
    /// instances keep arriving or going (`World::gc_busy`), a cycle (and
    /// with it the weak cache's dead entries) takes GC_CYCLE_PASSES
    /// collector intervals whatever the heap's size; while the only ones
    /// watched are those scripts still hold (cached templates: nothing to
    /// free), GC_IDLE_CYCLE_S. The work is spread over the frames, and no
    /// frame does more than Studio's LuauGc job does in one
    /// (GC_FRAME_MAX_KB; a huge heap's cycle takes longer instead): one
    /// step of heap / 2 (up to 16 MB) per pass was a 10-14 ms frame twice a
    /// second in Place E, 16 ms (89 ms at worst) in a Place A match.
    /// Nothing to do while no unparented instance is watched.
    pub fn gc_step(&self, dt: f64) {
        let lua = &self.lua;
        // Cross-thread memory-pressure signal from Android `onLowMemory` / UI trim:
        // collect on the VM thread cleanly without needing a lock or message.
        let pressure_epoch = rustudio_core::heap::memory_pressure_epoch();
        if self.gc_pressure_epoch.swap(pressure_epoch, std::sync::atomic::Ordering::Relaxed)
            != pressure_epoch
        {
            let _ = lua.gc_collect();
            rustudio_core::heap::trim();
            return;
        }
        let low_ram = matches!(
            rustudio_core::heap::memory_tier(),
            rustudio_core::heap::MemoryTier::UltraLow | rustudio_core::heap::MemoryTier::Low
        );
        let Some((has_orphans, busy)) = lua
            .app_data_ref::<World>()
            .filter(|w| w.doc.is_some())
            .map(|w| (!w.orphans.is_empty(), w.gc_busy))
        else {
            return;
        };
        if !has_orphans && !low_ram {
            return;
        }
        let heap_kb = (lua.used_memory() / 1024) as f64;
        let kb = if has_orphans && busy {
            let pass_kb = (heap_kb / mech::GC_CYCLE_PASSES as f64)
                .clamp(mech::GC_STEP_MIN_KB as f64, mech::GC_STEP_MAX_KB as f64);
            pass_kb * (dt / mech::GC_INTERVAL).clamp(0.0, 1.0)
        } else if has_orphans {
            heap_kb * (dt / mech::GC_IDLE_CYCLE_S).clamp(0.0, 1.0)
        } else {
            // Low-RAM idle sweep: keep pure-Luau garbage (strings/tables) bounded
            // even when no unparented Instances are pending collection.
            heap_kb * (dt / (mech::GC_IDLE_CYCLE_S * 1.5)).clamp(0.0, 1.0)
        };
        let kb = kb.ceil().clamp(1.0, mech::GC_FRAME_MAX_KB);
        let _ = unsafe {
            lua.exec_raw::<()>((), |state| {
                mlua::ffi::lua_gc(state, mlua::ffi::LUA_GCSTEP, kb as std::ffi::c_int);
            })
        };
    }

    /// Instances with a slot in the Lua value cache (bounded by the ones
    /// alive: a freed instance gives its slot back).
    pub fn lua_slots(&self) -> usize {
        self.lua.app_data_ref::<Cache>().map(|c| c.slots.len()).unwrap_or(0)
    }

    /// An instance the engine itself took out of the tree (a fallen part):
    /// the collector frees it once scripts can't reach it.
    pub fn note_orphan(&self, r: Ref) {
        if let Some(mut c) = self.lua.app_data_mut::<Cache>() {
            c.fresh.push(r);
        }
    }

    /// Lua-side counts for RUSTUDIO_MEMSTATS: (DOM instances reachable from
    /// the root, unparented instances being watched, instances freed so far,
    /// Lua values cached, connections, waiters, timers, Lua heap KB).
    pub fn mem_stats(&self) -> String {
        let lua = &self.lua;
        let (tree, orphans, freed, destroyed) = lua
            .app_data_ref::<World>()
            .and_then(|w| {
                let d = w.doc.as_ref()?;
                Some((d.dom.descendants().count(), w.orphans.len(), w.freed, w.destroyed.len()))
            })
            .unwrap_or_default();
        let (slots, _, cbs) = lua
            .app_data_ref::<Cache>()
            .map(|c| (c.slots.len(), 0usize, c.callbacks.len()))
            .unwrap_or_default();
        let (conns, waiters) = lua
            .app_data_ref::<Signals>()
            .map(|s| (s.conns.values().map(|v| v.len()).sum::<usize>(), s.waiters.values().map(|v| v.len()).sum::<usize>()))
            .unwrap_or_default();
        let (timers, deferred) = lua
            .app_data_ref::<Sched>()
            .map(|s| (s.timers.len(), s.deferred.len()))
            .unwrap_or_default();
        format!(
            "tree={tree} orphans={orphans} freed={freed} destroyed={destroyed} luavals={slots} cbs={cbs} conns={conns} waiters={waiters} timers={timers} deferred={deferred} luakb={}",
            lua.used_memory() / 1024
        )
    }

    /// Roblox's resumption point after each input it processes ("Input
    /// processing: resumes once per input", the deferred-events reference):
    /// the handlers a Deferred place queued for this input run now, before
    /// the next input of the frame changes its InputObject. There is one
    /// InputObject per finger and per device (`library.luau`
    /// `__rs_touch_object` / `__rs_input_event`; the PlayerModule compares
    /// them by identity), so a handler that ran at the frame's end saw the
    /// finger's last state: InputChanged with UserInputState End when a
    /// finger moved and lifted in one frame, which CameraInput:339 asserts
    /// against (a wall of "assertion failed!" on phones).
    pub fn input_resumption_point(&self) {
        self.dispatch();
    }

    /// Runs deferred threads and queued signal fires until both are empty.
    pub fn dispatch(&self) {
        let lua = &self.lua;
        let queued = lua.try_app_data_ref::<World>().is_ok_and(|w| {
            w.is_some_and(|w| !w.to_start.is_empty() || !w.now.is_empty() || !w.events.is_empty())
        }) || lua.try_app_data_ref::<Sched>().is_ok_and(|s| s.is_some_and(|s| !s.deferred.is_empty()));
        if !queued {
            retire_destroyed(lua);
            return;
        }
        // Frame-wide total over every `dispatch` call (a frame makes three: inside
        // a step, after the render events, and at the step's end), with the call
        // count beside it. `dis_immediate` and `sig_flush` accumulate under all of
        // them, so neither is a child of any one caller; this is the denominator
        // that makes "19.9 ms of flush work" readable as "over N dispatches".
        // Counted on entry, timed only at the outermost call: `dispatch` is
        // re-entered from inside the handlers it runs (a fire that dispatches
        // again), so a scope on every entry counted the same wall time several
        // times over — 49.7 calls a frame but only 22.2 ms "total". The count
        // still adds up across entries, which is what it is for.
        let outermost = DISPATCH_DEPTH.with(|d| {
            d.set(d.get() + 1);
            d.get() == 1
        });
        let _outer = OutermostDispatch(outermost);
        let _all = outermost.then(|| rustudio_core::bench::scope("dis_all"));
        rustudio_core::bench::add("dis_calls", 1.0, 1);
        for _ in 0..mech::MAX_DISPATCH_ROUNDS {
            let starting: Vec<Ref> = lua
                .app_data_mut::<World>()
                .map(|mut w| std::mem::take(&mut w.to_start))
                .unwrap_or_default();
            {
                let _sc = rustudio_core::bench::scope("dis_start");
                for s in starting {
                    let still = world(lua).map(|w| w.runs_here(s)).unwrap_or(false);
                    if still {
                        self.run_script(s);
                    }
                }
            }
            let deferred: Vec<(Thread, Vec<Value>)> = sched(lua)
                .map(|mut s| s.deferred.drain(..).collect())
                .unwrap_or_default();
            // Fires made outside any script call (engine steps, input) that
            // the place runs immediately: run them first, at this point.
            {
                let _sc = rustudio_core::bench::scope("dis_immediate");
                signal_timing::flush_immediate(lua);
            }
            let events: Vec<(Ref, String, Vec<Value>, u64, u32)> = lua
                .app_data_mut::<World>()
                .map(|mut w| std::mem::take(&mut w.events))
                .unwrap_or_default();
            // Threads the immediate fires just deferred (a handler's
            // task.defer) run in this cycle too, as Roblox drains its
            // deferred queue before the invocation point ends.
            let more = || {
                sched(lua).is_ok_and(|s| !s.deferred.is_empty())
                    || lua.app_data_ref::<World>().is_some_and(|w| !w.to_start.is_empty())
            };
            if deferred.is_empty() && events.is_empty() && !more() {
                retire_destroyed(lua);
                return;
            }
            let _sc = rustudio_core::bench::scope("dis_deferred");
            for (th, args) in deferred {
                crate::script_profiler::with_entry(
                    crate::script_profiler::EntryKind::Deferred,
                    || (None, None),
                    || resume_thread_timed(lua, &th, args),
                );
            }
            drop(_sc);
            let _sc = rustudio_core::bench::scope("dis_events");
            for (r, name, args, seq, depth) in events {
                if name.starts_with('\0') {
                    domains::anim::run_hook(lua, &name, &args);
                    continue;
                }
                signal_timing::deliver_deferred(lua, r, name, args, seq, depth);
            }
        }
        if let Some(mut w) = lua.app_data_mut::<World>() {
            w.output.push((
                Level::Warn,
                "Too many chained signal fires in one frame; the rest run next frame".into(),
            ));
        }
    }
}

/// The Luau frames of a thread stopped by an error, innermost first:
/// (chunk name, line, function name), read with Luau's own
/// `debug.traceback(thread)` ("Name:3 function f" / "Name:6" / "[C] function
/// error"). C frames and rustudio's own chunks are left out, as Studio's
/// stack printer skips frames without a line.
fn thread_frames(lua: &Lua, th: &Thread) -> Vec<(String, u32, Option<String>)> {
    // debug.traceback(thread) uses this VM function with level zero for
    // a stopped thread. Read it directly so reporting an error never calls
    // a Lua global or converts the thread through a second Lua invocation.
    let _scope = rustudio_core::bench::scope("script_traceback");
    // SAFETY: exec_raw puts the supplied Thread on the protected call's
    // stack. The native formatter leaves its result above that argument.
    let tb = unsafe {
        lua.exec_raw::<String>(th.clone(), |state| {
            let thread = mlua::ffi::lua_tothread(state, 1);
            let level = i32::from(state == thread);
            mlua::ffi::luaL_traceback_(state, thread, std::ptr::null(), level);
            mlua::ffi::lua_remove(state, 1);
        })
    };
    tb.map(|s| s.lines().filter_map(parse_frame).collect()).unwrap_or_default()
}

fn parse_frame(l: &str) -> Option<(String, u32, Option<String>)> {
    let l = l.trim();
    let (loc, func) = match l.split_once(" function ") {
        Some((a, f)) => (a, Some(f.trim().to_string()).filter(|f| !f.is_empty())),
        None => (l, None),
    };
    let (path, line) = loc.rsplit_once(':')?;
    let line = line.trim().parse().ok()?;
    (!path.starts_with('[') && !path.starts_with("rustudio.")).then(|| (path.to_string(), line, func))
}

fn report(lua: &Lua, e: &mlua::Error) {
    report_frames(lua, e, Vec::new());
}

/// A bounded, content-free hint for Android logcat. Script error messages may
/// contain game data, so the detailed message and stack remain in Output; this
/// exposes only a fixed component/category and a line number.
fn core_error_hint(frames: &[(String, u32, Option<String>)], msg: &str) -> Option<(&'static str, u32, &'static str)> {
    let (path, line, _) = frames.iter().find(|(path, _, _)| {
        path.starts_with("CoreGui.") || path.starts_with("CorePackages.") || path == "StarterScript"
    })?;
    let component = if path.contains("DevConsole") {
        "DevConsole"
    } else if path.starts_with("CorePackages.") {
        "CorePackages"
    } else {
        "CoreGui"
    };
    let category = if msg.contains("attempt to index nil") {
        "nil-index"
    } else if msg.contains("attempt to call") {
        "call-failed"
    } else if msg.contains("not a valid member") {
        "missing-member"
    } else if msg.contains("Instance that no longer exists") || msg.contains("the Instance no longer exists") {
        "removed-instance"
    } else {
        "other"
    };
    Some((component, *line, category))
}

/// Output for a script error, as Studio prints it: the error,
/// then in blue "Stack Begin", one "Script '{}', Line {} - function {}" (or
/// "Script '{}', Line {}" when the frame has no function name) per Luau
/// frame, "Stack End". With no frames known, the error's own "Name:line".
fn report_frames(lua: &Lua, e: &mlua::Error, mut frames: Vec<(String, u32, Option<String>)>) {
    let _scope = rustudio_core::bench::scope("script_error_report");
    let msg = describe_error(e);
    if frames.is_empty() {
        if let Some((path, line)) = error_origin(&msg) {
            frames.push((path.to_string(), line, None));
        } else if let Some((path, line)) = callback_origin(e) {
            frames.push((path, line, None));
        }
    }
    if lua.app_data_ref::<World>().is_some_and(|w| w.mode == RunMode::Client) {
        if let Some((component, line, category)) = core_error_hint(&frames, &msg) {
            static CORE_ERRORS_LOGGED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            if CORE_ERRORS_LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32 {
                log::warn!("Live CoreScript error: {component} line {line} ({category}); details in Output");
            }
        }
    }
    let target = {
        let Some(mut w) = lua.app_data_mut::<World>() else { return };
        w.output.push((Level::Error, msg.clone()));
        if !frames.is_empty() {
            let mark = STACK_MARK;
            w.output.push((Level::Info, format!("{mark}Stack Begin")));
            for (path, line, func) in &frames {
                let text = match func {
                    Some(f) => format!("Script '{path}', Line {line} - function {f}"),
                    None => format!("Script '{path}', Line {line}"),
                };
                w.output.push((Level::Info, format!("{mark}{text}  —  {path}:{line}")));
            }
            w.output.push((Level::Info, format!("{mark}Stack End")));
        }
        // ScriptContext.Error(message, stackTrace, script): the script from
        // the message's "Full.Name:line:" prefix when it resolves.
        w.doc.as_ref().and_then(|d| {
            let root = d.dom.root_ref();
            let sc = d.find_child(root, "ScriptContext")?;
            if !w.listening.contains(&sc) {
                rustudio_core::telemetry::fired("Error");
                return None;
            }
            // An engine error has no prefix: the innermost frame's script.
            let path = match error_origin(&msg) {
                Some((p, _)) => p,
                None => frames.first().map(|f| f.0.as_str()).unwrap_or(""),
            };
            // (By name, segment by segment: `find_child` is by class, which
            // only ever matched a service's first segment — the game's
            // handler got nil for every script.)
            let mut cur = root;
            let mut found = !path.is_empty();
            for name in path.split('.') {
                let next = d
                    .dom
                    .get_by_ref(cur)
                    .and_then(|p| p.children().iter().copied().find(|c| d.dom.get_by_ref(*c).is_some_and(|i| i.name == name)));
                match next {
                    Some(c) => cur = c,
                    None => {
                        found = false;
                        break;
                    }
                }
            }
            Some((sc, found.then_some(cur)))
        })
    };
    if let Some((sc, script)) = target {
        // The stack trace as Studio passes it: "Full.Name, line N\n" per
        // frame (" - function f" when named).
        let trace: String = frames
            .iter()
            .map(|(path, line, func)| match func {
                Some(f) => format!("{path}, line {line} - function {f}\n"),
                None => format!("{path}, line {line}\n"),
            })
            .collect();
        let args = (|| -> mlua::Result<Vec<Value>> {
            Ok(vec![
                Value::String(lua.create_string(&msg)?),
                Value::String(lua.create_string(&trace)?),
                match script {
                    Some(s) => inst_value(lua, s)?,
                    None => Value::Nil,
                },
            ])
        })();
        if let (Ok(args), Some(mut w)) = (args, lua.app_data_mut::<World>()) {
            w.fire(sc, "Error", args);
        }
    }
}

/// A bench key for a name (event, global).
fn name_key(name: &str) -> usize {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    name.hash(&mut h);
    h.finish() as usize
}

/// "Chunk:line" where a function is defined (bench labels).
fn function_label(f: &Function) -> String {
    let i = f.info();
    format!(
        "{}:{}",
        i.short_src.or(i.source).unwrap_or_default().trim_start_matches('='),
        i.line_defined.unwrap_or(0)
    )
}

/// "Chunk:line" where a suspended thread is waiting (bench labels): the
/// first frame outside rustudio's own chunks (wait / task.wait). A thread
/// not started yet (a signal's handler, a spawned function) has no frames:
/// it is named by the function waiting on its stack, where it is defined.
fn thread_label(lua: &Lua, th: &Thread) -> String {
    let Ok(info) = lua
        .globals()
        .get::<Table>("debug")
        .and_then(|d| d.get::<Function>("info"))
    else {
        return "(resume) ?".to_string();
    };
    for level in 1..6 {
        match info.call::<(Option<String>, Option<i64>)>((th.clone(), level, "sl")) {
            Ok((Some(src), line))
                if !src.trim_start_matches('=').starts_with("rustudio.") && !src.starts_with('[') =>
            {
                return format!("(resume) {}:{}", src.trim_start_matches('='), line.unwrap_or(0));
            }
            Ok((Some(_), _)) => continue,
            _ => break,
        }
    }
    unstarted_label(th).unwrap_or_else(|| "(resume) ?".to_string())
}

/// The function at the bottom of a thread's stack, "chunk:line defined",
/// when it is Lua outside rustudio's chunks.
fn unstarted_label(th: &Thread) -> Option<String> {
    // SAFETY: a Thread's pointer is its lua_State, alive while `th` is; the
    // index stays within its stack and getinfo only reads.
    unsafe {
        let l = th.state();
        let _guard = mlua::ffi::enter_raw_hook(l);
        let n = mlua::ffi::lua_gettop(l);
        if n < 1 {
            return None;
        }
        let mut ar: mlua::ffi::lua_Debug = std::mem::zeroed();
        if mlua::ffi::lua_getinfo(l, -n, c"sl".as_ptr(), &mut ar) == 0 || ar.source.is_null() {
            return None;
        }
        let src = std::ffi::CStr::from_ptr(ar.source).to_string_lossy();
        let src = src.trim_start_matches(['=', '@']);
        (!src.starts_with('[') && !src.starts_with("rustudio.")).then(|| format!("(resume) {src}:{}", ar.linedefined))
    }
}

/// `resume`, timed per thread while a bench runs. A new thread is labelled
/// before it runs: once resumed it may have finished, and a finished
/// thread's stack names nothing ("(resume) ?").
fn resume_thread_timed(lua: &Lua, th: &Thread, args: Vec<Value>) {
    if rustudio_core::bench::lua_prof_on() && th.status() == ThreadStatus::Resumable {
        let key = th.to_pointer() as usize;
        let pre = (!rustudio_core::bench::lua_seen(key)).then(|| thread_label(lua, th));
        rustudio_core::bench::lua_timed(key, || pre.filter(|l| l != "(resume) ?").unwrap_or_else(|| thread_label(lua, th)), || resume(lua, th, args))
    } else {
        resume(lua, th, args)
    }
}

/// Starts closing this side's DataModel, as a Roblox server does when it
/// shuts down (Studio: Stop): each game:BindToClose callback runs on its own
/// thread, at its registrant's identity, with the close reason. The session
/// keeps stepping until close_pending is false or the shutdown deadline.
pub fn begin_close(lua: &Lua, reason: &str) -> mlua::Result<()> {
    let callbacks = {
        let mut w = world(lua)?;
        if w.closing {
            return Ok(());
        }
        w.closing = true;
        std::mem::take(&mut w.close_callbacks)
    };
    let reason: Value = lua
        .load(format!("return Enum.CloseReason.{reason}"))
        .set_name("=rustudio.close")
        .eval()
        .unwrap_or(Value::Nil);
    for (f, ident) in callbacks {
        let th = domains::assets_cloud::scene::create_thread(lua, f)?;
        security::set(&th, ident);
        world(lua)?.close_threads.push(th.clone());
        resume(lua, &th, vec![reason.clone()]);
    }
    Ok(())
}

/// Whether a BindToClose callback is still running (yielded).
pub fn close_pending(lua: &Lua) -> bool {
    world(lua).is_ok_and(|w| w.close_threads.iter().any(|t| t.status() == ThreadStatus::Resumable))
}

/// Resumes a coroutine under the script timeout, routing errors to Output.
pub fn resume(lua: &Lua, th: &Thread, args: Vec<Value>) {
    if th.status() != ThreadStatus::Resumable {
        return;
    }
    let outermost = lua
        .app_data_ref::<Budget>()
        .is_some_and(|b| b.start.is_none());
    if outermost {
        if let Some(mut b) = lua.app_data_mut::<Budget>() {
            b.start = Some(Instant::now());
        }
    }
    let hitch = rustudio_core::bench::hitch_on().then(Instant::now);
    let label = hitch.map(|_| thread_label(lua, th));
    if hitch.is_some() && outermost {
        rustudio_core::bench::hitch_api_take();
    }
    if let Some(mut p) = lua.app_data_mut::<ProfileDepth>() {
        if !p.0.is_empty() {
            p.0.remove(&(th.to_pointer() as usize));
        }
    }
    let prof = crate::script_profiler::begin_resume(lua, th);
    // Engine-scheduled coroutines have no caller waiting for their results.
    let r = th.resume::<()>(MultiValue::from_vec(args));
    if let Some(p) = prof {
        crate::script_profiler::end_resume(p, th.status() != ThreadStatus::Resumable);
    }
    if let (Some(t0), Some(l)) = (hitch, label) {
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if ms > 10.0 {
            let after = thread_label(lua, th);
            let err = r.as_ref().err().map(|e| describe_error(e)).unwrap_or_default();
            eprintln!("HITCH resume {ms:.1} ms {l} / after {after} {err:.200}");
            if outermost && ms > 300.0 {
                for (k, t, n) in rustudio_core::bench::hitch_api_take().into_iter().take(12) {
                    eprintln!("HITCH   {t:.1} ms {n}x {k}");
                }
            }
        }
    }
    if outermost {
        if let Some(mut b) = lua.app_data_mut::<Budget>() {
            b.start = None;
            b.timed_out = false;
        }
    }
    if let Err(e) = r {
        report_frames(lua, &e, thread_frames(lua, th));
    }
}

/// Releases one tracked Instance property reference.
fn release_prop_ref(counts: &mut HashMap<Ref, usize>, target: Ref) {
    if let std::collections::hash_map::Entry::Occupied(mut count) = counts.entry(target) {
        if *count.get() == 1 {
            count.remove();
        } else {
            *count.get_mut() = count.get().saturating_sub(1);
        }
    }
}

fn remove_prop_source(sources: &mut HashMap<Ref, Vec<Ref>>, target: Ref, source: Ref) {
    if let Some(list) = sources.get_mut(&target) {
        if let Some(i) = list.iter().position(|&s| s == source) {
            list.swap_remove(i);
        }
        if list.is_empty() {
            sources.remove(&target);
        }
    }
}

/// Reconciles the tracked `Ref` edge `(r, key) -> target` (both Lua writes in
/// `store_prop_key` and live replication writes in `notify_prop_in`).
fn set_prop_ref_edge(w: &mut World, r: Ref, key: rbx_dom_weak::Ustr, target: Option<Ref>) {
    if let Some(edges) = w.prop_ref_edges.get_mut(&r) {
        if let Some(index) = edges.iter().position(|(prop, _)| *prop == key) {
            if Some(edges[index].1) == target {
                return;
            }
            let (_, old_target) = edges.swap_remove(index);
            if edges.is_empty() {
                w.prop_ref_edges.remove(&r);
            }
            release_prop_ref(&mut w.prop_ref_counts, old_target);
            remove_prop_source(&mut w.prop_ref_sources, old_target, r);
        }
    }
    if let Some(target) = target {
        w.prop_ref_edges.entry(r).or_default().push((key, target));
        *w.prop_ref_counts.entry(target).or_insert(0) += 1;
        let sources = w.prop_ref_sources.entry(target).or_default();
        if !sources.contains(&r) {
            sources.push(r);
        }
    }
}

/// Whether `x` is held by a `Ref` property from *outside* the candidate
/// orphan subtree `orphan_root`. A `Ref` from inside the subtree (its own
/// Motor6D / Weld / ObjectValue) is a cycle Luau collects once nothing outside
/// reaches it; counting it pinned every welded rig, tool and vehicle forever.
/// Depth-capped conservatively: past the cap we keep rather than risk freeing
/// a target still reachable through a long chain of detached holders.
fn prop_ref_externally_held(
    w: &World,
    x: Ref,
    orphan_root: Ref,
    tree_root: Ref,
    pinned: &dyn Fn(Ref) -> bool,
    lua_alive: &dyn Fn(Ref) -> bool,
    depth: u8,
) -> bool {
    if !w.prop_ref_counts.contains_key(&x) {
        return false;
    }
    if depth == 0 {
        return true;
    }
    let Some(sources) = w.prop_ref_sources.get(&x) else {
        return true;
    };
    for &src in sources {
        let mut cur = src;
        loop {
            if cur == orphan_root {
                // Internal edge within the candidate subtree.
                break;
            }
            if cur == tree_root || pinned(cur) || lua_alive(cur) {
                return true;
            }
            let Some(inst) = w.d().dom.get_by_ref(cur) else { break };
            let parent = inst.parent();
            if parent.is_some() {
                cur = parent;
            } else {
                // Another unparented subtree's root: holds `x` only if
                // something external holds that root in turn.
                if prop_ref_externally_held(w, cur, orphan_root, tree_root, pinned, lua_alive, depth - 1) {
                    return true;
                }
                break;
            }
        }
    }
    false
}

/// A place script's chunk name: `@` + its full name. Instance names are
/// place-controlled, so they must never land in the `=` namespace that
/// security::internal_chunk trusts as rustudio's own (a ModuleScript named
/// `rustudio.x` parented to nil). Luau shows `@` and `=` names alike
/// (short_src: errors, tracebacks, debug.info "s") up to LUA_IDSIZE; past it
/// `@` would keep the tail, so cut to the 255 bytes `=` shows.
pub(crate) fn place_chunk_name(full_name: &str) -> String {
    let mut end = full_name.len().min(255);
    while !full_name.is_char_boundary(end) {
        end -= 1;
    }
    format!("@{}", &full_name[..end])
}

/// Whether a source asks for native code (`--!native` among the hot
/// comments at its top; a rough look at the first lines, for the
/// `[startup]` summary only).
fn native_marked(source: &str) -> bool {
    let mut end = source.len().min(512);
    while !source.is_char_boundary(end) {
        end -= 1;
    }
    source[..end]
        .lines().take_while(|l| l.trim_start().is_empty() || l.trim_start().starts_with("--")).any(|l| l.contains("--!native"))
}

/// The --!native scripts loaded without their native code yet: a big
/// game's 67 native modules (1.4 MB of Luau) went through the code
/// generator inside Play's start; they run interpreted for their first
/// frames instead and native_drain builds them a few milliseconds a
/// frame (Luau attaches the code to the protos, so the closures made at
/// the load take it up at their next call).
#[derive(Default)]
struct NativeQueue {
    on: bool,
    items: Vec<(Function, usize)>,
    built: usize,
    bytes: usize,
    took: std::time::Duration,
    frames: u32,
}

/// Native code for queued scripts, within a frame's budget (at least one
/// a frame): called at the start of every Runtime::step.
fn native_drain(lua: &Lua) {
    const BUDGET: std::time::Duration = std::time::Duration::from_millis(3);
    let Some(mut q) = lua.app_data_mut::<NativeQueue>() else { return };
    if q.items.is_empty() {
        return;
    }
    let t0 = std::time::Instant::now();
    q.frames += 1;
    while let Some((f, bytes)) = q.items.pop() {
        lua.compile_native(&f);
        q.built += 1;
        q.bytes += bytes;
        if t0.elapsed() >= BUDGET {
            break;
        }
    }
    q.took += t0.elapsed();
    if q.items.is_empty() {
        rustudio_core::load_trace::native_built(q.built, q.bytes, q.took, q.frames);
        q.built = 0;
        q.bytes = 0;
        q.took = std::time::Duration::ZERO;
        q.frames = 0;
    }
}

/// Prepare network bytecode only after checking the pinned Roblox signature,
/// except for the narrowly scoped short-code session policy below. Parsing
/// alone is not a trust decision.
#[derive(Debug)]
struct LiveScriptFailure {
    reason: &'static str,
    raw_bytes: usize,
    original_bytes: usize,
    unpacked: bool,
}

#[derive(Default)]
struct LiveScriptRejections {
    total: u64,
    short_session_admitted: u64,
    // Fixed labels only: no script contents, hashes, paths or user data.
    by_reason: std::collections::BTreeMap<(&'static str, &'static str, bool), u64>,
}

fn verified_live_script(raw: &[u8], pinned_session_code: bool) -> Result<Vec<u8>, LiveScriptFailure> {
    const MAX_CODE: usize = rustudio_join::program_check::MAX_LIVE_SCRIPT_BYTES;
    let container = if !raw.is_empty() && raw.len() <= MAX_CODE {
        rustudio_join::program_check::unpack_live_script_container(raw).ok()
    } else {
        None
    };
    let unpacked = container.is_some();
    let original = container.as_deref().unwrap_or(raw);
    let failure = |reason| LiveScriptFailure { reason, raw_bytes: raw.len(), original_bytes: original.len(), unpacked };
    if raw.is_empty() || raw.len() > MAX_CODE || original.len() > MAX_CODE { return Err(failure("size limit")); }
    // Rove's short-code policy trusts delivery from the allocation-pinned
    // session, not a signature or structural parsing. It is enabled only for
    // unchanged code recorded by the live bridge from that exact session.
    let short = pinned_session_code && original.len() < 256;
    if !short {
        static TRUST: std::sync::OnceLock<Result<rustudio_join::program_check::PublicTrust, rustudio_join::program_check::ProgramError>> = std::sync::OnceLock::new();
        let trust = TRUST.get_or_init(rustudio_join::program_check::PublicTrust::embedded)
            .as_ref().map_err(|_| failure("trust table unavailable"))?;
        trust.verify_live_script(original).map_err(|e| failure(e.reason()))?;
    }
    let normalized = rustudio_join::bytecode_format::normalize_live_script(original, Some(203))
        .map_err(|e| failure(e.reason()))?;
    let metadata = &normalized.metadata;
    if !(metadata["bytecode_version"] == 13 || metadata["bytecode_version"] == 14)
        || metadata["type_version"] != 3
        || if short {
            metadata["trailer_bytes"] != 0 || metadata["prototype_extension_bytes"] != 0
                || normalized.bytes.len() != original.len()
        } else {
            metadata["trailer_bytes"] != 24
        }
    {
        return Err(failure(if short { "invalid short session bytecode" } else { "unsupported signed bytecode version or trailer" }));
    }
    Ok(normalized.bytes)
}

/// Process-local cache only: it is never deserialized from untrusted disk.
/// Both the complete received bytes and the current session admission policy
/// must match. In particular, an unsigned short script admitted by a pinned
/// session cannot be reused by an unpinned session. Cache successful checks
/// only; the verifier and format bounds above remain authoritative.
struct LiveBytecodeCache {
    entries: std::collections::HashMap<(bool, [u8; 32]), (std::sync::Arc<[u8]>, std::sync::Arc<[u8]>)>,
    order: std::collections::VecDeque<(bool, [u8; 32])>,
    bytes: usize,
    cap: usize,
    hits: u64,
}

impl LiveBytecodeCache {
    fn new(cap: usize) -> Self {
        Self { entries: Default::default(), order: Default::default(), bytes: 0, cap, hits: 0 }
    }

    fn key(raw: &[u8], pinned_session_code: bool) -> (bool, [u8; 32]) {
        (pinned_session_code, *blake3::hash(raw).as_bytes())
    }

    fn get(&mut self, raw: &[u8], pinned_session_code: bool) -> Option<std::sync::Arc<[u8]>> {
        let key = Self::key(raw, pinned_session_code);
        let (original, prepared) = self.entries.get(&key)?;
        if &original[..] != raw { return None; }
        self.hits = self.hits.saturating_add(1);
        if self.hits.is_power_of_two() && rustudio_core::load_trace::startup_trace() {
            log::info!("Live: verified bytecode cache hits={} entries={} bytes={}", self.hits, self.entries.len(), self.bytes);
        }
        Some(prepared.clone())
    }

    fn insert(&mut self, raw: &[u8], pinned_session_code: bool, prepared: std::sync::Arc<[u8]>) {
        let size = raw.len().saturating_add(prepared.len());
        if size > self.cap { return; }
        let key = Self::key(raw, pinned_session_code);
        // A hash collision cannot authorize different input. Replace its old
        // entry and FIFO position only after the new input was verified.
        if let Some((old_raw, old_prepared)) = self.entries.remove(&key) {
            self.bytes -= old_raw.len() + old_prepared.len();
            self.order.retain(|k| *k != key);
        }
        while self.bytes + size > self.cap {
            let Some(old) = self.order.pop_front() else { break };
            if let Some((old_raw, old_prepared)) = self.entries.remove(&old) {
                self.bytes -= old_raw.len() + old_prepared.len();
            }
        }
        self.entries.insert(key, (std::sync::Arc::from(raw), prepared));
        self.order.push_back(key);
        self.bytes += size;
    }
}

fn cached_verified_live_script(raw: &[u8], pinned_session_code: bool) -> Result<std::sync::Arc<[u8]>, LiveScriptFailure> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<LiveBytecodeCache>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(LiveBytecodeCache::new(
        if cfg!(target_os = "android") { 32 * 1024 * 1024 } else { 64 * 1024 * 1024 },
    )));
    // Do not hash oversized or empty untrusted input before the size policy.
    if !raw.is_empty() && raw.len() <= rustudio_join::program_check::MAX_LIVE_SCRIPT_BYTES {
        if let Ok(mut c) = cache.lock() {
            if let Some(hit) = c.get(raw, pinned_session_code) { return Ok(hit); }
        }
    }
    let prepared: std::sync::Arc<[u8]> = verified_live_script(raw, pinned_session_code)?.into();
    if let Ok(mut c) = cache.lock() { c.insert(raw, pinned_session_code, prepared.clone()); }
    Ok(prepared)
}

fn note_live_script_rejection(lua: &Lua, failure: &LiveScriptFailure) {
    if lua.app_data_ref::<LiveScriptRejections>().is_none() {
        lua.set_app_data(LiveScriptRejections::default());
    }
    let Some(mut stats) = lua.app_data_mut::<LiveScriptRejections>() else { return };
    stats.total = stats.total.saturating_add(1);
    let bucket = if failure.original_bytes < 256 { "under-256" } else { "256-plus" };
    let count = stats.by_reason.entry((failure.reason, bucket, failure.unpacked)).or_default();
    *count = count.saturating_add(1);
    // Logarithmic reporting stays bounded during a burst while exposing totals
    // by failure reason, size bucket and whether the container was recognized.
    if stats.total.is_power_of_two() {
        log::warn!("Live: bytecode rejections total={} reasons(size,unpacked)={:?} latest_bytes={}/{}",
            stats.total, stats.by_reason, failure.raw_bytes, failure.original_bytes);
    }
}

fn note_short_session_script(lua: &Lua) {
    if lua.app_data_ref::<LiveScriptRejections>().is_none() {
        lua.set_app_data(LiveScriptRejections::default());
    }
    if let Some(mut stats) = lua.app_data_mut::<LiveScriptRejections>() {
        stats.short_session_admitted = stats.short_session_admitted.saturating_add(1);
        if stats.short_session_admitted.is_power_of_two() {
            log::warn!("Live: short unsigned bytecode admitted from pinned session total={} (not signature-verified)", stats.short_session_admitted);
        }
    }
}

/// Compiles a script's Source with `script` bound in its own environment.
fn compile_script(lua: &Lua, r: Ref, shared: &Table) -> mlua::Result<Function> {
    let (mut source, name, core, live_code, awaiting_code, live_client) = {
        let w = world(lua)?;
        let live = w.mode == RunMode::Client;
        let source = match w.d().prop(r, "Source") {
            Some(Variant::String(s)) if !live || s.chars().all(|c| c >= ' ' || matches!(c, '\n' | '\r' | '\t')) => s,
            _ => String::new(),
        };
        let mut code = None;
        if live {
            if let Some(instance) = w.d().dom.get_by_ref(r) {
                for key in ["Source", "Bytecode", "ScriptBytecode"] {
                    let value = instance.properties.get(&ustr(key));
                    let session_code = w.d().pinned_session_code
                        && value.is_some()
                        && w.d().live_received_code.get(&(r, ustr(key))) == value;
                    match value {
                        Some(Variant::BinaryString(b)) if !AsRef::<[u8]>::as_ref(b).is_empty() => {
                            code = Some((key, AsRef::<[u8]>::as_ref(b).to_vec(), session_code));
                            break;
                        }
                        Some(Variant::String(s)) if !s.is_empty() && (key != "Source"
                            || !s.chars().all(|c| c >= ' ' || matches!(c, '\n' | '\r' | '\t'))) => {
                            code = Some((key, s.as_bytes().to_vec(), session_code));
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
        let awaiting = live
            && (w.d().replicated_peer.contains_key(&r) || w.d().live_template_scripts.contains(&r))
            && source.is_empty() && code.is_none();
        (source, w.full_name(r).replace('\0', ""), w.core_scripts.modules.get(&r).cloned(), code, awaiting, live)
    };
    let memory_category=domains::assets_cloud::scene::begin(lua,r)?;
    let result=(|| {
    // `_G`, `shared`, `script`, locked, reading through to `shared` (the
    // public globals) and flagged safe for Luau's fast paths (fastcall
    // builtins, pairs/ipairs loops, pcall), as Roblox's sandboxed script
    // envs are; Luau clears it itself if the script calls getfenv/setfenv.
    let _ = shared;
    let env = crate::globals_parity::new_env(lua, Some(inst_value(lua, r)?))?;
    // A Script inside a loaded plugin's tree also gets `plugin`.
    domains::script_env(lua, r, &env)?;
    // CoreScript modules and plugin scripts don't share game scripts' _G
    // and shared.
    if core.is_some() || !matches!(env.raw_get::<Value>("plugin")?, Value::Nil) {
        crate::globals_parity::use_privileged_globals(lua, &env)?;
    }
    // A module from Studio's data model patch (CorePackages, RobloxGui's
    // Modules): Roblox's own bytecode.
    if let Some(b) = core {
        let code = prepare_luaur_binary(lua, &b, &name)?;
        return lua.load(&code[..]).set_mode(mlua::chunk::ChunkMode::Binary)
            .set_name(place_chunk_name(&name))
            .set_environment(env)
            .into_function();
    }
    if awaiting_code {
        return Err(rt_err(format!("{name}: replicated script code has not arrived")));
    }
    if source.is_empty() {
        if let Some((field, raw, session_code)) = live_code {
            // Only Source bytes which are printable UTF-8 are treated as text.
            // Short code can use pinned-session provenance; everything else
            // must verify against the Roblox public trust table.
            let text = (field == "Source").then(|| std::str::from_utf8(&raw).ok()).flatten()
                .filter(|s| s.chars().all(|c| c >= ' ' || matches!(c, '\n' | '\r' | '\t')));
            match text {
                Some(text) => source = text.to_owned(),
                None => {
                    let bytes = cached_verified_live_script(&raw, session_code).map_err(|failure| {
                        note_live_script_rejection(lua, &failure);
                        rt_err(format!("{name}: replicated bytecode rejected ({})", failure.reason))
                    })?;
                    let code = prepare_luaur_binary(lua, &bytes, &name)?;
                    if session_code && bytes.len() < 256 {
                        note_short_session_script(lua);
                    }
                    return lua.load(&code[..]).set_mode(mlua::chunk::ChunkMode::Binary)
                        .set_name(place_chunk_name(&name)).set_environment(env).into_function();
                }
            }
        }
    }
    // Big sources compile once (the other side of Play, the next run):
    // bytecode_cache.rs.
    let t0 = std::time::Instant::now();
    let cached = crate::bytecode_cache::get(&source, lua.backend());
    let (bytes, was_cached, native) = (source.len(), cached.is_some(), native_marked(&source));
    // (NativeQueue: a --!native script loads interpreted and is built in
    // the frames after)
    let defer = native && lua.app_data_ref::<NativeQueue>().is_some_and(|q| q.on);
    if defer {
        lua.enable_jit(false);
    }
    let f = match cached {
        Some(b) => lua.load(&b[..]).set_mode(mlua::chunk::ChunkMode::Binary)
            .set_name(place_chunk_name(&name))
            .set_environment(env)
            .into_function(),
        None => {
            let chunk = lua.load(source)
                .set_name(place_chunk_name(&name))
                .set_environment(env);
            // Never let mlua auto-detect network Source as binary bytecode.
            if live_client {
                chunk.set_mode(mlua::chunk::ChunkMode::Text).into_function()
            } else {
                chunk.into_function()
            }
        },
    };
    if defer {
        lua.enable_jit(true);
        if let (Ok(f), Some(mut q)) = (&f, lua.app_data_mut::<NativeQueue>()) {
            q.items.push((f.clone(), bytes));
        }
    }
    // (the `[startup]` summary of a Play's compiling: load_trace.rs)
    rustudio_core::load_trace::note_compile(bytes, was_cached, native, t0.elapsed());
    f
    })();
    domains::assets_cloud::scene::restore(lua,memory_category)?;
    result
}

/// Prepare bytecode only after its provenance/authentication policy has run.
/// This compatibility pass is not a complete security verifier.
fn prepare_luaur_binary<'a>(lua: &Lua, bytes: &'a [u8], name: &str) -> mlua::Result<std::borrow::Cow<'a, [u8]>> {
    if lua.backend() == mlua::Backend::Luaur {
        rustudio_join::bytecode_format::prepare_luaur_bytecode(bytes)
            .map_err(|e| rt_err(format!("{name}: luaur bytecode compatibility check failed ({})", e.reason())))
    } else {
        Ok(std::borrow::Cow::Borrowed(bytes))
    }
}

/// Starts the CoreScript `name` of Studio's data model patch
/// (`PatchRoot.CoreScripts`, core_scripts.rs) as a CoreScript instance under
/// `parent` (none: parentless, as the engine's own StarterScript), at the
/// CoreScript identity. Its chunk is `=` + its full name, the names Roblox
/// reports (`StarterScript`, `CoreGui.RobloxGui.CoreScripts/<Name>`) and
/// security::internal_chunk knows. None when the patch has no such script.
pub(crate) fn start_core_script(lua: &Lua, name: &str, parent: Ref) -> mlua::Result<Option<Ref>> {
    let (r, code, full, args) = {
        let mut w = world(lua)?;
        let Some(code) = w.core_scripts.scripts.get(name).cloned() else { return Ok(None) };
        // Roblox supplies the place ID to LoadingScript as its first vararg.
        // Other entry CoreScripts and AddCoreScriptLocal keep their old args.
        let args = if name == "LoadingScript" {
            let root = w.d().dom.root_ref();
            match w.d().prop(root, "PlaceId") {
                Some(Variant::Int64(id)) if id > 0 => vec![Value::Number(id as f64)],
                Some(Variant::Int32(id)) if id > 0 => vec![Value::Number(id as f64)],
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        let r = w.dm().dom.insert(parent, InstanceBuilder::new("CoreScript").with_name(name));
        if parent.is_none() {
            w.orphans.insert(r);
        } else {
            w.dm().mark_tree(r);
        }
        w.structure_changed = true;
        w.started.insert(r);
        let full = w.full_name(r);
        (r, code, full, args)
    };
    let env = crate::globals_parity::new_privileged_env(lua, Some(inst_value(lua, r)?))?;
    let code = prepare_luaur_binary(lua, &code, &full)?;
    let f = lua.load(&code[..]).set_mode(mlua::chunk::ChunkMode::Binary).set_name(format!("={full}")).set_environment(env).into_function()?;
    let th = domains::assets_cloud::scene::create_thread(lua, f)?;
    security::set(&th, security::CORE);
    resume(lua, &th, args);
    Ok(Some(r))
}

// ------------------------------------------------------- client ↔ server

/// Converts a Lua value for the other VM. Functions, coroutines and other
/// non-transferable values become nil, as with Roblox remotes.
pub fn export(v: &Value, depth: usize) -> Xfer {
    match v {
        Value::Nil => Xfer::Nil,
        Value::Boolean(b) => Xfer::Bool(*b),
        Value::Number(n) => Xfer::Num(*n),
        Value::Integer(i) => Xfer::Num(*i as f64),
        Value::String(s) => Xfer::Str(s.as_bytes().to_vec()),
        Value::Buffer(b) => Xfer::Buffer(b.to_vec()),
        Value::Vector(_) => Xfer::V3(crate::ltypes::v3_opt(v).map(|x| x.0).unwrap_or_default()),
        Value::Table(t) if depth < 32 => {
            let mut out = Vec::new();
            for (k, v) in t.pairs::<Value, Value>().flatten() {
                out.push((export(&k, depth + 1), export(&v, depth + 1)));
            }
            Xfer::Table(out)
        }
        Value::UserData(_) => {
            if let Some(r) = opt_inst(v) {
                Xfer::Inst(r)
            } else if let Some(x) = opt_ud::<LVector3>(v) {
                Xfer::V3(x.0)
            } else if let Some(x) = opt_ud::<LVector2>(v) {
                Xfer::V2(x.0)
            } else if let Some(x) = opt_ud::<LRay>(v) {
                Xfer::Ray(x)
            } else if let Some(x) = opt_ud::<LCFrame>(v) {
                Xfer::CF(x.0)
            } else if let Some(x) = opt_ud::<LColor3>(v) {
                Xfer::C3(x.0)
            } else if let Some(x) = opt_ud::<LBrickColor>(v) {
                Xfer::Brick(x.0)
            } else if let Some(x) = opt_ud::<LUDim>(v) {
                Xfer::UDim(x)
            } else if let Some(x) = opt_ud::<LUDim2>(v) {
                Xfer::UDim2(x)
            } else if let Some(x) = opt_ud::<LEnumItem>(v) {
                Xfer::EnumItem(x)
            } else {
                Xfer::Nil
            }
        }
        _ => Xfer::Nil,
    }
}

/// Rebuilds a transferred value in this VM; `map` turns the sender's
/// instance refs into ours (unknown instances arrive as nil).
pub fn import(lua: &Lua, x: &Xfer, map: &dyn Fn(Ref) -> Option<Ref>) -> mlua::Result<Value> {
    let ud = |u: AnyUserData| Value::UserData(u);
    Ok(match x {
        Xfer::Nil => Value::Nil,
        Xfer::Bool(b) => Value::Boolean(*b),
        Xfer::Num(n) => Value::Number(*n),
        Xfer::Str(s) => Value::String(lua.create_string(s)?),
        Xfer::Buffer(b) => Value::Buffer(lua.create_buffer(b)?),
        Xfer::Table(items) => {
            let t = lua.create_table()?;
            for (k, v) in items {
                let k = import(lua, k, map)?;
                if !k.is_nil() {
                    t.raw_set(k, import(lua, v, map)?)?;
                }
            }
            Value::Table(t)
        }
        Xfer::Inst(r) => match map(*r) {
            Some(m) => inst_value(lua, m)?,
            None => Value::Nil,
        },
        Xfer::V3(v) => LVector3(*v).into_value(),
        Xfer::V2(v) => ud(lua.create_userdata(LVector2(*v))?),
        Xfer::Ray(ray) => ud(lua.create_userdata(*ray)?),
        Xfer::CF(c) => LCFrame(*c).into_lua(lua)?,
        Xfer::C3(c) => ud(lua.create_userdata(LColor3(*c))?),
        Xfer::Brick(b) => ud(lua.create_userdata(LBrickColor(*b))?),
        Xfer::UDim(u) => ud(lua.create_userdata(*u)?),
        Xfer::UDim2(u) => ud(lua.create_userdata(*u)?),
        Xfer::EnumItem(e) => ud(lua.create_userdata(e.clone())?),
    })
}

/// Coroutines waiting in InvokeServer, by request id.
#[derive(Default)]
struct Invokes {
    waiting: HashMap<u64, Thread>,
    next: u64,
}

const INVOKE_PRELUDE: &str = r##"
local yield, running = coroutine.yield, coroutine.running
function __rs_lua_methods.InvokeServer(self, ...)
    __rs_member_check(self, "RemoteFunction", "InvokeServer")
    if __rs_has_peer() then
        __rs_invoke_server(self, running(), ...)
        return yield()
    end
    local cb = __rs_get_callback(self, "OnServerInvoke")
    while not cb do
        task.wait()
        cb = __rs_get_callback(self, "OnServerInvoke")
    end
    return cb(game:GetService("Players").LocalPlayer, ...)
end
function __rs_lua_methods.InvokeClient(self, player, ...)
    __rs_member_check(self, "RemoteFunction", "InvokeClient")
    if typeof(player) ~= "Instance" or not player:IsA("Player") then
        error("Unable to cast value to Object", 2)
    end
    if not __rs_has_peer() then
        error("InvokeClient can only be called from the server", 2)
    end
    __rs_invoke_server(self, running(), ...)
    return yield()
end
-- Client side of InvokeClient: like Roblox, the call is held until
-- OnClientInvoke is set.
function __rs_serve_client_invoke(remote, id, ...)
    local cb = __rs_get_callback(remote, "OnClientInvoke")
    while not cb do
        task.wait()
        if remote.Parent == nil then return end
        cb = __rs_get_callback(remote, "OnClientInvoke")
    end
    local res = table.pack(pcall(cb, ...))
    if res[1] then
        __rs_invoke_reply(remote, id, true, table.unpack(res, 2, res.n))
    else
        __rs_invoke_reply(remote, id, false, tostring(res[2]))
    end
end
-- Server side of InvokeServer: held until OnServerInvoke is set, as Roblox
-- queues it (the client's call stays yielded meanwhile).
function __rs_serve_invoke(remote, player, id, ...)
    local cb = __rs_get_callback(remote, "OnServerInvoke")
    while not cb do
        task.wait()
        if remote.Parent == nil then return end
        cb = __rs_get_callback(remote, "OnServerInvoke")
    end
    local res = table.pack(pcall(cb, player, ...))
    if res[1] then
        __rs_invoke_reply(nil, id, true, table.unpack(res, 2, res.n))
    else
        __rs_invoke_reply(nil, id, false, tostring(res[2]))
    end
end
"##;

impl Runtime {
    /// Marks this runtime as one side of a two-DataModel Play session.
    pub fn install_side(&self) -> mlua::Result<()> {
        let lua = &self.lua;
        lua.set_app_data(Invokes::default());
        let g = lua.globals();
        g.set(
            "__rs_has_peer",
            lua.create_function(|lua, ()| Ok(world(lua)?.has_peer))?,
        )?;
        g.set(
            "__rs_invoke_server",
            lua.create_function(|lua, args: MultiValue| {
                let mut it = args.into_iter();
                let remote = it
                    .next()
                    .and_then(|v| opt_inst(&v))
                    .ok_or_else(|| rt_err("InvokeServer: bad remote"))?;
                let th = match it.next() {
                    Some(Value::Thread(t)) => t,
                    _ => return Err(rt_err("InvokeServer must be called from a script thread")),
                };
                let payload: Vec<Xfer> = it.map(|v| export(&v, 0)).collect();
                let id = {
                    let mut inv = lua
                        .app_data_mut::<Invokes>()
                        .ok_or_else(|| rt_err("invokes missing"))?;
                    inv.next += 1;
                    let id = inv.next;
                    inv.waiting.insert(id, th);
                    id
                };
                world(lua)?.outbox.push(RemoteMsg {
                    inst: remote,
                    kind: RemoteKind::Invoke(id),
                    args: payload,
                });
                Ok(())
            })?,
        )?;
        g.set(
            "__rs_invoke_reply",
            lua.create_function(|lua, args: MultiValue| {
                let mut it = args.into_iter();
                let remote = it.next().and_then(|v| opt_inst(&v)).unwrap_or_else(Ref::none);
                let raw_id = it.next().and_then(|v| num(&v)).unwrap_or(0.0);
                let ok = matches!(it.next(), Some(Value::Boolean(true)));
                let payload: Vec<Xfer> = it.map(|v| export(&v, 0)).collect();
                let mut w = world(lua)?;
                if w.mode == RunMode::Client && !remote.is_none() {
                    // Live client's OnClientInvoke answer: the wire request id
                    // is signed i32 (exact in f64) and scoped to `remote`.
                    w.outbox.push(RemoteMsg {
                        inst: remote,
                        kind: RemoteKind::ClientReply(raw_id as i32, ok),
                        args: payload,
                    });
                } else {
                    w.outbox.push(RemoteMsg {
                        inst: Ref::none(),
                        kind: RemoteKind::Reply(raw_id as u64, ok),
                        args: payload,
                    });
                }
                Ok(())
            })?,
        )?;
        lua.load(INVOKE_PRELUDE).set_name("=rustudio.invoke").exec()
    }

    /// Fires `event` on a remote here, with arguments from the other side.
    pub fn deliver_event(
        &self,
        remote: Ref,
        event: &str,
        player: Option<Ref>,
        args: &[Xfer],
        map: &dyn Fn(Ref) -> Option<Ref>,
    ) {
        let lua = &self.lua;
        let mut vals = Vec::new();
        if let Some(p) = player {
            vals.push(self.inst(p));
        }
        for a in args {
            match import(lua, a, map) {
                Ok(v) => vals.push(v),
                Err(e) => report(lua, &e),
            }
        }
        if !cfg!(feature = "public-release") && event == "OnClientEvent" {
            static DELIVERIES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = DELIVERIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if n <= 3 || n.is_power_of_two() {
                log::info!("Live remote runtime: {n} OnClientEvent(s) reached runtime; listener_present={} (not confirmation of callback execution)", hears(lua, remote, event));
            }
        }
        // Roblox queues reliable RemoteEvent invocations arriving before any
        // script connects to OnClientEvent / OnServerEvent (up to 256 per
        // remote), flushing them FIFO when a listener attaches.
        // UnreliableRemoteEvent never queues.
        if is_remote_event_signal(event) {
            let is_reliable = lua
                .app_data_ref::<World>()
                .is_some_and(|w| w.d().dom.get_by_ref(remote).is_some_and(|i| i.class == "RemoteEvent"));
            if is_reliable {
                let key = (remote, event.to_string());
                let mut warn_overflow = false;
                let mut queued = false;
                if let Some(mut s) = lua.app_data_mut::<Signals>() {
                    let has_listener = s.conns.get(&key).is_some_and(|v| !v.is_empty())
                        || s.waiters.get(&key).is_some_and(|v| !v.is_empty());
                    let has_pending = s.remote_queue.get(&key).is_some_and(|q| !q.is_empty());
                    if !has_listener || has_pending {
                        let q = s.remote_queue.entry(key.clone()).or_default();
                        if q.len() < REMOTE_QUEUE_LIMIT {
                            q.push_back(std::mem::take(&mut vals));
                        } else if s.remote_queue_warned.insert(key) {
                            warn_overflow = true;
                        }
                        queued = true;
                    }
                }
                if warn_overflow {
                    if let Some(mut w) = lua.app_data_mut::<World>() {
                        let full = w.full_name(remote);
                        w.output.push((
                            Level::Warn,
                            format!(
                                "Remote event invocation queue exhausted for {full}; did you forget to implement {event}?"
                            ),
                        ));
                    }
                }
                if queued {
                    return;
                }
            }
        }
        self.fire(remote, event, vals);
    }

    /// Runs OnServerInvoke for a client's InvokeServer.
    pub fn serve_invoke(
        &self,
        remote: Ref,
        player: Ref,
        id: u64,
        args: &[Xfer],
        map: &dyn Fn(Ref) -> Option<Ref>,
    ) {
        let lua = &self.lua;
        let run = || -> mlua::Result<()> {
            let f: Function = lua.globals().get("__rs_serve_invoke")?;
            let th = domains::assets_cloud::scene::create_thread(lua,f)?;
            let mut vals = vec![
                self.inst(remote),
                self.inst(player),
                Value::Number(id as f64),
            ];
            for a in args {
                vals.push(import(lua, a, map)?);
            }
            crate::script_profiler::with_entry(
                crate::script_profiler::EntryKind::Remote,
                || (None, None),
                || resume(lua, &th, vals),
            );
            Ok(())
        };
        if let Err(e) = run() {
            report(lua, &e);
        }
    }

    /// Runs OnClientInvoke for the server's InvokeClient (the reply waits
    /// until a callback is set).
    pub fn serve_client_invoke(
        &self,
        remote: Ref,
        id: u64,
        args: &[Xfer],
        map: &dyn Fn(Ref) -> Option<Ref>,
    ) {
        self.run_client_invoke(remote, id as f64, args, map);
    }

    /// Live network client's `RemoteOnInvokeClient`: the wire request id is a
    /// signed `i32`, which is passed to Lua and echoed back without truncation.
    pub fn serve_live_client_invoke(
        &self,
        remote: Ref,
        request_id: i32,
        args: &[Xfer],
        map: &dyn Fn(Ref) -> Option<Ref>,
    ) {
        self.run_client_invoke(remote, f64::from(request_id), args, map);
    }

    fn run_client_invoke(
        &self,
        remote: Ref,
        id: f64,
        args: &[Xfer],
        map: &dyn Fn(Ref) -> Option<Ref>,
    ) {
        let lua = &self.lua;
        let run = || -> mlua::Result<()> {
            let f: Function = lua.globals().get("__rs_serve_client_invoke")?;
            let th = domains::assets_cloud::scene::create_thread(lua,f)?;
            let mut vals = vec![self.inst(remote), Value::Number(id)];
            for a in args {
                vals.push(import(lua, a, map)?);
            }
            crate::script_profiler::with_entry(
                crate::script_profiler::EntryKind::Remote,
                || (None, None),
                || resume(lua, &th, vals),
            );
            Ok(())
        };
        if let Err(e) = run() {
            report(lua, &e);
        }
    }

    /// Tokens whose script coroutines are still waiting for an invoke reply.
    /// A live network session uses this snapshot to discard cancelled work.
    pub fn active_invoke_ids(&self) -> HashSet<u64> {
        self.lua.app_data_ref::<Invokes>()
            .map(|invokes| invokes.waiting.keys().copied().collect())
            .unwrap_or_default()
    }

    /// Resumes the InvokeServer / InvokeClient caller with the other side's answer.
    pub fn finish_invoke(
        &self,
        id: u64,
        ok: bool,
        args: &[Xfer],
        map: &dyn Fn(Ref) -> Option<Ref>,
    ) {
        let lua = &self.lua;
        let Some(th) = lua.app_data_mut::<Invokes>().and_then(|mut i| {
            let t = i.waiting.get(&id).cloned();
            i.waiting.retain(|k, _| *k != id);
            t
        }) else {
            return;
        };
        if ok {
            let vals: Vec<Value> = args
                .iter()
                .filter_map(|a| import(lua, a, map).ok())
                .collect();
            crate::script_profiler::with_entry(
                crate::script_profiler::EntryKind::Remote,
                || (None, None),
                || resume(lua, &th, vals),
            );
        } else {
            let msg = match args.first() {
                Some(Xfer::Str(s)) => String::from_utf8_lossy(s).into_owned(),
                _ => "remote invoke failed".into(),
            };
            if th.status() == ThreadStatus::Resumable {
                if let Err(e) = th.resume_error::<MultiValue>(msg) {
                    report(lua, &e);
                }
            }
        }
    }

    /// Sets a property the way a script would (Humanoid.Health → Died etc.).
    /// Runs a library global (`__rs_…`) in a new thread, like task.spawn:
    /// it may yield; errors go to Output.
    pub fn spawn_global(&self, name: &str, args: Vec<Value>) {
        let Ok(f) = self.lua.globals().get::<Function>(name) else {
            return;
        };
        match domains::assets_cloud::scene::create_thread(&self.lua,f) {
            Ok(th) if rustudio_core::bench::lua_prof_on() => rustudio_core::bench::lua_timed(
                name_key(name),
                || format!("(rustudio) {name}"),
                || resume(&self.lua, &th, args),
            ),
            Ok(th) => resume(&self.lua, &th, args),
            Err(e) => report(&self.lua, &e),
        }
    }

    pub fn set(&self, r: Ref, key: &str, v: Value) {
        if let Err(e) = newindex(&self.lua, r, key, v) {
            report(&self.lua, &e);
        }
    }

    /// Replication: sets a property as the server did (fires Changed here).
    pub fn apply_prop(&self, r: Ref, name: &str, v: Variant) {
        self.apply_prop_opts(r, name, v, true)
    }

    /// A replicated Ref property whose target was still in flight when the
    /// instance was copied (`replicate::flush_refs`): both sides arrived
    /// from the server, which already posed them, so the joint assembly
    /// pose walk is wasted (one whole-assembly walk per weld of a
    /// streaming map).
    pub fn apply_prop_arrived(&self, r: Ref, name: &str, v: Variant) {
        self.apply_prop_opts(r, name, v, false)
    }

    fn apply_prop_opts(&self, r: Ref, name: &str, v: Variant, pose_joints: bool) {
        // A Humanoid's Health from the server fires HealthChanged here, and
        // Died when it reaches 0 (Roblox fires both on the clients too).
        let health = (name == "Health")
            .then(|| {
                let w = world(&self.lua).ok()?;
                let d = w.d();
                if d.class_of(r).as_deref() != Some("Humanoid") {
                    return None;
                }
                let old = match d.prop(r, "Health") {
                    Some(Variant::Float32(h)) => h,
                    _ => 100.0,
                };
                match v {
                    Variant::Float32(h) => Some((old, h)),
                    _ => None,
                }
            })
            .flatten();
        let character = match (name, &v) {
            ("Character", Variant::Ref(c)) if c.is_some() => Some(*c),
            _ => None,
        };
        let stored = if pose_joints {
            store_prop_wire(&self.lua, r, name, v)
        } else {
            store_prop_arrived(&self.lua, r, name, v)
        };
        if let Err(e) = stored {
            report(&self.lua, &e);
        }
        // The LocalPlayer's Character set: the LocalScripts already in that
        // model start now, as in Roblox (a server may stream the character
        // in before it sets the property); ones that arrive later start as
        // they arrive (set_parent).
        if let (Some(c), Ok(mut w)) = (character, world(&self.lua)) {
            if w.d().exists(c) {
                w.queue_scripts(c);
            }
        }
        if let (Some((old, new)), Ok(mut w)) = (health, world(&self.lua)) {
            if new != old {
                w.fire(r, "HealthChanged", vec![Value::Number(new as f64)]);
                if new <= 0.0 && old > 0.0 {
                    w.fire(r, "Died", vec![]);
                }
            }
        }
    }

    /// Replication: sets or clears one attribute as the server did, preserving
    /// every other attribute (including client-local ones).
    pub fn apply_attr(&self, r: Ref, name: &str, v: Option<Variant>) {
        if world(&self.lua).ok().is_none_or(|w| !w.d().exists(r)) {
            return;
        }
        if let Err(e) = set_attr(&self.lua, r, name, v) {
            report(&self.lua, &e);
        }
    }

    /// Replication: adds or removes one CollectionService tag as the server
    /// did, preserving every other tag (including client-local ones).
    pub fn apply_tag(&self, r: Ref, tag: &str, present: bool) {
        if world(&self.lua).ok().is_none_or(|w| !w.d().exists(r)) {
            return;
        }
        let res = if present {
            ext::add_tag(&self.lua, r, tag)
        } else {
            ext::remove_tag(&self.lua, r, tag)
        };
        if let Err(e) = res {
            report(&self.lua, &e);
        }
    }

    /// Replication: renames as the server did.
    pub fn apply_name(&self, r: Ref, name: &str) {
        let lua = &self.lua;
        let changed = world(lua).ok().and_then(|mut w| {
            let i = w.dm().dom.get_by_ref_mut(r)?;
            if i.name == name {
                return None;
            }
            i.name = name.to_string();
            w.dm().mark_prop(r, ustr("Name"));
            Some(())
        });
        if changed.is_some() {
            if let (Ok(s), Ok(mut w)) = (lua.create_string("Name"), world(lua)) {
                w.fire(r, "Changed", vec![Value::String(s)]);
                w.fire(r, "Changed:Name", vec![]);
            }
        }
    }

    /// Replication: reparents as the server did (fires ChildAdded etc.).
    pub fn apply_parent(&self, r: Ref, parent: Ref) {
        if let Err(e) = set_parent(&self.lua, r, parent) {
            report(&self.lua, &e);
        }
    }

    pub(crate) fn apply_parent_replicated(&self, r: Ref, parent: Ref) {
        if let Err(e) = set_parent_opts(&self.lua, r, parent, true, true, domains::world::part::EnterPose::Replicated) {
            report(&self.lua, &e);
        }
    }

    /// Detaches a batch of streamed leaf parts directly under Workspace.
    /// Their hierarchy signals still queue in replication order.
    pub(crate) fn stream_out_workspace_parts(&self, parts: &[Ref]) -> bool {
        let Some(mut world) = self.world_mut() else {
            return false;
        };
        let document = world.d();
        let Some(workspace) = document.workspace() else {
            return false;
        };
        // A primary part loss, a tool, or a script under a departing part can
        // require work between individual parent changes.
        if matches!(document.prop(workspace, "PrimaryPart"), Some(Variant::Ref(r)) if r.is_some())
            || parts.iter().any(|&r| {
                document.dom.get_by_ref(r).is_none_or(|instance| {
                    instance.parent() != workspace
                        || !instance.children().is_empty()
                        || !doc::is_a(&instance.class, "BasePart")
                })
            })
        {
            return false;
        }
        let departing: rustc_hash::FxHashSet<_> = parts.iter().copied().collect();
        world.dm().dom.detach_matching_children(workspace, |r| departing.contains(&r));
        for &r in parts {
            world.orphans.insert(r);
            world.record(RepOp::Parent(r));
            world.dm().mark_tree(r);
        }
        world.structure_changed = true;
        drop(world);

        for &r in parts {
            if let Err(e) = fire_parent_signals(&self.lua, r, workspace, Ref::none(), vec![r]) {
                report(&self.lua, &e);
            }
        }
        true
    }

    /// A property the editor (or undo, Team Create, a file sync) changed
    /// outside Lua, already in the document: Changed (a ValueBase's new
    /// value for Value) and its GetPropertyChangedSignal fire, as for a
    /// script's write (the plugin host's edit sync).
    pub fn notify_prop(&self, r: Ref, name: &str) {
        notify_prop_in(&self.lua, r, name)
    }

    /// Tracks initial `Variant::Ref` properties of a live-created instance
    /// (the live bridge reports a create as a parent edge, without per-property
    /// `notify_prop` calls for the fields it already converted).
    pub fn notify_created_refs(&self, r: Ref) {
        if let Ok(mut w) = world(&self.lua) {
            let edges: Vec<(rbx_dom_weak::Ustr, Ref)> = w
                .d()
                .dom
                .get_by_ref(r)
                .map(|i| {
                    i.properties
                        .iter()
                        .filter_map(|(&k, v)| match v {
                            Variant::Ref(t) if t.is_some() => Some((k, *t)),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            for (k, t) in edges {
                set_prop_ref_edge(&mut w, r, k, Some(t));
            }
        }
    }

    /// Reconcile a replicated Sound state already written by the live bridge.
    /// Do not emit Played/Paused or rewrite the document: the ordinary bridge
    /// reports property signals and the player processes the queued command.
    pub fn notify_live_sound(&self, r: Ref, sound_id_changed: bool) {
        let Ok(mut w) = world(&self.lua) else { return };
        if w.mode != RunMode::Client || !w.d().replicated_peer.contains_key(&r)
            || w.d().class_of(r).as_deref() != Some("Sound") { return; }
        let on = matches!(w.d().prop(r, "Playing"), Some(Variant::Bool(true)));
        let playing = w.input.sound_playing.contains(&r);
        let paused = w.input.sound_paused.contains(&r);
        let cmd = match (on, playing, paused, sound_id_changed) {
            (true, false, true, _) => Some(ext::SoundCmd::Resume),
            (true, false, false, _) => Some(ext::SoundCmd::Play),
            (false, true, _, _) => Some(ext::SoundCmd::Pause),
            (true, true, _, true) => Some(ext::SoundCmd::Play),
            _ => None,
        };
        // Every decision is reported, including "nothing to do": the last two
        // captures could show that no world Sound ever started, but not whether
        // `Playing = true` ever arrived, nor whether it arrived and was
        // dismissed here. Those are different bugs in different places.
        log::info!(
            "audio: replicated Sound changed (id_changed={sound_id_changed}): Playing={on}, we think playing={playing} paused={paused} -> {cmd:?} for {:?}",
            w.d().prop(r, "SoundId"),
        );
        if let Some(cmd) = cmd {
            if on {
                w.input.sound_playing.insert(r);
                w.input.sound_paused.remove(&r);
            } else {
                w.input.sound_playing.remove(&r);
                w.input.sound_paused.insert(r);
            }
            // A Playing and SoundId write can arrive together. One Play at
            // the end of that ordered interval uses the final current ID.
            let already_pending = sound_id_changed && cmd == ext::SoundCmd::Play
                && w.requests.sounds.iter().rev().find(|(s, _)| *s == r).is_some_and(|(_, c)| *c == cmd);
            if !already_pending { w.requests.sounds.push((r, cmd)); }
        }
    }

    /// Apply the hidden server boolean playback update to a replicated Sound.
    /// This is equivalent to a Playing property assignment, not Play(): it
    /// must preserve position and not manufacture Played/Paused events.
    pub fn notify_live_sound_playing(&self, r: Ref, on: bool) {
        let cmd = {
            let Ok(w) = world(&self.lua) else { return };
            if w.mode != RunMode::Client || !w.d().replicated_peer.contains_key(&r)
                || w.d().class_of(r).as_deref() != Some("Sound") { return; }
            let playing = w.input.sound_playing.contains(&r);
            let paused = w.input.sound_paused.contains(&r);
            match (on, playing, paused) {
                (true, false, true) => Some(ext::SoundCmd::Resume),
                (true, false, false) => Some(ext::SoundCmd::Play),
                (false, true, _) => Some(ext::SoundCmd::Pause),
                _ => None,
            }
        };
        if let Some(cmd) = cmd {
            if let Err(err) = ext::sound_ev(&self.lua, r, cmd, false) { report(&self.lua, &err); }
        }
    }

    /// Apply a replicated `Sound.playbackActionSync(action)` event (0=Play,
    /// 1=Pause, 2=Resume, 3=Stop) on a live client without duplicating
    /// transitions already applied by `PlayingUpdatedFromServer`.
    pub fn notify_live_sound_action(&self, r: Ref, action: i64) {
        let cmd = {
            let Ok(w) = world(&self.lua) else { return };
            if w.mode != RunMode::Client || !w.d().replicated_peer.contains_key(&r)
                || w.d().class_of(r).as_deref() != Some("Sound") { return; }
            let playing = w.input.sound_playing.contains(&r);
            let paused = w.input.sound_paused.contains(&r);
            match action {
                0 if !playing || paused => Some(ext::SoundCmd::Play),
                1 if playing && !paused => Some(ext::SoundCmd::Pause),
                2 if paused => Some(ext::SoundCmd::Resume),
                3 if playing || paused => Some(ext::SoundCmd::Stop),
                _ => None,
            }
        };
        if let Some(cmd) = cmd {
            if let Err(err) = ext::sound_ev(&self.lua, r, cmd, true) { report(&self.lua, &err); }
        }
    }

    /// Apply the hidden server TimePosition event to a replicated Sound.
    /// This is an event, not a property write: no Played/Paused is
    /// manufactured, but the value is stored like one so reads and the next
    /// Play agree with the sender, and a playing or paused sound seeks there
    /// at once — the position a late asset must start from.
    pub fn notify_live_sound_time(&self, r: Ref, t: f64) {
        if !t.is_finite() || t < 0.0 {
            return;
        }
        let t = t.min(24.0 * 3600.0);
        let moved = {
            let Ok(mut w) = world(&self.lua) else { return };
            if w.mode != RunMode::Client || !w.d().replicated_peer.contains_key(&r)
                || w.d().class_of(r).as_deref() != Some("Sound") {
                return;
            }
            let old = ext::sound_time(&w, r);
            w.input.sound_pos.insert(r, t);
            if w.input.sound_playing.contains(&r) || w.input.sound_paused.contains(&r) {
                w.requests.sound_seeks.push((r, t));
            }
            if let Some(i) = w.dm().dom.get_by_ref_mut(r) {
                i.properties.insert(ustr("TimePosition"), Variant::Float64(t));
            }
            w.dm().mark_prop(r, ustr("TimePosition"));
            old != t
        };
        if moved {
            if let Ok(mut w) = world(&self.lua) {
                if let Ok(name) = self.lua.create_string("TimePosition") {
                    w.fire(r, "Changed", vec![Value::String(name)]);
                    w.fire(r, "Changed:TimePosition", vec![]);
                }
            }
        }
        log::info!("audio: server TimePosition -> {t:.3}s");
    }

    /// Report an attribute already written by the live replication bridge.
    pub fn notify_attribute(&self, r: Ref, name: &str) {
        if let Ok(mut w) = world(&self.lua) {
            if !w.d().exists(r) || !w.listening.contains(&r) { return; }
            let want_attr = w.hears(r, "AttributeChanged");
            let want_suffixed = w.hears_suffixed(r, "AttributeChanged:", name);
            if !want_attr && !want_suffixed && !rustudio_core::telemetry::on() { return; }
            if let Ok(name_value) = self.lua.create_string(name) {
                if want_attr {
                    w.fire(r, "AttributeChanged", vec![Value::String(name_value)]);
                }
                if want_suffixed {
                    w.fire(r, &format!("AttributeChanged:{name}"), vec![]);
                }
            }
        }
    }

    /// Report a replicated health transition already applied to the document.
    pub fn notify_health(&self, r: Ref, old: f32, new: f32) {
        if old == new { return; }
        if let Ok(mut w) = world(&self.lua) {
            if w.d().class_of(r).as_deref() != Some("Humanoid") { return; }
            w.fire(r, "HealthChanged", vec![Value::Number(new as f64)]);
            if new <= 0.0 && old > 0.0 { w.fire(r, "Died", vec![]); }
        }
    }

    /// An instance the editor moved, created (`old` none) or removed (`new`
    /// none) outside Lua, already done in the document: the hierarchy
    /// signals fire as for a script's Parent write. `descendants`: the
    /// moved subtree below `r`.
    pub fn notify_parent(&self, r: Ref, old: Ref, new: Ref, descendants: Vec<Ref>) {
        if let Ok(mut w) = world(&self.lua) {
            if new.is_none() {
                w.orphans.remove(&r);
            }
        }
        if let Err(e) = fire_parent_signals(&self.lua, r, old, new, descendants) {
            report(&self.lua, &e);
        }
    }

    /// A streamed subtree the document already holds (`live_bridge`): pose it
    /// the way `set_parent_opts` poses a parent write into Workspace, because
    /// `notify_parent` only reports the edge. Without this a clone the server
    /// welds arrives at its creation frames and never moves — the first clone
    /// can look right (its sent frames were already final) and the second not.
    /// `old` is where it came from: only entering Workspace from outside it
    /// poses, as `set_parent_opts` does.
    pub fn pose_streamed_enter(&self, r: Ref, old: Ref) {
        let (descendants, snaps) = {
            let Ok(mut w) = world(&self.lua) else { return };
            let in_ws = |d: &Document, p: Ref| {
                p.is_some() && d.workspace().is_some_and(|ws| p == ws || d.is_ancestor(ws, p))
            };
            if in_ws(w.d(), old) || !in_ws(w.d(), r) {
                return;
            }
            let descendants: Vec<Ref> = w.d().dom.descendants_of(r).map(|i| i.referent()).collect();
            if descendants.is_empty() {
                return;
            }
            // `weld_snaps`, as `set_parent_opts` runs when a parent enters the
            // Workspace: a weld with a stored or wire-default (`State = 3`,
            // `CFrame0 = Identity`) offset keeps it; an unactivated template
            // weld (`State = 1`) derives its offset from the parts' current
            // frames (the activation the real client performs) and the snap
            // moves the arrived side around the outside anchor (an item
            // gripping the character's existing hand).
            let (snaps, activated) = weld_snaps(w.d(), &descendants);
            if !activated.is_empty() {
                rustudio_core::bench::add("weld_snaps_activated", activated.len() as f64, 1);
            }
            for (weld, rel) in &activated {
                log_weld_offset(w.d(), *weld, "weld_snaps (streamed enter)", rel);
                set_weld_offset(w.dm(), *weld, Some(*rel));
            }
            (descendants, snaps)
        };
        for (part, xf) in &snaps {
            if let Err(e) = store_prop(&self.lua, *part, "CFrame", Variant::CFrame(xf.to_cframe())) {
                report(&self.lua, &e);
            }
        }
        let Ok(mut w) = world(&self.lua) else { return };
        let moves = domains::world::part::entering_joint_moves(
            w.d(),
            &descendants,
            domains::world::part::EnterPose::Replicated,
        );
        if !moves.is_empty() {
            rustudio_core::bench::add("weld_entered_writes", moves.len() as f64, 1);
            apply_assembly_pose(&mut w, moves);
        }
    }

    /// A received parent correction was already applied to the shared document.
    /// Detach only client-created grips left on the old hand: server-owned
    /// welds remain under server authority and must await their own removal.
    /// When the server equips a Tool directly into `LocalPlayer.Character`
    /// without supplying its own `RightGrip` (e.g. `ServerEquipTool` or server
    /// `Humanoid:EquipTool`), create and replicate the local `RightGrip` so the
    /// server welds `Handle` to the hand.
    pub fn reconcile_received_tool_parent(&self, tool: Ref, old: Ref, new: Ref) {
        if old == new { return; }
        let (grips, equip_candidates) = match world(&self.lua) {
            Ok(w) if w.d().dom.get_by_ref(tool).is_some_and(|i| i.parent() == new) => {
                let d = w.d();
                let grips = crate::tool_grip::ungripped_welds(d, tool, old).into_iter()
                    .filter(|weld| !d.replicated_peer.contains_key(weld))
                    .collect::<Vec<_>>();
                let equip_candidates = if w.mode == RunMode::Client
                    && local_player_character(d) == Some(new)
                    && d.class_of(tool).is_some_and(|class| doc::is_a(&class, "Tool"))
                {
                    crate::tool_grip::gripped_tools(d, tool, false)
                } else {
                    Vec::new()
                };
                (grips, equip_candidates)
            }
            _ => return,
        };
        if let Ok(w) = world(&self.lua) {
            if w.d().class_of(tool).is_some_and(|class| rustudio_core::doc::is_a(&class, "Tool")) {
                static TOOL_MOVES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                let n = TOOL_MOVES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if n < 64 {
                    let category = |id| match w.d().class_of(id).as_deref() {
                        Some("Backpack") => "backpack",
                        Some("Model") => "model",
                        None => "missing",
                        _ => "other",
                    };
                    log::info!("live: received tool parent {} -> {}; local grips detached={}",
                        category(old), category(new), grips.len());
                }
            }
        }
        for grip in grips {
            if let Err(error) = set_parent_opts(&self.lua, grip, Ref::none(), false, false, domains::world::part::EnterPose::Replicated) {
                report(&self.lua, &error);
            }
        }
        for candidate in equip_candidates {
            if let Err(error) = ensure_grip_for_candidate(&self.lua, candidate, false) {
                report(&self.lua, &error);
            }
        }
    }

    /// When a Tool's `Handle` streams in or reparents into a Tool that is
    /// already equipped on `LocalPlayer.Character`, create and replicate the
    /// local `RightGrip` if no weld for that `Handle` exists yet.
    pub fn reconcile_received_tool_handle(&self, handle: Ref) {
        let candidates = match world(&self.lua) {
            Ok(w) if w.mode == RunMode::Client => {
                let d = w.d();
                let Some(inst) = d.dom.get_by_ref(handle) else { return; };
                if inst.name != "Handle" || !doc::is_a(&inst.class, "BasePart") {
                    return;
                }
                let tool = inst.parent();
                if !d.class_of(tool).is_some_and(|c| doc::is_a(&c, "Tool")) {
                    return;
                }
                let Some(character) = local_player_character(d) else { return; };
                if d.dom.get_by_ref(tool).map(|t| t.parent()) != Some(character) {
                    return;
                }
                crate::tool_grip::gripped_tools(d, tool, false)
                    .into_iter()
                    .filter(|g| g.handle == handle)
                    .collect::<Vec<_>>()
            }
            _ => return,
        };
        for candidate in candidates {
            if let Err(error) = ensure_grip_for_candidate(&self.lua, candidate, false) {
                report(&self.lua, &error);
            }
        }
    }

    /// When the server replicates its own `RightGrip` Weld onto the local
    /// character, detach any duplicate client-created `RightGrip` holding the
    /// same `Part1` (cancelling its unsent create or replicating removal).
    pub fn reconcile_received_right_grip(&self, weld: Ref) {
        let duplicates = match world(&self.lua) {
            Ok(w) if w.mode == RunMode::Client => {
                let d = w.d();
                if !d.replicated_peer.contains_key(&weld) {
                    return;
                }
                let Some(inst) = d.dom.get_by_ref(weld) else { return; };
                if inst.name != "RightGrip" || !doc::is_a(&inst.class, "Weld") {
                    return;
                }
                let hand = inst.parent();
                let Some(character) = local_player_character(d) else { return; };
                if hand.is_none() || (hand != character && !d.is_ancestor(character, hand)) {
                    return;
                }
                let handle = match d.prop(weld, "Part1") {
                    Some(Variant::Ref(p)) if p.is_some() => p,
                    _ => return,
                };
                let Some(hand_inst) = d.dom.get_by_ref(hand) else { return; };
                hand_inst
                    .children()
                    .iter()
                    .copied()
                    .filter(|&c| {
                        c != weld
                            && !d.replicated_peer.contains_key(&c)
                            && d.dom.get_by_ref(c).is_some_and(|i| {
                                i.name == "RightGrip" && doc::is_a(&i.class, "Weld")
                            })
                            && matches!(d.prop(c, "Part1"), Some(Variant::Ref(p)) if p == handle)
                    })
                    .collect::<Vec<_>>()
            }
            _ => return,
        };
        for dup in duplicates {
            if let Err(error) = set_parent_opts(&self.lua, dup, Ref::none(), false, false, domains::world::part::EnterPose::Replicated) {
                report(&self.lua, &error);
            }
        }
    }

    /// When the server replicates a `Tool.Grip` change on an equipped Tool,
    /// mirror it onto a client-owned `RightGrip.C1` without echoing back.
    pub fn reconcile_received_tool_grip(&self, tool: Ref) {
        let update = match world(&self.lua) {
            Ok(w) if w.mode == RunMode::Client => {
                let d = w.d();
                if !d.class_of(tool).is_some_and(|c| doc::is_a(&c, "Tool")) {
                    return;
                }
                let cf = match d.prop(tool, "Grip") {
                    Some(Variant::CFrame(cf)) => cf,
                    _ => return,
                };
                let Some(weld) = crate::tool_grip::right_grip_of(d, tool) else { return; };
                if d.replicated_peer.contains_key(&weld) {
                    return;
                }
                Some((weld, cf))
            }
            _ => return,
        };
        if let Some((weld, cf)) = update {
            if let Err(error) = store_prop_wire(&self.lua, weld, "C1", Variant::CFrame(cf)) {
                report(&self.lua, &error);
            }
        }
    }

    /// Replay a streamed-out subtree already detached by the live bridge.
    /// Keep it available to callbacks and scripts holding Lua references, and
    /// let the usual orphan collector free it when it is no longer reachable.
    pub fn notify_streamed_out(&self, r: Ref, old: Ref) {
        let (descendants, stopped) = match world(&self.lua) {
            Ok(mut w) if w.d().exists(r) => {
                let descendants: Vec<Ref> = w.d().dom.descendants_of(r).map(|i| i.referent()).collect();
                for d in &descendants {
                    w.replicated_right_grips.remove(d);
                }
                let stopped: HashSet<Ref> = descendants.iter().copied()
                    .filter(|d| w.started.contains(d) && !w.runs_here(*d)).collect();
                w.structure_changed = true;
                (descendants, stopped)
            }
            _ => return,
        };
        self.notify_parent(r, old, Ref::none(), descendants);
        stop_code_of(&self.lua, &stopped);
        self.note_orphan(r);
    }

    /// Ends a running script as disabling it does: its connections go and
    /// its threads never resume (plugin unload).
    pub fn stop_script(&self, r: Ref) {
        stop_script(&self.lua, r);
    }

    /// Ends every thread and connection running code of these scripts
    /// (ModuleScripts too), wherever on its stack (the plugin host's unload).
    pub fn stop_code_of(&self, scripts: &HashSet<Ref>) {
        stop_code_of(&self.lua, scripts);
    }

    /// Reports an error to Output as a script error is (the plugin host).
    pub fn report_error(&self, e: &mlua::Error) {
        report(&self.lua, e);
    }

    /// Replication: the server destroyed `r` (Destroying fires here too,
    /// Parent locks, connections go), as Studio's client does on a
    /// DestroyInstance item.
    pub fn apply_destroy(&self, r: Ref) {
        if let Err(e) = destroy_inst(&self.lua, r) {
            report(&self.lua, &e);
        }
    }
}

/// Compile-only check for the script editor: (line, message) of the first
/// syntax error.
pub fn check_syntax(source: &str, name: &str) -> Option<(usize, String)> {
    luau_flags();
    let lua = Lua::new();
    let err = lua
        .load(source)
        .set_name(format!("={name}"))
        .into_function()
        .err()?;
    let msg = describe_error(&err);
    let line = msg
        .strip_prefix(name)
        .and_then(|rest| rest.strip_prefix(':'))
        .and_then(|rest| rest.split(':').next())
        .and_then(|n| n.trim().parse::<usize>().ok())
        .unwrap_or(1);
    Some((line, msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_tool_parent_correction_removes_only_local_grips() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let character = d.dom.insert(ws, InstanceBuilder::new("Model"));
        let _humanoid = d.dom.insert(character, InstanceBuilder::new("Humanoid"));
        let hand = d.dom.insert(character, InstanceBuilder::new("Part").with_name("Right Arm"));
        let backpack = d.dom.insert(ws, InstanceBuilder::new("Backpack"));
        let tool = d.dom.insert(backpack, InstanceBuilder::new("Tool"));
        let handle = d.dom.insert(tool, InstanceBuilder::new("Part").with_name("Handle"));
        let make_grip = || InstanceBuilder::new("Weld").with_name("RightGrip").with_property("Part1", Variant::Ref(handle));
        let local_grip = d.dom.insert(hand, make_grip());
        let server_grip = d.dom.insert(hand, make_grip());
        d.replicated_peer.insert(server_grip, 1);
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.reconcile_received_tool_parent(tool, character, backpack);
        let w = rt.world_mut().unwrap();
        assert_ne!(w.d().dom.get_by_ref(local_grip).map(|i| i.parent()), Some(hand));
        assert_eq!(w.d().dom.get_by_ref(server_grip).map(|i| i.parent()), Some(hand));
        assert!(w.outbox.is_empty(), "server correction must not be echoed");
    }

    #[test]
    fn live_tool_signal_queues_only_owned_received_equipped_tool() {
        let mut d = Document::new_place();
        let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
        let ws = d.workspace().unwrap();
        let player = d.dom.insert(players, InstanceBuilder::new("Player"));
        let character = d.dom.insert(ws, InstanceBuilder::new("Model"));
        let backpack = d.dom.insert(player, InstanceBuilder::new("Backpack"));
        let owned = d.dom.insert(character, InstanceBuilder::new("Tool"));
        let local = d.dom.insert(character, InstanceBuilder::new("Tool"));
        let stored = d.dom.insert(backpack, InstanceBuilder::new("Tool"));
        d.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        d.set_prop_live(player, ustr("Character"), Variant::Ref(character));
        d.replicated_peer.insert(owned, 1);
        d.replicated_peer.insert(stored, 2);
        let mut w = World::new(d, RunMode::Client);
        w.queue_live_tool_signal(local, true);
        w.queue_live_tool_signal(stored, true);
        w.queue_live_tool_signal(owned, true);
        w.queue_live_tool_signal(owned, false);
        assert_eq!(w.outbox.len(), 2);
        assert!(matches!(&w.outbox[0].kind, RemoteKind::ToolSignal(true)));
        assert!(matches!(&w.outbox[1].kind, RemoteKind::ToolSignal(false)));
    }

    #[test]
    fn live_tool_parent_outbox_ignores_replicated_and_foreign_moves() {
        let mut d = Document::new_place();
        let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
        let ws = d.workspace().unwrap();
        let player = d.dom.insert(players, InstanceBuilder::new("Player"));
        let backpack = d.dom.insert(player, InstanceBuilder::new("Backpack"));
        let character = d.dom.insert(ws, InstanceBuilder::new("Model"));
        let other = d.dom.insert(ws, InstanceBuilder::new("Model"));
        let tool = d.dom.insert(backpack, InstanceBuilder::new("Tool"));
        let local_tool = d.dom.insert(backpack, InstanceBuilder::new("Tool"));
        d.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        d.set_prop_live(player, ustr("Character"), Variant::Ref(character));
        d.replicated_peer.insert(tool, 1);
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        set_parent(&rt.lua, tool, character).unwrap();
        {
            let mut w = rt.world_mut().unwrap();
            assert_eq!(w.outbox.len(), 1);
            assert!(matches!(&w.outbox[0].kind, RemoteKind::ToolParent(p) if *p == character));
            w.outbox.clear();
        }
        set_parent_opts(&rt.lua, tool, backpack, true, true, domains::world::part::EnterPose::Replicated).unwrap();
        assert!(rt.world_mut().unwrap().outbox.is_empty(), "server changes must not echo");
        set_parent(&rt.lua, local_tool, character).unwrap();
        set_parent(&rt.lua, tool, other).unwrap();
        assert!(rt.world_mut().unwrap().outbox.is_empty(), "only owned replicated tools may be sent");
    }

    #[test]
    fn live_right_grip_outbox_create_prop_remove_and_dedup() {
        let mut d = Document::new_place();
        let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
        let ws = d.workspace().unwrap();
        let player = d.dom.insert(players, InstanceBuilder::new("Player"));
        let backpack = d.dom.insert(player, InstanceBuilder::new("Backpack"));
        let character = d.dom.insert(ws, InstanceBuilder::new("Model"));
        let _hum = d.dom.insert(character, InstanceBuilder::new("Humanoid"));
        let hand = d.dom.insert(character, InstanceBuilder::new("Part").with_name("Right Arm"));
        let tool = d.dom.insert(backpack, InstanceBuilder::new("Tool"));
        let handle = d.dom.insert(tool, InstanceBuilder::new("Part").with_name("Handle"));
        d.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        d.set_prop_live(player, ustr("Character"), Variant::Ref(character));
        for r in [player, backpack, character, hand, tool, handle] {
            d.replicated_peer.insert(r, 1);
        }

        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);

        // 1. Equipping emits ToolParent(character) followed by RightGripCreate.
        set_parent(&rt.lua, tool, character).unwrap();
        let weld = {
            let mut w = rt.world_mut().unwrap();
            assert_eq!(w.outbox.len(), 2);
            assert!(matches!(&w.outbox[0].kind, RemoteKind::ToolParent(p) if *p == character));
            assert!(matches!(
                &w.outbox[1].kind,
                RemoteKind::RightGripCreate { tool: t, hand: h, handle: hd, .. }
                    if *t == tool && *h == hand && *hd == handle
            ));
            let weld = w.outbox[1].inst;
            assert!(w.replicated_right_grips.contains(&weld));
            w.outbox.clear();
            weld
        };

        // 2. Local Tool.Grip edit updates RightGrip.C1 and queues RightGripProp.
        let new_cf = Xform { pos: glam::Vec3::new(1.0, 2.0, 3.0), rot: glam::Mat3::IDENTITY }.to_cframe();
        store_prop(&rt.lua, tool, "Grip", Variant::CFrame(new_cf)).unwrap();
        {
            let mut w = rt.world_mut().unwrap();
            assert_eq!(w.outbox.len(), 1);
            assert_eq!(w.outbox[0].inst, weld);
            assert!(matches!(&w.outbox[0].kind, RemoteKind::RightGripProp(RightGripProp::C1(_))));
            w.outbox.clear();
        }

        // 3. Server Tool.Grip update mirrors onto local RightGrip.C1 without echoing.
        let srv_cf = Xform { pos: glam::Vec3::new(4.0, 5.0, 6.0), rot: glam::Mat3::IDENTITY }.to_cframe();
        {
            let mut w = rt.world_mut().unwrap();
            w.dm().set_prop_live(tool, ustr("Grip"), Variant::CFrame(srv_cf));
        }
        rt.reconcile_received_tool_grip(tool);
        {
            let w = rt.world_mut().unwrap();
            assert!(w.outbox.is_empty(), "server Tool.Grip sync must not echo");
            assert_eq!(w.d().prop(weld, "C1"), Some(Variant::CFrame(srv_cf)));
        }

        // 4. Unequipping emits ToolParent(backpack) followed by RightGripRemove.
        set_parent(&rt.lua, tool, backpack).unwrap();
        {
            let mut w = rt.world_mut().unwrap();
            assert_eq!(w.outbox.len(), 2);
            assert!(matches!(&w.outbox[0].kind, RemoteKind::ToolParent(p) if *p == backpack));
            assert_eq!(w.outbox[1].inst, weld);
            assert!(matches!(&w.outbox[1].kind, RemoteKind::RightGripRemove));
            assert!(w.replicated_right_grips.is_empty());
            w.outbox.clear();
        }

        // 5. Same-frame RightGrip destruction cancels its unsent RightGripCreate.
        set_parent(&rt.lua, tool, character).unwrap();
        let weld2 = {
            let w = rt.world_mut().unwrap();
            crate::tool_grip::right_grip_of(w.d(), tool).unwrap()
        };
        destroy_inst(&rt.lua, weld2).unwrap();
        {
            let mut w = rt.world_mut().unwrap();
            assert!(!w.outbox.iter().any(|m| matches!(
                m.kind,
                RemoteKind::RightGripCreate { .. }
                    | RemoteKind::RightGripProp(_)
                    | RemoteKind::RightGripRemove
            )));
            assert!(w.replicated_right_grips.is_empty());
            w.outbox.clear();
        }

        // 6. Server-initiated equip creates local RightGrip; if a server RightGrip
        // arrives in the same batch, the local duplicate is detached and cancelled.
        {
            let mut w = rt.world_mut().unwrap();
            w.dm().dom.transfer_within(tool, backpack);
            w.dm().dom.transfer_within(tool, character);
        }
        rt.reconcile_received_tool_parent(tool, backpack, character);
        let local_weld = {
            let w = rt.world_mut().unwrap();
            assert_eq!(w.outbox.len(), 1);
            assert!(matches!(&w.outbox[0].kind, RemoteKind::RightGripCreate { .. }));
            w.outbox[0].inst
        };
        let server_weld = {
            let mut w = rt.world_mut().unwrap();
            let sw = w.dm().dom.insert(
                hand,
                InstanceBuilder::new("Weld")
                    .with_name("RightGrip")
                    .with_property("Part0", Variant::Ref(hand))
                    .with_property("Part1", Variant::Ref(handle)),
            );
            w.dm().replicated_peer.insert(sw, 1);
            sw
        };
        rt.reconcile_received_right_grip(server_weld);
        {
            let w = rt.world_mut().unwrap();
            assert_ne!(w.d().dom.get_by_ref(local_weld).map(|i| i.parent()), Some(hand));
            assert_eq!(w.d().dom.get_by_ref(server_weld).map(|i| i.parent()), Some(hand));
            assert!(w.outbox.is_empty(), "unsent local RightGripCreate must cancel when server sends RightGrip");
        }
    }

    #[test]
    fn core_error_hints_expose_only_fixed_categories() {
        let frames = vec![("CorePackages.Packages.DevConsoleMaster".to_owned(), 42, None)];
        assert_eq!(core_error_hint(&frames, "attempt to index nil with 'private text'"), Some(("DevConsole", 42, "nil-index")));
        assert_eq!(core_error_hint(&frames, "attempt to use an Instance that no longer exists"), Some(("DevConsole", 42, "removed-instance")));
        let game = vec![("Workspace.GameScript".to_owned(), 7, None)];
        assert_eq!(core_error_hint(&game, "attempt to index nil"), None);
    }

    #[test]
    fn live_bytecode_requires_authentication_and_size_bounds() {
        let unsigned = include_bytes!("../../rustudio-join/tests/fixtures/luau-v9/tiny.luac");
        assert!(verified_live_script(unsigned, false).is_err());
        assert!(verified_live_script(&[], false).is_err());
        let oversized = vec![1; rustudio_join::program_check::MAX_LIVE_SCRIPT_BYTES + 1];
        assert_eq!(verified_live_script(&oversized, false).unwrap_err().reason, "size limit");
        // Enlarging the live size bound must not admit unsigned long code.
        let unsigned_large = vec![1; 128 * 1024 + 1];
        assert_ne!(verified_live_script(&unsigned_large, false).unwrap_err().reason, "size limit");
        assert!(verified_live_script(&unsigned_large, true).is_err());
        let rejected = verified_live_script(&vec![1; 0x118], false).unwrap_err();
        assert_eq!(rejected.reason, "unrecognized-signature-envelope");
        assert_eq!(rejected.raw_bytes, 0x118);
        assert!(!rejected.unpacked);
    }

    // A minimal structurally valid v13/type3 module with one encoded RETURN.
    // Its opcode is multiplied by 227, inverse of the network decoder's 203.
    fn short_session_fixture() -> Vec<u8> {
        vec![13, 3, 0, 0, 1, 18, 1, 0, 0, 0, 0, 0, 1, 130, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]
    }

    #[test]
    fn luaur_executes_verified_short_session_bytecode() {
        let raw = short_session_fixture();
        assert!(verified_live_script(&raw, false).is_err());
        let prepared = cached_verified_live_script(&raw, true).unwrap();
        let lua = Lua::new_with_backend(mlua::Backend::Luaur);
        let prepared = prepare_luaur_binary(&lua, &prepared, "session fixture").unwrap();
        let env = lua.create_table().unwrap();
        env.set_safeenv(true);
        let f = lua.load(&prepared[..]).set_mode(mlua::chunk::ChunkMode::Binary)
            .set_environment(env).into_function().unwrap();
        f.call::<()>(()).unwrap();
        assert!(prepare_luaur_binary(&lua, &prepared[..2], "bad fixture").is_err());
    }

    #[test]
    fn short_bytecode_requires_pinned_session_and_exact_format() {
        let bytes = short_session_fixture();
        assert!(verified_live_script(&bytes, false).is_err());
        assert!(verified_live_script(&bytes, true).is_ok());
        let mut trailer = bytes.clone(); trailer.push(0);
        assert!(verified_live_script(&trailer, true).is_err());
        let mut version = bytes.clone(); version[0] = 9;
        assert!(verified_live_script(&version, true).is_err());
        let mut malformed = bytes.clone(); malformed.truncate(10);
        assert!(verified_live_script(&malformed, true).is_err());
        assert!(verified_live_script(&vec![1; 256], true).is_err());
    }

    #[test]
    fn live_bytecode_cache_preserves_session_policy_and_is_bounded() {
        let raw = short_session_fixture();
        let prepared: std::sync::Arc<[u8]> = verified_live_script(&raw, true).unwrap().into();
        let mut c = LiveBytecodeCache::new((raw.len() + prepared.len()) * 2);
        c.insert(&raw, true, prepared.clone());
        assert_eq!(&c.get(&raw, true).unwrap()[..], &prepared[..]);
        assert!(c.get(&raw, false).is_none(), "untrusted policy cannot reuse pinned-session code");
        let mut changed = raw.clone();
        changed[0] = 14;
        assert!(c.get(&changed, true).is_none(), "different bytes cannot hit");
        assert!(cached_verified_live_script(&raw, true).is_ok());
        assert!(cached_verified_live_script(&raw, false).is_err(), "global cache cannot bypass signature checks");
        let prepared2: std::sync::Arc<[u8]> = verified_live_script(&changed, true).unwrap().into();
        c.insert(&changed, true, prepared2);
        let mut third = raw.clone();
        third[0] = 14;
        third.push(0);
        c.insert(&third, true, std::sync::Arc::from(&b"data"[..]));
        assert!(c.bytes <= c.cap);
        assert!(c.get(&raw, true).is_none(), "oldest entry should be evicted");
        let before = c.bytes;
        c.insert(&vec![0; c.cap + 1], true, prepared);
        assert_eq!(c.bytes, before, "oversized entries must not consume the cache");
    }

    #[test]
    fn only_unchanged_received_short_code_uses_session_provenance() {
        let bytes = short_session_fixture();
        let value = Variant::BinaryString(rbx_dom_weak::types::BinaryString::from(bytes.clone()));
        let mut doc = Document::new_place();
        let root = doc.dom.root_ref();
        let module = doc.dom.insert(root, InstanceBuilder::new("ModuleScript").with_property("Source", value.clone()));
        doc.replicated_peer.insert(module, 1);
        doc.note_received_code(module, ustr("Source"), &value);
        let rt = Runtime::new().unwrap();
        let mut w = World::new(doc, RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        assert!(compile_script(&rt.lua, module, &rt.shared).is_err(), "unnegotiated session");
        world(&rt.lua).unwrap().dm().pinned_session_code = true;
        let f = compile_script(&rt.lua, module, &rt.shared).expect("pinned received code");
        f.call::<()>(()).unwrap();
        let mut modified = bytes; modified[0] = 14;
        assert!(verified_live_script(&modified, true).is_ok(), "replacement is structurally acceptable");
        world(&rt.lua).unwrap().dm().set_prop_live(module, ustr("Source"), Variant::BinaryString(
            rbx_dom_weak::types::BinaryString::from(modified)));
        assert!(compile_script(&rt.lua, module, &rt.shared).is_err(), "local replacement is not received code");
    }

    #[test]
    fn live_binary_text_is_compiled_but_network_bytecode_is_rejected() {
        let mut doc = Document::new_place();
        let root = doc.dom.root_ref();
        let module = doc.dom.insert(root, InstanceBuilder::new("ModuleScript").with_name("GameModule")
            .with_property("Source", Variant::BinaryString(rbx_dom_weak::types::BinaryString::from(
                b"return script.Name".to_vec()))));
        doc.replicated_peer.insert(module, 1);
        let rt = Runtime::new().unwrap();
        let mut w = World::new(doc, RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        let f = compile_script(&rt.lua, module, &rt.shared).unwrap();
        assert_eq!(f.call::<String>(()).unwrap(), "GameModule");
        {
            let mut w = world(&rt.lua).unwrap();
            w.dm().set_prop_live(module, ustr("Source"), Variant::BinaryString(
                rbx_dom_weak::types::BinaryString::from(
                    include_bytes!("../../rustudio-join/tests/fixtures/luau-v9/tiny.luac").to_vec())));
        }
        assert!(compile_script(&rt.lua, module, &rt.shared).is_err());
        // Some bytecode can also be represented by a valid UTF-8 String.
        // It must not bypass the binary check via mlua's auto-detection.
        let binary_as_string = std::str::from_utf8(
            include_bytes!("../../rustudio-join/tests/fixtures/luau-v9/tiny.luac")
        ).unwrap().to_string();
        world(&rt.lua).unwrap().dm().set_prop_live(module, ustr("Source"), Variant::String(binary_as_string));
        assert!(compile_script(&rt.lua, module, &rt.shared).is_err());
    }

    #[test]
    fn late_live_script_is_not_marked_started_before_source_arrives() {
        let mut doc = Document::new_place();
        let root = doc.dom.root_ref();
        let script = doc.dom.insert(root, InstanceBuilder::new("LocalScript").with_name("Late"));
        doc.replicated_peer.insert(script, 1);
        let rt = Runtime::new().unwrap();
        let mut w = World::new(doc, RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script(script);
        assert!(!world(&rt.lua).unwrap().started.contains(&script));
        rt.apply_prop(script, "Source", Variant::String("print('late-script-ran')".into()));
        rt.run_script(script);
        rt.run_script(script);
        let w = rt.leave();
        assert!(w.started.contains(&script));
        assert_eq!(w.output.iter().filter(|(_, line)| line.contains("late-script-ran")).count(), 1);
    }

    #[test]
    fn copied_live_template_waits_for_code_without_network_ownership() {
        let mut doc = Document::new_place();
        let root = doc.dom.root_ref();
        let script = doc.dom.insert(root, InstanceBuilder::new("LocalScript").with_name("CopiedLate"));
        doc.live_template_scripts.insert(script);
        assert!(!doc.replicated_peer.contains_key(&script));
        let rt = Runtime::new().unwrap();
        let mut w = World::new(doc, RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script(script);
        assert!(!world(&rt.lua).unwrap().started.contains(&script));
        rt.apply_prop(script, "Source", Variant::String("print('copied-script-ran')".into()));
        rt.run_script(script);
        rt.run_script(script);
        let w = rt.leave();
        assert_eq!(w.output.iter().filter(|(_, line)| line.contains("copied-script-ran")).count(), 1);
    }

    #[test]
    fn missing_live_module_code_can_be_required_after_it_arrives() {
        let mut doc = Document::new_place();
        let root = doc.dom.root_ref();
        let storage = doc.find_child(root, "ReplicatedStorage").unwrap();
        let module = doc.dom.insert(storage, InstanceBuilder::new("ModuleScript").with_name("LateModule"));
        doc.replicated_peer.insert(module, 1);
        let rt = Runtime::new().unwrap();
        let mut w = World::new(doc, RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.lua.load("local ok = pcall(require, game.ReplicatedStorage.LateModule); assert(not ok)").exec().unwrap();
        rt.apply_prop(module, "Source", Variant::String("return 42".into()));
        rt.lua.load("assert(require(game.ReplicatedStorage.LateModule) == 42)").exec().unwrap();
    }

    #[test]
    fn live_loading_fires_loaded_once_after_world_is_entered() {
        let rt = Runtime::new().unwrap();
        let mut w = World::new(Document::new_place(), RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.begin_loading();
        security::with_main_identity(&rt.lua, security::CORE, || rt.lua.load(r#"
            assert(not game:IsLoaded())
            loaded_events, replication_events = 0, 0
            game.Loaded:Connect(function() loaded_events += 1 end)
            game:GetService("ReplicatedFirst").FinishedReplicating:Connect(function()
                replication_events += 1
            end)
        "#).exec()).unwrap();
        // Like the player, remove and re-enter the world between frames.
        let world = rt.leave();
        rt.enter(world);
        rt.finish_loading();
        rt.finish_loading();
        rt.lua.load("assert(game:IsLoaded() and loaded_events == 1 and replication_events == 1)").exec().unwrap();
    }

    #[test]
    fn replicated_first_core_methods_are_routed_and_state_is_independent() {
        let rt = Runtime::new().unwrap();
        let mut w = World::new(Document::new_place(), RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.begin_loading();
        security::with_main_identity(&rt.lua, security::CORE, || rt.lua.load(r#"
            local rf = game:GetService('ReplicatedFirst')
            removed_events = 0
            rf.DefaultLoadingGuiRemoved:Connect(function() removed_events += 1 end)
            assert(not rf:IsFinishedReplicating())
            assert(not rf:IsDefaultLoadingGuiRemoved())
            rf:SetDefaultLoadingGuiRemoved()
            rf:SetDefaultLoadingGuiRemoved()
            assert(rf:IsDefaultLoadingGuiRemoved())
            assert(not rf:IsFinishedReplicating(), 'removing the GUI is not replication completion')
        "#).exec()).unwrap();
        rt.dispatch();
        rt.finish_loading();
        let unprivileged = security::with_main_identity(&rt.lua, security::COMMAND, || {
            rt.lua.load("return game:GetService('ReplicatedFirst'):IsFinishedReplicating()").eval::<bool>()
        });
        assert!(unprivileged.is_err(), "ReplicatedFirst core method must remain privileged");
        security::with_main_identity(&rt.lua, security::CORE, || rt.lua.load(r#"
            assert(game:GetService('ReplicatedFirst'):IsFinishedReplicating())
            assert(removed_events == 1)
        "#).exec()).unwrap();
    }

    #[test]
    fn system_theme_fallback_is_available_only_to_core_scripts() {
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(Document::new_place(), RunMode::Client));
        rt.bind_globals().unwrap();
        security::with_main_identity(&rt.lua, security::CORE, || rt.lua.load(r#"
            local theme = game:GetService("SystemThemeService")
            assert(theme:isSystemThemeAvailable() == false)
            for _, name in {"error", "light", "dark", "systemLight", "systemDark"} do
                local item = Enum.SystemThemeValue[name]
                assert(typeof(item) == "EnumItem" and item.Name == name)
                theme:setTheme(item)
            end
            assert(theme:getSystemTheme() == Enum.SystemThemeValue.error)
            assert(theme:getSystemThemeAsync() == Enum.SystemThemeValue.error)
            assert(not pcall(function() theme:setTheme(Enum.Material.Plastic) end), "wrong enum must fail")
            theme:setClassicThemeActive(true)
            assert(not pcall(function() theme:setClassicThemeActive(nil) end), "classic theme needs a boolean")
            theme:setAppIcon("")
            theme:setAppIcon("alternate")
            assert(not pcall(function() theme:setAppIcon(nil) end), "icon name must be a string")
            theme_probe_service = theme
            theme_probe_method = theme.isSystemThemeAvailable
            theme_probe_icon = theme.setAppIcon
            theme_probe_get = theme.getSystemTheme
            theme_probe_set = theme.setTheme
            theme_probe_connection = theme.OnLuaThemeUpdated:Connect(function() error("no theme provider") end)
            theme_probe_connection:Disconnect()
        "#).exec()).unwrap();
        // A cached method must not confer the CoreScript's capabilities.
        let unprivileged = security::with_main_identity(&rt.lua, security::GAME, || {
            rt.lua.load("return theme_probe_method(theme_probe_service)").eval::<bool>()
        });
        assert!(unprivileged.is_err(), "system theme method must remain RobloxScriptSecurity");
        let unprivileged_icon = security::with_main_identity(&rt.lua, security::GAME, || {
            rt.lua.load("theme_probe_icon(theme_probe_service, 'alternate')").exec()
        });
        assert!(unprivileged_icon.is_err(), "icon method must remain RobloxScriptSecurity");
        let unprivileged_theme = security::with_main_identity(&rt.lua, security::GAME, || {
            rt.lua.load("return theme_probe_get(theme_probe_service)").eval::<Value>()
        });
        assert!(unprivileged_theme.is_err(), "theme getter must remain RobloxScriptSecurity");
        let unprivileged_set = security::with_main_identity(&rt.lua, security::GAME, || {
            rt.lua.load("theme_probe_set(theme_probe_service, Enum.SystemThemeValue.dark)").exec()
        });
        assert!(unprivileged_set.is_err(), "theme setter must remain RobloxScriptSecurity");
    }

    #[test]
    fn serialization_service_hidden_from_game_scripts() {
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(Document::new_place(), RunMode::Client));
        rt.bind_globals().unwrap();
        security::with_main_identity(&rt.lua, security::CORE, || {
            rt.lua
                .load(r#"
            -- The wrappers task.wait() to honour the members' Yields tag;
            -- the main thread cannot yield, so they skip it there.
            local svc = game:GetService("SerializationService")
            assert(svc ~= nil, "SerializationService must exist in every DataModel")
            local part = Instance.new("Part")
            part.Name = "Probe"
            local buffer = svc:SerializeInstancesAsync({part})
            assert(typeof(buffer) == "buffer")
            local made = svc:DeserializeInstancesAsync(buffer)
            assert(#made == 1 and made[1]:IsA("Part") and made[1].Name == "Probe")
            local ok, e = pcall(function() svc:SerializeInstancesAsync({}) end)
            assert(not ok and string.find(tostring(e), "No instances provided for serialization", 1, true), e)
            serialization_probe_service = svc
            serialization_probe_part = part
        "#)
                .exec()
        })
        .unwrap();
        // The service exists for game scripts, but identity 2 lacks the
        // PluginOrOpenCloud capability its members carry (Studio's dump):
        // a cached reference confers nothing, on either method pair.
        security::with_main_identity(&rt.lua, security::GAME, || {
            rt.lua
                .load(r#"
            assert(game:GetService("SerializationService") ~= nil)
            local ok, e = pcall(function() return serialization_probe_service:SerializeInstancesAsync({serialization_probe_part}) end)
            assert(not ok and string.find(tostring(e), "lacking capability PluginOrOpenCloud", 1, true), e)
            local ok2, e2 = pcall(function() return serialization_probe_service:SerializeValue(1) end)
            assert(not ok2 and string.find(tostring(e2), "lacking capability PluginOrOpenCloud", 1, true), e2)
        "#)
                .exec()
        })
        .unwrap();
    }

    #[test]
    fn virtual_services_and_cookies_hidden_from_game_scripts() {
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(Document::new_place(), RunMode::Client));
        rt.bind_globals().unwrap();
        security::with_main_identity(&rt.lua, security::CORE, || {
            rt.lua
                .load(r#"
            local vim = game:GetService("VirtualInputManager")
            local vu = game:GetService("VirtualUser")
            assert(vim ~= nil and vu ~= nil, "hidden input services must exist in every DataModel")
            vim:SendKeyEvent(true, Enum.KeyCode.A, false, nil)
            vim:SendMouseMoveEvent(10, 20, nil)
            vim:WaitForInputEventsProcessed()
            vu:Button1Down(Vector2.zero)
            vu:SetKeyDown(Enum.KeyCode.W)
            local sc = game:GetService("ScriptContext")
            assert(type(sc:GetLuauHeapMemoryReport("x")) == "table")
            sc:CompressLuaApp()
            local cookies = game:GetService("CookiesService")
            assert(cookies ~= nil)
            assert(cookies:GetValue("missing") == "")
            cookies:SetValue("k", "v")
            assert(cookies:GetValue("k") == "v")
            cookies:DeleteValue("k")
            assert(cookies:GetValue("k") == "")
            virtual_probe_vim = vim
            virtual_probe_vu = vu
            cookies_probe = cookies
        "#)
                .exec()
        })
        .unwrap();
        // Game scripts see the services but every member is gated: the
        // cached references confer nothing.
        security::with_main_identity(&rt.lua, security::GAME, || {
            rt.lua
                .load(r#"
            assert(game:GetService("VirtualInputManager") ~= nil)
            local ok, e = pcall(function() return virtual_probe_vim:SendKeyEvent(true, Enum.KeyCode.A, false, nil) end)
            assert(not ok and string.find(tostring(e), "lacking capability RobloxScript", 1, true), e)
            local ok2, e2 = pcall(function() return virtual_probe_vu:Button1Down(Vector2.zero) end)
            assert(not ok2 and string.find(tostring(e2), "lacking capability LocalUser", 1, true), e2)
            local ok3, e3 = pcall(function() return cookies_probe:GetValue("k") end)
            assert(not ok3 and string.find(tostring(e3), "lacking capability RobloxScript", 1, true), e3)
        "#)
                .exec()
        })
        .unwrap();
    }

    #[test]
    fn change_history_service_lua_wiring() {
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(Document::new_place(), RunMode::Client));
        rt.bind_globals().unwrap();
        security::with_main_identity(&rt.lua, security::PLUGIN_IDENT, || {
            rt.lua
                .load(r#"
            local chs = game:GetService("ChangeHistoryService")
            local log = {}
            chs.OnRecordingStarted:Connect(function(name) table.insert(log, "started:" .. tostring(name)) end)
            chs.OnRecordingFinished:Connect(function(name, display, id, op) table.insert(log, "finished:" .. tostring(name) .. ":" .. tostring(op)) end)
            local id = chs:TryBeginRecording("Rec", "Display Rec")
            assert(type(id) == "string", id)
            assert(chs:TryBeginRecording("Again") == nil, "one recording at a time")
            assert(chs:IsRecordingInProgress() == true)
            assert(chs:IsRecordingInProgress(id) == true)
            assert(chs:IsRecordingInProgress("bogus") == false)
            chs:FinishRecording(id, Enum.FinishRecordingOperation.Commit)
            assert(#log == 2 and log[1] == "started:Rec" and log[2]:sub(1, 17) == "finished:Rec:Enum", table.concat(log, ","))
            local ok, e = pcall(function() chs:FinishRecording(id, Enum.FinishRecordingOperation.Cancel) end)
            assert(not ok and string.find(tostring(e), "No recording in progress", 1, true), e)
            local can_do, do_name = chs:GetCanUndo()
            assert(type(can_do) == "boolean" and (do_name == nil or type(do_name) == "string"))
            local can_re, re_name = chs:GetCanRedo()
            assert(type(can_re) == "boolean" and (re_name == nil or type(re_name) == "string"))
            chs:SetEnabled(false)
            assert(chs:GetCanUndo() == false, "SetEnabled(false) clears the history")
            chs:SetEnabled(true)
            chs:Undo()
            chs:Redo()
        "#)
                .exec()
        })
        .unwrap();
    }

    #[test]
    fn batch2_hidden_services_gating() {
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(Document::new_place(), RunMode::Client));
        rt.bind_globals().unwrap();
        security::with_main_identity(&rt.lua, security::CORE, || {
            rt.lua.load(r#"
            assert(game:GetService("MeshContentProvider") ~= nil)
            assert(game:GetService("RibbonNotificationService") ~= nil)
            assert(game:GetService("ToastNotificationService") ~= nil)
            assert(game:GetService("VoiceChatInternal") ~= nil)
            assert(game:GetService("ExperienceNotificationService") ~= nil)
            assert(game:GetService("AppStorageService") ~= nil)
            assert(type(game:GetService("MeshContentProvider"):GetContentMemoryData()) == "table")
            game:GetService("ToastNotificationService"):ShowNotification("hi", "id1")
            game:GetService("ToastNotificationService"):HideNotification("id1")
            game:GetService("RibbonNotificationService"):OnNotificationUpdateFromPlugin("a", "b")
            assert(game:GetService("VoiceChatService"):getInternalSessionId() == "")
            assert(game:GetService("VoiceChatInternal"):GetChannelId() == "")
            mesh_probe = game:GetService("MeshContentProvider")
            toast_probe = game:GetService("ToastNotificationService")
        "#).exec()
        }).unwrap();
        security::with_main_identity(&rt.lua, security::GAME, || {
            rt.lua.load(r#"
            local ok, e = pcall(function() return mesh_probe:GetContentMemoryData() end)
            assert(not ok and string.find(tostring(e), "lacking capability RobloxScript", 1, true), e)
            local ok2, e2 = pcall(function() toast_probe:ShowNotification("hi", "id1") end)
            assert(not ok2 and string.find(tostring(e2), "lacking capability RobloxScript", 1, true), e2)
            -- EncryptStringForPlayerId is ungated in Studio's dump: a game
            -- script gets its (stand-in) ciphertext string.
            local s = game:GetService("NetworkServer"):EncryptStringForPlayerId("secret", 12345)
            assert(type(s) == "string" and #s > 0 and s ~= "secret")
        "#).exec()
        }).unwrap();
    }

    #[test]
    fn script_editor_selection_and_virtual_input() {
        let mut d = Document::new_place();
        let root = d.dom.root_ref();
        let holder = d.dom.insert(root, InstanceBuilder::new("Folder").with_name("Holder"));
        let _script = d.dom.insert(
            holder,
            InstanceBuilder::new("Script")
                .with_name("TestScript")
                .with_property("Source", "local x = 1\n-- note\nprint(x)"),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Edit));
        rt.bind_globals().unwrap();
        security::with_main_identity(&rt.lua, security::PLUGIN_IDENT, || {
            rt.lua.load(r#"
            local ses = game:GetService("ScriptEditorService")
            assert(ses ~= nil, "ScriptEditorService missing")
            local src = ses:GetEditorSource(game.Holder.TestScript)
            assert(src == "local x = 1\n-- note\nprint(x)", src)
            local doc = ses:OpenScriptDocumentAsync(game.Holder.TestScript)
            assert(doc ~= nil and doc:IsA("ScriptDocument"), tostring(doc))
            assert(doc:GetText() == src)
            assert(doc:GetLineCount() == 3, doc:GetLineCount())
            assert(doc:GetLine(1) == "-- note", doc:GetLine(1))
            assert(ses:FindScriptDocument(game.Holder.TestScript) == doc)
            ses:UpdateSourceAsync(game.Holder.TestScript, function(old) return old .. "\n-- tail" end)
            assert(doc:GetText():sub(-7) == "-- tail", doc:GetText())
            local sel = game:GetService("Selection")
            local fired = 0
            sel.SelectionChanged:Connect(function() fired += 1 end)
            sel:Set({game.Holder.TestScript})
            assert(sel:Get()[1] == game.Holder.TestScript)
            assert(fired == 1, fired)
            sel:Add({game.Holder})
            assert(#sel:Get() == 2)
            sel:Remove({game.Holder})
            assert(#sel:Get() == 1)
            game:GetService("ScriptContext"):SetTimeout(30)
        "#).exec()
        }).unwrap();
        security::with_main_identity(&rt.lua, security::CORE, || {
            rt.lua.load(r#"
            local ses = game:GetService("ScriptEditorService")
            assert(ses:StripComments("a--x\nb") == "a   \nb", ses:StripComments("a--x\nb"))
            assert(
                ses:StripComments('s = "--not" -- real') == 's = "--not" ' .. string.rep(" ", 7),
                ses:StripComments('s = "--not" -- real')
            )
            assert(ses:GetActiveScriptDocument() ~= nil)
            local vu = game:GetService("VirtualUser")
            vu:MoveMouse(Vector2.new(10, 20))
            vu:ClickButton1(Vector2.new(30, 40))
        "#).exec()
        }).unwrap();
        security::with_main_identity(&rt.lua, security::GAME, || {
            rt.lua.load(r#"
            local ok = pcall(function() return game:GetService("ScriptEditorService"):GetEditorSource(game.Holder.TestScript) end)
            assert(not ok, "plugin-gated member callable from a game script")
            local ok2 = pcall(function() game:GetService("ScriptContext"):SetTimeout(1) end)
            assert(not ok2, "SetTimeout callable from a game script")
        "#).exec()
        }).unwrap();
        assert_eq!(world(&rt.lua).unwrap().input.mouse_xy, [30.0, 40.0]);
        let edges = crate::gui::share().mouse_edges.len();
        assert!(edges >= 2, "virtual click edges: {edges}");
    }

    #[test]
    fn batch4_boot_services_present() {
        // The measured DataModel service set is born with the place, as on
        // the official client (0.735 dispatch map: create specializations
        // for these classes; parenting registers them with the provider).
        // `Document::new_place` runs ensure_services, so presence here is
        // the boot state, before any GetService.
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(Document::new_place(), RunMode::Client));
        rt.bind_globals().unwrap();
        security::with_main_identity(&rt.lua, security::GAME, || {
            rt.lua.load(r#"
            assert(game:FindFirstChild("Stats") ~= nil, "Stats child")
            assert(game:FindFirstChild("HttpService") ~= nil, "HttpService child")
            local seen = {}
            for _, c in ipairs(game:GetChildren()) do seen[c.ClassName] = true end
            assert(seen["Stats"] and seen["Chat"] and seen["Debris"], "boot services in GetChildren")
            assert(game:GetService("AnalyticsService") ~= nil)
            local w = game.Workspace
            assert(w ~= nil and w:IsA("Workspace"), "workspace intact")
        "#).exec()
        }).unwrap();
    }

    #[test]
    fn batch3_full_dump_services_gating() {
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(Document::new_place(), RunMode::Client));
        rt.bind_globals().unwrap();
        security::with_main_identity(&rt.lua, security::CORE, || {
            rt.lua.load(r#"
            for _, cn in ipairs({"AuroraScriptService", "AuroraService", "BulkImportService", "DataModelPatchService", "InternalSyncService", "SnippetService", "WrapDeformMeshProvider"}) do
                assert(game:GetService(cn) ~= nil, cn)
            end
            assert(game:GetService("DataModelPatchService"):GetLuaVersion() == "")
            game:GetService("BulkImportService"):LaunchBulkImport()
            assert(type(game:GetService("AccountService"):GetDeviceAccessToken()) == "string")
            assert(type(game.Workspace:GetDebugId()) == "string")
        "#).exec()
        }).unwrap();
        security::with_main_identity(&rt.lua, security::PLUGIN_IDENT, || {
            rt.lua.load(r#"
            local id = game.Workspace:GetDebugId()
            assert(type(id) == "string" and #id > 0, id)
            assert(game.Workspace:GetDebugId() == id)
        "#).exec()
        }).unwrap();
        security::with_main_identity(&rt.lua, security::GAME, || {
            rt.lua.load(r#"
            local ok, e = pcall(function() game:GetService("BulkImportService"):LaunchBulkImport() end)
            assert(not ok and string.find(tostring(e), "RobloxScript", 1, true), e)
            local ok2, e2 = pcall(function() return game:GetService("AccountService"):GetDeviceAccessToken() end)
            assert(not ok2 and string.find(tostring(e2), "RobloxScript", 1, true), e2)
            local ok3, e3 = pcall(function() return game.Workspace:GetDebugId() end)
            assert(not ok3 and string.find(tostring(e3), "Plugin", 1, true), e3)
            -- AuroraService's own members are ungated in the Full dump:
            -- a game script gets the inert typed answer, not an error.
            game:GetService("AuroraService"):StepPhysics()
        "#).exec()
        }).unwrap();
    }

    #[test]
    fn core_dialog_lookup_finds_nearest_workspace_part() {
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(Document::new_place(), RunMode::Client));
        rt.bind_globals().unwrap();
        security::with_main_identity(&rt.lua, security::CORE, || rt.lua.load(r#"
            local gui = game:GetService('GuiService')
            assert(gui:GetClosestDialogToPosition(Vector3.zero) == nil)
            local near = Instance.new('Part'); near.Position = Vector3.new(2, 0, 0); near.Parent = workspace
            local far = Instance.new('Part'); far.Position = Vector3.new(50, 0, 0); far.Parent = workspace
            local n = Instance.new('Dialog'); n.Parent = near
            local f = Instance.new('Dialog'); f.Parent = far
            assert(gui:GetClosestDialogToPosition(Vector3.zero) == n)
            near.Parent = nil
            assert(gui:GetClosestDialogToPosition(Vector3.zero) == f)
        "#).exec()).unwrap();
    }

    #[test]
    fn removing_default_loading_gui_fires_replicated_first_signal_once() {
        let rt = Runtime::new().unwrap();
        let mut w = World::new(Document::new_place(), RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        security::with_main_identity(&rt.lua, security::CORE, || rt.lua.load(r#"
            local rf = game:GetService("ReplicatedFirst")
            removed_events, requested_events = 0, 0
            rf.DefaultLoadingGuiRemoved:Connect(function() removed_events += 1 end)
            rf.RemoveDefaultLoadingGuiSignal:Connect(function()
                requested_events += 1
                rf:SetDefaultLoadingGuiRemoved()
            end)
            rf:RemoveDefaultLoadingScreen()
            rf:RemoveDefaultLoadingScreen()
        "#).exec()).unwrap();
        rt.dispatch();
        rt.lua.load("assert(removed_events == 1 and requested_events == 1)").exec().unwrap();
        let game_connect = security::with_main_identity(&rt.lua, security::GAME, || {
            rt.lua.load("game:GetService('ReplicatedFirst').RemoveDefaultLoadingGuiSignal:Connect(function() end)").exec()
        });
        assert!(game_connect.is_err(), "request signal must remain RobloxScriptSecurity");
    }

    #[test]
    fn stuck_loading_fallback_hides_only_default_loading_gui() {
        let mut doc = Document::new_place();
        // new_place does not preinstall CoreGui; the live player normally does.
        let root = doc.dom.root_ref();
        let core_gui = doc.dom.insert(root, InstanceBuilder::new("CoreGui"));
        let folder = doc.dom.insert(core_gui, InstanceBuilder::new("Folder").with_name("RobloxLoadingGui"));
        let nested = doc.dom.insert(folder, InstanceBuilder::new("ScreenGui")
            .with_name("RobloxLoadingGui").with_property("Enabled", true));
        let loading = doc.dom.insert(core_gui, InstanceBuilder::new("ScreenGui")
            .with_name("RobloxLoadingGui").with_property("Enabled", true));
        let other = doc.dom.insert(core_gui, InstanceBuilder::new("ScreenGui")
            .with_name("ExperienceGui").with_property("Enabled", true));
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(doc, RunMode::Client));
        rt.bind_globals().unwrap();
        assert!(rt.dismiss_stuck_loading_screen());
        assert!(!rt.dismiss_stuck_loading_screen());
        let w = rt.leave();
        assert_eq!(w.d().prop(loading, "Enabled"), Some(Variant::Bool(false)));
        assert_eq!(w.d().prop(other, "Enabled"), Some(Variant::Bool(true)));
        assert_eq!(w.d().prop(nested, "Enabled"), Some(Variant::Bool(true)));
    }

    #[test]
    fn loading_fallback_handles_screen_created_after_first_check() {
        let mut doc = Document::new_place();
        let root = doc.dom.root_ref();
        let core = doc.dom.insert(root, InstanceBuilder::new("CoreGui"));
        doc.dom.insert(core, InstanceBuilder::new("ScreenGui")
            .with_name("RobloxLoadingGui").with_property("Enabled", false));
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(doc, RunMode::Client));
        rt.bind_globals().unwrap();
        assert!(!rt.dismiss_stuck_loading_screen());
        let late = world(&rt.lua).unwrap().dm().dom.insert(core, InstanceBuilder::new("ScreenGui")
            .with_name("RobloxLoadingGui").with_property("Enabled", true));
        assert!(rt.dismiss_stuck_loading_screen());
        assert_eq!(world(&rt.lua).unwrap().d().prop(late, "Enabled"), Some(Variant::Bool(false)));
    }

    #[test]
    fn stuck_loading_fallback_ignores_nested_and_disabled_screens() {
        let mut doc = Document::new_place();
        let root = doc.dom.root_ref();
        let core_gui = doc.dom.insert(root, InstanceBuilder::new("CoreGui"));
        let folder = doc.dom.insert(core_gui, InstanceBuilder::new("Folder").with_name("RobloxLoadingGui"));
        let nested = doc.dom.insert(folder, InstanceBuilder::new("ScreenGui")
            .with_name("RobloxLoadingGui").with_property("Enabled", true));
        let disabled = doc.dom.insert(core_gui, InstanceBuilder::new("ScreenGui")
            .with_name("RobloxLoadingGui").with_property("Enabled", false));
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(doc, RunMode::Client));
        rt.bind_globals().unwrap();
        assert!(!rt.dismiss_stuck_loading_screen());
        let w = rt.leave();
        assert_eq!(w.d().prop(nested, "Enabled"), Some(Variant::Bool(true)));
        assert_eq!(w.d().prop(disabled, "Enabled"), Some(Variant::Bool(false)));
    }

    #[test]
    fn optional_verified_player_app_boot_probe() {
        let Some(path) = std::env::var_os("RUSTUDIO_UNIVERSAL_APP_TEST_MODEL") else { return };
        println!("UniversalApp probe: creating isolated document");
        let mut doc = Document::new_place();
        println!("UniversalApp probe: verifying and installing model");
        let mut patch = rustudio_core::studio_content::install_verified_universal_app(&mut doc, std::path::Path::new(&path)).unwrap();
        println!("UniversalApp probe: model installed, checking entry");
        assert!(!patch.modules.is_empty());
        // Only this test owns bytes just installed from the pinned model hash.
        // Every entry is also signature checked before its wrapper/opcodes are
        // transformed. A general or place-supplied Installed is NOT provenance.
        let trust = rustudio_join::program_check::PublicTrust::embedded().unwrap();
        let prepare = |bytes: &[u8], label: &str| -> std::sync::Arc<[u8]> {
            let body = bytes.strip_prefix(&[0x52, 0x7a, 0x10, 0x4a, 0x5b, 0x32, 0x09, 0xe0])
                .unwrap_or_else(|| panic!("UniversalApp probe: {label}: unexpected wrapper"));
            trust.verify_player_app_probe(body)
                .unwrap_or_else(|e| panic!("UniversalApp probe: {label}: signature rejected: {e}"));
            let normalized = rustudio_join::bytecode_format::normalize_player_app_probe(body)
                .unwrap_or_else(|e| panic!("UniversalApp probe: {label}: normalization failed: {e}"));
            assert_eq!(normalized.metadata["bytecode_version"], 14, "{label}");
            assert_eq!(normalized.metadata["type_version"], 3, "{label}");
            assert_eq!(normalized.metadata["trailer_bytes"], 24, "{label}");
            assert_eq!(normalized.metadata["prototype_extension_bytes"], 0, "{label}");
            std::sync::Arc::from(normalized.bytes)
        };
        let entry = patch.scripts.get("LuaAppStarterScript").expect("app entry");
        let normalized_entry = prepare(entry, "LuaAppStarterScript");
        patch.scripts.insert("LuaAppStarterScript".into(), normalized_entry);
        // `requireChunk` loads LuauForge ModuleScripts, including the 22 MiB
        // bundled chunk, not just the entry. Process largest first so failures
        // identify the actual startup boundary before the thousands of smaller
        // packaged modules. Nothing from this test is used by production VMs.
        let mut modules: Vec<_> = patch.modules.keys().copied().collect();
        modules.sort_unstable_by_key(|r| std::cmp::Reverse(patch.modules[r].len()));
        for (i, r) in modules.iter().enumerate() {
            let name = doc.dom.get_by_ref(*r).map(|inst| inst.name.as_str()).unwrap_or("missing module");
            let prepared = prepare(&patch.modules[r], name);
            patch.modules.insert(*r, prepared);
            if (i + 1) % 500 == 0 { println!("UniversalApp probe: prepared {} modules", i + 1); }
        }
        println!("UniversalApp probe: entry and {} modules authenticated and normalized", modules.len());
        // LUAUFORGE_MAIN waits for Players.LocalPlayer before mounting the
        // app. This is an isolated, signed-out fixture identity, not an
        // authenticated Roblox account or a joined game session.
        let players = doc.find_child(doc.dom.root_ref(), "Players").expect("fixture Players");
        let player = doc.dom.insert(players, InstanceBuilder::new("Player").with_name("OfflineProbe"));
        doc.dom.get_by_ref_mut(players).unwrap().properties.insert(ustr("LocalPlayer"), Variant::Ref(player));
        let rt = Runtime::new().unwrap();
        let mut w = World::new(doc, RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        // The Player app normally receives server-configured fast variables.
        // This offline fixture has no flag service. `ifv` does arithmetic on
        // the error reporter threshold at module load; missing GetFVariable
        // values are empty strings, so tonumber returns nil. These positive
        // values are probe-only placeholders, not measured Roblox defaults.
        // The separate token bucket in the decompiled reporter uses 3/600;
        // they merely let this isolated test discover the next boot boundary.
        security::with_main_identity(&rt.lua, security::CORE, || rt.lua.load(r#"
            game:DefineFastInt("LuaAppErrorReporterRateLimitThreshold", 3)
            game:DefineFastInt("LuaAppErrorReporterRateLimitIntervalInSec", 600)
            assert(tonumber(settings():GetFVariable("LuaAppErrorReporterRateLimitThreshold")) == 3)
            assert(tonumber(settings():GetFVariable("LuaAppErrorReporterRateLimitIntervalInSec")) == 600)
        "#).exec()).unwrap();
        println!("UniversalApp probe: seeded placeholder error-reporter flags (threshold 3, interval 600 s; offline only)");
        world(&rt.lua).unwrap().core_scripts = patch;
        start_core_script(&rt.lua, "LuaAppStarterScript", Ref::none()).unwrap().expect("app entry");
        rt.dispatch();
        let w = rt.leave();
        // Diagnostic only. The signed-out, off-screen fixture cannot prove
        // the UI rendered, authenticated, or can launch a game.
        println!("UniversalApp startup output (offline fixture):");
        for (level, text) in w.output.iter().take(20) { println!("{level:?}: {text}"); }
        let mounted = w.d().find_child(w.d().dom.root_ref(), "CoreGui")
            .and_then(|core_gui| w.d().find_child(core_gui, "App"))
            .is_some();
        println!("UniversalApp probe: CoreGui.App mounted after dispatch: {mounted}");
        // A successful single dispatch without an error is not proof that
        // asynchronous startup completed or Home rendered.
        assert!(!w.output.iter().any(|(level, _)| *level == Level::Error), "the app entry reported a runtime error");
    }

    #[test]
    fn loading_core_script_only_starts_for_an_unloaded_world() {
        for (loaded, removed) in [(true, false), (false, false), (false, true)] {
            let rt = Runtime::new().unwrap();
            let mut w = World::new(Document::new_place(), RunMode::Play);
            w.side = Side::Client;
            w.loaded = loaded;
            rt.enter(w);
            rt.bind_globals().unwrap();
            if removed {
                rt.lua.load("game:GetService('ReplicatedFirst'):RemoveDefaultLoadingScreen()").exec().unwrap();
            }
            let mut installed = rustudio_core::core_scripts::Installed::default();
            // A tiny compiled script makes the start observable without a
            // Studio patch or any dependency on the real loading GUI.
            let bytecode = crate::bytecode_cache::compiler().compile("return").unwrap();
            installed.scripts.insert("LoadingScript".into(), std::sync::Arc::from(bytecode));
            let _ = rt.start_core_scripts(installed);
            let w = rt.leave();
            let started = w.orphans.iter().any(|r| {
                w.d().dom.get_by_ref(*r).is_some_and(|i| i.name == "LoadingScript")
            });
            assert_eq!(started, !loaded && !removed);
        }
    }

    #[test]
    fn loading_core_script_receives_the_joined_place_id() {
        let mut doc = Document::new_place();
        let root = doc.dom.root_ref();
        doc.dom.get_by_ref_mut(root).unwrap().properties.insert(ustr("PlaceId"), Variant::Int64(12345));
        let rt = Runtime::new().unwrap();
        let mut w = World::new(doc, RunMode::Client);
        w.side = Side::Client;
        w.loaded = false;
        rt.enter(w);
        rt.bind_globals().unwrap();
        let mut installed = rustudio_core::core_scripts::Installed::default();
        let bytecode = crate::bytecode_cache::compiler().compile("print('loading place', select(1, ...), game.PlaceId)").unwrap();
        installed.scripts.insert("LoadingScript".into(), std::sync::Arc::from(bytecode));
        let _ = rt.start_core_scripts(installed);
        let w = rt.leave();
        assert!(w.output.iter().any(|(_, text)| text.contains("loading place") && text.matches("12345").count() == 2), "{:?}", w.output);
    }

    fn run(src: &str) -> Vec<(Level, String)> {
        run_in_place(Document::new_place(), src)
    }

    fn run_in_place(mut d: Document, src: &str) -> Vec<(Level, String)> {
        let sss = d
            .find_child(d.dom.root_ref(), "ServerScriptService")
            .unwrap();
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script")
                .with_name("T")
                .with_property("Source", src.to_string()),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        for _ in 0..120 {
            rt.step(1.0 / 60.0);
        }
        rt.leave().output
    }

    /// MeshSize reads the size a union was made at (InitialSize), not its
    /// Size, and isn't 0 when the property itself never arrived (it is
    /// neither saved nor replicated) [Studio: TriangleMeshPartProp's MeshSize
    /// is getInitialSize].
    #[test]
    fn mesh_size_reads_the_initial_size() {
        use rbx_dom_weak::types::Vector3;
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        d.dom.insert(ws, InstanceBuilder::new("UnionOperation").with_name("U")
            .with_property("Size", Vector3::new(3.0, 4.0, 25.0))
            .with_property("InitialSize", Vector3::new(3.0, 4.0, 19.375)));
        let out = run_in_place(d, r#"
            print("MESH", tostring(workspace.U.MeshSize))
        "#);
        assert!(out.iter().any(|(_, s)| s.starts_with("MESH 3, 4, 19.375")), "{out:?}");
    }

    /// Vector2 and Vector3 take `lerp` as well as `Lerp` (Studio: 2, 3 and
    /// 2, 3, 4 halfway from (1, 2) to (3, 4) and (1, 2, 3) to (3, 4, 5)).
    #[test]
    fn vectors_lerp_in_lowercase_too() {
        let out = run(r#"
            print("V2", tostring(Vector2.new(1, 2):lerp(Vector2.new(3, 4), 0.5)))
            print("V3", tostring(Vector3.new(1, 2, 3):lerp(Vector3.new(3, 4, 5), 0.5)))
        "#);
        assert!(out.iter().any(|(_, s)| s.starts_with("V2 2, 3")), "{out:?}");
        assert!(out.iter().any(|(_, s)| s.starts_with("V3 2, 3, 4")), "{out:?}");
    }

    /// A class neither the reflection database nor the API dump lists (a
    /// place saved by a newer Studio, an internal class) is still an
    /// Instance [Roblox docs: Instance]: it has Instance's members.
    #[test]
    fn an_unlisted_class_has_instance_members() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let odd = d.dom.insert(ws, InstanceBuilder::new("NoSuchClassInTheDump").with_name("Odd"));
        d.dom.insert(odd, InstanceBuilder::new("Folder").with_name("Inner"));
        let out = run_in_place(d, r#"
            local odd = workspace:WaitForChild("Odd")
            print("unlisted", odd:IsA("BasePart"), odd:FindFirstChild("Inner") ~= nil, #odd:GetChildren(), odd:GetFullName())
        "#);
        assert!(out.iter().any(|(_, t)| t.starts_with("unlisted false true 1 Workspace.Odd")), "{out:?}");
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
    }

    /// Text cut mid-character by `string.sub` (a display name shortened to
    /// fit) is taken where Roblox takes any bytes: in names and string
    /// properties the whole characters stay; an attribute keeps every byte
    /// (attribute_value: games keep `buffer.tostring` output in one).
    #[test]
    fn properties_names_and_attributes_take_non_utf8_strings() {
        let out = run(r#"
            local bad = "abcdef\xE2\x80" .. "..."
            local f = Instance.new("Folder", workspace)
            local v = Instance.new("StringValue", f)
            v.Value = bad
            v.Name = bad
            f:SetAttribute("a", bad)
            local bytes = buffer.tostring(buffer.fromstring(string.pack("<dd", 1, -2.5)))
            f:SetAttribute("b", bytes)
            print("utf8", v.Value, v.Name, f:GetAttribute("a") == bad, f:FindFirstChild(bad) == v,
                f:GetAttribute("b") == bytes, #f:GetAttribute("b"), typeof(f:GetAttribute("b")))
        "#);
        assert!(out.iter().any(|(_, t)| t.starts_with("utf8 abcdef... abcdef... true true true 16 string")), "{out:?}");
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
    }

    /// TextFits before a label's first layout measures its text against its
    /// box (Roblox answers at once; SettingsHub's version footer turns
    /// TextScaled on for a label whose TextFits is false right after making
    /// it).
    #[test]
    fn text_fits_before_the_first_layout() {
        let out = run(r#"
            local sg = Instance.new("ScreenGui", workspace)
            local roomy = Instance.new("TextLabel")
            roomy.Size = UDim2.fromOffset(300, 50)
            roomy.TextSize = 14
            roomy.Text = "Version 1"
            roomy.Parent = sg
            local tight = Instance.new("TextLabel")
            tight.Size = UDim2.fromOffset(10, 5)
            tight.TextSize = 14
            tight.Text = "A line of text far wider than its box"
            tight.Parent = sg
            print("fits", roomy.TextFits, tight.TextFits)
        "#);
        assert!(out.iter().any(|(_, t)| t.starts_with("fits true false")), "{out:?}");
    }

    /// The Developer Console's Script Profiler tab: ClientStart / ClientStop
    /// then ClientRequestData answers on OnNewData with the player and a
    /// session in the console's JSON form, and DeserializeJSON turns the
    /// wire form's FunctionIds / NodeIds into Children with self Duration.
    #[test]
    fn script_profiler_service_answers_the_console() {
        let rt = Runtime::new().unwrap();
        let mut w = World::new(Document::new_place(), RunMode::Play);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        let r = security::with_main_identity(&rt.lua, security::CORE, || {
            rt.lua
                .load(r#"
                    local sp = game:GetService("ScriptProfilerService")
                    local me = Instance.new("Folder")
                    sp.OnNewData:Connect(function(player, json)
                        local d = sp:DeserializeJSON(json)
                        print("data", player == me, d.Version, #d.Nodes, d.SessionEndTime >= d.SessionStartTime)
                    end)
                    sp:ClientStart(me, 1000)
                    sp:ClientStop(me)
                    sp:ClientRequestData(me)
                    local d = sp:DeserializeJSON('{"Version":2,"Categories":[{"Name":"Heartbeat","NodeId":1}],'
                        .. '"Nodes":[{"TotalDuration":10,"FunctionIds":[1,2],"NodeIds":[2,3]},{"TotalDuration":4},{"TotalDuration":5}],'
                        .. '"Functions":[{"Name":"a","TotalDuration":4},{"Name":"b","TotalDuration":5}]}')
                    print("tree", d.Nodes[1].Children[1], d.Nodes[1].Children[2], d.Nodes[1].Duration,
                        d.Nodes[2].Children, d.Nodes[2].Duration, d.Nodes[1].FunctionIds, sp:DeserializeJSON(nil))
                "#)
                .set_name("=core")
                .exec()
        });
        assert!(r.is_ok(), "{r:?}");
        rt.step(1.0 / 60.0);
        let out = rt.leave().output;
        assert!(out.iter().any(|(_, t)| t.starts_with("tree 2 3 1 nil 4 nil nil")), "{out:?}");
        assert!(out.iter().any(|(_, t)| t.starts_with("data true 2 0 true")), "{out:?}");
    }

    /// Bytecode whose loader raises an error (a constant table keyed by a
    /// constant not loaded yet: "table index is nil") fails to load, with
    /// native code on. The loader used to report success with the message
    /// where the closure goes, and the native compile of that "closure"
    /// segfaulted (a game's LocalScript whose bytecode had been mangled into
    /// UTF-8 text).
    #[test]
    fn a_loader_error_fails_the_load_with_native_code_on() {
        let mut bytes = crate::bytecode_cache::compiler().compile("--!native\nlocal t = {zz = {}} return t").unwrap();
        // The table constant {zz}: LBC_CONSTANT_TABLE (5) or
        // LBC_CONSTANT_TABLE_WITH_CONSTANTS (8), one key, constant 0 ("zz"),
        // right after the "zz" string constant (3, string 1). Point its key
        // at the table's own slot (1), still nil while it is built.
        let at = bytes.windows(5).position(|w| w[..2] == [3, 1] && (w[2] == 5 || w[2] == 8) && w[3..] == [1, 0]).expect("the {zz} constant");
        bytes[at + 4] = 1;
        let lua = Lua::new();
        lua.enable_jit(true);
        let err = lua.load(&bytes[..]).set_mode(mlua::chunk::ChunkMode::Binary).set_name("=T").into_function().unwrap_err();
        assert!(err.to_string().contains("T: table index is nil"), "{err}");
        // The stack is as it was: a good chunk loads and runs after.
        let good = crate::bytecode_cache::compiler().compile("--!native\nreturn 1 + 2").unwrap();
        assert_eq!(lua.load(&good[..]).set_mode(mlua::chunk::ChunkMode::Binary).eval::<i32>().unwrap(), 3);
    }

    #[test]
    fn camera_zoom_limits_clamp_the_property_being_set() {
        let mut doc = Document::new_place();
        let players = doc.find_child(doc.dom.root_ref(), "Players").unwrap();
        doc.dom.insert(players, InstanceBuilder::new("Player").with_name("TestPlayer"));
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(doc, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.lua.load(r#"
            for _, instance in {game:GetService("StarterPlayer"), game.Players.TestPlayer} do
                instance.CameraMinZoomDistance = 1
                instance.CameraMaxZoomDistance = 50
                instance.CameraMinZoomDistance = 75
                assert(instance.CameraMinZoomDistance == 50 and instance.CameraMaxZoomDistance == 50)
                instance.CameraMaxZoomDistance = 25
                assert(instance.CameraMinZoomDistance == 50 and instance.CameraMaxZoomDistance == 50)
                instance.CameraMinZoomDistance = 10
                instance.CameraMaxZoomDistance = "25"
                assert(instance.CameraMinZoomDistance == 10 and instance.CameraMaxZoomDistance == 25)
            end
        "#).exec().unwrap();
    }

    /// Roblox clamps a Humanoid's speeds and jumps at 0 (WalkSpeed since
    /// 2017): a game taking 100 off a WalkSpeed of 8 to hold the player
    /// still during an emote gets 0, not a walk backwards at 92 studs/s;
    /// a tween of WalkSpeed passes the same setter. MaxHealth lowered
    /// under Health takes Health with it.
    #[test]
    fn lowercase_reads_prefer_exact_children_without_case_folding_child_names() {
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(Document::new_place(), RunMode::Run));
        rt.bind_globals().unwrap();
        // Based on Rove's Roblox-checked world_tests.rs at 2cc9b06.
        rt.lua.load(r#"
            local tb = Instance.new("TextBox")
            tb.Text = "hi"
            assert(tb.text == "hi" and tb.textSize == tb.TextSize)
            local child = Instance.new("Folder", tb)
            child.Name = "Thing"
            assert(not pcall(function() return tb.thing end))
            child.Name = "text"
            assert(tb.text == child)
        "#).exec().unwrap();
    }

    #[test]
    fn humanoid_speed_and_jump_setters_clamp_at_zero() {
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(Document::new_place(), RunMode::Run));
        rt.bind_globals().unwrap();
        rt.lua.load(r#"
            local model = Instance.new("Model", workspace)
            local h = Instance.new("Humanoid", model)
            h.WalkSpeed = 8
            h.WalkSpeed = h.WalkSpeed - 100
            assert(h.WalkSpeed == 0, "WalkSpeed " .. h.WalkSpeed)
            h.WalkSpeed = 16
            assert(h.WalkSpeed == 16)
            h.JumpPower = -5
            assert(h.JumpPower == 0, "JumpPower " .. h.JumpPower)
            h.JumpPower = 5000
            assert(h.JumpPower == 1000, "JumpPower " .. h.JumpPower)
            h.JumpHeight = -1
            assert(h.JumpHeight == 0)
            h.MaxSlopeAngle = 120
            assert(h.MaxSlopeAngle == 89)
            h.MaxHealth = 100
            h.Health = 100
            h.MaxHealth = 40
            assert(h.MaxHealth == 40 and h.Health == 40, "Health " .. h.Health)
            local tween = game:GetService("TweenService"):Create(h, TweenInfo.new(0.2), { WalkSpeed = -30 })
            tween:Play()
            _G.h = h
        "#).exec().unwrap();
        for _ in 0..30 {
            // Tweens advance on Heartbeat, as in a play session.
            let rs = rt
                .world_mut()
                .and_then(|w| w.d().find_child(w.d().dom.root_ref(), "RunService"));
            if let Some(rs) = rs {
                rt.fire(rs, "Heartbeat", vec![Value::Number(1.0 / 60.0)]);
            }
            rt.step(1.0 / 60.0);
        }
        rt.lua.load(r#"assert(_G.h.WalkSpeed == 0, "tweened WalkSpeed " .. _G.h.WalkSpeed)"#).exec().unwrap();
    }

    #[test]
    fn input_actions_keep_gamepad_sticks_and_other_held_bindings() {
        let rt = Runtime::new().unwrap();
        let mut w = World::new(Document::new_place(), RunMode::Play);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.lua.load(r#"
            local ctx = Instance.new("InputContext", workspace)
            ctx.Name = "TestInputContext"
            local move = Instance.new("InputAction", ctx)
            move.Name = "Move"
            move.Type = Enum.InputActionType.Direction2D
            local stick = Instance.new("InputBinding", move)
            stick.KeyCode = Enum.KeyCode.Thumbstick1
            stick.Deadzone = NumberRange.new(0, 1)
            stick.ResponseCurve = 2
            local keyboard = Instance.new("InputBinding", move)
            keyboard.Up = Enum.KeyCode.W

            local jump = Instance.new("InputAction", ctx)
            jump.Name = "Jump"
            local button = Instance.new("InputBinding", jump)
            button.KeyCode = Enum.KeyCode.ButtonA
        "#).exec().unwrap();
        rt.step(1.0 / 60.0);
        rt.lua.load(r#"
            local move = workspace.TestInputContext.Move
            local jump = workspace.TestInputContext.Jump
            local presses, releases = 0, 0
            jump.Pressed:Connect(function() presses += 1 end)
            jump.Released:Connect(function() releases += 1 end)

            local function input(state, device, key, x)
                __rs_input_event(state, device, key, x or 0, 0, 0, 0, 0, false)
            end
            input("Change", "Gamepad1", "Thumbstick1", .5)
            assert(move:GetState() == Vector2.new(.25, 0), tostring(move:GetState()))
            __rs_input_frame_end(1/60)
            input("Begin", "Keyboard", "W")
            assert(move:GetState() == Vector2.new(.25, 1))
            input("Change", "Gamepad1", "Thumbstick1", 0)
            assert(move:GetState() == Vector2.new(0, 1))
            input("End", "Keyboard", "W")
            assert(move:GetState() == Vector2.zero)
            input("Begin", "Gamepad1", "ButtonA")
            input("Begin", "Gamepad2", "ButtonA")
            input("End", "Gamepad1", "ButtonA")
            assert(jump:GetState())
            input("End", "Gamepad2", "ButtonA")
            assert(not jump:GetState())
            task.defer(function() assert(presses == 1 and releases == 1) end)
        "#).exec().unwrap();
        rt.step(1.0 / 60.0);
        let out = rt.leave().output;
        assert!(out.iter().all(|(level, _)| *level != Level::Error), "{out:?}");
    }

    #[test]
    fn render_callbacks_run_before_waiting_tasks_resume() {
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(Document::new_place(), RunMode::Run));
        rt.bind_globals().unwrap();
        rt.lua.load(r#"
            local seen = false
            game:GetService("RunService").RenderStepped:Connect(function() seen = true end)
            task.spawn(function() task.wait(); assert(seen, "render callback ran after task.wait") end)
        "#).exec().unwrap();
        let rs = { let w = world(&rt.lua).unwrap(); w.d().find_child(w.d().dom.root_ref(), "RunService").unwrap() };
        rt.fire(rs, "RenderStepped", vec![Value::Number(1.0 / 60.0)]);
        rt.step(1.0 / 60.0);
        let out = rt.leave().output;
        assert!(out.iter().all(|(level, _)| *level != Level::Error), "{out:?}");
    }

    #[test]
    fn timers_keep_legacy_cadence_and_can_cancel_another_due_task() {
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(Document::new_place(), RunMode::Run));
        rt.bind_globals().unwrap();
        rt.lua.load(r#"
            result = {}
            local function mark(name)
                table.insert(result, name)
            end
            local cancelled
            task.delay(0, function()
                task.cancel(cancelled)
                mark("task")
                task.wait()
                mark("again")
            end)
            cancelled = task.delay(0, function() mark("cancelled") end)
            spawn(function() mark("spawn") end)
            task.spawn(function()
                wait()
                mark("wait")
            end)
        "#).exec().unwrap();
        let state = || rt.lua.load("return table.concat(result, ',')").eval::<String>().unwrap();
        rt.step(1.0 / 60.0);
        assert_eq!(state(), "task");
        rt.step(1.0 / 60.0);
        assert_eq!(state(), "task,spawn,wait,again");
    }

    #[test]
    fn playing_an_unloaded_sound_keeps_its_play_request() {
        let probe = r#"
            local sound = Instance.new("Sound", workspace)
            local missingId = "rbxasset://sounds/rustudio-test-file-does-not-exist.ogg"
            local played, loaded = 0, 0
            sound.Played:Connect(function(id)
                played += 1
                assert(id == missingId)
                assert(sound.Playing == (not immediate))
                assert(not sound.IsLoaded and sound.TimeLength == 0)
            end)
            sound.Loaded:Connect(function() loaded += 1 end)
            sound.SoundId = missingId
            assert(not sound.Playing and not sound.IsLoaded and sound.TimeLength == 0)
            sound:Play()
            assert(sound.Playing and not sound.IsLoaded and sound.TimeLength == 0)
            assert(played == (if immediate then 1 else 0) and loaded == 0)
            task.wait()
            assert(sound.Playing and not sound.IsLoaded and sound.TimeLength == 0)
            assert(played == 1 and loaded == 0)
            task.wait(0.25)
            assert(sound.Playing and not sound.IsLoaded and sound.TimeLength == 0)
            assert(played == 1 and loaded == 0)
            print("sound request checked")
        "#;
        for (signal_behavior, immediate) in [(1, true), (2, false)] {
            let mut d = Document::new_place();
            let workspace = d.workspace().unwrap();
            d.dom.get_by_ref_mut(workspace).unwrap().properties.insert(
                ustr("SignalBehavior2"),
                Variant::Enum(rbx_dom_weak::types::Enum::from_u32(signal_behavior)),
            );
            let out = run_in_place(d, &format!("local immediate = {immediate}\n{probe}"));
            assert!(out.iter().all(|(level, _)| *level != Level::Error), "{out:?}");
            assert!(out.iter().any(|(_, msg)| msg.starts_with("sound request checked")), "{out:?}");
        }
    }

    #[test]
    fn controlled_textbox_observes_committed_typing_without_echoing_the_caret() {
        use signal_timing::SignalMode;

        for signal_mode in [SignalMode::Immediate, SignalMode::Deferred] {
            let rt = Runtime::new().unwrap();
            let mut w = World::new(Document::new_place(), RunMode::Play);
            w.side = Side::Client;
            w.signal_mode = signal_mode;
            rt.enter(w);
            rt.bind_globals().unwrap();
            rt.step(1.0 / 60.0);
            let r: Ref = opt_inst(&rt.lua.load(r#"
                local gui = Instance.new("ScreenGui", game:GetService("StarterGui"))
                box = Instance.new("TextBox", gui)
                box.ClearTextOnFocus = true
                box.TextEditable = true
                box.Text = "old"
                box:CaptureFocus()
                assert(box:IsFocused(), "CaptureFocus did not focus the TextBox")
                assert(box.Text == "" and box.CursorPosition == 1, "CaptureFocus did not clear Text")
                events = {}
                for _, prop in {"Text", "CursorPosition", "SelectionStart"} do
                    box:GetPropertyChangedSignal(prop):Connect(function()
                        table.insert(events, string.format("%s:%s:%d:%d",
                            prop, box.Text, box.CursorPosition, box.SelectionStart))
                    end)
                end
                box:GetPropertyChangedSignal("Text"):Connect(function()
                    -- A controlled component reads the edit and renders those props back.
                    local text, caret, selection = box.Text, box.CursorPosition, box.SelectionStart
                    box.Text = text
                    box.CursorPosition = caret
                    box.SelectionStart = selection
                end)
                return box
            "#).eval::<Value>().unwrap()).unwrap();
            rt.dispatch();
            crate::gui::share().tb_script_sel.retain(|(box_ref, ..)| *box_ref != r);

            domains::gui_input::apply_textbox_edit(&rt.lua, r, Some("a".into()), Some(2), None);
            rt.dispatch();
            rt.lua.load(r#"
                assert(table.concat(events, ",") == "CursorPosition:a:2:-1,Text:a:2:-1")
            "#).exec().unwrap();
            assert!(!crate::gui::share().tb_script_sel.iter().any(|(box_ref, ..)| *box_ref == r));

            rt.lua.load(r#"
                box:GetPropertyChangedSignal("Text"):Connect(function()
                    box.CursorPosition = 1
                end)
            "#).exec().unwrap();
            domains::gui_input::apply_textbox_edit(&rt.lua, r, Some("ab".into()), Some(3), None);
            rt.dispatch();
            rt.lua.load("assert(box.Text == 'ab' and box.CursorPosition == 1)").exec().unwrap();
            let mut gui = crate::gui::share();
            assert!(gui.tb_script_sel.contains(&(r, Some(1), None)));
            gui.focus = None;
            gui.focus_req.retain(|req| *req != Some(r));
            gui.tb_cursor.remove(&r);
            gui.tb_sel.remove(&r);
            gui.tb_script_sel.retain(|(box_ref, ..)| *box_ref != r);
        }
    }

    #[test]
    fn same_brightness_leaves_the_journal_and_signals_untouched() {
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(Document::new_place(), RunMode::Run));
        rt.bind_globals().unwrap();
        let exec = |source| rt.lua.load(source).exec().unwrap();
        let journal_end = || world(&rt.lua).unwrap().d().journal_end();
        exec(r#"
            light = Instance.new("PointLight", workspace)
            changes = 0
            light.Changed:Connect(function(name)
                if name == "Brightness" then changes += 1 end
            end)
        "#);
        let before = journal_end();
        exec("light.Brightness = light.Brightness");
        rt.dispatch();
        exec("assert(changes == 0)");
        assert_eq!(before, journal_end());
        exec("light.Brightness = light.Brightness + 0.25");
        rt.dispatch();
        exec("assert(changes == 1)");
        assert_eq!(before + 1, journal_end());
        exec("light.Brightness = light.Brightness");
        rt.dispatch();
        exec("assert(changes == 1)");
        assert_eq!(before + 1, journal_end());
    }

    #[test]
    fn children_arrays_are_independent_and_keep_instance_identity() {
        let out = run(r#"
            local folder = Instance.new("Folder")
            local empty = folder:GetChildren()
            empty[1] = folder
            assert(#folder:GetChildren() == 0)
            local child = Instance.new("Part", folder)
            assert(folder:GetChildren()[1] == child and empty[1] == folder)
            local singleton = folder:GetChildren()
            singleton[1] = nil
            assert(folder:GetChildren()[1] == child and #singleton == 0)
            local other = Instance.new("Model", folder)
            local children = folder:GetChildren()
            assert(#children == 2 and children[1] == child and children[2] == other)
            assert(child:IsA("BasePart") and not other:IsA("BasePart"))
            assert(not child:IsA("a class that doesn't exist"))
        "#);
        assert!(out.iter().all(|(level, _)| *level != Level::Error), "{out:?}");
    }

    /// WaitForChild resumes from the child's arrival, before the handlers
    /// of what is added after it in the same step: the gun's handler, waiting
    /// on its ToolWeld, finishes before the knife's, which comes whole right
    /// after (a game that equips whichever tool's handler is built first).
    /// Polled once a frame, the knife's ran first. The timeout and a
    /// renamed child still end the wait.
    #[test]
    fn wait_for_child_resumes_when_the_child_arrives() {
        let out = run(r#"
            local bp = Instance.new("Folder")
            bp.Name = "Backpack"
            bp.Parent = workspace
            local order = {}
            bp.ChildAdded:Connect(function(tool)
                tool:WaitForChild("ToolWeld")
                table.insert(order, tool.Name)
            end)
            local gun = Instance.new("Folder")
            gun.Name = "Gun"
            gun.Parent = bp
            task.wait()
            task.wait()
            local weld = Instance.new("Motor6D")
            weld.Name = "ToolWeld"
            weld.Parent = gun
            local knife = Instance.new("Folder")
            knife.Name = "Knife"
            local kweld = Instance.new("Motor6D")
            kweld.Name = "ToolWeld"
            kweld.Parent = knife
            knife.Parent = bp
            task.wait()
            task.wait()
            print("order " .. table.concat(order, ","))
            print("timeout " .. tostring(workspace:WaitForChild("Nope", 0.1)))
            local f = Instance.new("Folder")
            f.Name = "x"
            f.Parent = workspace
            task.delay(0.1, function() f.Name = "Renamed" end)
            print("renamed " .. workspace:WaitForChild("Renamed").Name)
        "#);
        let has = |want: &str| out.iter().any(|(_, s)| s.starts_with(want));
        assert!(has("order Gun,Knife "), "{out:?}");
        assert!(has("timeout nil "), "{out:?}");
        assert!(has("renamed Renamed "), "{out:?}");
    }

    #[test]
    fn native_attribute_reads_keep_luau_types() {
        let out = run(r#"
            local light = Instance.new("PointLight")
            light:SetAttribute("BaseBrightness", 0.625)
            light:SetAttribute("Enabled", false)
            local seed = Vector3.new(1, 2, 3)
            light:SetAttribute("FlickerSeed", seed)
            assert(light:GetAttribute("BaseBrightness") == 0.625)
            assert(light:GetAttribute("Enabled") == false)
            assert(light:GetAttribute("FlickerSeed") == seed)
            light:SetAttribute("BaseBrightness", nil)
            assert(light:GetAttribute("BaseBrightness") == nil)
        "#);
        assert!(out.iter().all(|(level, _)| *level != Level::Error), "{out:?}");
    }

    #[test]
    fn value_changed_delivers_typed_value_and_property_signal_has_no_arguments() {
        let out = run(r##"
            local n = Instance.new("NumberValue")
            n.Changed:Connect(function(v) assert(type(v) == "number"); print("value", 1-v) end)
            n:GetPropertyChangedSignal("Value"):Connect(function(...) assert(select("#", ...) == 0); print("property") end)
            n.Value = .25
        "##);
        assert!(out.iter().all(|(level, _)| *level != Level::Error), "{out:?}");
        assert!(out.iter().any(|(_, s)| s.starts_with("value 0.75 ")), "{out:?}");
        assert!(out.iter().any(|(_, s)| s.starts_with("property ")), "{out:?}");
    }

    #[test]
    fn basics() {
        let out = run("local p = Instance.new(\"Part\")\n\
            p.Name = \"X\"\n\
            p.Size = Vector3.new(2, 3, 4)\n\
            p.Parent = workspace\n\
            local hits = 0\n\
            p.Changed:Connect(function(prop) hits += 1 end)\n\
            p.Transparency = 0.5\n\
            print(workspace:FindFirstChild(\"X\") == p, p.Size.Y, typeof(p), p:IsA(\"BasePart\"))\n\
            local t = task.wait(0.5)\n\
            print(\"waited\", t >= 0.49, hits)\n\
            print(tostring(CFrame.new(1, 2, 3) * Vector3.new(1, 0, 0)), Enum.Material.Neon.Value)\n\
            local ok, err = pcall(function() return p.Nope end)\n\
            print(ok, err)\n\
            error(\"boom\")\n");
        let text: Vec<&str> = out.iter().map(|(_, s)| s.as_str()).collect();
        assert!(text[0].starts_with("true 3 Instance true"), "{text:?}");
        assert!(text[0].contains("ServerScriptService.T:8"), "{text:?}");
        assert!(text[1].starts_with("waited true 1"), "{text:?}");
        assert!(text[2].starts_with("2, 2, 3 288"), "{text:?}");
        assert!(
            text[3].contains("Nope is not a valid member of Part"),
            "{text:?}"
        );
        assert!(
            out[4].0 == Level::Error && out[4].1.contains("ServerScriptService.T:14: boom"),
            "{out:?}"
        );
    }

    /// Model pivots as a Studio gave them (2026-11-15, the same
    /// script in execute_luau): a PrimaryPart destroyed or parented out of
    /// its model is cleared at once and the pivot stays where the part's
    /// was; PivotTo then moves the WorldPivot with the parts.
    #[test]
    fn pivot_follows_pivot_to_and_lost_primary_part() {
        let out = run("local m = Instance.new(\"Model\")\n\
            local c = Instance.new(\"Part\") c.Name = \"Center\" c.Anchored = true c.Position = Vector3.new(0, 900, 0) c.Parent = m\n\
            local a = Instance.new(\"Part\") a.Anchored = true a.Position = Vector3.new(0, 900, 60) a.Parent = m\n\
            m.PrimaryPart = c m.Parent = workspace\n\
            local k = m:Clone() k.Parent = workspace\n\
            k.Center:Destroy()\n\
            print(\"A\", k.PrimaryPart, k:GetPivot().Position)\n\
            k:PivotTo(CFrame.new(0, 400, 300))\n\
            k:PivotTo(CFrame.new(10, 400, 300))\n\
            print(\"B\", k:GetPivot().Position, k.Part.Position)\n\
            local k2 = m:Clone() k2.Parent = workspace\n\
            k2.Center.Parent = workspace\n\
            print(\"C\", k2.PrimaryPart, k2:GetPivot().Position)\n\
            local k3 = m:Clone() k3.Center:Destroy()\n\
            print(\"D\", k3.PrimaryPart)\n");
        let text: Vec<&str> = out.iter().map(|(_, s)| s.as_str()).collect();
        assert!(text[0].starts_with("A nil 0, 900, 0"), "{text:?}");
        assert!(text[1].starts_with("B 10, 400, 300 10, 400, 360"), "{text:?}");
        assert!(text[2].starts_with("C nil 0, 900, 0"), "{text:?}");
        assert!(text[3].starts_with("D nil"), "{text:?}");
    }

    #[test]
    fn part_pivot_methods_respect_rotated_offset() {
        let out = run(r#"
            local p = Instance.new("Part", workspace)
            p.Anchored = true
            p.CFrame = CFrame.new(3, 8, -5) * CFrame.Angles(0, math.pi / 2, 0)
            p.PivotOffset = CFrame.new(2, 1, -3) * CFrame.Angles(0, 0, math.pi / 2)
            local initial = p.CFrame * p.PivotOffset
            assert((p:GetPivot().Position - initial.Position).Magnitude < 0.001)
            assert((p:GetPivot().LookVector - initial.LookVector).Magnitude < 0.001)
            local target = CFrame.new(30, 20, -10) * CFrame.Angles(0.2, 0.5, -0.4)
            p:PivotTo(target)
            local expected = target * p.PivotOffset:Inverse()
            assert((p.CFrame.Position - expected.Position).Magnitude < 0.001)
            assert((p:GetPivot().Position - target.Position).Magnitude < 0.001)
            assert((p:GetPivot().LookVector - target.LookVector).Magnitude < 0.001)
            print("part pivot offset")
        "#);
        assert!(out.iter().any(|(level, line)| *level == Level::Info && line.starts_with("part pivot offset")), "{out:?}");
    }

    #[test]
    fn legacy_primary_part_methods_use_the_part_cframe() {
        let out = run(r#"
            local model = Instance.new("Model", workspace)
            local root = Instance.new("Part", model)
            local sibling = Instance.new("Part", model)
            local spawn = CFrame.new(-305.21, 182.035, 222.9)
            local ok, err = pcall(model.GetPrimaryPartCFrame, model)
            assert(not ok and string.find(err, "no PrimaryPart has been set", 1, true))
            ok, err = pcall(model.SetPrimaryPartCFrame, model, spawn)
            assert(not ok and string.find(err, "no PrimaryPart has been set", 1, true))

            root.CFrame = CFrame.new(305.367, 122.1, 99.9) * CFrame.Angles(0.45, 0.584, -0.83)
            local offset = Vector3.new(0, 3, 2)
            sibling.CFrame = root.CFrame * CFrame.new(offset)
            root.PivotOffset = CFrame.new(5, 2, -1)
            model.PrimaryPart = root
            model:SetPrimaryPartCFrame(spawn)
            assert(root.CFrame == spawn, "primary did not land at the spawn CFrame")
            assert(model:GetPrimaryPartCFrame() == root.CFrame)
            assert((sibling.Position - spawn:PointToWorldSpace(offset)).Magnitude < 0.001)
            assert(model:GetPivot() == spawn * root.PivotOffset)
            print("legacy primary part frame")
        "#);
        assert!(
            out.iter().any(|(level, line)| *level == Level::Info && line.starts_with("legacy primary part frame")),
            "{out:?}"
        );
    }

    /// An error lists its Luau frames the way Studio's Output does.
    #[test]
    fn error_stack_lines() {
        let out = run("local function inner()\n\terror(\"deep\")\nend\nlocal function outer()\n\tinner()\nend\nouter()\n");
        let text: Vec<String> = out.iter().map(|(_, s)| s.replace(STACK_MARK, "")).collect();
        let at = text.iter().position(|t| t == "Stack Begin").expect("stack");
        assert_eq!(
            &text[at..at + 5],
            &[
                "Stack Begin".to_string(),
                "Script 'ServerScriptService.T', Line 2 - function inner  —  ServerScriptService.T:2".to_string(),
                "Script 'ServerScriptService.T', Line 5 - function outer  —  ServerScriptService.T:5".to_string(),
                "Script 'ServerScriptService.T', Line 7  —  ServerScriptService.T:7".to_string(),
                "Stack End".to_string(),
            ],
            "{text:?}"
        );
    }

    #[test]
    fn modules_and_signals() {
        let mut d = Document::new_place();
        let rs = d.find_child(d.dom.root_ref(), "ReplicatedStorage").unwrap();
        d.dom.insert(
            rs,
            InstanceBuilder::new("ModuleScript")
                .with_name("Lib")
                .with_property(
                    "Source",
                    "return { add = function(a, b) return a + b end }".to_string(),
                ),
        );
        let sss = d
            .find_child(d.dom.root_ref(), "ServerScriptService")
            .unwrap();
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_name("T").with_property(
                "Source",
                "local Lib = require(game:GetService('ReplicatedStorage'):WaitForChild('Lib'))\n\
                 local ev = Instance.new('BindableEvent')\n\
                 task.delay(0.1, function() ev:Fire('hi', 7) end)\n\
                 local a, b = ev.Event:Wait()\n\
                 print(Lib.add(2, 3), a, b)"
                    .to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        for _ in 0..30 {
            rt.step(1.0 / 60.0);
        }
        let out = rt.leave().output;
        assert!(out.iter().any(|(_, s)| s.starts_with("5 hi 7")), "{out:?}");
    }

    #[test]
    fn timeout() {
        let out = run("while true do end");
        assert!(
            out.iter().any(|(_, s)| s.contains("Script timeout")),
            "{out:?}"
        );
    }

    /// game:BindToClose as on a Roblox server shutting down (Studio Stop):
    /// each callback runs on its own thread with the close reason, may yield,
    /// and the session keeps stepping until they return; new binds fail.
    #[test]
    fn bind_to_close_runs_yielding_callbacks() {
        let mut d = Document::new_place();
        let sss = d.find_child(d.dom.root_ref(), "ServerScriptService").unwrap();
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_name("Closer").with_property(
                "Source",
                "game:BindToClose(function(reason)
                    print('close begins', reason)
                    task.wait(0.25)
                    print('close saved')
                    print('rebind', pcall(game.BindToClose, game, function() end))
                end)"
                .to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        rt.step(1.0 / 60.0);
        super::begin_close(&rt.lua, "DeveloperShutdown").unwrap();
        assert!(super::close_pending(&rt.lua), "the callback is waiting");
        let mut frames = 0;
        while super::close_pending(&rt.lua) && frames < 120 {
            rt.step(1.0 / 60.0);
            frames += 1;
        }
        assert!(!super::close_pending(&rt.lua), "finished within {frames} frames");
        let out: Vec<String> = rt.leave().output.into_iter().map(|(_, s)| s).collect();
        let has = |p: &str| out.iter().any(|l| l.starts_with(p));
        assert!(has("close begins Enum.CloseReason.DeveloperShutdown"), "{out:?}");
        assert!(has("close saved"), "{out:?}");
        assert!(has("rebind false BindToClose failed because the model is already being closed."), "{out:?}");
    }

    #[test]
    fn bind_to_close_is_server_only() {
        let mut d = Document::new_place();
        let rt = Runtime::new().unwrap();
        let mut w = World::new(std::mem::replace(&mut d, Document::new_place()), RunMode::Play);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        let err = rt.lua.load("game:BindToClose(function() end)").exec().unwrap_err().to_string();
        assert!(err.contains("BindToClose can only be called on the server."), "{err}");
    }

    /// A script that catches its own timeout with pcall and loops still
    /// stops: once timed out, every edge of that resume errors.
    #[test]
    fn timeout_survives_pcall_loops() {
        let out = run(
            "local caught = 0
             while true do
               local ok, e = pcall(function() while true do end end)
               if not ok then caught += 1 end
             end",
        );
        assert!(out.iter().any(|(_, s)| s.contains("Script timeout")), "{out:?}");
    }
}

#[cfg(test)]
mod legacy_tests {
    use super::*;

    fn run(src: &str) -> Vec<(Level, String)> {
        run_in(Document::new_place(), src)
    }

    /// `run` with a Player in Players (scripts can't create one).
    fn run_with_player(src: &str) -> Vec<(Level, String)> {
        let mut d = Document::new_place();
        let root = d.dom.root_ref();
        let players = match d.find_child(root, "Players") {
            Some(p) => p,
            None => d.dom.insert(root, InstanceBuilder::new("Players").with_name("Players")),
        };
        d.dom.insert(players, InstanceBuilder::new("Player").with_name("Player"));
        run_in(d, src)
    }

    fn run_in(mut d: Document, src: &str) -> Vec<(Level, String)> {
        let sss = d
            .find_child(d.dom.root_ref(), "ServerScriptService")
            .unwrap();
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script")
                .with_name("T")
                .with_property("Source", src.to_string()),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        for _ in 0..120 {
            // Tweens advance on Heartbeat, as in a play session.
            let rs = rt
                .world_mut()
                .and_then(|w| w.d().find_child(w.d().dom.root_ref(), "RunService"));
            if let Some(rs) = rs {
                rt.fire(rs, "Heartbeat", vec![Value::Number(1.0 / 60.0)]);
            }
            rt.step(1.0 / 60.0);
        }
        rt.leave().output
    }

    /// Round 12's members, against Roblox's documented results.
    #[test]
    fn round12_api_members() {
        let out = run("local r = workspace:Spherecast(Vector3.new(50, 20, 50), 2, Vector3.new(0, -50, 0))\n\
            print('sphere', r.Instance.Name, math.floor(r.Position.Y * 100 + 0.5) / 100, r.Normal.Y, math.floor(r.Distance * 100 + 0.5) / 100)\n\
            local b = workspace:Blockcast(CFrame.new(50, 20, 50), Vector3.new(4, 4, 4), Vector3.new(0, -50, 0))\n\
            print('block', b.Instance.Name, math.floor(b.Distance * 100 + 0.5) / 100)\n\
            local p = Instance.new('Part'); p.Anchored = true; p.Size = Vector3.new(4, 4, 4); p.Position = Vector3.new(-50, 2, 0); p.Parent = workspace\n\
            local c = p:GetClosestPointOnSurface(Vector3.new(-40, 3, 0))\n\
            print('closest', c.X, c.Y, c.Z)\n\
            local m = Instance.new('Model'); p.Parent = m; m.Parent = workspace\n\
            print('pivot', m.WorldPivot.Position.X)\n\
            local f = Instance.new('Frame')\n\
            print('tween', f:TweenSize(UDim2.new(0, 100, 0, 50), 'Out', 'Quad', 0.1), f:TweenSize(UDim2.new(0, 10, 0, 5), 'Out', 'Quad', 0.1, false))\n\
            local r15h = Instance.new('Humanoid'); local ra = Instance.new('Part'); ra.Name = 'RightHand'; local ut = Instance.new('Part'); ut.Name = 'UpperTorso'\n\
            print('limb', r15h:GetLimb(Instance.new('Part')).Name, r15h:GetLimb(ra).Name, r15h:GetLimb(ut).Name)\n\
            print('groups', workspace:GetMaxCollisionGroups(), game:GetService('PhysicsService'):GetCollisionGroupName(0))\n\
            print('sun', math.floor(game.Lighting:GetSunDirection().Magnitude * 100 + 0.5) / 100)\n\
            print('job', game.JobId == '', game.PlaceId)\n\
            local keep = Instance.new('Folder'); local drop = Instance.new('Part', keep); drop.Archivable = false; Instance.new('Part', keep)\n\
            print('archivable', #keep:Clone():GetChildren())\n\
            print('limits', select(2, pcall(workspace.Spherecast, workspace, Vector3.zero, 300, Vector3.new(0, -1, 0))))\n\
            print('limits', select(2, pcall(workspace.Spherecast, workspace, Vector3.zero, 1, Vector3.new(0, -2000, 0))))\n\
            print('limits', select(2, pcall(workspace.Spherecast, workspace, Vector3.zero, -1, Vector3.new(0, -1, 0))))\n");
        let text: Vec<&str> = out.iter().map(|(_, t)| t.as_str()).collect();
        let has = |s: &str| text.iter().any(|t| t.starts_with(s));
        assert!(has("sphere Baseplate 0 1 18"), "{text:?}");
        assert!(has("block Baseplate 18"), "{text:?}");
        assert!(has("closest -48 3 0"), "{text:?}");
        assert!(has("pivot -50"), "{text:?}");
        assert!(has("tween true false"), "{text:?}");
        assert!(has("limb Unknown RightArm Torso"), "{text:?}");
        assert!(has("groups 32 Default"), "{text:?}");
        assert!(has("sun 1"), "{text:?}");
        assert!(has("job true 0"), "{text:?}");
        assert!(has("archivable 1"), "{text:?}");
        // Studio's own messages: max radius 256 = ShapecastMaxSize 512 / 2.
        let lim = |s: &str| text.iter().any(|t| t.starts_with("limits") && t.contains(s));
        assert!(lim("The maximum radius is 256.000000."), "{text:?}");
        assert!(lim("Attempt to shapecast with distance 2000.000000. The maximum distance is 1024."), "{text:?}");
        assert!(lim("Invalid Radius. Must be greater than or equal to 0, got -1.000000."), "{text:?}");
    }

    #[test]
    fn humanoid_health_and_legacy_names() {
        let out = run("local h = Instance.new(\"Humanoid\")\n\
            print(h.Health, h.MaxHealth, h.WalkSpeed)\n\
            print(script.parent == script.Parent, game.workspace == workspace, workspace:findFirstChild(\"Baseplate\") ~= nil)\n\
            local p = Instance.new(\"Part\", workspace)\n\
            local c = p:clone()\n\
            print(c.className, #workspace:getChildren() > 0, p:isA(\"BasePart\"))\n\
            p:remove()\n\
            print(p.Parent)\n\
            local r = Ray.new(Vector3.new(0, 50, 0), Vector3.new(0, -100, 0))\n\
            local hit, pos = workspace:FindPartOnRay(r)\n\
            print(hit and hit.Name, math.floor(pos.Y + 0.5))\n\
            local res = workspace:Raycast(Vector3.new(0, 50, 0), Vector3.new(0, -100, 0))\n\
            print(res.Instance.Name, res.Normal.Y)\n\
            local cs = game:GetService(\"CollectionService\")\n\
            cs:AddTag(workspace.Baseplate, \"Floor\")\n\
            print(#cs:GetTagged(\"Floor\"), workspace.Baseplate:HasTag(\"Floor\"))\n\
            local hs = game:GetService(\"HttpService\")\n\
            print(hs:JSONEncode({a = 1}), hs:JSONDecode('[1,2,3]')[3])\n\
            local t = game:GetService(\"TweenService\"):Create(workspace.Baseplate, TweenInfo.new(0.2), {Transparency = 1})\n\
            t.Completed:Connect(function(state) print(\"tween\", state.Name, workspace.Baseplate.Transparency) end)\n\
            t:Play()\n\
            local part = Instance.new(\"Part\", workspace)\n\
            game:GetService(\"Debris\"):AddItem(part, 0.5)\n\
            delay(1, function() print(\"debris\", part.Parent) end)\n\
            local okds, errds = pcall(function() return game:GetService(\"DataStoreService\"):GetDataStore(\"x\") end)\n\
            print(okds, string.find(tostring(errds), \"publish this place\") ~= nil)\n\
            print(typeof(NumberSequence.new(1)), typeof(Region3.new(Vector3.new(), Vector3.one)), ypcall ~= nil, version() ~= nil)\n");
        let text: Vec<String> = out
            .iter()
            .map(|(_, t)| t.split("  —").next().unwrap_or("").to_string())
            .collect();
        let errors: Vec<&(Level, String)> =
            out.iter().filter(|(l, _)| *l == Level::Error).collect();
        assert!(errors.is_empty(), "{out:?}");
        assert_eq!(text[0], "100 100 16", "{text:?}");
        assert_eq!(text[1], "true true true", "{text:?}");
        assert_eq!(text[2], "Part true true", "{text:?}");
        assert_eq!(text[3], "nil", "{text:?}");
        assert_eq!(text[4], "SpawnLocation 1", "{text:?}");
        assert_eq!(text[5], "SpawnLocation 1", "{text:?}");
        assert_eq!(text[6], "1 true", "{text:?}");
        assert_eq!(text[7], "{\"a\":1} 3", "{text:?}");
        assert!(
            text.iter().any(|t| t == "false true"),
            "unpublished DataStore errors like Studio: {text:?}"
        );
        assert!(
            text.iter().any(|t| t == "NumberSequence Region3 true true"),
            "{text:?}"
        );
        assert!(text.iter().any(|t| t == "tween Completed 1"), "{text:?}");
        assert!(text.iter().any(|t| t == "debris nil"), "{text:?}");
    }

    /// Require by string (another admin script's `require("./String")`) and a
    /// types-only module that ends `return nil` (round 25).
    #[test]
    fn require_by_string_and_nil_modules() {
        let module = |name: &str, src: &str| {
            InstanceBuilder::new("ModuleScript")
                .with_name(name)
                .with_property("Source", src.to_string())
        };
        let mut d = Document::new_place();
        let sss = d
            .find_child(d.dom.root_ref(), "ServerScriptService")
            .unwrap();
        let src = "local a = require('@self/A')\n\
            print('req', a.s, a.b, a.t == nil, a.t2 == nil)\n\
            print('missing', select(2, pcall(function() return require('@self/Missing') end)))\n\
            print('noret', select(2, pcall(function() return require('@self/NoRet') end)))\n\
            print('prefix', select(2, pcall(function() return require('A') end)))";
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script")
                .with_name("T")
                .with_property("Source", src.to_string())
                .with_child(
                    module("A", "return { s = require('./S'), b = require('@self/B'), t = require('@self/Types'), t2 = require('@self/Types') }")
                        .with_child(module("B", "return require('../S') .. '+b'"))
                        .with_child(module("Types", "export type X = number\nreturn nil")),
                )
                .with_child(module("S", "return 'sib'"))
                .with_child(module("NoRet", "local x = 1")),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        rt.step(1.0 / 60.0);
        let out = rt.leave().output;
        let text: Vec<&str> = out.iter().map(|(_, t)| t.as_str()).collect();
        assert!(text.iter().any(|t| t.starts_with("req sib sib+b true true")), "{text:?}");
        assert!(
            text.iter().any(|t| t.starts_with("missing") && t.contains("could not resolve child component \"Missing\"")),
            "{text:?}"
        );
        assert!(
            text.iter().any(|t| t.starts_with("noret") && t.contains("did not return exactly one value")),
            "{text:?}"
        );
        assert!(
            text.iter().any(|t| t.starts_with("prefix") && t.contains("must start with a valid prefix")),
            "{text:?}"
        );
    }

    /// UniversalApp's entry uses @game paths to reach its embedded chunks.
    /// This exercises resolution from a CoreScript context; it does not grant
    /// trust to any installed bytecode or prove that the app has booted.
    #[test]
    fn core_script_requires_game_alias_module() {
        let mut doc = Document::new_place();
        let root = doc.dom.root_ref();
        let packages = doc.dom.insert(root, InstanceBuilder::new("CorePackages").with_name("CorePackages"));
        let chunks = doc.dom.insert(packages, InstanceBuilder::new("Folder").with_name("LuauForgeChunks"));
        doc.dom.insert(chunks, InstanceBuilder::new("ModuleScript").with_name("bundled")
            .with_property("Source", "return 'fixture chunk'".to_string()));
        let script = doc.dom.insert(root, InstanceBuilder::new("LocalScript").with_name("FixtureCore")
            .with_property("Source", "print('GAME_ALIAS', require('@game/CorePackages/LuauForgeChunks/bundled'))".to_string()));
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(doc, RunMode::Client));
        rt.bind_globals().unwrap();
        rt.run_script_as(script, security::CORE);
        rt.step(1.0 / 60.0);
        let out = rt.leave().output;
        assert!(!out.iter().any(|(level, _)| *level == Level::Error), "{out:?}");
        assert!(out.iter().any(|(_, text)| text.starts_with("GAME_ALIAS fixture chunk")), "{out:?}");
    }

    /// A disabled script starts when a script enables it (round 26:
    /// Place B Newer's music GUI Handler), once.
    #[test]
    fn enabling_a_script_starts_it() {
        let mut d = Document::new_place();
        let sss = d
            .find_child(d.dom.root_ref(), "ServerScriptService")
            .unwrap();
        d.dom.insert(
            sss,
            InstanceBuilder::new("Script")
                .with_name("Later")
                .with_property("Disabled", true)
                .with_property("Source", "print('later ran')".to_string()),
        );
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_name("T").with_property(
                "Source",
                "local l = script.Parent.Later\nprint('before', l.Enabled)\nl.Enabled = true\nl.Enabled = false\nl.Enabled = true\nprint('state', l.Enabled, l.Disabled)"
                    .to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        rt.step(1.0 / 60.0);
        let out = rt.leave().output;
        let ran = out.iter().filter(|(_, t)| t.starts_with("later ran")).count();
        assert_eq!(ran, 1, "{out:?}");
        assert!(out.iter().any(|(_, t)| t.starts_with("before false")), "{out:?}");
        assert!(out.iter().any(|(_, t)| t.starts_with("state true false")), "{out:?}");
    }

    /// An event is a userdata, typeof "RBXScriptSignal", and a bool property takes any
    /// value by truthiness, as in Roblox (round 26:
    /// another admin script's Flux connects FocusLost by typeof, binds Visible to a number).
    #[test]
    fn signal_typeof() {
        let mut d = Document::new_place();
        let sss = d
            .find_child(d.dom.root_ref(), "ServerScriptService")
            .unwrap();
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_name("T").with_property(
                "Source",
                "local b = Instance.new('TextBox')\n\
                 local p = {FocusLost = function() end, Text = 'x'}\n\
                 for k, v in p do\n\
                     if typeof(b[k]) == 'RBXScriptSignal' then b[k]:Connect(v) else b[k] = v end\n\
                 end\n\
                 print('types', type(b.FocusLost), tostring(b.FocusLost), b.FocusLost == b.FocusLost, typeof(b.FocusLost), typeof(b.FocusLost:Connect(print)), typeof({}), typeof(b), b.Text)\n\
                 b.Visible = 0; local a = b.Visible; b.Visible = nil\n\
                 print('bool', a, b.Visible)"
                    .to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        rt.step(1.0 / 60.0);
        let out = rt.leave().output;
        assert!(
            out.iter()
                .any(|(_, t)| t.starts_with("types userdata Signal FocusLost true RBXScriptSignal RBXScriptConnection table Instance x")),
            "{out:?}"
        );
        assert!(out.iter().any(|(_, t)| t.starts_with("bool true false")), "{out:?}");
    }

    /// A legacy Script in a player's PlayerGui runs on the server, as in
    /// Studio (round 26: Place B Newer's "server version" label).
    #[test]
    fn player_gui_scripts_run() {
        let mut d = Document::new_place();
        let root = d.dom.root_ref();
        let players = match d.find_child(root, "Players") {
            Some(p) => p,
            None => d.dom.insert(root, InstanceBuilder::new("Players").with_name("Players")),
        };
        let p = d.dom.insert(players, InstanceBuilder::new("Player").with_name("Player"));
        let gui = d.dom.insert(p, InstanceBuilder::new("PlayerGui").with_name("PlayerGui"));
        d.dom.insert(
            gui,
            InstanceBuilder::new("Script")
                .with_name("version")
                .with_property("Disabled", true)
                .with_property("Source", "print('gui script ran')".to_string()),
        );
        let sss = d.find_child(root, "ServerScriptService").unwrap();
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_name("T").with_property(
                "Source",
                "game.Players.Player.PlayerGui.version.Enabled = true".to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        rt.step(1.0 / 60.0);
        let out = rt.leave().output;
        assert!(out.iter().any(|(_, t)| t.starts_with("gui script ran")), "{out:?}");
    }

    #[test]
    fn replicated_character_starts_only_local_scripts_once_in_either_order() {
        for character_first in [false, true] {
            let mut d = Document::new_place();
            let root = d.dom.root_ref();
            let players = d.find_child(root, "Players").unwrap();
            let player = d.dom.insert(players, InstanceBuilder::new("Player"));
            let other = d.dom.insert(players, InstanceBuilder::new("Player"));
            d.dom.get_by_ref_mut(players).unwrap().properties
                .insert(ustr("LocalPlayer"), Variant::Ref(player));
            let workspace = d.workspace().unwrap();
            let character = d.dom.insert(workspace, InstanceBuilder::new("Model"));
            let script_parent = if character_first { root } else { character };
            let script = d.dom.insert(script_parent, InstanceBuilder::new("LocalScript")
                .with_property("Source", "print('character script ran')".to_string()));
            d.dom.insert(character, InstanceBuilder::new("LocalScript")
                .with_property("Disabled", true)
                .with_property("Source", "error('disabled character script ran')".to_string()));
            let rt = Runtime::new().unwrap();
            let mut w = World::new(d, RunMode::Play);
            w.side = Side::Client;
            rt.enter(w);
            rt.bind_globals().unwrap();
            rt.apply_prop(other, "Character", Variant::Ref(character));
            assert!(world(&rt.lua).unwrap().to_start.is_empty());
            rt.apply_prop(player, "Character", Variant::Ref(character));
            if character_first {
                rt.apply_parent(script, character);
            }
            // Repeated replication before dispatch must still execute once.
            rt.apply_prop(player, "Character", Variant::Ref(character));
            assert!(world(&rt.lua).unwrap().to_start.iter().all(|r| *r == script));
            rt.dispatch();
            rt.apply_prop(player, "Character", Variant::Ref(character));
            rt.dispatch();
            let out = rt.leave().output;
            assert_eq!(out.len(), 1, "{out:?}");
            assert!(out[0].1.starts_with("character script ran"), "{out:?}");
        }
    }

    /// Round 26's library gaps from Place D's second admin script and Place B's
    /// an admin script, on the client: settings() refused to a game script,
    /// TextService filtering refused on the client, a CoreGuiType by name,
    /// and a humanoid model with its Animator.
    #[test]
    fn script_library_gaps() {
        let mut d = Document::new_place();
        let sp = d.find_child(d.dom.root_ref(), "StarterPlayer").unwrap();
        let sps = d.find_child(sp, "StarterPlayerScripts").unwrap();
        let s = d.dom.insert(
            sps,
            InstanceBuilder::new("LocalScript").with_name("T").with_property(
                "Source",
                "print('settings', pcall(settings))\n\
                 print('filter', pcall(function() return game:GetService('TextService'):FilterStringAsync('hello', 1) end))\n\
                 local sg = game:GetService('StarterGui')\n\
                 sg:SetCoreGuiEnabled('Chat', false)\n\
                 print('coregui', sg:GetCoreGuiEnabled('Chat'), sg:GetCoreGuiEnabled(Enum.CoreGuiType.Chat), sg:GetCoreGuiEnabled(Enum.CoreGuiType.Backpack))\n\
                 local m = game:GetService('Players'):CreateHumanoidModelFromUserId(1)\n\
                 print('animator', m.Humanoid:FindFirstChild('Animator') ~= nil)"
                    .to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Run);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script(s);
        rt.step(1.0 / 60.0);
        let out = rt.leave().output;
        let has = |p: &str| out.iter().any(|(_, t)| t.starts_with(p));
        assert!(
            has("settings false The current thread cannot call 'settings' (lacking capability Plugin)"),
            "{out:?}"
        );
        // Server-only in Roblox: a LocalScript gets the engine's error.
        assert!(has("filter false Must only be called from server scripts"), "{out:?}");
        assert!(has("coregui false false true"), "{out:?}");
        assert!(has("animator true"), "{out:?}");
    }

    /// Touch screens (src/play.rs's finger dispatch, src/library.luau's
    /// `__rs_touch_event` / `__rs_touch_gesture`, src/domains/gui_input.luau's
    /// Fingers): a finger's Begin / Change / End reaches a Touch
    /// ContextActionService binding, UserInputService's InputBegan,
    /// TouchStarted / TouchMoved / TouchEnded with ONE InputObject per
    /// finger (the PlayerModule compares them by identity), and an input
    /// action's TouchPosition binding (ViewportPosition while down, (-1, -1)
    /// after); a Tap gesture reaches UserInputService.TouchTap.
    #[test]
    fn fingers_reach_the_scripts() {
        let mut d = Document::new_place();
        let sp = d.find_child(d.dom.root_ref(), "StarterPlayer").unwrap();
        let sps = d.find_child(sp, "StarterPlayerScripts").unwrap();
        let src = r#"
            local UIS = game:GetService("UserInputService")
            local CAS = game:GetService("ContextActionService")
            CAS:BindAction("T", function(name, state, io)
                print("cas", state.Name, io.UserInputType.Name, io.Position.X, io.Position.Y)
                return Enum.ContextActionResult.Pass
            end, false, Enum.UserInputType.Touch)
            local first
            UIS.InputBegan:Connect(function(io, gpe) print("began", io.UserInputType.Name, tostring(gpe)) end)
            UIS.TouchStarted:Connect(function(io, gpe) first = io; print("started", io.Position.X, io.Position.Y, tostring(gpe)) end)
            UIS.TouchMoved:Connect(function(io, gpe) print("moved", tostring(io == first), io.Delta.X, io.Delta.Y) end)
            UIS.TouchEnded:Connect(function(io, gpe) print("ended", tostring(io == first), io.UserInputState.Name) end)
            UIS.TouchTap:Connect(function(pos, gpe) print("tap", #pos, pos[1].X, pos[1].Y, tostring(gpe)) end)
            local ctx = Instance.new("InputContext")
            ctx.Priority = 300
            ctx.Parent = script
            local act = Instance.new("InputAction")
            act.Type = Enum.InputActionType.ViewportPosition
            act.Parent = ctx
            local b = Instance.new("InputBinding")
            b.KeyCode = Enum.KeyCode.TouchPosition
            b.Parent = act
            act.StateChanged:Connect(function(p) print("stick", p.X, p.Y) end)
            print("ready")
        "#;
        let s = d.dom.insert(
            sps,
            InstanceBuilder::new("LocalScript").with_name("T").with_property("Source", src.to_string()),
        );
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Run);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script(s);
        for _ in 0..3 {
            rt.step(1.0 / 60.0);
        }
        let str = |x: &str| Value::String(rt.lua.create_string(x).unwrap());
        let touch = |state: &str, x: f64, y: f64, dx: f64, dy: f64| {
            let began_on = rt.lua.create_table().unwrap();
            rt.spawn_global(
                "__rs_touch_event",
                vec![
                    str(state),
                    Value::Number(1.0),
                    Value::Number(x),
                    Value::Number(y),
                    Value::Number(dx),
                    Value::Number(dy),
                    Value::Boolean(false),
                    Value::Table(began_on),
                ],
            );
            rt.step(1.0 / 60.0);
        };
        touch("Begin", 100.0, 200.0, 0.0, 0.0);
        touch("Change", 110.0, 205.0, 10.0, 5.0);
        touch("End", 110.0, 205.0, 0.0, 0.0);
        let points = rt.lua.create_table().unwrap();
        points.push(crate::ltypes::LVector2(glam::Vec2::new(110.0, 205.0))).unwrap();
        rt.spawn_global(
            "__rs_touch_gesture",
            vec![str("Tap"), Value::Table(points), Value::Nil, Value::Nil, Value::Nil, Value::Nil, Value::Nil, Value::Boolean(false)],
        );
        for _ in 0..3 {
            rt.step(1.0 / 60.0);
        }
        let out = rt.leave().output;
        let has = |p: &str| out.iter().any(|(_, t)| t.starts_with(p));
        assert!(has("ready"), "{out:?}");
        assert!(has("cas Begin Touch 100 200"), "{out:?}");
        assert!(has("cas End Touch 110 205"), "{out:?}");
        assert!(has("began Touch false"), "{out:?}");
        assert!(has("started 100 200 false"), "{out:?}");
        assert!(has("moved true 10 5"), "{out:?}");
        assert!(has("ended true End"), "{out:?}");
        // (a ViewportPosition is in viewport coordinates: the GUI's + the
        // 58 px top inset, which the DynamicThumbstick takes back)
        assert!(has("stick 100 258"), "{out:?}");
        assert!(has("stick 110 263"), "{out:?}");
        assert!(has("stick -1 -1"), "{out:?}");
        assert!(has("tap 1 110 205 false"), "{out:?}");
        assert!(!out.iter().any(|(l, _)| *l == Level::Error), "{out:?}");
    }

    /// A Deferred place (Workspace.SignalBehavior): a finger's handlers see
    /// the state of the event they are for even when the finger began,
    /// moved and lifted inside one frame — each input is its own resumption
    /// point (`input_resumption_point`), as in Roblox, where the handlers
    /// run before the next input changes the finger's one InputObject.
    /// (The PlayerModule's CameraInput asserts UserInputState == Change in
    /// its InputChanged handler: a phone running Forsaken, whose
    /// SignalBehavior is Deferred, filled the Output with
    /// "CameraInput:339: assertion failed!".)
    #[test]
    fn deferred_finger_handlers_see_their_own_state() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        d.dom
            .get_by_ref_mut(ws)
            .unwrap()
            .properties
            .insert(ustr("SignalBehavior2"), Variant::Enum(rbx_dom_weak::types::Enum::from_u32(2)));
        let sp = d.find_child(d.dom.root_ref(), "StarterPlayer").unwrap();
        let sps = d.find_child(sp, "StarterPlayerScripts").unwrap();
        let src = r#"
            local UIS = game:GetService("UserInputService")
            local first
            UIS.InputBegan:Connect(function(io) first = io; print("began", io.UserInputState.Name, io.Position.X) end)
            UIS.InputChanged:Connect(function(io) print("changed", io.UserInputState.Name, tostring(io == first), io.Position.X) end)
            UIS.InputEnded:Connect(function(io) print("ended", io.UserInputState.Name, tostring(io == first), io.Position.X) end)
            print("ready")
        "#;
        let s = d.dom.insert(
            sps,
            InstanceBuilder::new("LocalScript").with_name("T").with_property("Source", src.to_string()),
        );
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Run);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script(s);
        rt.step(1.0 / 60.0);
        let str = |x: &str| Value::String(rt.lua.create_string(x).unwrap());
        // Begin, Change and End in one frame, as a quick swipe lands.
        for (state, x) in [("Begin", 100.0), ("Change", 110.0), ("End", 120.0)] {
            let began_on = rt.lua.create_table().unwrap();
            rt.spawn_global(
                "__rs_touch_event",
                vec![
                    str(state),
                    Value::Number(1.0),
                    Value::Number(x),
                    Value::Number(200.0),
                    Value::Number(0.0),
                    Value::Number(0.0),
                    Value::Boolean(false),
                    Value::Table(began_on),
                ],
            );
            rt.input_resumption_point();
        }
        rt.step(1.0 / 60.0);
        let out = rt.leave().output;
        let has = |p: &str| out.iter().any(|(_, t)| t.starts_with(p));
        assert!(has("ready"), "{out:?}");
        assert!(has("began Begin 100"), "{out:?}");
        assert!(has("changed Change true 110"), "{out:?}");
        assert!(has("ended End true 120"), "{out:?}");
        assert!(!out.iter().any(|(l, _)| *l == Level::Error), "{out:?}");
    }

    /// UserInputService:GetLastInputType() before any input is the
    /// device's own kind, as Roblox answers it: Touch on a touch screen,
    /// Keyboard on a desktop (library.luau `last_input`). The PlayerModule's
    /// ControlModule reads it as it starts to pick its controls; on a phone
    /// Roblox's TouchGui gets its JumpButton before a finger lands, and LBG's
    /// ClientRenderer builds its own touch buttons only when that JumpButton
    /// exists at the join-time `SetSettings` (else not until the next spawn).
    #[test]
    fn last_input_type_starts_as_the_devices_kind() {
        fn first_answer(touch: bool) -> Vec<(Level, String)> {
            crate::touch_input::TEST_GAME_TOUCH.with(|c| c.set(Some(touch)));
            let mut d = Document::new_place();
            let sp = d.find_child(d.dom.root_ref(), "StarterPlayer").unwrap();
            let sps = d.find_child(sp, "StarterPlayerScripts").unwrap();
            let src = r#"
                local UIS = game:GetService("UserInputService")
                local changes = {}
                UIS.LastInputTypeChanged:Connect(function(t) table.insert(changes, t.Name) end)
                print("first", UIS:GetLastInputType().Name, tostring(UIS.TouchEnabled))
                task.wait()
                task.wait()
                print("changes", #changes, table.concat(changes, ","))
            "#;
            let s = d.dom.insert(
                sps,
                InstanceBuilder::new("LocalScript").with_name("T").with_property("Source", src.to_string()),
            );
            let rt = Runtime::new().unwrap();
            let mut w = World::new(d, RunMode::Run);
            w.side = Side::Client;
            rt.enter(w);
            rt.bind_globals().unwrap();
            rt.run_script(s);
            for _ in 0..4 {
                rt.step(1.0 / 60.0);
            }
            let out = rt.leave().output;
            crate::touch_input::TEST_GAME_TOUCH.with(|c| c.set(None));
            out
        }
        let has = |out: &[(Level, String)], p: &str| out.iter().any(|(_, t)| t.starts_with(p));
        let touch = first_answer(true);
        assert!(has(&touch, "first Touch true"), "{touch:?}");
        // (the first answer is not a change: no LastInputTypeChanged for it)
        assert!(has(&touch, "changes 0"), "{touch:?}");
        let desk = first_answer(false);
        assert!(has(&desk, "first Keyboard false"), "{desk:?}");
        assert!(has(&desk, "changes 0"), "{desk:?}");
    }

    /// `Instance.new` names an instance as Studio's constructor does: the
    /// old VFX idiom `Instance.new("SpecialMesh", part)` then `part.Mesh`,
    /// `Instance.new("StringValue", x)` then `x.Value`; a Part stays "Part".
    #[test]
    fn instance_new_gives_studios_constructor_names() {
        let mut d = Document::new_place();
        let sp = d.find_child(d.dom.root_ref(), "StarterPlayer").unwrap();
        let sps = d.find_child(sp, "StarterPlayerScripts").unwrap();
        let src = r#"
            local part = Instance.new("Part")
            local mesh = Instance.new("SpecialMesh", part)
            local value = Instance.new("StringValue", part)
            local event = Instance.new("BindableEvent", part)
            print("names", part.Name, mesh.Name, value.Name, event.Name)
            print("found", part.Mesh == mesh, part.Value == value, part.Event == event, part:FindFirstChild("SpecialMesh") == nil)
        "#;
        let s = d.dom.insert(
            sps,
            InstanceBuilder::new("LocalScript").with_name("T").with_property("Source", src.to_string()),
        );
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Run);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script(s);
        rt.step(1.0 / 60.0);
        let out = rt.leave().output;
        let has = |p: &str| out.iter().any(|(_, t)| t.starts_with(p));
        assert!(has("names Part Mesh Value Event"), "{out:?}");
        assert!(has("found true true true true"), "{out:?}");
    }

    #[test]
    fn live_mesh_create_and_rename_are_visible_to_luau_after_normalization() {
        use rove_client_core::{runtime_delta::RuntimeDeltaNormalizer, schema::Schema, session::SessionRecord, world::WorldStore};
        use rustudio_live::{live::Live, snapshot::{self, ValueConverter}, world};
        use serde_json::json;

        for compact in [false, true] {
            let schema = Schema { version: 3, flags: 0, enums: vec![], classes: vec![], properties: vec![], events: vec![], strings: vec![], names: vec![], lr_types: vec![], parent_property_id: 0, decoded_bytes: 0 };
            let mut store = WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
            let built = world::build(snapshot::parse(r#"{"version":1,"sequence":0,"nodes":[]}"#).unwrap(), "Live".into()).unwrap();
            let mut live = Live::from_world(&built.world);
            let rt = Runtime::new().unwrap();
            let mut doc = built.world.doc;
            doc.ensure_services();
            let mut w = World::new(doc, RunMode::Client);
            w.side = Side::Client;
            rt.enter(w);
            rt.bind_globals().unwrap();
            let mut conv = ValueConverter::default();
            let mut normalizer = RuntimeDeltaNormalizer::new(&schema).unwrap();
            let delta = json!({"version":1,"delta":true,"sequence":4,"actions":[
                {"sequence":1,"kind":"create","id":"ws","node":{"id":"ws","class_name":"Workspace","parent":null,"properties":{}}},
                {"sequence":2,"kind":"create","id":"vfx","node":{"id":"vfx","class_name":"Folder","parent":"ws","properties":{"Name":"VFX"}}},
                {"sequence":3,"kind":"create","id":"ring","node":{"id":"ring","class_name":"Part","parent":"vfx","properties":{"Name":"ring"}}},
                {"sequence":4,"kind":"create","id":"mesh","node":{"id":"mesh","class_name":"SpecialMesh","parent":"ring","properties":{}}}
            ]});
            let record = SessionRecord { packet_kind:131, world_sequence:4, world_delta:delta.into(), events:vec![], pings:vec![], tags:vec![], regions:vec![], metadata:vec![], property_changes:vec![] };
            let pre = store.view();
            store.apply_delta(&record.world_delta).unwrap();
            let normalized = if compact { normalizer.normalize_for_shared_view(&pre, &store.view(), &record, false).unwrap() } else { normalizer.normalize(&pre, &record, false).unwrap() };
            if compact { assert_eq!(normalized.compact_create_ids.len(), 4); }
            let actions = normalized.worker_delta["actions"].as_array().unwrap();
            live.apply(rt.world_mut().unwrap().dm(), actions, &mut conv);
            rt.lua.load(r#"assert(workspace.VFX.ring.Mesh.ClassName == "SpecialMesh"); assert(workspace.VFX.ring:FindFirstChild("SpecialMesh") == nil)"#).exec().unwrap();
            live.apply(rt.world_mut().unwrap().dm(), &[json!({"kind":"set","id":"mesh","fields":{"Name":"Renamed"}})], &mut conv);
            rt.lua.load(r#"assert(workspace.VFX.ring:FindFirstChild("Mesh") == nil); assert(workspace.VFX.ring.Renamed.ClassName == "SpecialMesh")"#).exec().unwrap();
            live.apply(rt.world_mut().unwrap().dm(), &[json!({"kind":"set","id":"mesh","fields":{"Name":"Mesh"}})], &mut conv);
            rt.lua.load(r#"assert(workspace.VFX.ring.Mesh.ClassName == "SpecialMesh")"#).exec().unwrap();
        }
    }

    /// With Roblox's own CoreScripts running, their TopBar's
    /// GuiService:SetTopbarInset (the bar's widest strip clear of the
    /// unibar and the health bar) is where a TopbarSafeInsets ScreenGui
    /// goes — TopbarPlus's icons after the real unibar, not after this
    /// build's drawn bar — in its AbsolutePosition / AbsoluteSize, in
    /// GetInsetArea and in the TopbarInset property (changed signal too).
    /// The settings page's SoundService:GetOutputDevices() is a device list
    /// (names, guids, index), never an error it would feed to pairs().
    #[test]
    fn core_scripts_topbar_inset_places_topbar_safe_insets_guis() {
        let mut d = Document::new_place();
        let sp = d.find_child(d.dom.root_ref(), "StarterPlayer").unwrap();
        let sps = d.find_child(sp, "StarterPlayerScripts").unwrap();
        let src = r#"
            local GuiService = game:GetService("GuiService")
            local gui = Instance.new("ScreenGui")
            gui.Name = "TopbarPlus"
            gui.IgnoreGuiInset = true
            gui.ScreenInsets = Enum.ScreenInsets.TopbarSafeInsets
            gui.Parent = game:GetService("StarterGui")
            GuiService:GetPropertyChangedSignal("TopbarInset"):Connect(function()
                local i = GuiService.TopbarInset
                print("changed", i.Min.X, i.Max.X, gui.AbsolutePosition.X, gui.AbsoluteSize.X)
            end)
        "#;
        let s = d.dom.insert(
            sps,
            InstanceBuilder::new("LocalScript").with_name("T").with_property("Source", src.to_string()),
        );
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Run);
        w.side = Side::Client;
        w.input.view_size = [800.0, 600.0];
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script(s);
        rt.step(1.0 / 60.0);
        let r = security::with_main_identity(&rt.lua, security::CORE, || {
            rt.lua
                .load(r#"
                    local GuiService = game:GetService("GuiService")
                    GuiService:SetTopbarInset(Rect.new(212, 0, 660, 58))
                    local i = GuiService.TopbarInset
                    print("inset", i.Min.X, i.Min.Y, i.Max.X, i.Max.Y)
                    local gui = game:GetService("StarterGui").TopbarPlus
                    print("gui", gui.AbsolutePosition.X, gui.AbsolutePosition.Y, gui.AbsoluteSize.X, gui.AbsoluteSize.Y)
                    local a = GuiService:GetInsetArea(Enum.ScreenInsets.TopbarSafeInsets)
                    print("area", a.Min.X, a.Min.Y, a.Max.X, a.Max.Y)
                    local names, guids, index = game:GetService("SoundService"):GetOutputDevices()
                    print("devices", typeof(names), #names, typeof(guids), guids[1] == "", index, typeof(names[1]))
                    local n, g = game:GetService("SoundService"):GetOutputDevice()
                    print("device", n == names[1], g)
                "#)
                .set_name("=core")
                .exec()
        });
        assert!(r.is_ok(), "{r:?}");
        rt.step(1.0 / 60.0);
        let inset = world(&rt.lua).unwrap().topbar_inset;
        let out = rt.leave().output;
        let has = |p: &str| out.iter().any(|(_, t)| t.starts_with(p));
        assert_eq!(inset, Some(LRect { min: glam::Vec2::new(212.0, 0.0), max: glam::Vec2::new(660.0, 58.0) }));
        assert!(has("inset 212 0 660 58"), "{out:?}");
        assert!(has("changed 212 660 212 448"), "{out:?}");
        assert!(has("gui 212 -58 448 58"), "{out:?}");
        assert!(has("area 212 -58 660 0"), "{out:?}");
        assert!(has("devices table 1 table true 1 string"), "{out:?}");
        assert!(has("device true "), "{out:?}");
    }

    /// A game's TextBox under the soft keyboard (Android, viewport.rs
    /// `keyboard_pan`): the keyboard's place reaches
    /// UserInputService.OnScreenKeyboardVisible / Position / Size in the
    /// game's coordinates, and a focus lost with Enter fires
    /// ReturnPressedFromOnScreenKeyboard before FocusLost on a touch-only
    /// device (as a phone's games see it; never on a desktop).
    #[test]
    fn soft_keyboard_reaches_the_scripts() {
        crate::touch_input::TEST_GAME_TOUCH.with(|c| c.set(Some(true)));
        let touch = crate::touch_input::game_touch();
        assert!(touch);
        let mut d = Document::new_place();
        let sg = d.find_child(d.dom.root_ref(), "StarterGui").unwrap();
        let gui = d.dom.insert(sg, InstanceBuilder::new("ScreenGui").with_name("G"));
        d.dom.insert(gui, InstanceBuilder::new("TextBox").with_name("Box"));
        let sp = d.find_child(d.dom.root_ref(), "StarterPlayer").unwrap();
        let sps = d.find_child(sp, "StarterPlayerScripts").unwrap();
        let src = r#"
            local UIS = game:GetService("UserInputService")
            local box = game:GetService("StarterGui").G.Box
            box.ReturnPressedFromOnScreenKeyboard:Connect(function() print("return") end)
            box.FocusLost:Connect(function(enter) print("lost", tostring(enter)) end)
            print("kb0", tostring(UIS.OnScreenKeyboardVisible), UIS.OnScreenKeyboardPosition.X, UIS.OnScreenKeyboardPosition.Y, UIS.OnScreenKeyboardSize.X, UIS.OnScreenKeyboardSize.Y)
            -- (a frame in: the GUI domain has seen this DataModel by then,
            -- as it has when a place's scripts start)
            task.wait()
            box:CaptureFocus()
            print("focused", tostring(box:IsFocused()), tostring(UIS:GetFocusedTextBox() == box))
            task.wait()
            print("kb1", tostring(UIS.OnScreenKeyboardVisible), UIS.OnScreenKeyboardPosition.X, UIS.OnScreenKeyboardPosition.Y, UIS.OnScreenKeyboardSize.X, UIS.OnScreenKeyboardSize.Y)
            box:ReleaseFocus(true)
            print("done")
        "#;
        let s = d.dom.insert(
            sps,
            InstanceBuilder::new("LocalScript").with_name("T").with_property("Source", src.to_string()),
        );
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Run);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        crate::touch_input::set_soft_keyboard(None);
        rt.run_script(s);
        // (what the viewport publishes while the keyboard is up: its place
        // over the view, points from the view's top-left below the inset)
        crate::touch_input::set_soft_keyboard(Some(crate::touch_input::SoftKeyboard { x: 0.0, y: 310.5, w: 800.0, h: 290.0 }));
        for _ in 0..5 {
            rt.step(1.0 / 60.0);
        }
        crate::touch_input::set_soft_keyboard(None);
        let out = rt.leave().output;
        let has = |p: &str| out.iter().any(|(_, t)| t.starts_with(p));
        assert!(has("kb0 false 0 0 0 0"), "{out:?}");
        assert!(has("focused true true"), "{out:?}");
        assert!(has("kb1 true 0 310.5 800 290"), "{out:?}");
        assert!(has("lost true"), "{out:?}");
        assert!(has("done"), "{out:?}");
        let at = |p: &str| out.iter().position(|(_, t)| t.starts_with(p)).unwrap();
        assert!(at("return") < at("lost true"), "{out:?}");
        assert!(!out.iter().any(|(l, _)| *l == Level::Error), "{out:?}");
        crate::touch_input::TEST_GAME_TOUCH.with(|c| c.set(None));
    }

    /// Roblox's touch-button CoreScript (ContextActionTouch, which
    /// StarterScript runs when UserInputService.TouchScreenEnabled — its
    /// own, RobloxScriptSecurity — or TouchEnabled is on) hears
    /// BoundActionAdded / Changed / Removed as a
    /// game binds, retitles and unbinds an action with createTouchButton,
    /// and answers GetButton's GetActionButtonEvent with
    /// FireActionButtonFoundSignal; an action without a button gets nil.
    #[test]
    fn touch_buttons_reach_the_core_script() {
        crate::touch_input::TEST_GAME_TOUCH.with(|c| c.set(Some(true)));
        let mut d = Document::new_place();
        let sp = d.find_child(d.dom.root_ref(), "StarterPlayer").unwrap();
        let sps = d.find_child(sp, "StarterPlayerScripts").unwrap();
        let src = r#"
            local UIS = game:GetService("UserInputService")
            local CAS = game:GetService("ContextActionService")
            print("touch", tostring(UIS.TouchEnabled))
            task.wait()
            CAS:BindAction("Dash", function() end, true, Enum.KeyCode.Q)
            CAS:BindAction("Quiet", function() end, false, Enum.KeyCode.E)
            CAS:SetTitle("Dash", "Dash!")
            CAS:SetPosition("Dash", UDim2.fromOffset(10, 20))
            local b = CAS:GetButton("Dash")
            print("button", tostring(b and b.Name), tostring(CAS:GetButton("Quiet")), tostring(CAS:GetButton("None")))
            CAS:UnbindAction("Dash")
            task.wait()
            print("done")
        "#;
        let s = d.dom.insert(
            sps,
            InstanceBuilder::new("LocalScript").with_name("T").with_property("Source", src.to_string()),
        );
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Run);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        // The CoreScript's half, condensed.
        let r = security::with_main_identity(&rt.lua, security::CORE, || {
            rt.lua
                .load(r#"
                    local CAS = game:GetService("ContextActionService")
                    -- (RobloxScriptSecurity, StarterScript's test for a touch screen)
                    print("screen", tostring(game:GetService("UserInputService").TouchScreenEnabled))
                    local buttons = {}
                    CAS.BoundActionAdded:Connect(function(name, touch, info, core)
                        print("added", name, tostring(touch), tostring(info.createTouchButton), tostring(core))
                        if touch then
                            local b = Instance.new("ImageButton")
                            b.Name = "Button_" .. name
                            buttons[name] = b
                        end
                    end)
                    CAS.BoundActionChanged:Connect(function(name, field, t)
                        print("changed", name, field, tostring(t[field]))
                    end)
                    CAS.BoundActionRemoved:Connect(function(name, info, core)
                        print("removed", name, tostring(info.title), tostring(core))
                        buttons[name] = nil
                    end)
                    CAS.GetActionButtonEvent:Connect(function(name)
                        print("asked", name)
                        if buttons[name] then CAS:FireActionButtonFoundSignal(name, buttons[name]) end
                    end)
                "#)
                .set_name("=core")
                .exec()
        });
        assert!(r.is_ok(), "{r:?}");
        rt.run_script(s);
        for _ in 0..12 {
            rt.step(1.0 / 60.0);
        }
        let out = rt.leave().output;
        crate::touch_input::TEST_GAME_TOUCH.with(|c| c.set(None));
        let has = |p: &str| out.iter().any(|(_, t)| t.starts_with(p));
        assert!(has("touch true"), "{out:?}");
        assert!(has("screen true"), "{out:?}");
        assert!(has("added Dash true true false"), "{out:?}");
        assert!(has("added Quiet false false false"), "{out:?}");
        assert!(has("changed Dash title Dash!"), "{out:?}");
        assert!(has("changed Dash position {0, 10}, {0, 20}"), "{out:?}");
        assert!(has("asked Dash"), "{out:?}");
        assert!(has("button Button_Dash nil nil"), "{out:?}");
        assert!(has("removed Dash Dash! false"), "{out:?}");
        assert!(has("done"), "{out:?}");
        assert!(!out.iter().any(|(l, _)| *l == Level::Error), "{out:?}");
    }

    /// Comparative synthetic microbenchmark, not an Android FPS prediction.
    #[test]
    fn gui_tool_tracking_cache_benchmark() {
        let mut d = Document::new_place();
        let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
        let ws = d.workspace().unwrap();
        let player = d.dom.insert(players, InstanceBuilder::new("Player"));
        let character = d.dom.insert(ws, InstanceBuilder::new("Model"));
        d.dom.insert(character, InstanceBuilder::new("Tool"));
        let part = d.dom.insert(ws, InstanceBuilder::new("Part"));
        d.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        d.set_prop_live(player, ustr("Character"), Variant::Ref(character));
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Play);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.lua.globals().set("benchPart", rt.inst(part)).unwrap();
        rt.lua.load(r#"
            local g = __test_gui_input_glue
            function baseline()
                local ok, p = pcall(function()
                    local ok, s = pcall(game.GetService, game, "Players")
                    if not (ok and s and pcall(function() return s.Parent end)) then
                        s = game:FindFirstChildOfClass("Players")
                    end
                    return s.LocalPlayer
                end)
                p = ok and p or nil
                local char = p and p.Character
                local tool = char and char:FindFirstChildOfClass("Tool")
                return p, char, tool
            end
            function cached()
                if not g.tool_watch_changed() then return end
                local p, char = baseline()
                g.tool_watch_remember(p, char)
            end
            cached()
        "#).exec().unwrap();
        for (label, source) in [
            ("baseline stable", "for i=1,1000 do baseline() end"),
            ("cached stable", "for i=1,1000 do cached() end"),
            ("baseline property churn", "for i=1,1000 do benchPart.Transparency = (i % 2) * 0.1; baseline() end"),
            ("cached property churn", "for i=1,1000 do benchPart.Transparency = (i % 2) * 0.1; cached() end"),
        ] {
            let start = std::time::Instant::now();
            rt.lua.load(source).exec().unwrap();
            println!("tool watch synthetic {label}: {:.3} ms / 1000", start.elapsed().as_secs_f64() * 1000.0);
        }
        rt.leave();
    }

    #[test]
    fn gui_prompt_idle_synthetic_benchmark() {
        // Synthetic baseline vs candidate on the same runtime: no tracked or
        // shown prompts, with a nil Character and either a small Player or
        // many unrelated direct children. This is not an Android frame test.
        for children in [0, 5_000] {
            let mut d = Document::new_place();
            let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
            let player = d.dom.insert(players, InstanceBuilder::new("Player").with_name("Local"));
            d.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
            d.dom.insert(player, InstanceBuilder::new("PlayerGui"));
            for _ in 0..children {
                d.dom.insert(player, InstanceBuilder::new("Folder").with_name("Unrelated"));
            }
            let rt = Runtime::new().unwrap();
            let mut w = World::new(d, RunMode::Client);
            w.side = Side::Client;
            rt.enter(w);
            rt.bind_globals().unwrap();
            rt.step(1.0 / 60.0);
            let module: Table = rt.lua.named_registry_value("rs_gui_input").unwrap();
            let baseline: Function = module.get("test_prompt_baseline").unwrap();
            let candidate: Function = module.get("test_prompt_candidate").unwrap();
            const ITERATIONS: usize = 500;
            for (label, step) in [("baseline", baseline), ("candidate", candidate)] {
                let start = std::time::Instant::now();
                for _ in 0..ITERATIONS { step.call::<()>(()).unwrap(); }
                println!("prompt idle synthetic: {label}, {children} extra Player children, {ITERATIONS} steps: {:.3} ms", start.elapsed().as_secs_f64() * 1000.0);
            }
            let output = rt.leave().output;
            assert!(!output.iter().any(|(level, _)| *level == Level::Error), "{output:?}");
        }
    }

    #[test]
    fn gui_prompt_ui_retries_when_the_source_arrives_late() {
        let mut d = Document::new_place();
        let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
        let player = d.dom.insert(players, InstanceBuilder::new("Player").with_name("Local"));
        d.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        d.dom.insert(player, InstanceBuilder::new("PlayerGui"));
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.lua.load(r#"
            attempts = 0
            now = 0
            __test_gui_input_glue.time = function() return now end
            __test_gui_input_glue.prompt_ui = function()
                attempts += 1
                if attempts == 1 then return nil end
                return function() end
            end
        "#).exec().unwrap();
        // The ordinary GUI step binds its cached game/workspace roots before
        // invoking the prompt substep. Do the same before testing it directly.
        rt.step(1.0 / 60.0);
        let module: Table = rt.lua.named_registry_value("rs_gui_input").unwrap();
        let step: Function = module.get("test_prompt_candidate").unwrap();
        step.call::<()>(()).unwrap();
        step.call::<()>(()).unwrap();
        assert_eq!(rt.lua.load("return attempts").eval::<u32>().unwrap(), 1);
        rt.lua.load("now = 5").exec().unwrap();
        step.call::<()>(()).unwrap();
        step.call::<()>(()).unwrap();
        assert_eq!(rt.lua.load("return attempts").eval::<u32>().unwrap(), 2);
        let out = rt.leave().output;
        assert!(!out.iter().any(|(level, _)| *level == Level::Error), "{out:?}");
    }

    #[test]
    fn gui_prompt_candidate_cache_invalidates_on_range_category_change() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let part = d.dom.insert(ws, InstanceBuilder::new("Part")
            .with_property("CFrame", rbx_dom_weak::types::CFrame::new(
                Vector3::new(5.0, 0.0, 0.0), rbx_dom_weak::types::Matrix3::identity())));
        d.dom.insert(part, InstanceBuilder::new("ProximityPrompt")
            .with_property("MaxActivationDistance", 5.0f32)
            .with_property("MaxIndicatorDistance", 10.0f32));
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        let glue: Table = rt.lua.globals().get("__test_gui_input_glue").unwrap();
        let candidates: Function = glue.get("prompt_candidates").unwrap();
        let workspace: Value = rt.lua.globals().get("workspace").unwrap();
        let call = |x| {
            let (found, changed): (Value, bool) = candidates
                .call((workspace.clone(), LVector3(Vec3::new(x, 0.0, 0.0))))
                .unwrap();
            (found, changed)
        };

        // At distance five the prompt is indicator-only (the activation test
        // is strict), but it remains in the candidate union.
        let (first, first_changed) = call(0.0);
        assert!(first_changed);
        assert!(!first.is_nil());
        let (_, stable) = call(0.0);
        assert!(!stable, "an unchanged cell and range category must reuse the selection");

        // Moving one stud into activation range leaves the union unchanged,
        // but changes activation/indicator membership and must invalidate it.
        let (second, category_changed) = call(1.0);
        assert!(category_changed);
        assert!(!second.is_nil());
        let out = rt.leave().output;
        assert!(!out.iter().any(|(level, _)| *level == Level::Error), "{out:?}");
    }

    #[test]
    fn gui_prompt_service_indicator_cap_clamps_on_write() {
        let rt = Runtime::new().unwrap();
        let mut w = World::new(Document::new_place(), RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.lua.load(r#"
            local pps = game:GetService("ProximityPromptService")
            pps.MaxIndicatorsVisible = 100
            assert(pps.MaxIndicatorsVisible == 64)
            pps.MaxIndicatorsVisible = -1
            assert(pps.MaxIndicatorsVisible == 0)
            pps.MaxPromptsVisible = 100
            assert(pps.MaxPromptsVisible == 100)
        "#).exec().unwrap();
        let out = rt.leave().output;
        assert!(!out.iter().any(|(level, _)| *level == Level::Error), "{out:?}");
    }

    #[test]
    fn gui_prompt_indicator_only_does_not_require_line_of_sight() {
        let mut d = Document::new_place();
        let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
        let player = d.dom.insert(players, InstanceBuilder::new("Player").with_name("Local"));
        d.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        d.dom.insert(player, InstanceBuilder::new("PlayerGui"));
        let ws = d.workspace().unwrap();
        let camera = d.find_child(ws, "Camera").unwrap();
        d.set_prop_live(ws, ustr("CurrentCamera"), Variant::Ref(camera));
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Play);
        w.side = Side::Client;
        w.input.view_size = [800.0, 600.0];
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.lua.load(r#"
            local player = game:GetService("Players").LocalPlayer
            local character = Instance.new("Model", workspace)
            local root = Instance.new("Part", character)
            root.Name = "HumanoidRootPart"
            root.CFrame = CFrame.new(0, 0, 0)
            player.Character = character
            workspace.CurrentCamera.CFrame = CFrame.new(0, 0, 0)

            -- The prompt is outside activation range but inside indicator range.
            -- This part occludes it; an indicator-only candidate must not be
            -- discarded by ProximityPrompt.RequiresLineOfSight.
            local blocker = Instance.new("Part", workspace)
            blocker.Anchored = true
            blocker.Size = Vector3.new(4, 4, 1)
            blocker.CFrame = CFrame.new(0, 0, -10)
            local holder = Instance.new("Part", workspace)
            holder.Anchored = true
            holder.CFrame = CFrame.new(0, 0, -20)
            prompt = Instance.new("ProximityPrompt", holder)
            prompt.RequiresLineOfSight = true
            prompt.MaxActivationDistance = 5
            prompt.MaxIndicatorDistance = 30

            local pps = game:GetService("ProximityPromptService")
            pps.Enabled = true
            indicator_events = {}
            shown_events = 0
            pps.IndicatorShown:Connect(function() table.insert(indicator_events, "service") end)
            pps.IndicatorHidden:Connect(function() table.insert(indicator_events, "service-hidden") end)
            pps.PromptShown:Connect(function() shown_events += 1 end)
            prompt.IndicatorShown:Connect(function() table.insert(indicator_events, "prompt") end)
            prompt.IndicatorHidden:Connect(function() table.insert(indicator_events, "prompt-hidden") end)
        "#).exec().unwrap();
        for _ in 0..4 { rt.step(1.0 / 60.0); }
        assert_eq!(rt.lua.load("return table.concat(indicator_events, ',')").eval::<String>().unwrap(), "service,prompt");
        assert_eq!(rt.lua.load("return shown_events").eval::<u32>().unwrap(), 0);
        rt.lua.load("prompt:Destroy()").exec().unwrap();
        for _ in 0..2 { rt.step(1.0 / 60.0); }
        assert_eq!(rt.lua.load("return table.concat(indicator_events, ',')").eval::<String>().unwrap(), "service,prompt,service-hidden,prompt-hidden");
        let out = rt.leave().output;
        assert!(!out.iter().any(|(level, _)| *level == Level::Error), "{out:?}");
    }

    #[test]
    fn gui_prompt_destroy_ends_hold_before_hidden_events() {
        let mut d = Document::new_place();
        let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
        let player = d.dom.insert(players, InstanceBuilder::new("Player").with_name("Local"));
        d.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        d.dom.insert(player, InstanceBuilder::new("PlayerGui"));
        let ws = d.workspace().unwrap();
        let camera = d.find_child(ws, "Camera").unwrap();
        d.set_prop_live(ws, ustr("CurrentCamera"), Variant::Ref(camera));
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Play);
        w.side = Side::Client;
        w.input.view_size = [800.0, 600.0];
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.lua.load(r#"
            local player = game:GetService("Players").LocalPlayer
            local character = Instance.new("Model", workspace)
            local root = Instance.new("Part", character)
            root.Name = "HumanoidRootPart"
            root.Anchored = true
            root.CFrame = CFrame.new(0, 0, 0)
            player.Character = character
            workspace.CurrentCamera.CFrame = CFrame.new(0, 0, 0)

            events = {}
            local function record(name) table.insert(events, name) end
            local pps = game:GetService("ProximityPromptService")
            pps.Enabled = true
            pps.PromptShown:Connect(function() record("shown") end)
            pps.PromptTriggered:Connect(function() record("service-triggered") end)
            pps.PromptTriggerEnded:Connect(function() record("service-ended") end)
            pps.PromptHidden:Connect(function() record("service-hidden") end)

            holder = Instance.new("Part", workspace)
            holder.Anchored = true
            holder.CFrame = CFrame.new(0, 0, -5)
            prompt = Instance.new("ProximityPrompt", holder)
            prompt.RequiresLineOfSight = false
            prompt.MaxActivationDistance = 10
            prompt.HoldDuration = 0
            prompt.Triggered:Connect(function() record("prompt-triggered") end)
            prompt.TriggerEnded:Connect(function() record("prompt-ended") end)
            prompt.PromptHidden:Connect(function() record("prompt-hidden") end)
        "#).exec().unwrap();
        for _ in 0..3 { rt.step(1.0 / 60.0); }
        assert_eq!(rt.lua.load("return table.concat(events, ',')").eval::<String>().unwrap(), "shown");

        rt.lua.load("events = {}; prompt:InputHoldBegin()").exec().unwrap();
        rt.dispatch();
        rt.lua.load("events = {}; prompt:Destroy()").exec().unwrap();
        for _ in 0..2 { rt.step(1.0 / 60.0); }
        rt.dispatch();
        assert_eq!(
            rt.lua.load("return table.concat(events, ',')").eval::<String>().unwrap(),
            "prompt-ended,service-ended,service-hidden,prompt-hidden"
        );
        let out = rt.leave().output;
        assert!(!out.iter().any(|(level, _)| *level == Level::Error), "{out:?}");
    }

    #[test]
    fn gui_prompt_selection_shows_hides_and_ends_holds() {
        let mut d = Document::new_place();
        let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
        let player = d.dom.insert(players, InstanceBuilder::new("Player").with_name("Local"));
        d.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        d.dom.insert(player, InstanceBuilder::new("PlayerGui"));
        let ws = d.workspace().unwrap();
        let camera = d.find_child(ws, "Camera").unwrap();
        d.set_prop_live(ws, ustr("CurrentCamera"), Variant::Ref(camera));
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Play);
        w.side = Side::Client;
        w.input.view_size = [800.0, 600.0];
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.lua.load(r#"
            local player = game:GetService("Players").LocalPlayer
            local character = Instance.new("Model", workspace)
            local root = Instance.new("Part", character)
            root.Name = "HumanoidRootPart"
            root.CFrame = CFrame.new(0, 0, 0)
            player.Character = character
            workspace.CurrentCamera.CFrame = CFrame.new(0, 0, 0)
            local pps = game:GetService("ProximityPromptService")
            pps.Enabled = true
            events = {}
            pps.PromptShown:Connect(function(p) table.insert(events, "shown") end)
            pps.PromptHidden:Connect(function(p) table.insert(events, "hidden") end)
            pps.PromptTriggered:Connect(function(p) table.insert(events, "triggered") end)
            pps.PromptTriggerEnded:Connect(function(p) table.insert(events, "ended") end)
            holder = Instance.new("Part", workspace)
            holder.CFrame = CFrame.new(0, 0, -5)
            prompt = Instance.new("ProximityPrompt", holder)
            prompt.RequiresLineOfSight = false
            prompt.MaxActivationDistance = 10
            prompt.HoldDuration = 0
        "#).exec().unwrap();
        for _ in 0..3 { rt.step(1.0 / 60.0); }
        assert_eq!(rt.lua.load("return table.concat(events, ',')").eval::<String>().unwrap(), "shown");
        rt.lua.load("prompt:InputHoldBegin()").exec().unwrap();
        rt.dispatch();
        rt.lua.load("holder.CFrame = CFrame.new(0, 0, -50)").exec().unwrap();
        for _ in 0..3 { rt.step(1.0 / 60.0); }
        assert_eq!(rt.lua.load("return table.concat(events, ',')").eval::<String>().unwrap(), "shown,triggered,ended,hidden");
        rt.lua.load("holder.CFrame = CFrame.new(0, 0, -5)").exec().unwrap();
        for _ in 0..3 { rt.step(1.0 / 60.0); }
        rt.lua.load("prompt.Parent = nil").exec().unwrap();
        for _ in 0..3 { rt.step(1.0 / 60.0); }
        assert_eq!(rt.lua.load("return table.concat(events, ',')").eval::<String>().unwrap(), "shown,triggered,ended,hidden,shown,hidden");
        // An explicit hold on a detached prompt still progresses even though
        // the tracked and visible prompt sets are empty.
        rt.lua.load("prompt.HoldDuration = 0.05; prompt:InputHoldBegin()").exec().unwrap();
        for _ in 0..6 { rt.step(1.0 / 60.0); }
        rt.lua.load("prompt:InputHoldEnd()").exec().unwrap();
        rt.dispatch();
        assert_eq!(rt.lua.load("return table.concat(events, ',')").eval::<String>().unwrap(), "shown,triggered,ended,hidden,shown,hidden,triggered,ended");
        let out = rt.leave().output;
        assert!(!out.iter().any(|(level, _)| *level == Level::Error), "{out:?}");
    }

    #[test]
    fn gui_prompt_shown_reports_device_input_type() {
        for (touch, expected) in [(false, "Keyboard"), (true, "Touch")] {
            crate::touch_input::TEST_GAME_TOUCH.with(|c| c.set(Some(touch)));
            let mut d = Document::new_place();
            let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
            let player = d.dom.insert(players, InstanceBuilder::new("Player").with_name("Local"));
            d.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
            d.dom.insert(player, InstanceBuilder::new("PlayerGui"));
            let ws = d.workspace().unwrap();
            let camera = d.find_child(ws, "Camera").unwrap();
            d.set_prop_live(ws, ustr("CurrentCamera"), Variant::Ref(camera));
            let rt = Runtime::new().unwrap();
            let mut w = World::new(d, RunMode::Play);
            w.side = Side::Client;
            w.input.view_size = [800.0, 600.0];
            rt.enter(w);
            rt.bind_globals().unwrap();
            rt.lua.load(r#"
                local player = game:GetService("Players").LocalPlayer
                local character = Instance.new("Model", workspace)
                local root = Instance.new("Part", character)
                root.Name = "HumanoidRootPart"
                player.Character = character
                workspace.CurrentCamera.CFrame = CFrame.new(0, 0, 0)
                local pps = game:GetService("ProximityPromptService")
                pps.Enabled = true
                seen_service, seen_prompt = nil, nil
                pps.PromptShown:Connect(function(p, input) seen_service = input.Name end)
                local holder = Instance.new("Part", workspace)
                holder.CFrame = CFrame.new(0, 0, -5)
                local prompt = Instance.new("ProximityPrompt", holder)
                prompt.RequiresLineOfSight = false
                prompt.MaxActivationDistance = 10
                prompt.PromptShown:Connect(function(input) seen_prompt = input.Name end)
            "#).exec().unwrap();
            for _ in 0..3 { rt.step(1.0 / 60.0); }
            let (service, prompt): (String, String) = rt.lua.load("return seen_service, seen_prompt").eval().unwrap();
            assert_eq!(service, expected);
            assert_eq!(prompt, expected);
            let out = rt.leave().output;
            assert!(!out.iter().any(|(level, _)| *level == Level::Error), "{out:?}");
            crate::touch_input::TEST_GAME_TOUCH.with(|c| c.set(None));
        }
    }

    #[test]
    fn live_sound_replication_queues_ordered_play_pause_and_resume() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let sound = d.dom.insert(ws, InstanceBuilder::new("Sound").with_property("Playing", true));
        d.replicated_peer.insert(sound, 1);
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.notify_live_sound(sound, false);
        rt.notify_live_sound(sound, true); // same pending play, late asset id
        {
            let w = rt.world_mut().unwrap();
            assert!(w.input.sound_playing.contains(&sound));
            assert_eq!(w.requests.sounds, vec![(sound, ext::SoundCmd::Play)]);
        }
        rt.world_mut().unwrap().dm().set_prop_live(sound, ustr("Playing"), Variant::Bool(false));
        rt.notify_live_sound(sound, false);
        rt.world_mut().unwrap().dm().set_prop_live(sound, ustr("Playing"), Variant::Bool(true));
        rt.notify_live_sound(sound, false);
        {
            let w = rt.world_mut().unwrap();
            assert_eq!(w.requests.sounds, vec![(sound, ext::SoundCmd::Play), (sound, ext::SoundCmd::Pause), (sound, ext::SoundCmd::Resume)]);
            assert!(w.input.sound_playing.contains(&sound));
            assert!(!w.input.sound_paused.contains(&sound));
        }
        rt.leave();
    }

    #[test]
    fn gui_prompt_idle_retains_lazy_players_service_creation() {
        let mut d = Document::new_place();
        let root = d.dom.root_ref();
        let players = d.find_child(root, "Players").unwrap();
        let player = d.dom.insert(players, InstanceBuilder::new("Player"));
        d.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        d.dom.insert(player, InstanceBuilder::new("PlayerGui"));
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.step(1.0 / 60.0);
        {
            let mut w = rt.world_mut().unwrap();
            w.dm().dom.transfer_within(players, Ref::none());
            w.dm().mark_tree(players);
            assert!(w.d().find_child(root, "Players").is_none());
        }
        // Call just this stage; no tool tracker or other phase can recreate it.
        let module: Table = rt.lua.named_registry_value("rs_gui_input").unwrap();
        let step: Function = module.get("test_prompt_candidate").unwrap();
        step.call::<()>(()).unwrap();
        assert!(rt.world_mut().unwrap().d().find_child(root, "Players").is_some());
        let out = rt.leave().output;
        assert!(!out.iter().any(|(level, _)| *level == Level::Error), "{out:?}");
    }

    #[test]
    fn gui_prompt_idle_publication_preserves_lazy_service_creation() {
        let rt = Runtime::new().unwrap();
        let mut w = World::new(Document::new_place(), RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.step(1.0 / 60.0);
        let module: Table = rt.lua.named_registry_value("rs_gui_input").unwrap();
        let step: Function = module.get("test_prompt_candidate").unwrap();
        let (root, old) = {
            let mut w = rt.world_mut().unwrap();
            let root = w.d().dom.root_ref();
            let old = w.d().find_child(root, "ProximityPromptService").unwrap();
            w.dm().set_prop_live(old, ustr("Enabled"), Variant::Bool(false));
            (root, old)
        };
        let services_before = rustudio_core::bench::section_total("input_prompt_service").1;
        let enabled_before = rustudio_core::bench::section_total("input_prompt_enabled").1;
        step.call::<()>(()).unwrap();
        step.call::<()>(()).unwrap();
        assert_eq!(rustudio_core::bench::section_total("input_prompt_service").1 - services_before, 0,
            "idle steps should skip the protected lookup while the service exists");
        assert_eq!(rustudio_core::bench::section_total("input_prompt_enabled").1 - enabled_before, 0,
            "an idle empty publication does not need to read Enabled");
        {
            let mut w = rt.world_mut().unwrap();
            w.dm().dom.transfer_within(old, Ref::none());
            w.dm().mark_tree(old);
            assert!(w.d().find_child(root, "ProximityPromptService").is_none());
        }
        // Not a one-second timer: even a removed service is recreated on the
        // very next idle step, and a different instance is used afterwards.
        step.call::<()>(()).unwrap();
        let new = rt.world_mut().unwrap().d().find_child(root, "ProximityPromptService").unwrap();
        assert_ne!(old, new);
        step.call::<()>(()).unwrap();
        assert_eq!(rt.world_mut().unwrap().d().find_child(root, "ProximityPromptService"), Some(new));
        let out = rt.leave().output;
        assert!(!out.iter().any(|(level, _)| *level == Level::Error), "{out:?}");
    }

    #[test]
    fn gui_prompt_tracking_count_follows_streaming_and_removal() {
        let rt = Runtime::new().unwrap();
        let mut w = World::new(Document::new_place(), RunMode::Play);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        // Prime the domain and its class-filtered subscriptions before adding.
        rt.step(1.0 / 60.0);
        let sample = || {
            let before = rustudio_core::bench::section_total("input_prompt_tracked_count");
            rt.step(1.0 / 60.0);
            let after = rustudio_core::bench::section_total("input_prompt_tracked_count");
            assert_eq!(after.1 - before.1, 1);
            (after.0 - before.0) as u32
        };
        let context_before = rustudio_core::bench::section_total("input_prompt_context").1;
        let idle_before = rustudio_core::bench::section_total("input_prompt_idle_steps").1;
        assert_eq!(sample(), 0);
        assert_eq!(rustudio_core::bench::section_total("input_prompt_idle_steps").1, idle_before + 1);
        assert_eq!(rustudio_core::bench::section_total("input_prompt_context").1, context_before,
            "an idle prompt step must not resolve player, root or camera");
        rt.lua.load(r#"
            holder = Instance.new("Part", workspace)
            first = Instance.new("ProximityPrompt", holder)
            second = Instance.new("ProximityPrompt", game:GetService("ReplicatedStorage"))
        "#).exec().unwrap();
        rt.dispatch();
        assert_eq!(sample(), 2, "tracking is DataModel-wide, not just Workspace");
        assert!(rustudio_core::bench::section_total("input_prompt_context").1 > context_before,
            "a streamed-in prompt must reactivate context lookup");
        rt.lua.load("first.Parent = nil").exec().unwrap();
        rt.dispatch();
        assert_eq!(sample(), 1);
        rt.lua.load("first.Parent = holder").exec().unwrap();
        rt.dispatch();
        assert_eq!(sample(), 2);
        rt.lua.load("holder:Destroy(); second:Destroy()").exec().unwrap();
        rt.dispatch();
        assert_eq!(sample(), 0, "removal and pruning must not double-decrement");
        let out = rt.leave().output;
        assert!(!out.iter().any(|(level, _)| *level == Level::Error), "{out:?}");
    }

    #[test]
    fn gui_tool_tracking_observes_reparent_and_character_replacement() {
        let mut d = Document::new_place();
        let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
        let player = d.dom.insert(players, InstanceBuilder::new("Player").with_name("Local"));
        d.dom.get_by_ref_mut(players).unwrap().properties.insert(ustr("LocalPlayer"), Variant::Ref(player));
        let pg = d.dom.insert(player, InstanceBuilder::new("PlayerGui"));
        let script = d.dom.insert(pg, InstanceBuilder::new("LocalScript").with_property("Source", r#"
            local p = game:GetService("Players").LocalPlayer
            local cas = game:GetService("ContextActionService")
            local seen = {}
            cas.LocalToolEquipped:Connect(function(t) table.insert(seen, "+" .. t.Name) end)
            cas.LocalToolUnequipped:Connect(function(t) table.insert(seen, "-" .. t.Name) end)
            local a = Instance.new("Model", workspace)
            local b = Instance.new("Model", workspace)
            local tool = Instance.new("Tool")
            tool.Name = "First"
            tool.TextureId = "rbxassetid://42"
            tool.Parent = a
            p.Character = a
            task.wait(0.1)
            assert(cas:GetCurrentLocalToolIcon() == "rbxassetid://42")
            tool.Parent = nil
            task.wait(0.1)
            tool.Parent = b
            p.Character = b
            task.wait(0.1)
            tool.Parent = nil
            local second = Instance.new("Tool")
            second.Name = "Second"
            second.Parent = b
            task.wait(0.1)
            local third = Instance.new("Tool")
            third.Name = "Third"
            third.TextureId = "rbxassetid://43"
            third.Parent = b
            task.wait(0.1)
            assert(table.concat(seen, ",") == "+First,-First,+First,-First,+Second", table.concat(seen, ","))
            second.Parent = nil
            task.wait(0.1)
            assert(table.concat(seen, ",") == "+First,-First,+First,-First,+Second,-Second,+Third", table.concat(seen, ","))
            assert(cas:GetCurrentLocalToolIcon() == "rbxassetid://43")
            third:Destroy()
            task.wait(0.1)
            assert(cas:GetCurrentLocalToolIcon() == "")
            print("tool tracking complete")
        "#.to_string()));
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Play);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script(script);
        for _ in 0..60 { rt.step(1.0 / 60.0); }
        let out = rt.leave().output;
        assert!(out.iter().any(|(_, text)| text.starts_with("tool tracking complete")), "{out:?}");
        assert!(!out.iter().any(|(level, _)| *level == Level::Error), "{out:?}");
    }

    /// Without the CoreScripts, this build's own touch buttons
    /// (domains/context_action_touch.luau, started by gui_input.luau) stand
    /// in for ContextActionTouch on a touch screen:
    /// PlayerGui.ContextActionGui.ContextButtonFrame gets Roblox's 45 × 45
    /// ImageButton at its first place for an action bound with
    /// createTouchButton (none for one without), its ActionTitle /
    /// ActionIcon / Position follow SetTitle / SetImage / SetPosition,
    /// GetButton gets it, a finger landing on it runs the handler with
    /// Begin and its lift there with End — a lift elsewhere, after it
    /// dragged off, with Cancel — through CallFunction (which a game
    /// script may not call itself), and UnbindAction takes it away.
    #[test]
    fn touch_buttons_without_the_core_scripts() {
        crate::touch_input::TEST_GAME_TOUCH.with(|c| c.set(Some(true)));
        let mut d = Document::new_place();
        let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
        let p = d.dom.insert(players, InstanceBuilder::new("Player").with_name("Local"));
        d.dom.get_by_ref_mut(players).unwrap().properties.insert(ustr("LocalPlayer"), Variant::Ref(p));
        let pg = d.dom.insert(p, InstanceBuilder::new("PlayerGui").with_name("PlayerGui"));
        let src = r#"
            local CAS = game:GetService("ContextActionService")
            local pg = script.Parent
            task.wait()
            CAS:BindAction("Dash", function(name, state, io)
                print("act", name, state.Name, io.UserInputType.Name, io.Position.X, io.Position.Y)
                return Enum.ContextActionResult.Sink
            end, true, Enum.KeyCode.Q)
            CAS:BindAction("Quiet", function() end, false, Enum.KeyCode.E)
            CAS:SetTitle("Dash", "Dash!")
            CAS:SetImage("Dash", "rbxassetid://1234")
            task.wait()
            local gui = pg:FindFirstChild("ContextActionGui")
            local frame = gui and gui:FindFirstChild("ContextButtonFrame")
            local b = frame and frame:FindFirstChild("ContextActionButton")
            print("gui", tostring(gui and gui.ResetOnSpawn), tostring(frame and frame.Visible), tostring(b and b.ClassName), #frame:GetChildren())
            print("button", b.Size.X.Offset, b.Size.Y.Offset, b.Position.X.Offset, b.Position.Y.Offset, tostring(b.Active), b.Image)
            print("title", b.ActionTitle.Text, b.ActionIcon.Image, b.ActionTitle.Font.Name, b.ActionTitle.TextSize, tostring(b.ActionTitle.TextWrapped))
            print("get", tostring(CAS:GetButton("Dash") == b), tostring(CAS:GetButton("Quiet")))
            CAS:SetPosition("Dash", UDim2.fromOffset(10, 20))
            CAS:SetTitle("Dash", nil)
            print("moved", b.Position.X.Offset, b.Position.Y.Offset, "[" .. b.ActionTitle.Text .. "]")
            local ok, err = pcall(function() return CAS:CallFunction("Dash", Enum.UserInputState.Begin, nil) end)
            print("call", tostring(ok), tostring(err))
            print("ready")
            -- (the fingers come now, from the test)
            for _ = 1, 8 do task.wait() end
            CAS:UnbindAction("Dash")
            task.wait()
            print("gone", tostring(frame:FindFirstChild("ContextActionButton")), tostring(CAS:GetButton("Dash")))
        "#;
        let s = d.dom.insert(
            pg,
            InstanceBuilder::new("LocalScript").with_name("T").with_property("Source", src.to_string()),
        );
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Play);
        w.side = Side::Client;
        w.input.view_size = [1000.0, 600.0];
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script(s);
        let printed = |p: &str| rt.world_mut().is_some_and(|w| w.output.iter().any(|(_, t)| t.starts_with(p)));
        for _ in 0..12 {
            if printed("ready") {
                break;
            }
            rt.step(1.0 / 60.0);
        }
        assert!(printed("ready"), "{:?}", rt.world_mut().map(|w| w.output.clone()));
        let button = {
            let w = rt.world_mut().unwrap();
            let d = w.d();
            d.dom.descendants_of(d.dom.root_ref()).find(|i| i.name == "ContextActionButton").map(|i| i.referent())
        }
        .expect("the touch button");
        // A finger: its InputObject (the GUI's events get it first, as
        // play_game.rs fire_gui_events does), then UserInputService's event.
        let finger = |state: &str, x: f64, y: f64| -> Value {
            let f: Function = rt.lua.globals().get("__rs_touch_object").unwrap();
            f.call::<Value>((7.0, state, x, y, 0.0, 0.0)).unwrap()
        };
        let str = |x: &str| Value::String(rt.lua.create_string(x).unwrap());
        let uis = |state: &str, x: f64, y: f64| {
            let began_on = rt.lua.create_table().unwrap();
            rt.spawn_global(
                "__rs_touch_event",
                vec![
                    str(state),
                    Value::Number(7.0),
                    Value::Number(x),
                    Value::Number(y),
                    Value::Number(0.0),
                    Value::Number(0.0),
                    Value::Boolean(true),
                    Value::Table(began_on),
                ],
            );
        };
        // Lands on the button, lifts on it: Begin, End.
        let io = finger("Begin", 10.0, 20.0);
        rt.fire(button, "InputBegan", vec![io]);
        rt.input_resumption_point();
        uis("Begin", 10.0, 20.0);
        rt.step(1.0 / 60.0);
        let io = finger("End", 11.0, 21.0);
        rt.fire(button, "InputEnded", vec![io]);
        rt.input_resumption_point();
        uis("End", 11.0, 21.0);
        rt.step(1.0 / 60.0);
        // Lands on it, drags off, lifts elsewhere: Begin, Cancel.
        let io = finger("Begin", 12.0, 22.0);
        rt.fire(button, "InputBegan", vec![io]);
        rt.input_resumption_point();
        uis("Begin", 12.0, 22.0);
        rt.step(1.0 / 60.0);
        uis("End", 300.0, 300.0);
        rt.step(1.0 / 60.0);
        for _ in 0..12 {
            if printed("gone") {
                break;
            }
            rt.step(1.0 / 60.0);
        }
        let out = rt.leave().output;
        crate::touch_input::TEST_GAME_TOUCH.with(|c| c.set(None));
        let has = |p: &str| out.iter().any(|(_, t)| t.starts_with(p));
        assert!(has("gui false true ImageButton 1"), "{out:?}");
        assert!(has("button 45 45 123 70 true https://www.roblox.com/asset/?id=97166444"), "{out:?}");
        assert!(has("title Dash! rbxassetid://1234 SourceSansBold 18 true"), "{out:?}");
        assert!(has("get true nil"), "{out:?}");
        assert!(has("moved 10 20 []"), "{out:?}");
        assert!(has("call false"), "{out:?}");
        assert!(out.iter().any(|(_, t)| t.starts_with("call false") && t.contains("lacking capability RobloxScript")), "{out:?}");
        // (a print's line carries its script and line after an em dash)
        let acts: Vec<&str> = out
            .iter()
            .filter(|(_, t)| t.starts_with("act "))
            .map(|(_, t)| t.split("  \u{2014}").next().unwrap_or(t).trim_end())
            .collect();
        assert_eq!(
            acts,
            [
                "act Dash Begin Touch 10 20",
                "act Dash End Touch 11 21",
                "act Dash Begin Touch 12 22",
                "act Dash Cancel Touch 300 300",
            ],
            "{out:?}"
        );
        assert!(has("gone nil nil"), "{out:?}");
        assert!(!out.iter().any(|(l, _)| *l == Level::Error), "{out:?}");
    }

    /// an admin script's client anti-tamper, condensed (Client.Core.Anti and
    /// Shared.Service ReadOnly): settings() refused inside a metamethod
    /// (rt0001 kicked every Play), Instance/Enum metamethods are unnamed C
    /// functions raising the same string each time, and a Lua-written
    /// method called with the wrong self says "Expected ':' not '.'".
    #[test]
    fn adonis_tamper_checks() {
        let mut d = Document::new_place();
        let sp = d.find_child(d.dom.root_ref(), "StarterPlayer").unwrap();
        let sps = d.find_child(sp, "StarterPlayerScripts").unwrap();
        let src = r#"
            local ro = setmetatable({}, { __index = function() return pcall(settings) end })
            print("ro", ro.x)
            local function mm(f)
                local m
                xpcall(f, function() m = debug.info(2, "f") end)
                local ok1, e1 = pcall(m)
                local ok2, e2 = pcall(m)
                local parts = { debug.info(m, "s"), debug.info(m, "l"), debug.info(m, "n") == "",
                    debug.info(m, "a"), ok1, type(e1), rawequal(e1, e2) }
                for i, v in parts do parts[i] = tostring(v) end
                return table.concat(parts, " ")
            end
            print("idx", mm(function() local c = game.____________ end))
            print("nidx", mm(function() game.____________ = 5 end))
            print("ncall", mm(function() game:____________() end))
            print("eidx", mm(function() local c = Enum.HumanoidStateType.____________ end))
            print("rf", pcall(Instance.new("RemoteFunction").InvokeServer, workspace))
        "#;
        let s = d.dom.insert(
            sps,
            InstanceBuilder::new("LocalScript")
                .with_name("T")
                .with_property("Source", src.to_string()),
        );
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Run);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script(s);
        rt.step(1.0 / 60.0);
        let out = rt.leave().output;
        let text: Vec<String> = out
            .iter()
            .map(|(_, t)| t.split("  —").next().unwrap_or("").to_string())
            .collect();
        for want in [
            "ro false",
            "idx [C] -1 true 0 false string true",
            "nidx [C] -1 true 0 false string true",
            "ncall [C] -1 true 0 false string true",
            "eidx [C] -1 true 0 false string true",
            "rf false Expected ':' not '.' calling member function InvokeServer",
        ] {
            assert!(text.iter().any(|t| t.starts_with(want)), "{want}: {text:?}");
        }
    }

    /// Engine errors caught by pcall are the engine's text without a
    /// position (round 26). (GetProductInfo, once tested here, is
    /// web_social_http's now: domains/web_social.rs tests it.)
    #[test]
    fn engine_error_text() {
        let mut d = Document::new_place();
        let sss = d
            .find_child(d.dom.root_ref(), "ServerScriptService")
            .unwrap();
        let src = "print('member', pcall(function() return workspace.Nope end))\n\
            print('dot', pcall(function() game:GetService('Players'):FindFirstChildOfClass('Player').Kick(workspace, 'x') end))\n\
            print('wskick', pcall(function() workspace:Kick('x') end))\n\
            local tr = game:GetService('LocalizationService'):GetTranslatorForLocaleAsync('en-us')\n\
            print('tr', tr.ClassName, tr.LocaleId, tr:Translate(game, 'hi'), tr:GetPropertyChangedSignal('LocaleId'):Connect(print).Connected)\n\
            print('ds', pcall(function() return game:GetService('DataStoreService'):GetDataStore('x') end))";
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script")
                .with_name("T")
                .with_property("Source", src.to_string()),
        );
        // Game scripts can't make a Player (WritePlayer); the test places one.
        let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
        d.dom.insert(players, InstanceBuilder::new("Player").with_name("P"));
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        for _ in 0..10 {
            rt.step(1.0 / 60.0);
        }
        let out = rt.leave().output;
        let text: Vec<String> = out
            .iter()
            .map(|(_, t)| t.split("  —").next().unwrap_or("").to_string())
            .collect();
        assert!(
            text.iter().any(|t| t == "member false Nope is not a valid member of Workspace \"Workspace\""),
            "{text:?}"
        );
        assert!(text.iter().any(|t| t == "tr Translator en-us hi true"), "{text:?}");
        // an admin script's anti-kick check, word for word.
        assert!(
            text.iter().any(|t| t == "dot false Expected ':' not '.' calling member function Kick"),
            "{text:?}"
        );
        assert!(
            text.iter().any(|t| t == "wskick false Kick is not a valid member of Workspace \"Workspace\""),
            "{text:?}"
        );
        assert!(
            text.iter().any(|t| t == "ds false You must publish this place to the web to access DataStore."),
            "{text:?}"
        );
    }
    /// ClearAllChildren destroys the last child first, as Studio's
    /// Instance::clearAllChildren; Destroy cuts the whole
    /// subtree loose, parent before children, and locks every Parent.
    #[test]
    fn clear_all_children_last_first_and_destroy_detaches_all() {
        let out = run("local f = Instance.new('Folder', workspace)\n\
            for _, n in {'A', 'B', 'C'} do local x = Instance.new('Folder') x.Name = n x.Parent = f end\n\
            local order = {}\n\
            workspace.DescendantRemoving:Connect(function(d) table.insert(order, d.Name) end)\n\
            f:ClearAllChildren()\n\
            task.wait()\n\
            print('order', table.concat(order, ','))\n\
            local m = Instance.new('Model')\n\
            local a = Instance.new('Folder', m) local b = Instance.new('Folder', a) local c = Instance.new('Part', b)\n\
            for i = 1, 50 do Instance.new('Part', m) end\n\
            m.Parent = workspace\n\
            m:Destroy()\n\
            print('detached', m.Parent == nil, a.Parent == nil, b.Parent == nil, c.Parent == nil, #m:GetChildren(), #a:GetChildren(), #b:GetChildren())\n\
            print('locked', pcall(function() c.Parent = workspace end))\n\
            print('again', pcall(function() b:Destroy() end))\n");
        assert!(out.iter().any(|(_, t)| t.starts_with("order C,B,A")), "{out:?}");
        assert!(out.iter().any(|(_, t)| t.starts_with("detached true true true true 0 0 0")), "{out:?}");
        assert!(out.iter().any(|(_, t)| t.starts_with("locked false")), "{out:?}");
        assert!(out.iter().any(|(_, t)| t.starts_with("again true")), "{out:?}");
    }

    /// class_signals: DescendantAdded / Removing on game for the watched
    /// classes only (IsA), on parenting in, reparenting and Destroy.
    #[test]
    fn class_signals_fire_only_for_watched_classes() {
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(Document::new_place(), RunMode::Run));
        rt.bind_globals().unwrap();
        let (added, removing) = class_signals(&rt.lua, vec!["ProximityPrompt".into(), "HandleAdornment".into()]).unwrap();
        rt.lua.globals().set("added_sig", added).unwrap();
        rt.lua.globals().set("removing_sig", removing).unwrap();
        rt.lua.load("_G.log = {}\n\
            added_sig:Connect(function(i) table.insert(_G.log, '+' .. i.Name) end)\n\
            removing_sig:Connect(function(i) table.insert(_G.log, '-' .. i.Name) end)\n\
            local m = Instance.new('Model') m.Name = 'M'\n\
            for i = 1, 20 do Instance.new('Part', m) end\n\
            local pp = Instance.new('ProximityPrompt') pp.Name = 'PP' pp.Parent = m.Part\n\
            local box = Instance.new('BoxHandleAdornment') box.Name = 'Box' box.Parent = m\n\
            m.Parent = workspace\n\
            local f = Instance.new('Folder', workspace) m.Parent = f\n\
            f:Destroy()").exec().unwrap();
        rt.step(1.0 / 60.0);
        let log: String = rt.lua.load("table.sort(_G.log) return table.concat(_G.log, ',')").eval().unwrap();
        assert_eq!(log, "+Box,+Box,+PP,+PP,-Box,-Box,-PP,-PP");
    }

    #[test]
    fn destroyed_parent_nil_is_idempotent() {
        let out = run("local root = Instance.new('Folder', workspace)\n\
            local p = Instance.new('Part', root)\n\
            root:Destroy()\n\
            print('detached', p.Parent == nil)\n\
            print('nilparent', pcall(function() p.Parent = nil end))\n\
            print('reparent', pcall(function() p.Parent = workspace end))\n");
        assert!(out.iter().any(|(_, t)| t.starts_with("detached true")), "{out:?}");
        assert!(out.iter().any(|(_, t)| t.starts_with("nilparent true")), "{out:?}");
        assert!(out.iter().any(|(_, t)| t.starts_with("reparent false")), "{out:?}");
    }

    #[test]
    fn destroying_model_retires_its_scripts_from_surviving_signals() {
        assert_model_scripts_retire("workspace.Npc:Destroy()");
    }

    #[test]
    fn moving_model_to_replicated_storage_retires_legacy_scripts() {
        assert_model_scripts_retire("workspace.Npc.Parent = game:GetService('ReplicatedStorage')");
    }

    fn assert_model_scripts_retire(action: &str) {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let model = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("Npc"));
        d.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let worker = d.dom.insert(model, InstanceBuilder::new("Script").with_property("Source", r#"
            local model = script.Parent
            local run = game:GetService("RunService")
            _G.npc_connection = run.Heartbeat:Connect(function()
                assert(model.Humanoid)
            end)
            task.spawn(function()
                task.wait(1)
                warn("retired NPC resumed")
            end)
            task.delay(1, function() warn("retired NPC delay fired") end)
        "#.to_owned()));
        let observer_source = format!(r#"
            local run = game:GetService("RunService")
            local count = 0
            local live = run.Heartbeat:Connect(function() count += 1 end)
            task.wait(0.25)
            assert(_G.npc_connection.Connected)
            assert(count > 0)
            {action}
            assert(not _G.npc_connection.Connected)
            local before = count
            task.wait(1.25)
            assert(live.Connected and count > before)
            print("NPC script stopped")
        "#);
        let observer = d.dom.insert(ws, InstanceBuilder::new("Script").with_property("Source", observer_source));
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.run_script(worker);
        rt.run_script(observer);
        for _ in 0..120 {
            let run = world(&rt.lua).ok().and_then(|w| w.d().find_child(w.d().dom.root_ref(), "RunService")).unwrap();
            rt.fire(run, "Heartbeat", vec![]);
            rt.step(1.0 / 60.0);
        }
        let out = rt.leave().output;
        assert!(out.iter().any(|(_, text)| text.starts_with("NPC script stopped")), "{out:?}");
        assert!(out.iter().all(|(level, _)| *level == Level::Info), "{out:?}");
    }

    /// Tagged instances entering / leaving the DataModel fire the tag's
    /// InstanceAdded / InstanceRemoved signals (Place A's box, upgrade machine and
    /// perk lights track replicated map pieces this way); AddTag outside
    /// the DataModel fires nothing until it is parented in. DescendantAdded
    /// fires for every descendant of the moved instance.
    #[test]
    fn tag_signals_follow_data_model_membership() {
        let out = run("local CS = game:GetService('CollectionService')\n\
            local added, removed, desc = {}, {}, {}\n\
            CS:GetInstanceAddedSignal('Box'):Connect(function(i) table.insert(added, i.Name) end)\n\
            CS:GetInstanceRemovedSignal('Box'):Connect(function(i) table.insert(removed, i.Name) end)\n\
            workspace.DescendantAdded:Connect(function(i) table.insert(desc, i.Name) end)\n\
            local m = Instance.new('Model'); m.Name = 'M'\n\
            local p = Instance.new('Part'); p.Name = 'Lid'; p.Parent = m\n\
            p:AddTag('Box')\n\
            print('before', #added)\n\
            m.Parent = workspace\n\
            task.wait()\n\
            print('added', table.concat(added, ','))\n\
            print('desc', table.concat(desc, ','))\n\
            local c = m:Clone(); c.Name = 'C'; c:FindFirstChild('Lid').Name = 'Lid2'; c.Parent = workspace\n\
            m.Parent = nil\n\
            task.wait()\n\
            print('added2', table.concat(added, ','))\n\
            print('removed', table.concat(removed, ','))\n");
        assert!(out.iter().any(|(_, t)| t.starts_with("before 0")), "{out:?}");
        assert!(out.iter().any(|(_, t)| t.starts_with("added Lid")), "{out:?}");
        assert!(out.iter().any(|(_, t)| t.starts_with("desc M,Lid")), "{out:?}");
        assert!(out.iter().any(|(_, t)| t.starts_with("added2 Lid,Lid2")), "{out:?}");
        assert!(out.iter().any(|(_, t)| t.starts_with("removed Lid")), "{out:?}");
    }

    /// A profileend whose begin was before a yield warns, as in Studio
    /// (round 26); a balanced pair doesn't. Player:Move without a
    /// character warns once. Destroy twice is fine.
    #[test]
    fn profile_markers_and_move_warnings() {
        // (A game script can't Instance.new a Player: WritePlayer.)
        let out = run_with_player("debug.profilebegin('a')\n\
            debug.profileend()\n\
            debug.profilebegin('b')\n\
            task.wait()\n\
            debug.profileend()\n\
            local p = game:GetService('Players'):GetPlayers()[1]\n\
            p:Move(Vector3.new(1, 0, 0))\n\
            p:Move(Vector3.new(1, 0, 0))\n\
            local f = Instance.new('Folder')\n\
            local l = Instance.new('PointLight', f)\n\
            f:Destroy()\n\
            print('twice', pcall(l.Destroy, l))\n");
        // Destroying a destroyed instance's descendant is a no-op.
        assert!(out.iter().any(|(_, t)| t.starts_with("twice true")), "{out:?}");
        let warns: Vec<&String> = out.iter().filter(|(l, _)| *l == Level::Warn).map(|(_, t)| t).collect();
        assert_eq!(
            warns.iter().filter(|t| t.starts_with("debug.profileEnd() - No active profile annotation. At: Stack Begin")).count(),
            1,
            "{warns:?}"
        );
        assert_eq!(
            warns.iter().filter(|t| t.starts_with("Player:Move called, but player currently has no character.")).count(),
            1,
            "{warns:?}"
        );
    }
}

#[cfg(test)]
#[path = "selftest/attachment_runtime.rs"]
mod attachment_tests;

#[cfg(test)]
#[path = "selftest/bridge.rs"]
mod bridge_tests;

/// `Runtime::notify_prop` from inside Lua (ChangeHistoryService's undo,
/// src/plugin_host/api_history.rs): Changed for a property changed outside
/// the script's own write.
pub fn notify_prop_in(lua: &Lua, r: Ref, name: &str) {
    let Ok(mut w) = world(lua) else { return };
    // Live replication writes Ref properties directly into the Document:
    // keep the collector's Ref edges in step before any listener early-out.
    let key = ustr(name);
    let new_target = match w.d().prop(r, name) {
        Some(Variant::Ref(t)) if t.is_some() => Some(t),
        _ => None,
    };
    if new_target.is_some()
        || w.prop_ref_edges.get(&r).is_some_and(|e| e.iter().any(|(k, _)| *k == key))
    {
        set_prop_ref_edge(&mut w, r, key, new_target);
    }
    let root = w.d().dom.root_ref();
    if !w.listening.contains(&r) && !w.listening.contains(&root) {
        return;
    }
    let class = w.d().class_of(r);
    let value_changed = name == "Value" && class.is_some_and(|c| doc::is_a(&c, "ValueBase"));
    let v = if value_changed {
        let v = w.d().prop(r, name);
        drop(w);
        v.and_then(|v| variant_to_lua(lua, &v, None).ok()).unwrap_or(Value::Nil)
    } else {
        drop(w);
        match lua.create_string(name) {
            Ok(s) => Value::String(s),
            Err(_) => return,
        }
    };
    if let Ok(mut w) = world(lua) {
        w.fire(r, "Changed", vec![v]);
        if rustudio_core::telemetry::on() || w.hears_suffixed(r, "Changed:", name) {
            w.fire(r, &format!("Changed:{name}"), vec![]);
        }
    }
}

#[cfg(test)]
mod weld_offset_tests {
    use super::*;

    /// Runs `src` as a server Script in Play, with `setup` adding to the place first.
    fn run(setup: impl FnOnce(&mut Document), src: &str) -> Vec<(Level, String)> {
        let mut d = Document::new_place();
        setup(&mut d);
        let root = d.dom.root_ref();
        let sss = d.find_child(root, "ServerScriptService").unwrap();
        let s = d.dom.insert(sss, InstanceBuilder::new("Script").with_name("T").with_property("Source", src.to_string()));
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        for _ in 0..30 {
            rt.step(1.0 / 60.0);
        }
        rt.leave().output
    }

    fn line(out: &[(Level, String)], tag: &str) -> String {
        out.iter()
            .find_map(|(_, s)| s.strip_prefix(tag).map(|r| r.split("  —  ").next().unwrap_or(r).trim().to_string()))
            .unwrap_or_else(|| panic!("no {tag} in {out:?}"))
    }

    /// Studio 0.747 (a Studio server): a
    /// WeldConstraint takes its parts' offset when it becomes active (both
    /// parts in the Workspace) and keeps it while out of the Workspace; a
    /// weld made outside the Workspace holds its parts where they are when
    /// they enter it; Enabled or Part0/Part1 set again takes a new offset.
    /// rustudio snapped every such weld to an identity offset.
    #[test]
    fn weld_constraint_offset_is_taken_when_active() {
        let out = run(|_| {}, r#"
            local RS = game:GetService("ReplicatedStorage")
            local function mk(parent)
                local f = Instance.new("Model")
                local a = Instance.new("Part") a.Name = "A" a.Anchored = true a.CFrame = CFrame.new(0, 500, 0) a.Parent = f
                local b = Instance.new("Part") b.Name = "B" b.Anchored = true b.CFrame = CFrame.new(3, 500, 0) b.Parent = f
                f.Parent = parent
                return f, a, b
            end
            local function weld(a, b) local w = Instance.new("WeldConstraint") w.Part0 = a w.Part1 = b w.Parent = b return w end
            local function off(f) return string.format("%.2f", (f.A.CFrame:Inverse() * f.B.CFrame).Position.X) end
            local r = {}
            local f, a, b = mk(RS) weld(a, b) b.CFrame = CFrame.new(7, 500, 0) f.Parent = workspace
            table.insert(r, off(f))
            local t, ta, tb = mk(RS) weld(ta, tb) tb.CFrame = CFrame.new(9, 500, 0)
            local c = t:Clone() c.Parent = workspace
            table.insert(r, off(c))
            local g, ga, gb = mk(workspace) weld(ga, gb) g.Parent = RS gb.CFrame = CFrame.new(11, 500, 0) g.Parent = workspace
            table.insert(r, off(g))
            local h, ha, hb = mk(workspace) weld(ha, hb) h.Parent = RS
            local hc = h:Clone() hc.B.CFrame = CFrame.new(13, 500, 0) hc.Parent = workspace
            table.insert(r, off(hc))
            local k, ka, kb = mk(workspace) local kw = weld(ka, kb) k.Parent = RS kb.CFrame = CFrame.new(15, 500, 0)
            kw.Enabled = false kw.Enabled = true k.Parent = workspace
            table.insert(r, off(k))
            print("OFFSETS", table.concat(r, " "))
        "#);
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "OFFSETS"), "7.00 9.00 3.00 3.00 15.00", "{out:?}");
    }

    /// **The offset is taken before the solver can move the parts.** A
    /// WeldConstraint the wire delivered with no stored offset holds the
    /// relative pose its parts have when it is completed — `Part0⁻¹ · Part1`,
    /// the frame the equivalent `Weld` would be given — and once taken it is
    /// kept: a part the solver would have dropped away does not re-derive it
    /// into the fallen pose.
    #[test]
    fn weld_offset_is_taken_before_the_step_and_kept() {
        let cf = |x: f32, y: f32| Variant::CFrame(rbx_dom_weak::types::CFrame::new(
            rbx_dom_weak::types::Vector3::new(x, y, 0.0),
            rbx_dom_weak::types::Matrix3::identity(),
        ));
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let a = d.dom.insert(ws, InstanceBuilder::new("Part").with_property("CFrame", cf(0.0, 50.0)));
        let b = d.dom.insert(ws, InstanceBuilder::new("Part").with_property("CFrame", cf(4.0, 50.0)));
        let w = d.dom.insert(ws, InstanceBuilder::new("WeldConstraint")
            .with_property("Part0", Variant::Ref(a))
            .with_property("Part1", Variant::Ref(b))
            .with_property("State", Variant::Int32(1)));
        assert!(rustudio_core::body::weld_offset(&d, w).is_none(), "a template holds nothing");
        assert_eq!(activate_weld_offsets(&mut d, &[w]), 1, "the offset was not taken");
        let taken = rustudio_core::body::weld_offset(&d, w).expect("the weld holds its offset");
        assert!((taken.pos - Vec3::new(4.0, 0.0, 0.0)).length() < 1e-4, "{:?}", taken.pos);
        // Part1 falls four studs: the weld keeps the pose it was given, it
        // does not follow the part into the fallen position.
        d.dom.get_by_ref_mut(b).unwrap().properties.insert(ustr("CFrame"), cf(4.0, 42.0));
        assert_eq!(activate_weld_offsets(&mut d, &[w]), 0, "an activated weld takes no new offset");
        let kept = rustudio_core::body::weld_offset(&d, w).expect("still held");
        assert!((kept.pos - Vec3::new(4.0, 0.0, 0.0)).length() < 1e-4, "{:?}", kept.pos);
    }

    /// a game's hunter rigs were built in ReplicatedStorage: their welds are
    /// saved with State 1 and an identity CFrame0 (what a Studio save writes
    /// for a weld that was never active). A clone parented into the
    /// Workspace keeps its trim where the template has it. A weld saved
    /// active (State 3) still puts a moved part back (a game's lantern).
    #[test]
    fn saved_never_active_weld_keeps_the_parts_where_they_are() {
        let cf = |x: f32, y: f32| Variant::CFrame(rbx_dom_weak::types::CFrame::new(rbx_dom_weak::types::Vector3::new(x, y, 0.0), rbx_dom_weak::types::Matrix3::identity()));
        let at = |x: f32| cf(x, 50.0);
        let out = run(|d| {
            let rs = d.find_child(d.dom.root_ref(), "ReplicatedStorage").unwrap();
            for (name, state, c0) in [("Never", 1i32, 0.0f32), ("Active", 3i32, 2.0f32)] {
                let m = d.dom.insert(rs, InstanceBuilder::new("Model").with_name(name));
                let a = d.dom.insert(m, InstanceBuilder::new("Part").with_name("Torso").with_property("Anchored", true).with_property("CFrame", at(0.0)));
                let b = d.dom.insert(m, InstanceBuilder::new("Part").with_name("Stain").with_property("Anchored", true).with_property("CFrame", at(0.45)));
                d.dom.insert(b, InstanceBuilder::new("WeldConstraint")
                    .with_property("Part0", Variant::Ref(a))
                    .with_property("Part1", Variant::Ref(b))
                    .with_property("State", state)
                    .with_property("CFrame0", cf(c0, 0.0)));
            }
        }, r#"
            local RS = game:GetService("ReplicatedStorage")
            local function off(m) return string.format("%.2f", (m.Torso.CFrame:Inverse() * m.Stain.CFrame).Position.X) end
            local never = RS.Never:Clone() never.Parent = workspace
            local active = RS.Active:Clone() active.Parent = workspace
            print("SAVED", off(never), off(active))
        "#);
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "SAVED"), "0.45 2.00", "{out:?}");
    }

    /// A game's saw: a Motor6D from the hand to its blade and a WeldConstraint
    /// from the hand to its Root, cloned in with the hand already swung away from
    /// where the server placed the saw. The weld takes the offset the Motor6D
    /// states (identity here: the Root was made to sit on the hand), not the
    /// rotation between the swung hand and the Root.
    #[test]
    fn template_weld_beside_a_motor_takes_the_motors_offset() {
        let out = run(|_| {}, r#"
            local arm = Instance.new("Part") arm.Name = "Arm" arm.Anchored = true
            arm.CFrame = CFrame.new(0, 500, 0) * CFrame.Angles(math.rad(40), 0, 0) arm.Parent = workspace
            local saw = Instance.new("Model") saw.Name = "Saw"
            local root = Instance.new("Part") root.Name = "Root" root.Anchored = true root.CFrame = CFrame.new(0, 500, 0) root.Parent = saw
            local blade = Instance.new("Part") blade.Name = "Blade" blade.Anchored = true blade.CFrame = root.CFrame * CFrame.new(0, -1.5, 0) blade.Parent = saw
            local m = Instance.new("Motor6D") m.Name = "BuzzSaw" m.Part0 = arm m.Part1 = blade m.C0 = CFrame.new(0, -1.5, 0) m.C1 = CFrame.new() m.Parent = saw
            local w = Instance.new("WeldConstraint") w.Part0 = arm w.Part1 = root w.Parent = root
            saw.Parent = workspace
            local rx = arm.CFrame:ToObjectSpace(root.CFrame):ToEulerAnglesXYZ()
            print("REL", string.format("%.1f", math.abs(math.deg(rx))))
        "#);
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "REL"), "0.0", "{out:?}");
    }

    /// The same saw when the Motor6D's `Part0` / `Part1` arrive after the weld
    /// has entered (the live wire sends them a packet later): the motor's
    /// frames alone say the hand sits on the Root.
    #[test]
    fn template_weld_beside_an_unresolved_motor_takes_identity() {
        let out = run(|_| {}, r#"
            local arm = Instance.new("Part") arm.Name = "Arm" arm.Anchored = true
            arm.CFrame = CFrame.new(0, 500, 0) * CFrame.Angles(math.rad(40), 0, 0) arm.Parent = workspace
            local saw = Instance.new("Model") saw.Name = "Saw"
            local root = Instance.new("Part") root.Name = "Root" root.Anchored = true root.CFrame = CFrame.new(0, 500, 0) root.Parent = saw
            local blade = Instance.new("Part") blade.Name = "Blade" blade.Anchored = true blade.CFrame = root.CFrame * CFrame.new(0, -1.5, 0) blade.Parent = saw
            local m = Instance.new("Motor6D") m.Name = "BuzzSaw" m.C0 = CFrame.new(0, -1.5, 0) m.C1 = CFrame.new() m.Parent = saw
            local w = Instance.new("WeldConstraint") w.Part0 = arm w.Part1 = root w.Parent = root
            saw.Parent = workspace
            m.Part0 = arm m.Part1 = blade
            local rx = arm.CFrame:ToObjectSpace(root.CFrame):ToEulerAnglesXYZ()
            print("REL", string.format("%.1f", math.abs(math.deg(rx))))
        "#);
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "REL"), "0.0", "{out:?}");
    }

    /// A replicated WeldConstraint's hidden properties re-poses its parts:
    /// the wire carries CFrame0 / State / Part0Internal (never C0/C1 or
    /// Enabled), so each of those has to reach the assembly pose walk,
    /// whose offset for a WeldConstraint comes from CFrame0 — not from a
    /// C0/C1 pair the class does not have (which read as identity and
    /// snapped the held part onto Part0).
    #[test]
    fn received_weld_cframe0_reposes_the_held_part() {
        let cf = |x: f32, y: f32, z: f32| {
            Variant::CFrame(rbx_dom_weak::types::CFrame::new(
                rbx_dom_weak::types::Vector3::new(x, y, z),
                rbx_dom_weak::types::Matrix3::identity(),
            ))
        };
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let a = d.dom.insert(ws, InstanceBuilder::new("Part").with_name("A").with_property("Anchored", true).with_property("CFrame", cf(0.0, 500.0, 0.0)));
        let b = d.dom.insert(ws, InstanceBuilder::new("Part").with_name("B").with_property("CFrame", cf(3.0, 500.0, 0.0)));
        let w = d.dom
            .insert(
                b,
                InstanceBuilder::new("WeldConstraint")
                    .with_property("Part0", Variant::Ref(a))
                    .with_property("Part1", Variant::Ref(b))
                    .with_property("State", 3i32)
                    .with_property("CFrame0", cf(3.0, 0.0, 0.0)),
            );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Run));
        // The server moves the held part: the received CFrame0 alone has
        // to re-pose it (B starts at (3, 500, 0); without the pose the
        // walk never runs and it stays there).
        rt.apply_prop(w, "CFrame0", cf(10.0, 1.0, 0.0));
        let world = rt.leave();
        let pos = |r: Ref| match world.d().prop(r, "CFrame") {
            Some(Variant::CFrame(c)) => (c.position.x, c.position.y, c.position.z),
            other => panic!("no CFrame on {r:?}: {other:?}"),
        };
        assert_eq!(pos(b), (10.0, 501.0, 0.0), "held part re-posed from the received CFrame0");
        assert_eq!(pos(a), (0.0, 500.0, 0.0), "the anchored Part0 stays put");
    }

    /// Reproduces the live tool-equip bug: an active WeldConstraint welded at
    /// Identity (`Right Arm -> Root`) arrives on the wire with only
    /// `Part0Internal` / `Part1Internal` (`State = 3` and `CFrame0 = Identity`
    /// elided as constructor defaults), while the local character's arm is
    /// already rotated by an equip animation relative to the server's lagged
    /// `Root` CFrame. `pose_streamed_enter` and `activate_weld_offsets` must
    /// honor the elided Identity offset instead of snapping the arm's animated
    /// angle into `CFrame0`.
    #[test]
    fn streamed_active_identity_weld_keeps_identity_not_animated_hand_pose() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let arm_rot = glam::Mat3::from_rotation_x(23.2f32.to_radians());
        let arm_xf = Xform { pos: Vec3::new(0.0, 500.0, 0.0), rot: arm_rot };
        let arm = d.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Right Arm")
                .with_property("Anchored", true)
                .with_property("CFrame", Variant::CFrame(arm_xf.to_cframe())),
        );
        let saw = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("Saw"));
        // Server's lagged Root CFrame differs from the locally animated arm by
        // 23.2° and ~0.72 studs.
        let lagged_root_xf = Xform { pos: Vec3::new(-0.08, 499.95, -0.72), rot: glam::Mat3::IDENTITY };
        let root = d.dom.insert(
            saw,
            InstanceBuilder::new("Part")
                .with_name("Root")
                .with_property("CFrame", Variant::CFrame(lagged_root_xf.to_cframe())),
        );
        let bar_off = Xform { pos: Vec3::new(0.0, -0.35, -1.8), rot: glam::Mat3::IDENTITY };
        let bar = d.dom.insert(
            saw,
            InstanceBuilder::new("Part")
                .with_name("Bar")
                .with_property("CFrame", Variant::CFrame(compose(&lagged_root_xf, &bar_off).to_cframe())),
        );
        // Active identity weld on the wire: Part0Internal + Part1Internal ONLY.
        let w_arm = d.dom.insert(
            root,
            InstanceBuilder::new("WeldConstraint")
                .with_property("Part0Internal", Variant::Ref(arm))
                .with_property("Part1Internal", Variant::Ref(root)),
        );
        // Sibling active non-identity weld on the wire: CFrame0 sent, State elided.
        let _w_bar = d.dom.insert(
            bar,
            InstanceBuilder::new("WeldConstraint")
                .with_property("Part0Internal", Variant::Ref(root))
                .with_property("Part1Internal", Variant::Ref(bar))
                .with_property("CFrame0", Variant::CFrame(bar_off.to_cframe())),
        );

        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Client));
        rt.pose_streamed_enter(saw, Ref::none());
        let mut world = rt.leave();

        // Pre-step activation must not re-derive an already-active identity weld.
        assert_eq!(activate_weld_offsets(world.dm(), &[w_arm]), 0);
        let off = rustudio_core::body::weld_offset(world.d(), w_arm).expect("active identity weld");
        assert!(off.pos.length() < 1e-5, "unexpected offset pos {:?}", off.pos);
        assert!(off.rot.abs_diff_eq(glam::Mat3::IDENTITY, 1e-5), "unexpected offset rot {:?}", off.rot);

        // Root must sit squarely on the animated Right Arm, and Bar at Right Arm * bar_off.
        let read_xf = |r: Ref| match world.d().prop(r, "CFrame") {
            Some(Variant::CFrame(c)) => Xform::from_cframe(&c),
            other => panic!("missing CFrame on {r:?}: {other:?}"),
        };
        let got_root = read_xf(root);
        let got_bar = read_xf(bar);
        let want_bar = compose(&arm_xf, &bar_off);
        assert!((got_root.pos - arm_xf.pos).length() < 1e-4, "root pos {:?} vs {:?}", got_root.pos, arm_xf.pos);
        assert!(got_root.rot.abs_diff_eq(arm_xf.rot, 1e-4), "root rot diverged from arm");
        assert!((got_bar.pos - want_bar.pos).length() < 1e-4, "bar pos {:?} vs {:?}", got_bar.pos, want_bar.pos);
        assert!(got_bar.rot.abs_diff_eq(want_bar.rot, 1e-4), "bar rot diverged from arm");
    }

    /// A replicated template WeldConstraint carries explicit `State = 1`
    /// (differing from constructor default 3) and must still take its live
    /// relative pose when activated.
    #[test]
    fn streamed_template_weld_with_explicit_state_1_still_activates() {
        let cf = |x: f32| {
            Variant::CFrame(rbx_dom_weak::types::CFrame::new(
                rbx_dom_weak::types::Vector3::new(x, 50.0, 0.0),
                rbx_dom_weak::types::Matrix3::identity(),
            ))
        };
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let a = d.dom.insert(ws, InstanceBuilder::new("Part").with_property("CFrame", cf(1.0)));
        let b = d.dom.insert(ws, InstanceBuilder::new("Part").with_property("CFrame", cf(6.0)));
        let w = d.dom.insert(
            ws,
            InstanceBuilder::new("WeldConstraint")
                .with_property("Part0Internal", Variant::Ref(a))
                .with_property("Part1Internal", Variant::Ref(b))
                .with_property("State", Variant::Int32(1)),
        );
        assert!(rustudio_core::body::weld_offset(&d, w).is_none());
        assert_eq!(activate_weld_offsets(&mut d, &[w]), 1);
        let taken = rustudio_core::body::weld_offset(&d, w).expect("template activated");
        assert!((taken.pos - Vec3::new(5.0, 0.0, 0.0)).length() < 1e-4, "{:?}", taken.pos);
    }

    /// Enabling a wire-disabled WeldConstraint (`State = 0`, no stored
    /// `Enabled` property) from Lua must detect the state change, update
    /// `State` bit 0, and capture the parts' current relative offset.
    #[test]
    fn script_enabling_wire_disabled_weld_recomputes_offset() {
        let cf = |x: f32| {
            Variant::CFrame(rbx_dom_weak::types::CFrame::new(
                rbx_dom_weak::types::Vector3::new(x, 50.0, 0.0),
                rbx_dom_weak::types::Matrix3::identity(),
            ))
        };
        let out = run(|d| {
            let ws = d.workspace().unwrap();
            let a = d.dom.insert(ws, InstanceBuilder::new("Part").with_name("A").with_property("Anchored", true).with_property("CFrame", cf(2.0)));
            let b = d.dom.insert(ws, InstanceBuilder::new("Part").with_name("B").with_property("Anchored", false).with_property("CFrame", cf(9.0)));
            d.dom.insert(
                ws,
                InstanceBuilder::new("WeldConstraint")
                    .with_name("W")
                    .with_property("Part0Internal", Variant::Ref(a))
                    .with_property("Part1Internal", Variant::Ref(b))
                    .with_property("State", Variant::Int32(0)),
            );
        }, r#"
            local w = workspace.W
            assert(w.Enabled == false, "wire State=0 must read Enabled == false")
            w.Enabled = true
            assert(w.Enabled == true, "Enabled write must stick")
            workspace.A.CFrame = CFrame.new(10, 50, 0)
            print("POS", string.format("%.1f", workspace.B.CFrame.Position.X))
        "#);
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "POS"), "17.0", "{out:?}");
    }

    #[test]
    fn run_service_resolves_by_roblox_name() {
        let out = run(|_| {}, r#"
            local a = game["Run Service"]
            local b = game:FindFirstChild("Run Service")
            local c = game:WaitForChild("Run Service")
            local d = game:GetService("RunService")
            local folder = Instance.new("Folder")
            assert(a == d and b == d and c == d, "Run Service alias")
            assert(folder:FindFirstChild("Run Service") == nil, "only on DataModel")
            print("RUN_SVC", a.ClassName)
        "#);
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "RUN_SVC"), "RunService", "{out:?}");
    }

    #[test]
    fn legacy_datamodel_service_indexing() {
        let out = run(|_| {}, r#"
            local cp = game.ContentProvider
            assert(cp == game:GetService("ContentProvider"), "ContentProvider dot")
            assert(game:FindFirstChild("ContentProvider") == cp, "ContentProvider FindFirstChild")
            assert(game:WaitForChild("ContentProvider") == cp, "ContentProvider WaitForChild")
            assert(game.BadgeService == game:GetService("BadgeService"), "BadgeService dot")
            assert(game.TweenService == game:GetService("TweenService"), "TweenService dot")
            assert(game.JointsService == game:GetService("JointsService"), "JointsService dot")
            assert(game["Teleport Service"] == game:GetService("TeleportService"), "Teleport Service alias")
            assert(game["Script Context"] == game:GetService("ScriptContext"), "Script Context alias")
            assert(game:FindFirstChild("CoreGui") == nil, "CoreGui hidden")
            assert(game:FindFirstChild("StudioService") == nil, "StudioService hidden")
            assert(game:FindFirstChild("DebuggerManager") == nil, "DebuggerManager hidden")
            assert(game:FindFirstChild("ScriptEditorService") == nil, "ScriptEditorService hidden")
            assert(game:FindFirstChild("PluginGuiService") == nil, "PluginGuiService hidden")
            assert(game:FindFirstChild("DataStoreService") == nil, "DataStoreService on-demand")
            local ok_cg = pcall(function() return game.CoreGui end)
            local ok_ss = pcall(function() return game.StudioService end)
            local ok_dm = pcall(function() return game.DebuggerManager end)
            local ok_se = pcall(function() return game.ScriptEditorService end)
            local ok_ds = pcall(function() return game.DataStoreService end)
            assert(not ok_cg and not ok_ss and not ok_dm and not ok_se and not ok_ds, "restricted/on-demand services not indexable")
            local folder = Instance.new("Folder")
            assert(folder:FindFirstChild("ContentProvider") == nil, "only on DataModel")
            local ok_f = pcall(function() return folder.ContentProvider end)
            assert(not ok_f, "folder.ContentProvider errors")
            assert(UserSettings().GameSettings.SavedQualityLevel == Enum.SavedQualitySetting.QualityLevel10, "SavedQualityLevel default")
            local ok_setql, err_setql = pcall(function()
                UserSettings().GameSettings.SavedQualityLevel = Enum.SavedQualitySetting.Automatic
            end)
            assert(not ok_setql and string.find(err_setql, "lacking capability RobloxScript"),
                "SavedQualityLevel write denied from identity 2: " .. tostring(err_setql))
            local ok_set, err_set = pcall(settings)
            assert(not ok_set and string.find(err_set, "lacking capability Plugin"), "settings still denied")
            print("LEGACY_SVC", cp.ClassName)
        "#);
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "LEGACY_SVC"), "ContentProvider", "{out:?}");
    }

    /// UICorner's per-corner radii are real properties: a corner nothing set
    /// reads the corner radius, a set one keeps its value, and CornerRadius
    /// sets all four (Foundation's `.radius-circle ::UICorner` sets them).
    #[test]
    fn ui_corner_radii_per_corner() {
        let out = run(|_| {}, r#"
            local c = Instance.new("UICorner")
            local a = tostring(c.TopLeftRadius)
            c.TopLeftRadius = UDim.new(0.5, 0)
            local b = tostring(c.TopLeftRadius) .. "/" .. tostring(c.BottomRightRadius)
            c.CornerRadius = UDim.new(0, 4)
            local d = tostring(c.TopLeftRadius) .. "/" .. tostring(c.BottomRightRadius)
            print("CORNERS", a, b, d)
        "#);
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "CORNERS"), "0, 8 0.5, 0/0, 8 0, 4/0, 4", "{out:?}");
    }

    #[test]
    fn hidden_core_services_invisible_to_game_scripts() {
        let out = run(
            |d| {
                let root = d.dom.root_ref();
                let cg = d.dom.insert(root, InstanceBuilder::new("CoreGui").with_name("CoreGui"));
                d.dom.insert(cg, InstanceBuilder::new("ScreenGui").with_name("RobloxGui"));
                let cp = d.dom.insert(root, InstanceBuilder::new("CorePackages").with_name("CorePackages"));
                d.dom.insert(cp, InstanceBuilder::new("Folder").with_name("Packages"));
            },
            r#"
                assert(game:FindFirstChild("CoreGui") == nil, "CoreGui FFC hidden")
                assert(game:FindFirstChild("CorePackages") == nil, "CorePackages FFC hidden")
                assert(game:FindFirstChildOfClass("CoreGui") == nil, "CoreGui FFCoC hidden")
                assert(game:FindFirstChild("RobloxGui", true) == nil, "RobloxGui recursive hidden")
                assert(game:GetService("CoreGui") == nil, "CoreGui GetService hidden")
                assert(game:GetService("CorePackages") == nil, "CorePackages GetService hidden")
                assert(not pcall(function() return game.CoreGui end), "game.CoreGui hidden")
                assert(not pcall(function() return game.CorePackages end), "game.CorePackages hidden")
                for _, c in game:GetChildren() do
                    assert(c.ClassName ~= "CoreGui" and c.ClassName ~= "CorePackages", "GetChildren hidden")
                end
                -- (the Folder named Packages inside CorePackages; the Packages service itself is a visible child)
                for _, d in game:GetDescendants() do
                    assert(d.Name ~= "RobloxGui" and not (d.Name == "Packages" and d.ClassName == "Folder") and d.ClassName ~= "CoreGui" and d.ClassName ~= "CorePackages", "GetDescendants hidden")
                end
                print("CORE_HIDDEN", "ok")
            "#,
        );
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "CORE_HIDDEN"), "ok", "{out:?}");
    }

    #[test]
    fn camera_coordinate_frame_alias() {
        let out = run(|_| {}, r#"
            local cam = Instance.new("Camera")
            local sig = 0
            cam:GetPropertyChangedSignal("CFrame"):Connect(function() sig += 1 end)
            cam:GetPropertyChangedSignal("CoordinateFrame"):Connect(function() sig += 10 end)
            local cf = CFrame.new(10, 20, 30)
            cam.CoordinateFrame = cf
            assert(cam.CFrame == cf, "CoordinateFrame write updates CFrame")
            assert(cam.CoordinateFrame == cf, "CoordinateFrame read matches CFrame")
            local cf2 = CFrame.new(1, 2, 3)
            cam.CFrame = cf2
            assert(cam.CoordinateFrame == cf2, "CFrame write updates CoordinateFrame")
            assert(sig == 22, "both CFrame and CoordinateFrame signals fired, got " .. tostring(sig))
            print("CAM_CF_OK", sig)
        "#);
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "CAM_CF_OK"), "22", "{out:?}");
    }

    #[test]
    fn custom_physical_properties_accepts_nil() {
        let out = run(|_| {}, r#"
            local p = Instance.new("Part")
            p.CustomPhysicalProperties = PhysicalProperties.new(2, 0.4, 0.3)
            assert(p.CustomPhysicalProperties ~= nil)
            p.CustomPhysicalProperties = nil
            assert(p.CustomPhysicalProperties == nil, tostring(p.CustomPhysicalProperties))
            print("CPP", tostring(p.CustomPhysicalProperties))
        "#);
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "CPP"), "nil", "{out:?}");
    }

    #[test]
    fn client_bindables_dispatch_locally_without_network_outbox() {
        let rt = Runtime::new().unwrap();
        let mut w = World::new(Document::new_place(), RunMode::Client);
        w.side = Side::Client;
        w.has_peer = true;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.install_side().unwrap();
        rt.lua.load(r#"
            local event = Instance.new("BindableEvent")
            _G.bindableResult = nil
            event.Event:Connect(function(value) _G.bindableResult = value end)
            event:Fire("local")
            local fn = Instance.new("BindableFunction")
            fn.OnInvoke = function(value) return value + 1 end
            assert(fn:Invoke(41) == 42)
        "#).exec().unwrap();
        rt.dispatch();
        let g: mlua::Table = rt.lua.globals().get("_G").unwrap();
        assert_eq!(g.get::<String>("bindableResult").unwrap(), "local");
        assert!(rt.world_mut().unwrap().outbox.is_empty(), "bindables must not use the network outbox");
    }

    #[test]
    fn invoke_waits_for_the_callback() {
        let out = run(|_| {}, r#"
            local bf = Instance.new("BindableFunction")
            local rf = Instance.new("RemoteFunction")
            local got = {}
            task.spawn(function()
                got[1] = bf:Invoke("hi")
            end)
            task.spawn(function()
                got[2] = rf:InvokeServer(21)
            end)
            task.wait()
            bf.OnInvoke = function(x) return x .. "!" end
            rf.OnServerInvoke = function(_, n) return n * 2 end
            task.wait()
            task.wait()
            print("INV", tostring(got[1]), tostring(got[2]))
        "#);
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "INV"), "hi! 42", "{out:?}");
    }

    #[test]
    fn stop_script_cancels_pending_invoke_through_module() {
        let mut d = Document::new_place();
        let rs = d.find_child(d.dom.root_ref(), "ReplicatedStorage").unwrap();
        let sss = d.find_child(d.dom.root_ref(), "ServerScriptService").unwrap();
        d.dom.insert(rs, InstanceBuilder::new("RemoteFunction").with_name("GetVal"));
        d.dom.insert(
            rs,
            InstanceBuilder::new("ModuleScript")
                .with_name("Helper")
                .with_property("Source", "return function() return game.ReplicatedStorage.GetVal:InvokeServer() end".to_string()),
        );
        let holder = d.dom.insert(sss, InstanceBuilder::new("Folder").with_name("Holder"));
        let scr = d.dom.insert(
            holder,
            InstanceBuilder::new("Script")
                .with_name("Caller")
                .with_property(
                    "Source",
                    "local helper = require(game.ReplicatedStorage.Helper)\nlocal v = helper()\nprint('RESUMED', tostring(v), tostring(script.Parent))\n".to_string(),
                ),
        );
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Run);
        w.has_peer = true;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.install_side().unwrap();
        rt.run_script(scr);
        let req_id = rt.lua.app_data_ref::<Invokes>().and_then(|i| i.waiting.keys().next().copied());
        assert!(req_id.is_some(), "InvokeServer should register a pending invoke");
        rt.apply_destroy(holder);
        rt.finish_invoke(req_id.unwrap(), true, &[Xfer::Str(b"ok".to_vec())], &|r| Some(r));
        let out = rt.leave().output;
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert!(!out.iter().any(|(_, s)| s.contains("RESUMED")), "destroyed script should not resume after invoke: {out:?}");
    }

    #[test]
    fn native_script_loads_deferred_and_drains_on_step() {
        let mut d = Document::new_place();
        let sss = d.find_child(d.dom.root_ref(), "ServerScriptService").unwrap();
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_property(
                "Source",
                "--!native\nlocal function sum(n) local t = 0 for i = 1, n do t += i end return t end\nprint('NAT', sum(10))\n".to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        let queued = rt.lua.app_data_ref::<NativeQueue>().map_or(0, |q| q.items.len());
        let on = rt.lua.app_data_ref::<NativeQueue>().is_some_and(|q| q.on);
        if on {
            assert_eq!(queued, 1, "--!native script queued for deferred native build");
        }
        rt.step(1.0 / 60.0);
        let remaining = rt.lua.app_data_ref::<NativeQueue>().map_or(0, |q| q.items.len());
        assert_eq!(remaining, 0, "native queue drained on step");
        let out = rt.leave().output;
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "NAT"), "55", "{out:?}");
    }

    #[test]
    fn wait_for_child_timeout_validation() {
        let mut d = Document::new_place();
        let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
        let p = d.dom.insert(players, InstanceBuilder::new("Player").with_name("Local"));
        let pg = d.dom.insert(p, InstanceBuilder::new("PlayerGui").with_name("PlayerGui"));
        let s = d.dom.insert(
            pg,
            InstanceBuilder::new("LocalScript").with_property(
                "Source",
                r#"
                    local ok1, e1 = pcall(function() return workspace:WaitForChild("Camera", 0) end)
                    assert(not ok1 and string.find(tostring(e1), "illegal argument #2 (timeOut must be greater than 0)", 1, true), tostring(e1))
                    local ok2 = pcall(function() return workspace:WaitForChild("NopeNever", 0/0) end)
                    assert(not ok2)
                    local ok3 = pcall(function() return workspace:WaitForChild("NopeNever", -1) end)
                    assert(not ok3)
                    assert(workspace:WaitForChild("Camera", "soon") ~= nil)
                    print("WFC_OK")
                "#
                .to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Play);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script(s);
        for _ in 0..3 {
            rt.step(1.0 / 60.0);
        }
        let w = rt.leave();
        let out = w.output;
        assert!(out.iter().any(|(_, l)| l.contains("WFC_OK")), "{out:?}");
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
    }

    #[test]
    fn distributed_game_time_advances_and_coerces() {
        let mut d = Document::new_place();
        let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
        let p = d.dom.insert(players, InstanceBuilder::new("Player").with_name("Local"));
        let pg = d.dom.insert(p, InstanceBuilder::new("PlayerGui").with_name("PlayerGui"));
        let s = d.dom.insert(
            pg,
            InstanceBuilder::new("LocalScript").with_property(
                "Source",
                r#"
                    local ws = workspace
                    local changed = 0
                    ws:GetPropertyChangedSignal("DistributedGameTime"):Connect(function() changed += 1 end)
                    local t0 = ws.DistributedGameTime
                    task.wait()
                    local t1 = ws.DistributedGameTime
                    assert(t1 > t0, t0 .. " -> " .. t1)
                    assert(changed == 0, "client advance fired Changed " .. changed .. "x")
                    ws.DistributedGameTime = 42.5
                    assert(ws.DistributedGameTime == 42.5)
                    task.wait()
                    assert(changed >= 1, "script write fired " .. changed)
                    ws.DistributedGameTime = "x"
                    assert(ws.DistributedGameTime == 0)
                    ws.DistributedGameTime = true
                    assert(ws.DistributedGameTime == 0)
                    print("DGT_OK")
                "#
                .to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Play);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script(s);
        for _ in 0..5 {
            rt.step(1.0 / 60.0);
        }
        let w = rt.leave();
        let out = w.output;
        assert!(out.iter().any(|(_, l)| l.contains("DGT_OK")), "{out:?}");
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
    }

    #[test]
    fn distributed_game_time_server_fires_changed_each_step() {
        let mut d = Document::new_place();
        let sss = d.find_child(d.dom.root_ref(), "ServerScriptService").unwrap();
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_property(
                "Source",
                r#"
                    local changed = 0
                    workspace:GetPropertyChangedSignal("DistributedGameTime"):Connect(function() changed += 1 end)
                    task.wait()
                    task.wait()
                    assert(changed >= 2, "changed=" .. changed)
                    print("DGT_SRV_OK")
                "#
                .to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Play));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        for _ in 0..6 {
            rt.step(1.0 / 60.0);
        }
        let w = rt.leave();
        let out = w.output;
        assert!(out.iter().any(|(_, l)| l.contains("DGT_SRV_OK")), "{out:?}");
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
    }

    #[test]
    fn set_core_registration_contract() {
        let mut d = Document::new_place();
        let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
        let p = d.dom.insert(players, InstanceBuilder::new("Player").with_name("Local"));
        let pg = d.dom.insert(p, InstanceBuilder::new("PlayerGui").with_name("PlayerGui"));
        let s = d.dom.insert(
            pg,
            InstanceBuilder::new("LocalScript").with_property(
                "Source",
                r#"
                    local sg = game:GetService("StarterGui")
                    local ok1, e1 = pcall(function() return sg:GetCore("NopeCoreName") end)
                    assert(not ok1 and string.find(tostring(e1), "GetCore: NopeCoreName has not been registered by the CoreScripts", 1, true), tostring(e1))
                    local ok2, e2 = pcall(function() sg:SetCore("NopeCoreName", 1) end)
                    assert(not ok2 and string.find(tostring(e2), "SetCore: NopeCoreName has not been registered by the CoreScripts", 1, true), tostring(e2))
                    local cyc = {}
                    cyc.me = cyc
                    local ok3, e3 = pcall(function() sg:SetCore("NopeCoreName", cyc) end)
                    assert(not ok3 and string.find(tostring(e3), "tables cannot be cyclic", 1, true), tostring(e3))
                    sg:SetCore("TopbarEnabled", false)
                    assert(sg:GetCore("TopbarEnabled") == false)
                    sg:SetCore("TopbarEnabled", "x")
                    assert(sg:GetCore("TopbarEnabled") == false)
                    sg:SetCore("PointsNotificationsActive", false)
                    assert(sg:GetCore("PointsNotificationsActive") == false)
                    local ok4, e4 = pcall(function() sg:SetCoreGuiEnabled(Enum.CoreGuiType.Chat, "false") end)
                    assert(not ok4 and string.find(tostring(e4), "Unable to cast string to bool", 1, true), tostring(e4))
                    local ok5, e5 = pcall(function() sg:SetCoreGuiEnabled(Enum.CoreGuiType.Chat, 1) end)
                    assert(not ok5 and string.find(tostring(e5), "Unable to cast double to bool", 1, true), tostring(e5))
                    print("SETCORE_OK")
                "#
                .to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Play);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script(s);
        for _ in 0..3 {
            rt.step(1.0 / 60.0);
        }
        let w = rt.leave();
        let out = w.output;
        assert!(out.iter().any(|(_, l)| l.contains("SETCORE_OK")), "{out:?}");
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
    }

    #[test]
    fn set_core_on_the_server_warns_and_does_nothing() {
        let mut d = Document::new_place();
        let sss = d.find_child(d.dom.root_ref(), "ServerScriptService").unwrap();
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_property(
                "Source",
                r#"
                    local sg = game:GetService("StarterGui")
                    sg:SetCore("TopbarEnabled", false)
                    assert(sg:GetCore("TopbarEnabled") == true)
                    assert(sg:GetCoreGuiEnabled(Enum.CoreGuiType.Chat) == false)
                    sg:SetCoreGuiEnabled(Enum.CoreGuiType.Chat, false)
                    print("SETCORE_SRV_OK")
                "#
                .to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Play));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        for _ in 0..3 {
            rt.step(1.0 / 60.0);
        }
        let w = rt.leave();
        assert!(!w.topbar_off, "a server SetCore changed the top bar switch");
        let out = w.output;
        assert!(out.iter().any(|(_, l)| l.contains("SETCORE_SRV_OK")), "{out:?}");
        assert!(
            out.iter().any(|(l, m)| *l == Level::Warn
                && m.contains("StarterGui:SetCore must be called from a local script.")),
            "{out:?}"
        );
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
    }

    #[test]
    fn server_measures_no_text() {
        let mut d = Document::new_place();
        let sss = d.find_child(d.dom.root_ref(), "ServerScriptService").unwrap();
        let _label = d
            .dom
            .insert(
                sss,
                InstanceBuilder::new("TextLabel")
                    .with_name("Lbl")
                    .with_property("Text", Variant::String("Hello".into()))
                    .with_property("TextSize", Variant::Float32(24.0)),
            );
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_property(
                "Source",
                r#"
                    local label = script.Parent:WaitForChild("Lbl")
                    assert(label.TextBounds == Vector2.zero, tostring(label.TextBounds))
                    assert(label.TextFits == false)
                    print("TB_SRV_OK")
                "#
                .to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Play));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        for _ in 0..3 {
            rt.step(1.0 / 60.0);
        }
        let w = rt.leave();
        let out = w.output;
        assert!(out.iter().any(|(_, l)| l.contains("TB_SRV_OK")), "{out:?}");
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
    }

    #[test]
    fn user_input_service_bar_sizes_are_vectors() {
        // LuaApp's ViewportManager indexes StatusBarSize.Y (and
        // BottomBarSize.Y, RightBarSize.X) during mount. These props are
        // RobloxScriptSecurity with no stub default: without device_prop
        // they read nil and the mount dies on `.Y`.
        let mut d = Document::new_place();
        let sss = d.find_child(d.dom.root_ref(), "ServerScriptService").unwrap();
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_property(
                "Source",
                r#"
                    local uis = game:GetService("UserInputService")
                    assert(uis.StatusBarSize == Vector2.zero, tostring(uis.StatusBarSize))
                    assert(uis.StatusBarSize.Y == 0)
                    assert(uis.BottomBarSize == Vector2.zero, tostring(uis.BottomBarSize))
                    assert(uis.RightBarSize == Vector2.zero, tostring(uis.RightBarSize))
                    assert(uis.NavBarSize == Vector2.zero, tostring(uis.NavBarSize))
                    assert(uis.OnScreenKeyboardAnimationDuration == 0)
                    assert(uis.LegacyInputEventsEnabled == true)
                    assert(uis.OverrideMouseIconBehavior == Enum.OverrideMouseIconBehavior.None)
                    local ok, err = pcall(function() uis.LegacyInputEventsEnabled = false end)
                    if ok then
                        assert(uis.LegacyInputEventsEnabled == false)
                    else
                        assert(string.find(tostring(err), "read only", 1, true), tostring(err))
                    end
                    assert(type(game:GetService("GuiService"):GetUIScaleOptions()) == "table")
                    assert(uis:CreateVirtualInputForPluginGuiId("plugin") ~= nil)
                    -- RefreshScrollingFrame passes StatusBarTapped to an
                    -- ExternalEventConnection that Connects in didMount;
                    -- nil there breaks the Home feed's mount.
                    assert(uis.StatusBarTapped ~= nil, "StatusBarTapped")
                    assert(uis.StatusBarTapped:Connect(function() end) ~= nil)
                    assert(uis.TouchDrag ~= nil)
                    print("UIS_BARS_OK")
                "#
                .to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Play));
        rt.bind_globals().unwrap();
        // The bar sizes are RobloxScript-security reads (LuaApp's
        // ViewportManager, a CoreScript, reads them): run at CORE.
        security::with_main_identity(&rt.lua, security::CORE, || {
            rt.run_script(s);
            for _ in 0..3 {
                rt.step(1.0 / 60.0);
            }
        });
        let w = rt.leave();
        let out = w.output;
        assert!(out.iter().any(|(_, l)| l.contains("UIS_BARS_OK")), "{out:?}");
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
    }

    #[test]
    fn set_local_player_info_updates_local_player() {
        // LuaApp's setToLocalPlayer (after app-launch-info)
        // calls Players:SetLocalPlayerInfo; it used to be a
        // none() stub, so the server's identity never landed
        // on LocalPlayer.
        let mut d = Document::new_place();
        let sss = d.find_child(d.dom.root_ref(), "ServerScriptService").unwrap();
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_property(
                "Source",
                r#"
                    local players = game:GetService("Players")
                    local p = Instance.new("Player")
                    p.Parent = players
                    players:SetLocalPlayerInfo(424242, "BuilderBob", "Bob", Enum.MembershipType.Premium, false)
                    assert(p.UserId == 424242, tostring(p.UserId))
                    assert(p.Name == "BuilderBob", p.Name)
                    assert(p.DisplayName == "Bob", tostring(p.DisplayName))
                    assert(p.MembershipType == Enum.MembershipType.Premium, tostring(p.MembershipType))
                    print("SLPI_OK")
                "#
                .to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Play));
        rt.bind_globals().unwrap();
        // Instance.new("Player") wants WritePlayer and SetLocalPlayerInfo
        // is a RobloxScript member: LuaApp calls it as a CoreScript.
        security::with_main_identity(&rt.lua, security::CORE, || {
            rt.run_script(s);
            for _ in 0..3 {
                rt.step(1.0 / 60.0);
            }
        });
        let w = rt.leave();
        let out = w.output;
        assert!(out.iter().any(|(_, l)| l.contains("SLPI_OK")), "{out:?}");
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
    }

    #[test]
    fn topbar_inset_safe_insets_and_set_core_topbar_enabled() {
        let mut d = Document::new_place();
        let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
        let p = d.dom.insert(players, InstanceBuilder::new("Player").with_name("Local"));
        let pg = d.dom.insert(p, InstanceBuilder::new("PlayerGui").with_name("PlayerGui"));
        let sg = d.dom.insert(
            pg,
            InstanceBuilder::new("ScreenGui")
                .with_name("TopbarGui")
                .with_property("ScreenInsets", Variant::Enum(rbx_dom_weak::types::Enum::from_u32(3))),
        );
        let s = d.dom.insert(
            pg,
            InstanceBuilder::new("LocalScript").with_property(
                "Source",
                r#"
                    local gs = game:GetService("GuiService")
                    local sg = game:GetService("StarterGui")
                    local gui = script.Parent.TopbarGui
                    local changed = 0
                    gs:GetPropertyChangedSignal("TopbarInset"):Connect(function() changed += 1 end)
                    local r1 = gs.TopbarInset
                    assert(r1.Min.X == 128 and r1.Height == 58 and r1.Max.X == 1000, tostring(r1))
                    local area = gs:GetInsetArea(Enum.ScreenInsets.TopbarSafeInsets)
                    assert(area.Min.X == 128 and area.Min.Y == -58 and area.Max.Y == 0, tostring(area))
                    assert(gui.AbsolutePosition.X == 128 and gui.AbsolutePosition.Y == -58, tostring(gui.AbsolutePosition))
                    assert(gui.AbsoluteSize.X == 872 and gui.AbsoluteSize.Y == 58, tostring(gui.AbsoluteSize))
                    assert(sg:GetCore("TopbarEnabled") == true)
                    sg:SetCore("TopbarEnabled", false)
                    assert(sg:GetCore("TopbarEnabled") == false)
                    task.wait()
                    sg:SetCoreGuiEnabled(Enum.CoreGuiType.Chat, false)
                    task.wait()
                    local r2 = gs.TopbarInset
                    assert(r2.Min.X == 72 and r2.Height == 58 and changed >= 1, tostring(r2) .. " ch=" .. tostring(changed))
                    print("TOPBAR", r1.Min.X, r2.Min.X, changed)
                "#
                .to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Play);
        w.side = Side::Client;
        w.input.view_size = [1000.0, 600.0];
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script(s);
        for _ in 0..5 {
            rt.step(1.0 / 60.0);
        }
        let w = rt.leave();
        let _ = sg;
        assert!(w.topbar_off, "TopbarEnabled=false reflected in World::topbar_off");
        let out = w.output;
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert!(out.iter().any(|(_, s)| s.starts_with("TOPBAR 128 72")), "{out:?}");
    }

    #[test]
    fn get_last_input_type_defaults_to_device_kind() {
        let out = run(|_| {}, r#"
            local uis = game:GetService("UserInputService")
            print("UIT", tostring(uis:GetLastInputType()))
        "#);
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "UIT"), "Enum.UserInputType.Keyboard", "{out:?}");
    }

    #[test]
    fn collection_service_only_indexes_live_datamodel_members() {
        let out = run(|_| {}, r#"
            local tags = game:GetService("CollectionService")
            local folder = Instance.new("Folder")
            local part = Instance.new("Part", folder)
            assert(#tags:GetTagged("LifecycleProbe") == 0)
            part:AddTag("LifecycleProbe")
            assert(#tags:GetTagged("LifecycleProbe") == 0)
            folder.Parent = workspace
            assert(tags:GetTagged("LifecycleProbe")[1] == part)
            folder.Parent = nil
            assert(#tags:GetTagged("LifecycleProbe") == 0)
            assert(part:HasTag("LifecycleProbe"))
            folder.Parent = workspace
            assert(#tags:GetTagged("LifecycleProbe") == 1)
            folder:Destroy()
            assert(#tags:GetTagged("LifecycleProbe") == 0)
        "#);
        assert!(out.iter().all(|(level, _)| *level != Level::Error), "{out:?}");
    }

    #[test]
    fn hsv_extrapolation_and_packed_part_color_match_studio() {
        let out = run(|_| {}, r#"
            local part = Instance.new("Part", workspace)
            local function close(a, b)
                return math.abs(a.R - b.R) < 1e-5
                    and math.abs(a.G - b.G) < 1e-5
                    and math.abs(a.B - b.B) < 1e-5
            end
            assert(close(Color3.fromHSV(1, 1, 1), Color3.new(1, 0, 0)))
            assert(close(Color3.fromHSV(-0.25, 1, 1), Color3.new()))
            local c = Color3.fromHSV(2, 3, 4)
            assert(close(c, Color3.new(4, -8, -80)))
            part.Color = c
            assert(close(part.Color, Color3.fromRGB(252, 8, 80)))
            part.Color = Color3.fromHSV(0.8, 0.6, 0.9)
            assert(close(part.Color, Color3.fromRGB(201, 91, 229)))
            part.Color = Color3.fromHSV(66, 70, 248)
            assert(close(part.Color, Color3.fromRGB(8, 216, 128)))
        "#);
        assert!(out.iter().all(|(level, _)| *level != Level::Error), "{out:?}");
    }

    #[test]
    fn legacy_collision_groups_warn_once_and_apply_changes() {
        let out = run(|_| {}, r#"
            local physics = game:GetService("PhysicsService")
            local part = Instance.new("Part", workspace)
            local first = physics:CreateCollisionGroup("LegacyFirst")
            local second = physics:CreateCollisionGroup("LegacySecond")
            assert(type(first) == "number" and first == physics:GetCollisionGroupId("LegacyFirst"))
            assert(second == first + 1 and second == physics:GetCollisionGroupId("LegacySecond"))
            assert(physics:RegisterCollisionGroup("Modern") == nil)
            assert(physics:GetCollisionGroupName(first) == "LegacyFirst")
            assert(physics:GetCollisionGroupName(second) == "LegacySecond")
            physics:SetPartCollisionGroup(part, "LegacyFirst")
            physics:SetPartCollisionGroup(part, "LegacySecond")
            assert(physics:IsCollisionGroupRegistered("LegacyFirst"))
            assert(part.CollisionGroup == "LegacySecond")
        "#);
        assert!(out.iter().all(|(level, _)| *level != Level::Error), "{out:?}");
        for warning in [
            "CreateCollisionGroup is deprecated, please use RegisterCollisionGroup instead.",
            "SetPartCollisionGroup is deprecated, please use BasePart.CollisionGroup instead.",
            "GetCollisionGroupName is deprecated.",
        ] {
            assert_eq!(
                out.iter()
                    .filter(|(level, msg)| *level == Level::Warn && msg.starts_with(warning))
                    .count(),
                1,
                "{out:?}"
            );
        }
    }

    #[test]
    fn can_collide_with_and_team_get_players_and_sparse_cg_ids() {
        let out = run(|d| {
            let root = d.dom.root_ref();
            let teams = d.find_child(root, "Teams").unwrap_or_else(|| {
                d.dom.insert(root, InstanceBuilder::new("Teams").with_name("Teams"))
            });
            let players = d.find_child(root, "Players").unwrap_or_else(|| {
                d.dom.insert(root, InstanceBuilder::new("Players").with_name("Players"))
            });
            let red = d.dom.insert(teams, InstanceBuilder::new("Team").with_name("Red"));
            d.dom.insert(
                players,
                InstanceBuilder::new("Player")
                    .with_name("P1")
                    .with_property("Neutral", false)
                    .with_property("Team", red),
            );
            d.dom.insert(
                players,
                InstanceBuilder::new("Player")
                    .with_name("P2")
                    .with_property("Neutral", true)
                    .with_property("Team", red),
            );
        }, r#"
            local physics = game:GetService("PhysicsService")
            local teams = game:GetService("Teams")
            local players = game:GetService("Players")

            -- BasePart:CanCollideWith respects CanCollide, CollisionGroups, NoCollisionConstraint,
            -- and errors on non-BasePart arguments.
            local a = Instance.new("Part", workspace)
            local b = Instance.new("Part", workspace)
            assert(a:CanCollideWith(b) == true)
            local ok = pcall(function() a:CanCollideWith(workspace) end)
            assert(not ok, "CanCollideWith must reject non-BasePart")

            b.CanCollide = false
            assert(a:CanCollideWith(b) == false)
            b.CanCollide = true
            assert(a:CanCollideWith(b) == true)

            physics:RegisterCollisionGroup("Humans")
            physics:RegisterCollisionGroup("Barrier")
            physics:CollisionGroupSetCollidable("Humans", "Barrier", false)
            a.CollisionGroup = "Humans"
            b.CollisionGroup = "Barrier"
            assert(a:CanCollideWith(b) == false)
            b.CollisionGroup = "Default"
            assert(a:CanCollideWith(b) == true)

            local ncc = Instance.new("NoCollisionConstraint")
            ncc.Part0 = a
            ncc.Part1 = b
            ncc.Parent = a
            assert(a:CanCollideWith(b) == false)
            ncc.Enabled = false
            assert(a:CanCollideWith(b) == true)

            -- Team:GetPlayers filters out Neutral players (even when Team ref is set in DOM).
            local red = teams:FindFirstChild("Red")
            local p1 = players:FindFirstChild("P1")
            local p2 = players:FindFirstChild("P2")
            assert(red and p1 and p2)
            local list = red:GetPlayers()
            assert(#list == 1 and list[1] == p1, "Neutral player must not appear in Team:GetPlayers()")
            p1.Neutral = true
            assert(#red:GetPlayers() == 0, "Setting Neutral=true must remove player from Team:GetPlayers()")
            p2.Team = red
            local list2 = red:GetPlayers()
            assert(#list2 == 1 and list2[1] == p2, "Setting Team must clear Neutral and include player")

            -- Sparse collision group IDs after unregistering an earlier group.
            physics:UnregisterCollisionGroup("Humans")
            local bid = physics:GetCollisionGroupId("Barrier")
            assert(physics:GetCollisionGroupName(bid) == "Barrier")
            local found_barrier = false
            for _, g in ipairs(physics:GetCollisionGroups()) do
                if g.name == "Barrier" then
                    assert(g.id == bid, "list id must match sparse slot id")
                    found_barrier = true
                end
            end
            assert(found_barrier)
            local found_reg = false
            for _, g in ipairs(physics:GetRegisteredCollisionGroups()) do
                if g.name == "Barrier" then found_reg = true end
            end
            assert(found_reg)
        "#);
        assert!(out.iter().all(|(level, _)| *level != Level::Error), "{out:?}");
    }

    #[test]
    fn get_humanoid_description_populates_clothing_and_accessories() {
        let mut d = Document::empty();
        let root = d.dom.root_ref();
        let sss = d.dom.insert(root, InstanceBuilder::new("ServerScriptService").with_name("ServerScriptService"));
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_name("S").with_property(
                "Source",
                r#"
                local Players = game:GetService("Players")
                local desc = Players:GetHumanoidDescriptionFromUserId(42)
                print("DESC", desc.Shirt, desc.Pants, desc.Face, desc.HatAccessory, desc.ShouldersAccessory, desc.BackAccessory)
                local c = desc:Clone()
                print("CLONE", c.Shirt, c.HatAccessory, c.BackAccessory)
                "#.to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Play);
        w.avatar = Some(crate::avatar::AvatarLook {
            user_id: 42,
            r15: true,
            colors: crate::rig::BodyColors::default(),
            scales: crate::rig::Scales::default(),
            proportion: 0.0,
            body_type: 0.0,
            shirt: None,
            pants: None,
            tshirt: None,
            face: None,
            shirt_id: Some(1001),
            pants_id: Some(1002),
            tshirt_id: None,
            face_id: Some(1003),
            head_id: None,
            body_part_ids: Vec::new(),
            accessory_ids: vec![
                ("Hat".into(), 2001),
                ("Hat".into(), 2002),
                ("ShoulderAccessory".into(), 2003),
                ("BackAccessory".into(), 2004),
            ],
            accessories: Vec::new(),
            body_parts: Vec::new(),
            head: None,
            animations: Vec::new(),
            emotes: Vec::new(),
            skipped: Vec::new(),
        });
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script(s);
        let out = rt.leave().output;
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "DESC"), "1001 1002 1003 2001,2002 2003 2004", "{out:?}");
        assert_eq!(line(&out, "CLONE"), "1001 2001,2002 2004", "{out:?}");
    }

    #[test]
    fn failed_animation_load_warns_with_sanitized_id() {
        let out = run(|_| {}, r#"
            local m = Instance.new("Model", workspace)
            local h = Instance.new("Humanoid", m)
            local animator = Instance.new("Animator", h)
            local anim = Instance.new("Animation")
            anim.AnimationId = "invalid://missing-clip"
            animator:LoadAnimation(anim)
        "#);
        assert!(
            out.iter().any(|(l, s)| *l == Level::Warn && s.contains("Failed to load animation - sanitized ID: invalid://missing-clip")),
            "{out:?}"
        );
    }

    #[test]
    fn part_velocity_includes_angular_lever_arm() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let part = d.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Corner")
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(10.0, 2.0, 0.0),
                    rbx_types::Matrix3::identity(),
                ))),
        );
        let sss = d.find_child(d.dom.root_ref(), "ServerScriptService").unwrap();
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script")
                .with_name("Probe")
                .with_property(
                    "Source",
                    r#"
                    local p = workspace:WaitForChild("Corner")
                    local v, av = p.Velocity, p.AssemblyLinearVelocity
                    print(string.format("VEL %.2f %.2f %.2f | %.2f %.2f %.2f", v.X, v.Y, v.Z, av.X, av.Y, av.Z))
                    "#
                    .to_string(),
                ),
        );
        let doc_id = d.id;
        let mut w = World::new(d, RunMode::Run);
        w.velocities.insert(part, Vec3::new(1.0, 2.0, 3.0));
        let mut stats = rustudio_physics::physics::live::Stats::default();
        // spin = (0, 0, 2) rad/s about COM (0, 2, 0), part at (10, 2, 0) => spin x r = (0, 20, 0)
        stats.spin.insert(part, (Vec3::new(0.0, 0.0, 2.0), Vec3::new(0.0, 2.0, 0.0)));
        rustudio_physics::physics::live::publish(doc_id, stats);
        let rt = Runtime::new().unwrap();
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script(s);
        rt.step(1.0 / 60.0);
        let out = rt.leave().output;
        rustudio_physics::physics::live::publish(doc_id, Default::default());
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "VEL"), "1.00 22.00 3.00 | 1.00 2.00 3.00", "{out:?}");
    }

    #[test]
    fn get_player_by_user_id_coerces_numeric_strings() {
        let out = run(
            |d| {
                let players = d.find_child(d.dom.root_ref(), "Players").unwrap();
                d.dom.insert(
                    players,
                    InstanceBuilder::new("Player")
                        .with_name("Alice")
                        .with_property("UserId", 111067068i64),
                );
            },
            r#"
            local Players = game:GetService("Players")
            local p1 = Players:GetPlayerByUserId(111067068)
            local p2 = Players:GetPlayerByUserId("111067068")
            local p3 = Players:GetPlayerByUserId("not-a-number")
            print("RES", p1 and p1.Name, p2 and p2.Name, tostring(p3))
            "#,
        );
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "RES"), "Alice Alice nil", "{out:?}");
    }

    #[test]
    fn collection_service_get_tagged_excludes_non_datamodel() {
        let out = run(
            |_| {},
            r#"
            local CS = game:GetService("CollectionService")
            local p = Instance.new("Part")
            CS:AddTag(p, "Coin")
            local n0 = #CS:GetTagged("Coin")
            p.Parent = workspace
            local n1 = #CS:GetTagged("Coin")
            p.Parent = nil
            local n2 = #CS:GetTagged("Coin")
            p.Parent = workspace
            local n3 = #CS:GetTagged("Coin")
            p:Destroy()
            local n4 = #CS:GetTagged("Coin")
            print("COUNTS", n0, n1, n2, n3, n4)
            "#,
        );
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "COUNTS"), "0 1 0 1 0", "{out:?}");
    }

    /// ScriptContext.Error's third argument is the script that erred — the
    /// one the error's "Full.Name:line:" prefix names (an engine error with
    /// no prefix: the innermost frame's) — so a game's error reporter can
    /// call `script:GetFullName()`; it was always nil (the walk down the
    /// name went by class).
    #[test]
    fn script_context_error_passes_the_script() {
        let out = run(
            |d| {
                let rs = d.find_child(d.dom.root_ref(), "ReplicatedStorage").unwrap();
                d.dom.insert(
                    rs,
                    InstanceBuilder::new("ModuleScript")
                        .with_name("Mod")
                        .with_property("Source", "local M = {}\nfunction M.go() error('boom mod') end\nreturn M"),
                );
            },
            r#"
            game:GetService("ScriptContext").Error:Connect(function(m, t, s)
                print("SCE_" .. (m:match("boom %w+") or "nil index") .. " " .. typeof(s) .. " " .. (typeof(s) == "Instance" and s:GetFullName() or "-") .. " | " .. t:gsub("\n", "/"))
            end)
            task.spawn(function() error("boom main") end)
            task.spawn(function() require(game.ReplicatedStorage.Mod).go() end)
            task.spawn(function() local x = nil; x:GetFullName() end)
            "#,
        );
        assert_eq!(line(&out, "SCE_boom main"), "Instance ServerScriptService.T | ServerScriptService.T, line 5/");
        assert_eq!(
            line(&out, "SCE_boom mod"),
            "Instance ReplicatedStorage.Mod | ReplicatedStorage.Mod, line 2 - function go/ServerScriptService.T, line 6/"
        );
        assert_eq!(line(&out, "SCE_nil index"), "Instance ServerScriptService.T | ServerScriptService.T, line 7/");
    }

    #[test]
    fn require_module_error_prints_stack_trace() {
        let out = run(
            |d| {
                let rs = d.find_child(d.dom.root_ref(), "ReplicatedStorage").unwrap();
                d.dom.insert(
                    rs,
                    InstanceBuilder::new("ModuleScript")
                        .with_name("Inner")
                        .with_property("Source", "local x = 1\nerror('boom inner')\nreturn x"),
                );
                d.dom.insert(
                    rs,
                    InstanceBuilder::new("ModuleScript")
                        .with_name("Outer")
                        .with_property("Source", "local i = require(script.Parent.Inner)\nreturn i"),
                );
            },
            r#"
            require(game.ReplicatedStorage.Outer)
            "#,
        );
        let texts: Vec<&str> = out.iter().map(|(_, s)| s.as_str()).collect();
        assert!(
            texts.iter().any(|s| s.contains("Script 'ReplicatedStorage.Inner', Line 2")),
            "missing inner module stack frame: {texts:?}"
        );
        assert!(
            texts.iter().any(|s| s.contains("Script 'ReplicatedStorage.Outer', Line 1")),
            "missing outer module stack frame: {texts:?}"
        );
    }

    #[test]
    fn remote_event_queues_invocations_before_connect_and_flushes_fifo() {
        let mut d = Document::new_place();
        let rs = d.find_child(d.dom.root_ref(), "ReplicatedStorage").unwrap();
        let reliable = d.dom.insert(
            rs,
            InstanceBuilder::new("RemoteEvent").with_name("Reliable"),
        );
        let unreliable = d.dom.insert(
            rs,
            InstanceBuilder::new("UnreliableRemoteEvent").with_name("Unreliable"),
        );
        let cap_re = d.dom.insert(
            rs,
            InstanceBuilder::new("RemoteEvent").with_name("Capped"),
        );
        let script = d.dom.insert(
            rs,
            InstanceBuilder::new("LocalScript")
                .with_name("Client")
                .with_property(
                    "Source",
                    r#"
                    local RS = game:GetService("ReplicatedStorage")
                    local reliable = RS.Reliable
                    local unreliable = RS.Unreliable
                    local capped = RS.Capped

                    local log = {}
                    reliable.OnClientEvent:Once(function(v)
                        table.insert(log, "once:" .. tostring(v))
                    end)
                    task.spawn(function()
                        local v = reliable.OnClientEvent:Wait()
                        table.insert(log, "wait:" .. tostring(v))
                    end)
                    local c1
                    c1 = reliable.OnClientEvent:Connect(function(v)
                        table.insert(log, "c1:" .. tostring(v))
                        assert(c1 ~= nil, "connection handle should be assigned before callback")
                    end)
                    reliable.OnClientEvent:Connect(function(v)
                        table.insert(log, "c2:" .. tostring(v))
                    end)

                    local uCount = 0
                    unreliable.OnClientEvent:Connect(function()
                        uCount += 1
                    end)

                    local capCount = 0
                    capped.OnClientEvent:Connect(function()
                        capCount += 1
                    end)

                    task.wait(0.05)
                    print("LOG", table.concat(log, ","))
                    print("UNRELIABLE", uCount)
                    print("CAPPED", capCount)
                    "#,
                ),
        );

        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Play);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();

        let nomap = |_: Ref| None;
        // Deliver 4 invocations to reliable before any listener connects.
        for n in 1..=4 {
            rt.deliver_event(reliable, "OnClientEvent", None, &[Xfer::Num(n as f64)], &nomap);
        }
        // UnreliableRemoteEvent must drop pre-connect invocations.
        rt.deliver_event(unreliable, "OnClientEvent", None, &[Xfer::Num(99.0)], &nomap);
        // Overflow queue past REMOTE_QUEUE_LIMIT (256) to check cap + single warning.
        for n in 0..(REMOTE_QUEUE_LIMIT + 10) {
            rt.deliver_event(cap_re, "OnClientEvent", None, &[Xfer::Num(n as f64)], &nomap);
        }

        rt.run_script(script);
        rt.dispatch();
        // Now deliver a live 5th invocation; both c1 and c2 should see it.
        rt.deliver_event(reliable, "OnClientEvent", None, &[Xfer::Num(5.0)], &nomap);
        rt.dispatch();
        for _ in 0..10 {
            rt.step(1.0 / 60.0);
        }
        let out = rt.leave().output;
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(
            line(&out, "LOG"),
            "once:1,wait:2,c1:3,c1:4,c1:5,c2:5",
            "{out:?}"
        );
        assert_eq!(line(&out, "UNRELIABLE"), "0", "{out:?}");
        assert_eq!(line(&out, "CAPPED"), REMOTE_QUEUE_LIMIT.to_string(), "{out:?}");
        let warns: Vec<&str> = out
            .iter()
            .filter(|(l, _)| *l == Level::Warn)
            .map(|(_, s)| s.as_str())
            .collect();
        assert_eq!(warns.len(), 1, "expected exactly one overflow warning: {warns:?}");
        assert!(warns[0].contains("Remote event invocation queue exhausted"), "{warns:?}");
    }

    #[test]
    fn key_code_string_maps_symbols_and_letters() {
        let out = run(|_| {}, r#"
            local UIS = game:GetService("UserInputService")
            local cases = {
                { Enum.KeyCode.Slash, "/" },
                { Enum.KeyCode.BackSlash, "\\" },
                { Enum.KeyCode.Semicolon, ";" },
                { Enum.KeyCode.Quote, "'" },
                { Enum.KeyCode.Comma, "," },
                { Enum.KeyCode.Period, "." },
                { Enum.KeyCode.LeftBracket, "[" },
                { Enum.KeyCode.RightBracket, "]" },
                { Enum.KeyCode.Backquote, "`" },
                { Enum.KeyCode.Tilde, "~" },
                { Enum.KeyCode.Minus, "-" },
                { Enum.KeyCode.Equals, "=" },
                { Enum.KeyCode.A, "A" },
                { Enum.KeyCode.One, "1" },
                { Enum.KeyCode.KeypadPlus, "+" },
                { Enum.KeyCode.Escape, "" },
            }
            for _, c in cases do
                local got = UIS:GetStringForKeyCode(c[1])
                assert(got == c[2], c[1].Name .. " expected '" .. c[2] .. "' got '" .. tostring(got) .. "'")
            end
            print("OK")
        "#);
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "OK"), "", "{out:?}");
    }

    #[test]
    fn prop_ref_keeps_unparented_instance_alive() {
        let mut d = Document::empty();
        let root = d.dom.root_ref();
        d.dom.insert(root, InstanceBuilder::new("Workspace").with_name("Workspace"));
        let sss = d.dom.insert(root, InstanceBuilder::new("ServerScriptService").with_name("ServerScriptService"));
        let s1 = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_name("S1").with_property(
                "Source",
                r#"
                local btn = Instance.new("TextButton")
                btn.Name = "RefBtn"
                btn.Parent = workspace
                do
                    local sel = Instance.new("ImageLabel")
                    sel.Name = "VRSelector"
                    btn.SelectionImageObject = sel
                end
                "#.to_string(),
            ),
        );
        let s2 = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_name("S2").with_property(
                "Source",
                r#"
                local btn = workspace:FindFirstChild("RefBtn")
                local kept = btn and btn.SelectionImageObject
                assert(kept ~= nil and kept.Name == "VRSelector", "orphan ref collected")
                print("OK")
                "#.to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Play));
        rt.bind_globals().unwrap();
        rt.run_script(s1);
        rt.lua.gc_collect().unwrap();
        rt.lua.gc_collect().unwrap();
        rt.collect(&|_| false, 1000);
        rt.run_script(s2);
        let out = rt.leave().output;
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "OK"), "", "{out:?}");
    }

    /// Unparented instances a script keeps (templates in a table) don't hold
    /// up the collector: each pass, cut at its budget, starts where the last
    /// one stopped, so the unreachable ones behind them are freed in time.
    /// (Every pass started over at the same held instances and never got
    /// past them.)
    #[test]
    fn collector_passes_go_on_past_held_instances() {
        let mut d = Document::new_place();
        let sss = d.find_child(d.dom.root_ref(), "ServerScriptService").unwrap();
        let s = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_name("S").with_property(
                "Source",
                r#"
                _G.kept = {}
                for i = 1, 50 do
                    local f = Instance.new("Folder")
                    f.Name = "Held"
                    table.insert(_G.kept, f)
                end
                for i = 1, 5 do
                    Instance.new("Folder").Name = "Free"
                end
                "#
                .to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Play));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        rt.lua.gc_collect().unwrap();
        rt.lua.gc_collect().unwrap();
        for _ in 0..60 {
            rt.collect(&|_| false, 3);
        }
        // (the 50 held Folders are still watched; the 5 others were freed)
        let names: Vec<String> = {
            let w = rt.world_mut().unwrap();
            let d = w.d();
            w.orphans.iter().filter_map(|r| d.dom.get_by_ref(*r)).map(|i| i.name.clone()).collect()
        };
        assert_eq!(names.len(), 50, "{names:?}");
        assert!(names.iter().all(|n| n == "Held"), "{names:?}");
    }

    /// A detached rig / tool holds Ref properties onto its own parts (Weld
    /// Part0/Part1, ObjectValue.Value inside the model). Those internal edges
    /// are a cycle, not an external root: once Lua lets go of the model, the
    /// whole subtree collects. An attached holder's Ref still keeps it alive.
    #[test]
    fn collector_frees_detached_subtree_with_internal_ref_cycle() {
        let mut d = Document::new_place();
        let sss = d.find_child(d.dom.root_ref(), "ServerScriptService").unwrap();
        let s1 = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_name("S1").with_property(
                "Source",
                r#"
                local model = Instance.new("Model")
                model.Name = "Rig"
                local torso = Instance.new("Part")
                torso.Name = "Torso"
                torso.Parent = model
                local weld = Instance.new("Weld")
                weld.Name = "Grip"
                weld.Part0 = torso
                weld.Part1 = torso
                weld.Parent = torso
                local holder = Instance.new("ObjectValue")
                holder.Name = "Holder"
                holder.Parent = workspace
                _G.holder = holder
                model.Parent = workspace
                -- Internal cycle only: nothing outside Rig points at it.
                model.Parent = nil
                model, torso, weld = nil, nil, nil
                "#.to_string(),
            ),
        );
        let s2 = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_name("S2").with_property(
                "Source",
                r#"
                local model = Instance.new("Model")
                model.Name = "Rig2"
                local torso = Instance.new("Part")
                torso.Name = "Torso2"
                torso.Parent = model
                local obj = Instance.new("ObjectValue")
                obj.Value = torso
                obj.Parent = model
                _G.holder.Value = torso
                model, torso, obj = nil, nil, nil
                "#.to_string(),
            ),
        );
        let s3 = d.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_name("S3").with_property(
                "Source",
                "_G.holder.Value = nil".to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Play));
        rt.bind_globals().unwrap();
        rt.run_script(s1);
        rt.lua.gc_collect().unwrap();
        rt.lua.gc_collect().unwrap();
        let freed = rt.collect(&|_| false, 1000);
        assert_eq!(freed.len(), 3, "internal Ref cycle kept the rig alive: {freed:?}");

        // An attached ObjectValue in Workspace pointing into a second detached
        // rig is an external root: it keeps the rig; clearing Value frees it.
        rt.run_script(s2);
        rt.lua.gc_collect().unwrap();
        rt.lua.gc_collect().unwrap();
        let freed_kept = rt.collect(&|_| false, 1000);
        assert!(freed_kept.is_empty(), "external Ref from Workspace did not pin the target: {freed_kept:?}");
        rt.run_script(s3);
        rt.lua.gc_collect().unwrap();
        rt.lua.gc_collect().unwrap();
        let freed_after = rt.collect(&|_| false, 1000);
        assert_eq!(freed_after.len(), 3, "clearing external Ref did not release the rig: {freed_after:?}");
        let _ = rt.leave();
    }

    /// Live replication writes properties into the Document directly and calls
    /// `notify_prop`: a Ref written that way pins its detached target, and a
    /// later null / rebind releases it (even with no Changed listener).
    #[test]
    fn live_notify_prop_tracks_ref_edges_without_listeners() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let holder = d.dom.insert(ws, InstanceBuilder::new("ObjectValue").with_name("Holder"));
        let target = d.dom.insert(Ref::none(), InstanceBuilder::new("Part").with_name("StreamedOut"));
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Client));
        rt.bind_globals().unwrap();
        {
            let mut w = rt.world_mut().unwrap();
            let dm = w.dm();
            if let Some(i) = dm.dom.get_by_ref_mut(holder) {
                i.properties.insert(ustr("Value"), Variant::Ref(target));
            }
        }
        rt.notify_prop(holder, "Value");
        rt.note_orphan(target);
        assert!(rt.collect(&|_| false, 100).is_empty(), "live Ref write did not pin target");
        {
            let mut w = rt.world_mut().unwrap();
            let dm = w.dm();
            if let Some(i) = dm.dom.get_by_ref_mut(holder) {
                i.properties.insert(ustr("Value"), Variant::Ref(Ref::none()));
            }
        }
        rt.notify_prop(holder, "Value");
        assert_eq!(rt.collect(&|_| false, 100), vec![target], "live Ref clear did not release target");
        let _ = rt.leave();
    }

    #[test]
    fn scrolling_frame_canvas_position_clamps_on_write() {
        let mut d = Document::empty();
        let root = d.dom.root_ref();
        let sg = d.dom.insert(root, InstanceBuilder::new("ScreenGui").with_name("G"));
        let sf = d.dom.insert(
            sg,
            InstanceBuilder::new("ScrollingFrame")
                .with_name("S")
                .with_property("Size", Variant::UDim2(rbx_dom_weak::types::UDim2::new(
                    rbx_dom_weak::types::UDim::new(0.0, 200),
                    rbx_dom_weak::types::UDim::new(0.0, 100),
                )))
                .with_property("CanvasSize", Variant::UDim2(rbx_dom_weak::types::UDim2::new(
                    rbx_dom_weak::types::UDim::new(0.0, 0),
                    rbx_dom_weak::types::UDim::new(0.0, 150),
                ))),
        );
        let s = d.dom.insert(
            sg,
            InstanceBuilder::new("LocalScript").with_name("T").with_property(
                "Source",
                r#"
                local sf = game:FindFirstChild("S", true)
                sf.CanvasPosition = Vector2.new(50, 999)
                assert(sf.CanvasPosition == Vector2.new(0, 50), tostring(sf.CanvasPosition))
                sf.CanvasSize = UDim2.fromOffset(0, 60)
                sf.CanvasPosition = Vector2.new(0, 500)
                assert(sf.CanvasPosition == Vector2.new(0, 0), tostring(sf.CanvasPosition))
                print("OK")
                "#.to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Play);
        w.input.gui_layout.insert(
            sf,
            crate::gui::GuiBox {
                pos: [0.0, 0.0],
                size: [200.0, 100.0],
                rot: 0.0,
                text: None,
                text_fits: false,
                canvas: Some([200.0, 150.0]),
                window: Some([200.0, 100.0]),
                canvas_fit: Some(crate::gui::CanvasFit {
                    basis: [200.0, 100.0],
                    floor: [200.0, 100.0],
                    scale: 1.0,
                }),
            },
        );
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.run_script_as(s, security::CORE);
        let out = rt.leave().output;
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "OK"), "", "{out:?}");
    }

    #[test]
    fn stats_item_display_name_and_core_action_identity() {
        let mut d = Document::empty();
        let root = d.dom.root_ref();
        let stats = d.dom.insert(root, InstanceBuilder::new("Stats").with_name("Stats"));
        let perf = d.dom.insert(stats, InstanceBuilder::new("Folder").with_name("PerformanceStats"));
        d.dom.insert(perf, InstanceBuilder::new("StatsItem").with_name("Memory"));
        let s = d.dom.insert(
            root,
            InstanceBuilder::new("LocalScript").with_name("T").with_property(
                "Source",
                r#"
                local Stats = game:GetService("Stats")
                local CAS = game:GetService("ContextActionService")
                local mem = Stats.PerformanceStats.Memory
                assert(mem.DisplayName == "Memory", tostring(mem.DisplayName))
                local got = nil
                CAS:BindAction("CoreTestAction", function(_, st)
                    if st == Enum.UserInputState.Begin then
                        got = Stats:GetBrowserTrackerId()
                    end
                end, false, Enum.KeyCode.Period)
                __rs_input_event("Begin", "Keyboard", "Period", 0, 0, 0, 0, 0, false)
                assert(got == "0", "got=" .. tostring(got))
                print("OK")
                "#.to_string(),
            ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Play));
        rt.bind_globals().unwrap();
        rt.run_script_as(s, security::CORE);
        let out = rt.leave().output;
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
        assert_eq!(line(&out, "OK"), "", "{out:?}");
    }

    #[test]
    fn describe_error_preserves_multiline_validation_without_traceback() {
        let err = mlua::Error::RuntimeError(
            "ExpChat.mountClientApp:1705: Bad settings object passed to Chat:SetBubbleChatSettings:\n\
             [interface] bad value for Font:\n\
             (optional) EnumItem expected, got Font\n\
             stack traceback:\n\
             \t[C]: in function 'error'".into(),
        );
        let msg = describe_error(&err);
        assert!(msg.contains("Bad settings object passed to Chat:SetBubbleChatSettings:"), "{msg}");
        assert!(msg.contains("[interface] bad value for Font:"), "{msg}");
        assert!(msg.contains("EnumItem expected, got Font"), "{msg}");
        assert!(!msg.contains("stack traceback"), "{msg}");
    }

    #[test]
    fn client_mode_sets_budget_headroom_and_outside_budget_preserves_start() {
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(Document::new_place(), RunMode::Client));
        assert!(rt.lua.app_data_ref::<Budget>().is_some_and(|b| b.client_mode));
        if let Some(mut b) = rt.lua.app_data_mut::<Budget>() {
            b.start = Some(Instant::now() - Duration::from_secs(5));
        }
        outside_budget(&rt.lua, || std::thread::sleep(Duration::from_millis(25)));
        let elapsed = rt.lua.app_data_ref::<Budget>().and_then(|b| b.start).unwrap().elapsed();
        assert!(elapsed >= Duration::from_secs(4) && elapsed < Duration::from_secs(6), "{elapsed:?}");
        rt.leave();
        assert!(rt.lua.app_data_ref::<Budget>().is_some_and(|b| !b.client_mode));
    }

    #[test]
    fn gui_service_display_size_and_resolution_scale_reflect_host_metrics() {
        let prev_mm = crate::gui::viewport_mm();
        let prev_scale = crate::gui::resolution_scale();
        crate::gui::set_viewport_mm([72.0, 160.0]); // ~6.9" phone in portrait
        crate::gui::set_resolution_scale(3.0);

        let rt = Runtime::new().unwrap();
        let mut w = World::new(Document::new_place(), RunMode::Client);
        w.input.view_size = [412.0, 915.0];
        rt.enter(w);
        rt.bind_globals().unwrap();
        security::with_main_identity(&rt.lua, security::CORE, || {
            rt.lua.load(r#"
                local gs = game:GetService("GuiService")
                local uis = game:GetService("UserInputService")
                assert(gs:GetResolutionScale() == 3, "resolution scale")
                assert(gs.IsWindows == (uis:GetPlatform() == Enum.Platform.Windows), "IsWindows")
                assert(gs.ViewportDisplaySize == Enum.DisplaySize.Small, "phone should be Small, got " .. tostring(gs.ViewportDisplaySize))
            "#).exec()
        }).unwrap();
        rt.leave();

        crate::gui::set_viewport_mm([210.0, 297.0]); // ~14" tablet
        let rt2 = Runtime::new().unwrap();
        let mut w2 = World::new(Document::new_place(), RunMode::Client);
        w2.input.view_size = [800.0, 1130.0];
        rt2.enter(w2);
        rt2.bind_globals().unwrap();
        security::with_main_identity(&rt2.lua, security::CORE, || {
            rt2.lua.load(r#"
                local gs = game:GetService("GuiService")
                assert(gs.ViewportDisplaySize == Enum.DisplaySize.Large or gs.ViewportDisplaySize == Enum.DisplaySize.Medium)
            "#).exec()
        }).unwrap();
        rt2.leave();

        crate::gui::set_viewport_mm(prev_mm);
        crate::gui::set_resolution_scale(prev_scale);
    }

    #[test]
    fn core_ui_safe_insets_and_connect_parallel_and_bind_render_step() {
        let prev_insets = crate::gui::device_safe_insets();
        crate::gui::set_device_safe_insets([36.0, 0.0, 12.0, 16.0]);

        let rt = Runtime::new().unwrap();
        let mut doc = Document::new_place();
        let sg = doc.find_child(doc.dom.root_ref(), "StarterGui").unwrap();
        let _ = doc.dom.insert(sg, InstanceBuilder::new("ScreenGui").with_name("SafeGui"));
        let mut w = World::new(doc, RunMode::Client);
        w.input.view_size = [800.0, 400.0];
        rt.enter(w);
        rt.bind_globals().unwrap();
        rt.lua.load(r#"
            local gs = game:GetService("GuiService")
            local area = gs:GetInsetArea(Enum.ScreenInsets.CoreUISafeInsets)
            assert(area.Min.X == 36 and area.Min.Y == 0, "CoreUISafeInsets left/top")
            assert(area.Max.X == 788 and area.Max.Y == 400 - 16 - 58, "CoreUISafeInsets right/bottom")
            local none = gs:GetInsetArea(Enum.ScreenInsets.None)
            assert(none.Min.X == 0 and none.Max.X == 800, "None ignores device safe insets")

            local g = game:GetService("StarterGui"):WaitForChild("SafeGui")
            assert(g.AbsolutePosition.X == 36 and g.AbsolutePosition.Y == 0)
            assert(g.AbsoluteSize.X == 800 - 36 - 12 and g.AbsoluteSize.Y == 400 - 58 - 16)

            local rs = game:GetService("RunService")
            _G.__test_order = {}
            rs.RenderStepped:Connect(function() table.insert(_G.__test_order, "rs") end)
            rs:BindToRenderStep("first", Enum.RenderPriority.First.Value, function()
                table.insert(_G.__test_order, "bind")
            end)
        "#).exec().unwrap();
        let rs = {
            let w = world(&rt.lua).unwrap();
            w.d().find_child(w.d().dom.root_ref(), "RunService").unwrap()
        };
        rt.spawn_global("__rs_fire_render_steps", vec![Value::Number(1.0 / 60.0)]);
        rt.fire(rs, "RenderStepped", vec![Value::Number(1.0 / 60.0)]);
        rt.dispatch();
        rt.lua.load(r#"
            assert(#_G.__test_order == 2, "expected 2 render callbacks, got " .. #_G.__test_order)
            assert(_G.__test_order[1] == "bind" and _G.__test_order[2] == "rs", "BindToRenderStep must run before RenderStepped")

            local actor = Instance.new("Actor")
            actor.Parent = workspace
            local scr = Instance.new("LocalScript")
            scr.Parent = actor
            local env = setmetatable({ script = scr }, { __index = _G })
            local fn = setfenv(function()
                task.desynchronize()
                local ok, err = pcall(function()
                    game:GetService("RunService").Heartbeat:ConnectParallel(function() end)
                end)
                assert(not ok and tostring(err):find("not safe to call in parallel"), tostring(err))
                task.synchronize()
            end, env)
            fn()
        "#).exec().unwrap();
        rt.leave();
        crate::gui::set_device_safe_insets(prev_insets);
    }
}

/// Open `Runtime::dispatch` frames on this thread.
///
/// `dispatch` is re-entered from inside the handlers it runs (a fire that
/// dispatches again), so timing every entry counted the same wall time several
/// times: the capture showed 49.7 dispatches a frame with `dis_all` at 22.2 ms
/// while `rt_dispatch1` alone — one of its three callers — was 17.5 ms. Only
/// the outermost entry is timed; the count still adds up across all of them.
thread_local! {
    static DISPATCH_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Releases the dispatch depth however `dispatch` returns.
struct OutermostDispatch(bool);

impl Drop for OutermostDispatch {
    fn drop(&mut self) {
        DISPATCH_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

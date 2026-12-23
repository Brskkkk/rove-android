//! The open document: a Roblox DOM plus undo/redo, selection and the edit
//! operations every panel and tool goes through.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Cursor;

use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{Duration, Instant};

use glam::Vec3;
use rbx_dom_weak::types::{CFrame, Color3uint8, Enum, Ref, Variant, Vector3};
use rbx_dom_weak::{ustr, InstanceBuilder, Ustr, WeakDom};
use rbx_reflection::ClassTag;

use crate::mech;
use crate::math::Xform;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocKind {
    /// `.rbxl` / `.rbxlx`: the root is the DataModel.
    Place,
    /// `.rbxm` / `.rbxmx`: the root's children are the model's top-level items.
    Model,
}

#[derive(Debug, Clone)]
pub enum Change {
    Prop {
        r: Ref,
        name: Ustr,
        old: Option<Variant>,
        new: Option<Variant>,
    },
    Name {
        r: Ref,
        old: String,
        new: String,
    },
    Parent {
        r: Ref,
        old: Ref,
        new: Ref,
    },
    /// Forward: the instance lives in the DOM under `parent`.
    Create {
        r: Ref,
        parent: Ref,
    },
    /// Forward: the instance lives in limbo.
    Remove {
        r: Ref,
        parent: Ref,
    },
    /// A script moved an instance from outside the DataModel (`old`, none
    /// for a parentless one) into it (doc_history.rs): undo takes it out
    /// again, keeping it alive for the script.
    Enter {
        r: Ref,
        old: Ref,
        new: Ref,
    },
    /// A script destroyed the instance: the step has it, but nothing can
    /// bring it back (Studio's undo leaves Parent nil and locked).
    Destroy {
        r: Ref,
    },
}

/// One entry in a document's change journal.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mark {
    /// A property (or the Name) of an instance changed.
    Prop(Ref, Ustr),
    /// An instance was created, reparented, removed or destroyed: its whole
    /// subtree must be re-checked.
    Tree(Ref),
}

/// Who reads a journal (each keeps its own position).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reader {
    Scene = 0,
    Physics = 1,
    /// Script world queries (raycasts, region queries).
    Query = 2,
    /// A project folder's file write-back (src/project.rs).
    Project = 3,
    /// The client's own joints (crates/rustudio-physics/src/client_joints.rs).
    ClientJoints = 4,
    /// The SurfaceGuis / BillboardGuis under Workspace (crates/rustudio-engine/src/gui_input.rs).
    Gui = 5,
    /// The lights under Workspace (crates/rustudio-render/src/lighting.rs).
    Lights = 7,
    /// The client DataModel's anchored parts its LocalScripts move
    /// (crates/rustudio-physics/src/physics.rs follow_client).
    ClientPhysics = 8,
    /// ParticleEmitters, Beams and Trails under Workspace (crates/rustudio-render/src/effects.rs).
    Effects = 9,
    /// Outgoing Team Create edits.
    TeamCreate = 10,
    /// CollectionService's tag index (crates/rustudio-engine/src/runtime_ext.rs GetTagged).
    Tags = 11,
    /// Sounds, audio / video instances and Wires (crates/rustudio-engine/src/domains/media.rs).
    Media = 12,
    /// Motors and IKControls (crates/rustudio-engine/src/domains/anim.rs).
    Anim = 13,
    /// GUI boxes scripts listen to (runtime_ext::fire_layout_changes).
    Layout = 14,
    /// The studio solver's connector descriptions (physics_joints.rs studio_constraints).
    SolverJoints = 15,
    /// Parts inside drawn ViewportFrames (scene.rs `Scene::viewport_frames`).
    VfScene = 16,
    /// The edit-mode plugin runtime's view of edits made outside it
    /// (src/plugin_host/edit_sync.rs).
    Plugins = 17,
    /// The plugins' GUIs: dock widgets and CoreGui in the edit viewport
    /// (src/plugin_host/widgets_ui.rs).
    PluginGui = 18,
    /// The Highlights the editor's 3D view draws (src/viewport.rs).
    Highlights = 19,
    /// The Humanoids Play drives besides the player's (src/play_npc.rs).
    Npcs = 20,
    /// The Play worker's presentation document (rustudio-render/src/snapshot.rs).
    RenderSnapshot = 21,
    /// Animator bindings to joints and bones in a rig.
    AnimatorBindings = 22,
    /// Server-side anchored / AnimationController rigs posed from Motor6D.Transform.
    ServerJoints = 23,
    /// Edit-mode Sound preview playback and on-demand Sound loading
    /// (crates/rustudio-player/src/edit_audio.rs).
    EditAudio = 24,
    /// The Modal GuiButtons that free the game's mouse lock
    /// (crates/rustudio-engine/src/gui_modal.rs ModalIndex).
    Modal = 25,
    /// A joined player's character rig, including late joint endpoints.
    LiveCharacterRig = 26,
    /// Humanoid index for joined-client render-only remote smoothing.
    LiveRemotePresentation = 27,
    /// Replicated external rigid constraints presented with characters.
    LiveExternalAttachments = 28,
    Prompts = 29,
    /// WeldConstraints whose offset must be taken before the physics step
    /// (crates/rustudio-player/src/play.rs `activate_weld_offsets`).
    WeldActivation = 30,
    /// Dialog instances under Workspace (crates/rustudio-engine/src/runtime_ext.rs
    /// `GuiService:GetClosestDialogToPosition`).
    Dialogs = 31,
    /// Models whose rig-ness (`is_rig_model`) gates per-part presentation
    /// caches (live_physics_presentation / client_joints).
    LiveRig = 32,
}

const JOURNAL_READERS: usize = Reader::LiveRig as usize + 1;

/// What a reader gets back: everything changed (rebuild), or the new marks.
pub enum Marks {
    All,
    Some(Vec<Mark>),
}

/// Change journal: lets the scene and physics update only what changed.
struct Journal {
    /// Sequence number of `marks[0]`.
    base: u64,
    marks: Vec<Mark>,
    /// Spatial queries can be idle through many unrelated UI or script
    /// changes. Retain only marks the query cache consumes until its next
    /// read. None means its next read must rebuild.
    query: Option<Vec<Mark>>,
    /// Selector inputs can outlive the general journal between GUI steps.
    styles: Option<Vec<Mark>>,
    prompts: Option<Vec<Mark>>,
    tags: Option<Vec<Mark>>,
    /// Tree marks for `GuiService:GetClosestDialogToPosition` so per-frame
    /// CoreScript Heartbeat queries never walk the whole DataModel.
    dialogs: Option<Vec<Mark>>,
    /// Marks that can change whether a Model is a rig (`is_rig_model`):
    /// Tree changes, plus the `Anchored` flips that move a part into or out
    /// of the movable side of an assembly.
    live_rig: Option<Vec<Mark>>,
    /// Next sequence number each reader wants; None = hasn't read yet.
    read: [Option<u64>; JOURNAL_READERS],
    /// The joint graph's position (crates/rustudio-engine/src/domains/world_part.rs), read through
    /// `&self`: 0 = not reading, else the next sequence number + 1.
    graph_pos: std::sync::atomic::AtomicU64,
}

static NEXT_DOC_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct Command {
    pub label: String,
    pub changes: Vec<Change>,
    merge_key: Option<String>,
    at: Instant,
    /// Selection when the command was made; undo restores it.
    sel_before: Vec<Ref>,
    /// Selection right before it was undone; redo restores it.
    sel_after: Vec<Ref>,
    /// A ChangeHistoryService recording's display name (the editor shows it).
    display: Option<String>,
}

#[derive(Default)]
struct ChildBucket {
    first: Option<(u64, Ref)>,
    rest: BTreeMap<u64, Ref>,
}

impl ChildBucket {
    fn find(&self, mut allowed: impl FnMut(Ref) -> bool) -> Option<Ref> {
        let (_, first) = self.first?;
        if allowed(first) { Some(first) } else { self.rest.values().copied().find(|&r| allowed(r)) }
    }

    fn insert(&mut self, rank: u64, r: Ref) {
        if let Some((first, _)) = self.first {
            if first < rank {
                self.rest.insert(rank, r);
                return;
            }
            let (old_rank, old_ref) = self.first.unwrap();
            self.rest.insert(old_rank, old_ref);
        }
        self.first = Some((rank, r));
    }

    fn remove(&mut self, rank: u64) -> bool {
        if self.first.is_some_and(|(first, _)| first == rank) {
            self.first = self.rest.pop_first();
        } else {
            self.rest.remove(&rank);
        }
        self.first.is_none()
    }
}

#[derive(Default)]
struct ChildLookups {
    parents: FxHashMap<Ref, ChildLookup>,
    locations: FxHashMap<Ref, Ref>,
}

#[derive(Default)]
struct ChildLookup {
    next_rank: u64,
    entries: FxHashMap<Ref, (u64, String, Ustr)>,
    names: FxHashMap<String, ChildBucket>,
    classes: FxHashMap<Ustr, ChildBucket>,
    bases: FxHashMap<Ustr, ChildBucket>,
}

fn child_bases(class: Ustr, mut f: impl FnMut(Ustr)) {
    thread_local! {
        static BASES: RefCell<FxHashMap<Ustr, Vec<Ustr>>> = Default::default();
    }
    BASES.with(|bases| {
        let mut bases = bases.borrow_mut();
        for &base in bases.entry(class).or_insert_with(|| {
            if let Some(c) = db().classes.get(class.as_str()) {
                return std::iter::once(class)
                    .chain(db().superclasses_iter(c).filter(|c| c.name != class.as_str()).map(|c| ustr(c.name)))
                    .collect();
            }
            let mut out = vec![class];
            if let Some(api) = crate::api::get() {
                let mut cur = class.as_str();
                while let Some(base) = api.classes.get(cur).and_then(|c| c.superclass.as_deref()) {
                    out.push(ustr(base));
                    cur = base;
                }
            }
            out
        }).iter() {
            f(base);
        }
    });
}

impl ChildLookup {
    fn remove(&mut self, r: Ref) -> Option<u64> {
        fn remove<K: Eq + std::hash::Hash>(map: &mut FxHashMap<K, ChildBucket>, key: K, rank: u64) {
            if let std::collections::hash_map::Entry::Occupied(mut e) = map.entry(key) {
                if e.get_mut().remove(rank) { e.remove(); }
            }
        }
        let (rank, name, class) = self.entries.remove(&r)?;
        remove(&mut self.names, name, rank);
        remove(&mut self.classes, class, rank);
        child_bases(class, |base| remove(&mut self.bases, base, rank));
        Some(rank)
    }

    fn insert(&mut self, inst: &rbx_dom_weak::Instance, rank: Option<u64>) {
        let rank = rank.unwrap_or_else(|| {
            self.next_rank += 1;
            self.next_rank
        });
        let r = inst.referent();
        let class = inst.class;
        self.names.entry(inst.name.clone()).or_default().insert(rank, r);
        self.classes.entry(class).or_default().insert(rank, r);
        child_bases(class, |base| self.bases.entry(base).or_default().insert(rank, r));
        self.entries.insert(r, (rank, inst.name.clone(), class));
    }
}

impl ChildLookups {
    fn invalidate(&mut self, p: Ref) {
        if let Some(old) = self.parents.remove(&p) {
            for child in old.entries.keys() {
                if self.locations.get(child) == Some(&p) { self.locations.remove(child); }
            }
        }
    }

    fn update(&mut self, dom: &WeakDom, r: Ref, tree: bool) {
        let old = self.locations.get(&r).copied();
        let inst = dom.get_by_ref(r);
        if !tree {
            if let Some((parent, inst)) = old.zip(inst).filter(|(p, i)| *p == i.parent()) {
                if let Some(index) = self.parents.get_mut(&parent) {
                    if let Some((rank, name, _)) = index.entries.get_mut(&r) {
                        if *name != inst.name {
                            if let std::collections::hash_map::Entry::Occupied(mut e) = index.names.entry(std::mem::replace(name, inst.name.clone())) {
                                if e.get_mut().remove(*rank) { e.remove(); }
                            }
                            index.names.entry(inst.name.clone()).or_default().insert(*rank, r);
                        }
                    }
                }
                return;
            }
        }
        self.locations.remove(&r);
        let rank = old.and_then(|p| self.parents.get_mut(&p)?.remove(r));
        let Some(inst) = inst else {
            self.invalidate(r);
            return;
        };
        let p = inst.parent();
        let Some(index) = self.parents.get_mut(&p) else { return };
        let last = dom.get_by_ref(p).and_then(|i| i.children().last()) == Some(&r);
        let same = old == Some(p);
        if !same && !last {
            self.invalidate(p);
            return;
        }
        index.insert(inst, if same && !(tree && last) { rank } else { None });
        self.locations.insert(r, p);
    }
}

pub struct Document {
    pub dom: WeakDom,
    child_lookups: RwLock<ChildLookups>,
    /// Removed instances wait here so undo can bring them back with the same refs.
    limbo: WeakDom,
    pub kind: DocKind,
    pub path: Option<PathBuf>,
    pub title: String,
    /// The place on Roblox this document is (opened from Roblox, round 27):
    /// Ctrl+S saves a new version there, Play reports its ids.
    pub cloud: Option<rustudio_account::CloudOrigin>,
    undo: Vec<Command>,
    redo: Vec<Command>,
    /// Bumped on every change; the renderer and panels cache against it.
    pub revision: u64,
    saved_revision: u64,
    pub selection: Vec<Ref>,
    /// Unique per document (a play copy gets a new one).
    pub id: u64,
    /// Bumped when instances are added, moved, removed or renamed.
    pub tree_revision: u64,
    /// Bumped when tree structure or style-relevant properties (Name, Tags,
    /// Attributes, Selector, Priority, StyleSheet) change.
    pub style_revision: u64,
    /// **The instances a server sent us, and who we are to it** — the two facts
    /// network ownership turns on.
    ///
    /// A joined client's DataModel holds two kinds of instance: the ones that
    /// arrived through replication (the server's, and *it* owns their physics
    /// unless it says otherwise) and the ones this client's own scripts made
    /// (its own, and nobody else has them at all). Without the distinction a
    /// local solver has no way to tell a part it must not integrate from one it
    /// must, so it either simulates everything (parts falling that the server
    /// is holding still) or nothing (a client-created part frozen in the air).
    ///
    /// `replicated_peer` is that per-`Ref` half; `self_peer` is this session's
    /// own network scope — rove's `self.core.scope()`, the same id a
    /// `NetworkOwnerV3` names when the server hands an assembly to *us*.
    ///
    /// Empty on an edit document and on Play Solo's server, where every part is
    /// this process's own (see [`Document::is_local_physics`]).
    pub replicated_peer: rustc_hash::FxHashMap<Ref, u64>,
    /// Monotonic batch counter bumped once per `Live::apply` call so
    /// multi-part spawn writes share the same batch while later server-driven
    /// root movement stands out cleanly.
    pub replicated_batch: u64,
    /// Monotonic counter bumped on every server-replicated `BasePart.CFrame`
    /// `"set"` update (never bumped by local physics or client joint solvers).
    pub replicated_cframe_counter: u64,
    /// Latest `replicated_batch` that wrote `CFrame` via server `"set"` on each
    /// `BasePart` (covers both `0x83` script tweens and `0x85` physics).
    pub replicated_cframe_seq: rustc_hash::FxHashMap<Ref, u64>,
    /// Latest `replicated_cframe_counter` written specifically by a server
    /// datagram physics (`_physics_fields`) `CFrame` update on each `BasePart`.
    /// On live Roblox servers `0x85` physics only ever updates the assembly
    /// root, so this authoritatively identifies a custom rig's moving root.
    pub physics_cframe_seq: rustc_hash::FxHashMap<Ref, u64>,
    /// Client-local copies of streamed script templates, whose code may still
    /// arrive. This is script provenance only, not network ownership.
    pub live_template_scripts: rustc_hash::FxHashSet<Ref>,
    /// Code as received from this live session (or copied unchanged from it).
    /// Used only to prevent locally replaced bytes inheriting session trust.
    pub live_received_code: rustc_hash::FxHashMap<(Ref, Ustr), Variant>,
    /// The allocated server's certificate pin and bytecode range were checked.
    /// This is session provenance, not signature verification.
    pub pinned_session_code: bool,
    /// This client's own session scope (rove's `self.core.scope()`), once the
    /// join's globals have arrived.
    pub self_peer: Option<u64>,
    journal: Journal,
    /// ChangeHistoryService's state (doc_history.rs).
    history: history::History,
}

#[path = "doc_history.rs"]
mod history;
pub use history::{studio_step_name, FinishOp, HistoryEvent};

/// Who a joined document's parts belong to (see [`Document::owner`]).
///
/// A small snapshot taken once per frame, not a borrow of the document: the
/// readers (physics, the play session) walk it while holding `&mut Document`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner {
    /// This client's own session scope (rove's `self.core.scope()`); `None`
    /// until the join's globals have arrived, and until then nothing that came
    /// from the server is simulated here (ownership needs the id to say "ours").
    pub self_peer: Option<u64>,
    /// Assembly root of the authoritative LocalPlayer.Character, if known.
    pub local_character_root: Option<Ref>,
    /// Terrain's received server-local owner id, not a replication scope.
    pub server_owner: Option<u64>,
}

impl Owner {
    /// Whether `r` (in the assembly rooted at `root`) is simulated here.
    pub fn owns(&self, doc: &Document, r: Ref, root: Ref) -> bool {
        // Rule 2: this client's own scripts made it — no other machine has it,
        // so nothing will ever replicate its pose.
        if !doc.replicated_peer.contains_key(&r) && !doc.replicated_peer.contains_key(&root) {
            return true;
        }
        let Some(owner) = peer_of(doc.prop(root, "NetworkOwnerV3")) else { return false };
        if self.server_owner == Some(owner) { return false; }
        // Rove's Terrain comparison uses session-local owner ids, not instance
        // scopes. Apply that inference only to the authoritative LocalPlayer's
        // character root, never to arbitrary other players' assemblies.
        if self.local_character_root == Some(root) && self.server_owner.is_some() {
            return true;
        }
        self.self_peer == Some(owner)
    }
}

/// A `NetworkOwnerV3` property as the peer id it is, whatever width it arrived
/// in (rove writes it as a number; the bridge stores `Int64`, and a `$ref`-to-
/// Player spelling is read as that ref's own scope word).
pub fn peer_of(v: Option<Variant>) -> Option<u64> {
    match v? {
        Variant::Int64(n) => u64::try_from(n).ok().filter(|n| *n != 0),
        Variant::Int32(n) => u64::try_from(n).ok().filter(|n| *n != 0),
        Variant::Float64(n) => (n >= 1.0 && n.fract() == 0.0).then_some(n as u64),
        Variant::Float32(n) => (n >= 1.0 && n.fract() == 0.0).then_some(n as u64),
        _ => None,
    }
}

/// Studio's default for a property missing from a place file, where it
/// isn't the reflection database's: Lighting.Brightness reads 1 in Studio and
/// 1.981 from the database (round 21, terrain corpus place: its sun was twice
/// Studio's).
/// The Name a new instance of `class` gets: the name each class's
/// constructor gives it (Studio 0.748: the post effects pass
/// it to their shared base constructor Studio, e.g. Studio passes
/// "DepthOfField"; the rest by the same scan of creatable constructors),
/// else the class name. Team Create leaves Name out when it is this, and
/// `Instance.new` and Insert Object give it (a place saved from Studio
/// agrees: 1,069 of its 1,076 SpecialMeshes are "Mesh", so `part.Mesh`
/// finds the mesh a script made with `Instance.new("SpecialMesh")`).
/// Services stay as their class: RunService's real Name is "Run Service",
/// but `game.RunService` resolves by child name (runtime.rs `index_routed`
/// has no class fallback); `game["Run Service"]` finds it through
/// mech::service_class_for_name. The same table is in rustudio_net::model
/// (that crate can't depend on this one; src/live_sync.rs keeps the two
/// equal).
pub fn default_instance_name(class: &str) -> &str {
    match class {
        "BindableEvent" => "Event",
        "BindableFunction" => "Function",
        "WedgePart" => "Wedge",
        "CornerWedgePart" => "CornerWedge",
        "UnionOperation" => "Union",
        "BloomEffect" => "Bloom",
        "BlurEffect" => "Blur",
        "ColorCorrectionEffect" => "ColorCorrection",
        "ColorGradingEffect" => "ColorGrading",
        "DepthOfFieldEffect" => "DepthOfField",
        "SunRaysEffect" => "SunRays",
        "TouchTransmitter" => "TouchInterest",
        // Measured 2026-11-21: Instance.new(class).Name in Studio for every
        // creatable class (measured in Studio).
        "AnimationGraphDefinition" | "AnimationNodeDefinition" | "AnimationValueNodeDefinition" |
        "AnimationValueOutputDefinition" | "Annotation" | "AudioSearchParams" |
        "BubbleChatMessageProperties" | "CompositeValueCurve" | "CurveAnimation" |
        "DataStoreGetOptions" | "DataStoreIncrementOptions" | "DataStoreOptions" |
        "DataStoreSetOptions" | "EulerRotationCurve" | "ExperienceInviteOptions" | "FloatCurve" |
        "GetTextBoundsParams" | "HiddenSurfaceRemovalAsset" | "HumanoidController" | "MarkerCurve" |
        "PartOperationAsset" | "PluginAction" | "ReflectionMetadata" | "ReflectionMetadataCallbacks" |
        "ReflectionMetadataClass" | "ReflectionMetadataClasses" | "ReflectionMetadataEnum" |
        "ReflectionMetadataEnumItem" | "ReflectionMetadataEnums" | "ReflectionMetadataEvents" |
        "ReflectionMetadataFunctions" | "ReflectionMetadataMember" | "ReflectionMetadataProperties" |
        "ReflectionMetadataYieldFunctions" | "RotationCurve" | "StateMachineTransitionDefinition" |
        "TeleportOptions" | "TextChatMessageProperties" | "ValueCurve" | "Vector3Curve" |
        "VehicleController" | "VisualizationMode" | "VisualizationModeCategory" | "WorkspaceAnnotation" => "Instance",
        "BinaryStringValue" | "BoolValue" | "BrickColorValue" | "CFrameValue" | "Color3Value" |
        "IntValue" | "NumberValue" | "ObjectValue" | "RayValue" | "StringValue" | "Vector3Value" => "Value",
        "BlockMesh" | "FileMesh" | "SpecialMesh" => "Mesh",
        "Pants" | "Shirt" => "Clothing",
        "BodyColors" => "Body Colors",
        "GeneratedFolder" => "Folder",
        "IntersectOperation" => "Intersection",
        "NegateOperation" => "NegativePart",
        "NumberPose" => "Pose",
        "ShirtGraphic" => "Shirt Graphic",
        "TrussPart" => "Truss",
        _ => class,
    }
}

/// The attribute Studio leaves on Lighting once it has turned a place's
/// Technology into LightingStyle / PrioritizeLightingQuality (its unified
/// lighting migration); with it set, nothing is derived again.
pub const LIGHTING_MIGRATED_ATTRIBUTE: &str = "RBX_LightingTechnologyUnifiedMigration";

/// Lighting's LightingStyle (0 Realistic, 1 Soft) and
/// PrioritizeLightingQuality when the instance stores none. Already migrated
/// (LIGHTING_MIGRATED_ATTRIBUTE true, as every Team Create server's Lighting
/// is): the constructor's values, Realistic and true (0.744 Studio
/// stores 0 at and 1 at, the fields getters Studio and
/// Studio read). Not migrated (older files): Studio's migration from
/// Technology: Future → Realistic, true; ShadowMap → Soft, true; anything
/// else → Soft, false (measured too: MECHANICS.md "LightingStyle default").
pub fn lighting_style_default(inst: &rbx_dom_weak::Instance) -> (u32, bool) {
    let migrated = match inst.properties.get(&ustr("Attributes")) {
        Some(Variant::Attributes(a)) => matches!(a.get(LIGHTING_MIGRATED_ATTRIBUTE), Some(Variant::Bool(true))),
        _ => false,
    };
    if migrated {
        return (0, true);
    }
    let tech = match inst.properties.get(&ustr("Technology")) {
        Some(Variant::Enum(e)) => e.to_u32(),
        _ => crate::mech::TECHNOLOGY_SOFT[1],
    };
    (u32::from(crate::mech::TECHNOLOGY_SOFT.contains(&tech)), crate::mech::TECHNOLOGY_QUALITY.contains(&tech))
}

pub fn studio_default(class: &str, name: &str) -> Option<Variant> {
    if let Some(v) = constructor_default(class, name) {
        return Some(v);
    }
    match (class, name) {
        ("Lighting", "Brightness") => Some(Variant::Float32(crate::mech::LIGHTING_BRIGHTNESS_DEFAULT)),
        // Studio's UICorner default; the reflection database has none, and
        // files saved at the default leave it out (Place B's index UI).
        ("UICorner", "CornerRadius") => Some(Variant::UDim(rbx_dom_weak::types::UDim::new(0.0, 8))),
        // Every instance's (a plugin reads false: ); the
        // reflection database has no default.
        (_, "RobloxLocked") => Some(Variant::Bool(false)),
        // Every instance's: the empty set (Studio reads an empty
        // SecurityCapabilities; the reflection database has no default).
        (_, "Capabilities") => Some(Variant::SecurityCapabilities(rbx_dom_weak::types::SecurityCapabilities::from_bits(0))),
        // The other BaseParts are Smooth on every face from the constructor
        // (measured: MeshPart, CornerWedgePart, UnionOperation …; Part and
        // its kin are in constructor_default); the reflection database still
        // has the old Studs top / Inlet bottom. TrussPart keeps its own.
        (
            c,
            "TopSurface" | "BottomSurface" | "FrontSurface" | "BackSurface" | "LeftSurface" | "RightSurface",
        ) if c != "TrussPart" && is_a(c, "BasePart") => {
            Some(Variant::Enum(rbx_dom_weak::types::Enum::from_u32(0)))
        }
        _ => None,
    }
}

/// A property's class default, as `Document::prop` reads a missing one
/// (Studio's measured values first, then the reflection database's, its
/// serialized name followed). It is also what a Team Create server leaves out
/// of a record.
pub fn class_default(class: &str, name: &str) -> Option<Variant> {
    prop_plan(ustr(class), ustr(name)).and_then(|p| p.fixed.clone())
}

/// Reads a property directly off a standalone `WeakDom`, following the same
/// serialized-alias and reflection-default rules as `Document::prop` (used on
/// worker threads decoding animation clips without transferring instances into
/// the live DataModel).
pub fn dom_prop(dom: &WeakDom, r: Ref, name: &str) -> Option<Variant> {
    let key = ustr(name);
    let inst = dom.get_by_ref(r)?;
    if let Some(v) = inst.properties.get(&key) {
        return Some(v.clone());
    }
    let plan = prop_plan(inst.class, key)?;
    if let Some(alt) = plan.stored_as {
        if let Some(v) = inst.properties.get(&alt) {
            return Some(v.clone());
        }
    }
    if let Some(v) = &plan.fixed {
        return Some(v.clone());
    }
    if let Some(v) = inst.properties.get(&plan.xml) {
        return Some(v.clone());
    }
    if let Some(v) = &plan.xml_default {
        return Some(v.clone());
    }
    match &plan.upper {
        Some(u) => dom_prop(dom, r, u),
        None => None,
    }
}

/// What `Instance.new(class)` reads in Studio where the reflection
/// database's default (or, for classes newer than it, the API stubs') is
/// wrong. A Team Create server leaves a property out of a record when it
/// equals this value, so the live model reads the same through it.
/// Measured 2026-11-21 in Studio for every creatable class, compared with a
/// bare rustudio instance (measuring Studio lists any
/// difference left); services (Lighting, Terrain) from the Team Create mass
/// test: values the server omitted that Studio reads.
pub fn constructor_default(class: &str, name: &str) -> Option<Variant> {
    use rbx_dom_weak::types::{Content, ContentId, Enum};
    const SMOOTH: u32 = 0;
    const STUDS: u32 = 3;
    const INLET: u32 = 4;
    let id = |s: &str| Some(Variant::ContentId(ContentId::from(s.to_string())));
    match (class, name) {
        // The Part constructor's Studs top / Inlet bottom (Insert Part makes
        // them Smooth: new_part); WedgePart has an Inlet bottom only.
        ("Part" | "Seat" | "SpawnLocation" | "VehicleSeat" | "Terrain", "TopSurface") => Some(Variant::Enum(Enum::from_u32(STUDS))),
        ("WedgePart", "TopSurface") => Some(Variant::Enum(Enum::from_u32(SMOOTH))),
        ("Part" | "Seat" | "SpawnLocation" | "VehicleSeat" | "Terrain" | "WedgePart", "BottomSurface") => {
            Some(Variant::Enum(Enum::from_u32(INLET)))
        }
        // The constructor's (and the reflection database's) false; Studio's
        // new-place template turns it on (Document::new_place does too).
        ("Lighting", "GlobalShadows") => Some(Variant::Bool(false)),
        ("AdGui", "Active" | "AutoLocalize" | "EnableVideoAds" | "Enabled" | "ResetOnSpawn") => Some(Variant::Bool(true)),
        ("AdGui", "Face") => Some(Variant::Enum(Enum::from_u32(5))), // Front
        ("AdGui", "FallbackImageContent") => Some(Variant::Content(Content::none())),
        ("AudioDeviceInput", "Active") => Some(Variant::Bool(false)),
        ("AudioSearchParams", "MaxDuration") => Some(Variant::Int32(i32::MAX)),
        ("AvatarAccessoryRules", n) if n.ends_with("AccessoryOverride") => Some(Variant::Int64(-1)),
        ("AvatarAnimationRules", n) if n.ends_with("AnimationOverride") => Some(Variant::Int64(-1)),
        ("AvatarBodyRules", n) if n.ends_with("Override") => Some(Variant::Int64(-1)),
        // (Not the Classic* / *Shoes ones: Studio can't read those.)
        (
            "AvatarClothingRules",
            "DressSkirtAccessoryOverride" | "JacketAccessoryOverride" | "PantsAccessoryOverride" | "ShirtAccessoryOverride"
            | "ShortsAccessoryOverride" | "SweaterAccessoryOverride" | "TShirtAccessoryOverride",
        ) => Some(Variant::Int64(-1)),
        // Player is not creatable in Studio, so the generic measured
        // constructor table misses it. These are the 0.745 Player constructor
        // values documented in rove/runtime/player_defaults.inc. Explicit
        // replicated or locally written properties still take precedence.
        ("Player", "CameraMinZoomDistance") => Some(Variant::Float32(crate::mech::PLAYER_CAMERA_MIN_ZOOM_DEFAULT)),
        ("Player", "CameraMaxZoomDistance") => Some(Variant::Float32(crate::mech::PLAYER_CAMERA_MAX_ZOOM_DEFAULT)),
        ("Camera" | "ViewportCamera", "OrthographicSize") => Some(Variant::Float32(35.0)),
        ("Camera" | "ViewportCamera", "FieldOfView") => Some(Variant::Float32(70.0)),
        ("Camera" | "ViewportCamera", "HeadScale") => Some(Variant::Float32(1.0)),
        ("Camera" | "ViewportCamera", "NearPlaneZ") => Some(Variant::Float32(-0.5)),
        ("Camera" | "ViewportCamera", "HeadLocked") => Some(Variant::Bool(true)),
        // DebrisService's ctor (Studio 0.735 decompile): the field behind
        // MaxItems starts at 1000 (the stub's "0" is the reflection placeholder).
        ("Debris", "MaxItems") => Some(Variant::Int32(1000)),
        ("ViewportCamera", "ViewStretch") => Some(Variant::Float32(1.0)),
        // An asset number, not a content id.
        ("CharacterMesh", "MeshId" | "BaseTextureId" | "OverlayTextureId") => Some(Variant::Int64(0)),
        ("DataStoreGetOptions", "UseCache") => Some(Variant::Bool(true)),
        ("DebuggerWatch", "Expression") => Some(Variant::String(String::new())),
        ("GetTextBoundsParams", "Size") => Some(Variant::Float32(20.0)),
        ("ScrollingFrame", "TopImage") => id("rbxasset://textures/ui/Scroll/scroll-top.png"),
        ("ScrollingFrame", "MidImage") => id("rbxasset://textures/ui/Scroll/scroll-middle.png"),
        ("ScrollingFrame", "BottomImage") => id("rbxasset://textures/ui/Scroll/scroll-bottom.png"),
        ("SurfaceAppearance", "SurfaceSlot") => Some(Variant::Int32(-1)),
        _ => None,
    }
}

/// Read straight from an instance's property map by name somewhere (not
/// through `Document::prop`), so a file's value is always kept even when it
/// is the default. (Every capitalised string within a few lines of a
/// `properties.get` in the compiled crates, 2026-11-24: a superset, class
/// names and all; `implied_default_keeps_direct_reads` checks a sample.)
const KEEP_STORED: &[&str] = &[
    "Adornee", "Anchored", "AnimationId", "Archivable", "Attachment", "Attachment0",
    "Attachment1", "Attributes", "AutoRotate", "AvatarPartScaleType", "BaseImportData",
    "BasePart", "BodyPart", "C0", "C1", "CFrame", "CFrame0", "CFrame1", "Camera", "Changed",
    "CharacterMesh", "ChildData2", "ClockTime", "CloudEditCameraCoordinateFrame",
    "CloudEditPlayerActive", "CollaboratorColor3", "CollisionFidelity", "ConfigSnapshot",
    "Constraint", "Content", "CurDocGUID", "CurScriptLineNumber", "CurrentCamera",
    "CustomEventReceiver", "DataModel", "Decal", "Decoration", "DisplayName",
    "DistanceAttenuation", "DomainType", "EXPERIENCE", "Enabled", "Error", "Face", "Folder",
    "FontFace", "GameId", "GetAttribute", "GetBaseMaterialOverride", "GlobalShadows", "Glue",
    "GrassLength", "GuiButton", "Head", "Health", "HipHeight", "Hud", "Humanoid",
    "HumanoidRootPart", "IgnoreGuiInset", "InitialSize", "IsIdle", "JointInstance", "Jump",
    "JumpHeight", "JumpPower", "LeftHipRigAttachment", "Lighting", "LightingStyle",
    "LocalPlayer", "LowerTorso", "LuaSourceContainer", "ManualWeld", "MaterialColors",
    "MaterialImportData", "MaterialService", "MaxSlopeAngle", "MeshContent", "MeshData",
    "MeshId", "MeshImportData", "MeshPart", "Modal", "Model", "Motor", "Motor6D",
    "MouseBehavior", "MouseIconEnabled", "MoveDirection", "Name", "NoCollisionConstraint",
    "NoFace", "Object", "Outdated", "PackageLink", "PackagePermission", "Part0", "Part1",
    "PartOperation", "PartOperationAsset", "PermissionLevel", "PlaceId", "PlatformStand",
    "Play", "Player", "Players", "Playing", "PointLight", "PrimaryPart",
    "PrioritizeLightingQuality", "PrivateServerId", "Properties", "ReservedServerAccessCode",
    "ResetOnSpawn", "RootImportData", "RootRigAttachment", "RunContext", "ScreenGui",
    "ScreenInsets", "ScriptGuid", "ScrollBarImageColor3", "ServiceVisibilityService",
    "SignalBehavior", "SignalBehavior2", "Sit", "Size", "SmoothGrid", "Snap", "Sound", "Source",
    "SpotLight", "State", "SurfaceLight", "Tags", "Technology", "TeleportAsyncResult",
    "Terrain", "Text", "TextFilterResult", "Texture", "TextureContent", "TimeOfDay",
    "Transform", "Under13", "Use2022Materials", "Use2022MaterialsXml", "UseJumpPower", "UserId",
    "UserInputService", "Username", "Value", "WalkSpeed", "Weld", "WeldConstraint", "Workspace",
    "WorldPivot", "WorldPivotData",
];

/// The value a file's `class.key` needn't be stored as (`decode` leaves it
/// out): what `Document::prop` answers for a missing one, when that is also
/// the reflection database's default (what a save writes back for it). None
/// keeps every value: names read straight from the map (KEEP_STORED), XML
/// and content twins, aliases, references and binary data.
///
/// Most of a big place is defaults (a 44 MB place: 25.6 M stored values,
/// 69% defaults, 4.8 GB parsed), and the map holds each as a ~90-byte entry.
pub fn implied_default(class: &str, key: &str) -> Option<Variant> {
    thread_local! {
        static CACHE: std::cell::RefCell<rustc_hash::FxHashMap<(Box<str>, Box<str>), Option<Variant>>> =
            Default::default();
    }
    if let Some(v) = CACHE.with(|c| c.borrow().get(&(class.into(), key.into())).cloned()) {
        return v;
    }
    let v = (|| {
        if KEEP_STORED.contains(&key) || key.ends_with("_XML") || key.ends_with("Content") {
            return None;
        }
        // A content property, or the twin of one (MeshId ↔ MeshContent).
        if content_twin(key).is_some() {
            return None;
        }
        let plan = prop_plan(ustr(class), ustr(key))?;
        if plan.stored_as.is_some() || plan.twin.is_some() {
            return None;
        }
        let fixed = plan.fixed.clone()?;
        let db = db();
        let c = db.classes.get(class)?;
        if db.find_default_property(c, key) != Some(&fixed) {
            return None;
        }
        match fixed {
            Variant::Ref(_)
            | Variant::BinaryString(_)
            | Variant::SharedString(_)
            | Variant::Content(_)
            | Variant::ContentId(_)
            | Variant::UniqueId(_) => None,
            v => Some(v),
        }
    })();
    CACHE.with(|c| c.borrow_mut().insert((class.into(), key.into()), v.clone()));
    v
}

/// The instance-independent part of `Document::prop`'s fallback chain.
struct PropPlan {
    stored_as: Option<Ustr>,
    twin: Option<Ustr>,
    /// Studio's or the reflection database's default (or the empty id of a
    /// content property): returned before the XML twin is looked at.
    fixed: Option<Variant>,
    xml: Ustr,
    xml_default: Option<Variant>,
    upper: Option<String>,
}

/// None when the class isn't in the reflection database (prop gives None).
fn prop_plan(class: Ustr, key: Ustr) -> Option<std::rc::Rc<PropPlan>> {
    thread_local! {
        static PLANS: std::cell::RefCell<rustc_hash::FxHashMap<(Ustr, Ustr), Option<std::rc::Rc<PropPlan>>>> =
            Default::default();
    }
    if let Some(p) = PLANS.with(|m| m.borrow().get(&(class, key)).cloned()) {
        return p;
    }
    let name = key.as_str();
    let plan = (|| {
        let db = db();
        let Some(c) = db.classes.get(class.as_str()) else {
            // Newer than the reflection database: only a measured default.
            return Some(std::rc::Rc::new(PropPlan {
                stored_as: None,
                twin: None,
                fixed: Some(studio_default(class.as_str(), name)?),
                xml: ustr(&format!("{name}_XML")),
                xml_default: None,
                upper: None,
            }));
        };
        let stored_as = db.superclasses_iter(c).find_map(|c| match &c.properties.get(name)?.kind {
            rbx_reflection::PropertyKind::Canonical {
                serialization: rbx_reflection::PropertySerialization::SerializesAs(alt),
            } => Some(alt.to_string()),
            _ => None,
        });
        let twin = content_twin(name);
        let fixed = studio_default(class.as_str(), name)
            .or_else(|| {
                db.find_default_property(c, name)
                    .or_else(|| stored_as.as_deref().and_then(|alt| db.find_default_property(c, alt)))
                    .cloned()
            })
            .or_else(|| {
                // The legacy name of a Content twin with no default of its
                // own: the twin's (Sky.MoonTextureId reads the constructor's
                // rbxasset://sky/moon.jpg: 0.748 Studio).
                let t = twin?;
                match db.find_default_property(c, t)? {
                    Variant::Content(content) => content
                        .as_uri()
                        .map(|u| Variant::ContentId(rbx_dom_weak::types::ContentId::from(u.to_string()))),
                    _ => None,
                }
            })
            .or_else(|| {
                // A content property the class has but nothing set: the
                // empty id (MeshPart.TextureID reads "" in Roblox, not nil).
                // (Only a content property: CharacterMesh.MeshId is an asset
                // number, and reads 0.)
                let content = db.superclasses_iter(c).find_map(|c| c.properties.get(name)).is_some_and(|p| {
                    matches!(p.data_type, rbx_reflection::DataType::Value(rbx_dom_weak::types::VariantType::ContentId))
                });
                (twin.is_some() && content)
                    .then(|| Variant::ContentId(rbx_dom_weak::types::ContentId::from(String::new())))
            });
        let xml = format!("{name}_XML");
        let xml_default = db.find_default_property(c, &xml).cloned();
        let mut chars = name.chars();
        let upper = match chars.next() {
            Some(ch) if ch.is_ascii_lowercase() => Some(ch.to_ascii_uppercase().to_string() + chars.as_str()),
            _ => None,
        };
        Some(std::rc::Rc::new(PropPlan {
            stored_as: stored_as.map(|s| ustr(&s)),
            twin: twin.map(ustr),
            fixed,
            xml: ustr(&xml),
            xml_default,
            upper,
        }))
    })();
    PLANS.with(|m| m.borrow_mut().insert((class, key), plan.clone()));
    plan
}

pub fn db() -> &'static rbx_reflection::ReflectionDatabase<'static> {
    // Always the bundled one (Cargo.toml turns on debug_always_use_bundled, so
    // rbx_binary / rbx_xml agree): a machine-wide .rbxreflection file is ignored.
    rbx_reflection_database::get_bundled()
}

/// Services Studio keeps for the session only (never saved with the place):
/// the plugin host puts plugin widgets and plugin GUI in them.
pub const UNSAVED_SERVICES: &[&str] = &[
    "PluginGuiService",
    "RobloxPluginGuiService",
    "CoreGui",
    "StudioService",
    "PluginDebugService",
    "ScriptEditorService",
];

/// Whether `r` is in (or is) one of the UNSAVED_SERVICES.
pub fn in_unsaved_service(d: &Document, r: Ref) -> bool {
    let root = d.dom.root_ref();
    let mut cur = r;
    while let Some(i) = d.dom.get_by_ref(cur) {
        if i.parent() == root {
            // (A service itself appearing, as GetService makes one a file
            // left out, isn't an edit of the place either: Studio has them all.)
            return UNSAVED_SERVICES.contains(&i.class.as_str()) || (cur == r && is_service(i.class.as_str()));
        }
        cur = i.parent();
    }
    // (Removed: no longer anywhere; limbo instances count as the place's.)
    false
}

// ------------------------------------------- property readers (shared)

#[inline]
pub fn f32_of(v: Option<Variant>) -> Option<f32> {
    match v? {
        Variant::Float32(f) => Some(f),
        Variant::Float64(f) => Some(f as f32),
        Variant::Int32(i) => Some(i as f32),
        _ => None,
    }
}

#[inline]
pub fn vec3_of(v: Option<Variant>) -> Option<Vec3> {
    match v? {
        Variant::Vector3(v) => Some(Vec3::new(v.x, v.y, v.z)),
        _ => None,
    }
}

#[inline]
pub fn xform_of(doc: &Document, r: Ref) -> Option<Xform> {
    let key = crate::ukey!("CFrame");
    let inst = doc.dom.get_by_ref(r)?;
    // The pose journal normally points to a saved CFrame. Read the borrowed
    // value directly; older parts can still need the property fallback.
    let xf = match inst.properties.get(&key) {
        Some(Variant::CFrame(cf)) => Xform::from_cframe(cf),
        Some(_) => return None,
        None => match doc.prop_key(r, key)? {
            Variant::CFrame(cf) => Xform::from_cframe(&cf),
            _ => return None,
        },
    };
    // Old places can hold slightly skewed rotations.
    Some(xf.orthonormalized())
}

struct IsaTable {
    by_str: FxHashMap<&'static str, (u32, u32)>,
    by_ustr: FxHashMap<Ustr, (u32, u32)>,
}

fn isa_table() -> &'static IsaTable {
    static TABLE: std::sync::OnceLock<IsaTable> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let db = db();
        let mut nodes: FxHashMap<&'static str, Option<&'static str>> =
            FxHashMap::with_capacity_and_hasher(db.classes.len() + 256, Default::default());
        for (name, desc) in &db.classes {
            nodes.insert(name.as_ref(), desc.superclass.as_deref());
        }
        if let Some(api) = crate::api::get() {
            for (name, desc) in &api.classes {
                nodes.entry(name.as_str()).or_insert(desc.superclass.as_deref());
            }
        }
        let mut children: FxHashMap<&'static str, Vec<&'static str>> =
            FxHashMap::with_capacity_and_hasher(nodes.len(), Default::default());
        let mut roots = Vec::new();
        for (&name, &parent) in &nodes {
            match parent {
                Some(p) if p != name && nodes.contains_key(p) => {
                    children.entry(p).or_default().push(name);
                }
                _ => roots.push(name),
            }
        }
        let mut by_str = FxHashMap::with_capacity_and_hasher(nodes.len(), Default::default());
        let mut by_ustr = FxHashMap::with_capacity_and_hasher(nodes.len(), Default::default());
        let mut next_id = 1u32;
        fn dfs(
            node: &'static str,
            children: &FxHashMap<&'static str, Vec<&'static str>>,
            by_str: &mut FxHashMap<&'static str, (u32, u32)>,
            by_ustr: &mut FxHashMap<Ustr, (u32, u32)>,
            next_id: &mut u32,
        ) {
            if by_str.contains_key(node) {
                return;
            }
            let enter = *next_id;
            *next_id = next_id.wrapping_add(1);
            // Sentinel prevents cycles before children finish.
            by_str.insert(node, (enter, 0));
            if let Some(kids) = children.get(node) {
                for &child in kids {
                    dfs(child, children, by_str, by_ustr, next_id);
                }
            }
            let span = next_id.wrapping_sub(1).wrapping_sub(enter);
            by_str.insert(node, (enter, span));
            by_ustr.insert(ustr(node), (enter, span));
        }
        for root in roots {
            dfs(root, &children, &mut by_str, &mut by_ustr, &mut next_id);
        }
        IsaTable { by_str, by_ustr }
    })
}

/// `Instance:IsA` against the reflection database via O(1) DFS interval check.
#[inline]
pub fn is_a(class: &str, base: &str) -> bool {
    if class == base {
        return true;
    }
    let t = isa_table();
    let Some(&(ce, _)) = t.by_str.get(class) else {
        return false;
    };
    let Some(&(be, bs)) = t.by_str.get(base) else {
        return false;
    };
    ce.wrapping_sub(be) <= bs
}

/// Fast `Ustr` variant of [`is_a`] (avoids string hashing on interned class names).
#[inline]
pub fn is_a_ustr(class: Ustr, base: Ustr) -> bool {
    if class == base {
        return true;
    }
    let t = isa_table();
    let Some(&(ce, _)) = t.by_ustr.get(&class) else {
        return false;
    };
    let Some(&(be, bs)) = t.by_ustr.get(&base) else {
        return false;
    };
    ce.wrapping_sub(be) <= bs
}

pub fn is_service(class: &str) -> bool {
    db().classes
        .get(class)
        .is_some_and(|c| c.tags.contains(&ClassTag::Service))
        // Classes newer than the bundled reflection database: the pinned
        // dump's Service tag decides (its `service` flag), so GetService
        // still creates them instead of answering nil.
        || crate::api::get()
            .is_some_and(|a| a.classes.get(class).is_some_and(|c| c.service))
        || crate::mech::UNIVERSAL_APP_SERVICES.contains(&class)
}

/// Whether the reflection database (or the API dump beyond it) knows this
/// class at all.
///
/// Distinct from `is_creatable`, which asks whether `Instance.new` accepts it.
/// A live stream can name a class this build has never heard of — a newer
/// engine's, or a renamed one — and the difference between "the server sent a
/// class I cannot make" and "the server never sent it" is the whole diagnosis
/// for a world of Models with no parts in them.
pub fn class_known(class: &str) -> bool {
    db().classes.contains_key(class)
        || crate::api::get().is_some_and(|a| a.classes.contains_key(class))
}

pub fn is_creatable(class: &str) -> bool {
    is_script_creatable(class) && db().classes.get(class).is_some_and(|c| !c.tags.contains(&ClassTag::Deprecated))
}

/// What `Instance.new` accepts: Studio creates deprecated classes too
/// (FunctionalTest, Hint, Message); only the Insert Object list hides them.
pub fn is_script_creatable(class: &str) -> bool {
    match db().classes.get(class) {
        Some(c) => !c.tags.contains(&ClassTag::NotCreatable) && !c.tags.contains(&ClassTag::Service),
        // Newer than the reflection database: as the API dump says.
        None => crate::api::get()
            .and_then(|a| a.classes.get(class))
            .is_some_and(|c| c.creatable && !c.service),
    }
}

/// A property's enum item as its value (`Variant::Enum` / `Variant::EnumItem`).
pub fn enum_u32(v: Option<Variant>) -> Option<u32> {
    match v? {
        Variant::Enum(e) => Some(e.to_u32()),
        Variant::EnumItem(e) => Some(e.value),
        _ => None,
    }
}

/// The MaterialVariant a part is drawn with: its MaterialVariant name, else
/// MaterialService's `<Material>Name` override for its Material; the variant
/// (in MaterialService, same BaseMaterial) gives its ColorMap and StudsPerTile.
/// MaterialService.Use2022Materials (absent: false, the pre-2022 table,
/// which is what Studio draws for a place without the setting).
pub fn use_2022_materials(doc: &Document) -> bool {
    doc.find_child(doc.dom.root_ref(), "MaterialService")
        .and_then(|ms| {
            // Consult serialized values before reflection defaults: the API
            // property can default false while the XML property stores true.
            ["Use2022Materials", "Use2022MaterialsXml"]
                .iter()
                .find_map(|k| match doc.dom.get_by_ref(ms)?.properties.get(&rbx_dom_weak::ustr(k)).cloned() {
                    Some(Variant::Bool(b)) => Some(b),
                    _ => None,
                })
        })
        .unwrap_or(false)
}

/// A Content property's id as a string (an EditableImage / EditableMesh
/// resolves to its current generated id), trimmed; None when empty.
pub fn content_string(v: Option<Variant>) -> Option<String> {
    match v? {
        Variant::ContentId(c) => Some(c.as_str().to_string()),
        Variant::Content(c) => c.as_uri().map(str::to_string).or_else(|| {
            c.as_object().and_then(|o| crate::editable_source::content_uri(o, None))
        }),
        Variant::String(s) => Some(s),
        _ => None,
    }
    // Roblox reads content ids trimmed (Place B has "…?id=125882923   ").
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

/// `Enum.<enum_type>.<name>`'s value, from the reflection database (else the
/// API dump); a legacy name is the item it became (the dump's LegacyNames).
pub fn enum_item_value(enum_type: &str, name: &str) -> Option<u32> {
    enum_item_by_name(enum_type, name).map(|(_, value)| value)
}

/// The item of a dump enum with this name.
fn dump_item_by_name(enum_type: &str, name: &str) -> Option<(&'static str, u32)> {
    crate::api::get()?.enums.get(enum_type)?.iter()
        .find(|(n, _)| n == name).map(|(n, v)| (n.as_str(), *v))
}

/// The canonical name and value, preserving reflection's exact-name and
/// legacy-name precedence before falling back to the API dump. The dump is
/// also asked when the reflection database has the enum but not the item:
/// that database can be older than Studio's content (rbx_reflection_database
/// prefers a machine-wide `.rbxreflection/database.msgpack` another tool may
/// have left, e.g. one without `KeyCode.None` / `KeyCode.ButtonUp`).
pub fn enum_item_by_name(enum_type: &str, name: &str) -> Option<(&'static str, u32)> {
    match db().enums.get(enum_type) {
        Some(e) => {
            let found = e.items.get_key_value(name).or_else(|| {
                let now = crate::api::get()?.legacy_enum_items.get(&(enum_type.to_string(), name.to_string()))?;
                e.items.get_key_value(now.as_str())
            });
            match found {
                Some((name, value)) => Some((*name, *value)),
                None => dump_item_by_name(enum_type, name),
            }
        }
        None => dump_item_by_name(enum_type, name),
    }
}

/// The name of `Enum.<enum_type>`'s item `value` (the reflection database,
/// else the API dump).
pub fn enum_item_name(enum_type: &str, value: u32) -> Option<String> {
    let dump = || crate::api::get()?.enums.get(enum_type)?.iter().find(|(_, v)| *v == value).map(|(n, _)| n.clone());
    match db().enums.get(enum_type) {
        Some(e) => e.items.iter().find(|(_, v)| **v == value).map(|(k, _)| k.to_string()).or_else(dump),
        None => dump(),
    }
}

fn limbo_dom() -> WeakDom {
    WeakDom::new(InstanceBuilder::new("Folder").with_name("Limbo"))
}

pub fn new_part(
    name: &str,
    shape: u32,
    pos: glam::Vec3,
    size: glam::Vec3,
    color: [u8; 3],
) -> InstanceBuilder {
    let mut b = InstanceBuilder::new("Part")
        .with_name(name)
        .with_property("Anchored", true)
        .with_property("Size", Vector3::new(size.x, size.y, size.z))
        .with_property(
            "CFrame",
            CFrame::new(
                Vector3::new(pos.x, pos.y, pos.z),
                CFrame::identity().orientation,
            ),
        )
        .with_property("Color", Color3uint8::new(color[0], color[1], color[2]))
        // Insert Part's smooth faces: the constructor's are a Studs top and
        // an Inlet bottom (constructor_default).
        .with_property("TopSurface", Enum::from_u32(0))
        .with_property("BottomSurface", Enum::from_u32(0));
    // Block is the default shape; wedge classes have no Shape property at all.
    if shape != 1 {
        b.add_property("Shape", Enum::from_u32(shape));
    }
    b
}

impl Document {
    fn from_dom(mut dom: WeakDom, kind: DocKind, path: Option<PathBuf>, title: String) -> Self {
        // Instances of a class share their common property values from here
        // on (rbx_dom_weak's PropMap): ~1 GB less on a 180 000 instance place.
        // RUSTUDIO_NO_SHARE_PROPS=1 leaves every instance with its own
        // values, to rule the sharing in or out of a property bug.
        static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*OFF.get_or_init(|| std::env::var_os("RUSTUDIO_NO_SHARE_PROPS").is_some()) {
            // (a place's worth: the full-size maps the file was read into
            // are free now, and go back to the system)
            if dom.share_properties() >= 10_000 {
                crate::heap::trim();
            }
        }
        Document {
            dom,
            child_lookups: Default::default(),
            limbo: limbo_dom(),
            kind,
            path,
            title,
            cloud: None,
            undo: Vec::new(),
            redo: Vec::new(),
            revision: 1,
            saved_revision: 1,
            selection: Vec::new(),
            id: NEXT_DOC_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            tree_revision: 0,
            style_revision: 0,
            replicated_peer: Default::default(),
            replicated_batch: 0,
            replicated_cframe_counter: 0,
            replicated_cframe_seq: Default::default(),
            physics_cframe_seq: Default::default(),
            live_template_scripts: Default::default(),
            live_received_code: Default::default(),
            pinned_session_code: false,
            self_peer: None,
            journal: Journal {
                base: 0,
                marks: Vec::new(),
                query: None,
                styles: None,
                prompts: None,
                tags: None,
                dialogs: None,
                live_rig: None,
                read: [None; JOURNAL_READERS],
                graph_pos: std::sync::atomic::AtomicU64::new(0),
            },
            history: Default::default(),
        }
    }

    /// Record a bounded code property received from the pinned session, before
    /// it can be modified locally. Equality with this copy is required at load.
    pub fn note_received_code(&mut self, r: Ref, key: Ustr, value: &Variant) {
        let len = match value {
            Variant::BinaryString(b) => AsRef::<[u8]>::as_ref(b).len(),
            Variant::String(s) => s.len(),
            _ => 0,
        };
        if (1..=128 * 1024).contains(&len) {
            self.live_received_code.insert((r, key), value.clone());
        } else {
            self.live_received_code.remove(&(r, key));
        }
    }

    // -------------------------------------------------------------- journal

    /// Notes a property change (and bumps the revision).
    pub fn mark_prop(&mut self, r: Ref, name: Ustr) {
        self.revision += 1;
        let s = name.as_str();
        if s == "Name" {
            self.tree_revision += 1;
            self.child_lookups.get_mut().unwrap().update(&self.dom, r, false);
        }
        let mark = Mark::Prop(r, name);
        if matches!(s, "Name" | "Tags" | "Attributes" | "Selector" | "Priority" | "StyleSheet" | "Interactable")
            || (s == "Enabled" && self.class_of(r).is_some_and(|c| is_a(&c, "PluginGui")))
        {
            self.push_style_mark(mark);
        }
        self.push_mark(mark);
    }

    /// Applies a batch of `BasePart.CFrame` updates in one pass, skipping
    /// transforms that are already equal within floating-point solver tolerance
    /// and emitting all journal marks in a single bulk append. Returns the
    /// number of parts whose `CFrame` actually changed.
    pub fn batch_set_cframes(&mut self, writes: &[(Ref, Xform)]) -> usize {
        self.batch_set_cframes_collecting(writes, None)
    }

    /// Like [`Self::batch_set_cframes`], optionally appending each `Ref` whose
    /// `CFrame` actually changed into `changed_out`.
    pub fn batch_set_cframes_collecting(
        &mut self,
        writes: &[(Ref, Xform)],
        mut changed_out: Option<&mut Vec<Ref>>,
    ) -> usize {
        if writes.is_empty() {
            return 0;
        }
        let cframe_key = crate::ukey!("CFrame");
        let mut marks: Vec<Mark> = Vec::with_capacity(writes.len());
        for &(r, xf) in writes {
            let Some(inst) = self.dom.get_by_ref_mut(r) else {
                continue;
            };
            if let Some(Variant::CFrame(old_cf)) = inst.properties.get(&cframe_key) {
                let old = Xform::from_cframe(old_cf);
                if (old.pos - xf.pos).length_squared() <= 1e-10
                    && old.rot.abs_diff_eq(xf.rot, 1e-5)
                {
                    continue;
                }
            }
            let new_val = Variant::CFrame(xf.to_cframe());
            if let Some(slot) = inst.properties.get_mut(&cframe_key) {
                *slot = new_val;
            } else {
                inst.properties.insert(cframe_key, new_val);
            }
            marks.push(Mark::Prop(r, cframe_key));
            if let Some(out) = changed_out.as_deref_mut() {
                out.push(r);
            }
        }
        let count = marks.len();
        if count == 0 {
            return 0;
        }
        self.revision += 1;
        let j = &mut self.journal;
        if let Some(query) = &mut j.query {
            if query.len() + count > mech::JOURNAL_READER_LAG {
                j.query = None;
            } else {
                query.extend_from_slice(&marks);
            }
        }
        if let Some(prompts) = &mut j.prompts {
            if prompts.len() + count > mech::JOURNAL_READER_LAG {
                j.prompts = None;
            } else {
                prompts.extend_from_slice(&marks);
            }
        }
        if j.marks.len() + count > mech::JOURNAL_LIMIT {
            self.reset_general_marks();
        } else {
            j.marks.extend_from_slice(&marks);
        }
        count
    }

    /// Notes that `r`'s subtree was created, moved or removed.
    pub fn mark_tree(&mut self, r: Ref) {
        self.revision += 1;
        self.tree_revision += 1;
        self.child_lookups.get_mut().unwrap().update(&self.dom, r, true);
        let mark = Mark::Tree(r);
        self.push_style_mark(mark);
        self.push_mark(mark);
    }

    /// Everything may have changed: readers rebuild.
    pub fn mark_all(&mut self) {
        *self.child_lookups.get_mut().unwrap() = ChildLookups::default();
        self.journal.query = None;
        self.journal.styles = None;
        self.journal.prompts = None;
        self.journal.tags = None;
        self.journal.dialogs = None;
        self.journal.live_rig = None;
        self.style_revision += 1;
        self.reset_general_marks();
    }

    fn reset_general_marks(&mut self) {
        self.revision += 1;
        self.tree_revision += 1;
        let j = &mut self.journal;
        j.base += j.marks.len() as u64 + 1;
        j.marks.clear();
    }

    fn push_style_mark(&mut self, mark: Mark) {
        self.style_revision += 1;
        if let Some(marks) = self.journal.styles.as_mut() {
            if marks.len() >= mech::JOURNAL_READER_LAG {
                self.journal.styles = None;
            } else {
                marks.push(mark);
            }
        }
    }

    /// Reads the style selector changes independently of spatial readers.
    pub fn take_style_marks(&mut self) -> Marks {
        self.journal.styles.replace(Vec::new()).map_or(Marks::All, Marks::Some)
    }

    fn push_mark(&mut self, m: Mark) {
        let j = &mut self.journal;
        if let Some(query) = &mut j.query {
            let relevant = match m {
                Mark::Tree(_) => true,
                Mark::Prop(_, name) => matches!(
                    name.as_str(), "CFrame" | "Size" | "CanCollide" | "CanQuery" | "SmoothGrid" | "Shape"
                ),
            };
            if relevant {
                if query.len() >= mech::JOURNAL_READER_LAG {
                    j.query = None;
                } else {
                    query.push(m);
                }
            }
        }
        let (prompts, tags) = match m {
            Mark::Tree(_) => (true, true),
            Mark::Prop(_, name) => (
                // What the proximity-prompt step reads: the holder's frame
                // (Position / CFrame / Transform / WorldPivot / ...) and the
                // prompt's own activation distance, plus **everything the
                // selection loop compares a candidate on**. The prompt cell
                // grid skips its query on a frame whose prompt marks are empty
                // and the character has not left its cell (`prompt_grid_skips`),
                // so a property the loop reads but this list omits would leave
                // the prompt UI stale until something else moved: Enabled,
                // Exclusivity, the key code, line of sight, the drawn offset
                // and the texts are here for that reason, not for the grid.
                matches!(name.as_str(), "Position" | "CFrame" | "Transform" | "MaxActivationDistance" | "MaxIndicatorDistance" | "PrimaryPart" | "WorldPivot" | "WorldPivotData" | "PivotOffset" | "Size"
                    | "Enabled" | "Exclusivity" | "KeyboardKeyCode" | "RequiresLineOfSight" | "UIOffset"
                    | "HoldDuration" | "Style" | "ObjectText" | "ActionText" | "ClickablePrompt"),
                name == "Tags",
            ),
        };
        let dialogs = matches!(m, Mark::Tree(_));
        let live_rig = match m {
            Mark::Tree(_) => true,
            Mark::Prop(_, name) => name.as_str() == "Anchored",
        };
        for queue in [
            prompts.then_some(&mut j.prompts),
            tags.then_some(&mut j.tags),
            dialogs.then_some(&mut j.dialogs),
            live_rig.then_some(&mut j.live_rig),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(marks) = queue {
                if marks.len() >= mech::JOURNAL_READER_LAG { *queue = None; }
                else { marks.push(m); }
            }
        }
        if j.marks.len() >= mech::JOURNAL_LIMIT {
            // General readers rebuild. Spatial queries still have their
            // relevant marks, including the one that overflowed this list.
            self.reset_general_marks();
            return;
        }
        j.marks.push(m);
    }

    /// The marks `reader` hasn't seen yet (All on its first call, or when it
    /// fell too far behind). Marks every reader has seen are dropped.
    pub fn marks_for(&mut self, reader: Reader) -> Marks {
        let j = &mut self.journal;
        let dedicated = match reader {
            Reader::Prompts => Some(&mut j.prompts),
            Reader::Tags => Some(&mut j.tags),
            Reader::Dialogs => Some(&mut j.dialogs),
            Reader::LiveRig => Some(&mut j.live_rig),
            _ => None,
        };
        let out = if let Some(marks) = dedicated {
            return marks.replace(Vec::new()).map_or(Marks::All, Marks::Some);
        } else if reader == Reader::Query {
            j.query.replace(Vec::new()).map_or(Marks::All, Marks::Some)
        } else {
            match j.read[reader as usize] {
                Some(pos) if pos >= j.base => Marks::Some(j.marks[(pos - j.base) as usize..].to_vec()),
                _ => Marks::All,
            }
        };
        self.advance_mark_reader(reader);
        out
    }

    /// Advance past changes already known to a reader, such as its own writes.
    pub fn discard_marks_for(&mut self, reader: Reader) {
        if reader == Reader::Query {
            self.journal.query.get_or_insert_with(Vec::new).clear();
        }
        self.advance_mark_reader(reader);
    }

    fn advance_mark_reader(&mut self, reader: Reader) {
        let j = &mut self.journal;
        let end = j.base + j.marks.len() as u64;
        j.read[reader as usize] = Some(end);
        // A reader that stopped reading doesn't hold the journal back: it
        // rebuilds from scratch if it comes back.
        for r in j.read.iter_mut() {
            if r.is_some_and(|p| end - p > mech::JOURNAL_READER_LAG as u64) {
                *r = None;
            }
        }
        use std::sync::atomic::Ordering::Relaxed;
        let gp = j.graph_pos.load(Relaxed);
        if gp > 0 && end - (gp - 1) > mech::JOURNAL_READER_LAG as u64 {
            j.graph_pos.store(0, Relaxed);
        }
        let gp = j.graph_pos.load(Relaxed).checked_sub(1);
        let keep_from = j.read.iter().flatten().copied().chain(gp).min().unwrap_or(end);
        if keep_from > j.base {
            let n = ((keep_from - j.base) as usize).min(j.marks.len());
            j.marks.drain(..n);
            j.base += n as u64;
        }
    }

    /// The journal's end: what the next mark's sequence number will be.
    pub fn journal_end(&self) -> u64 {
        self.journal.base + self.journal.marks.len() as u64
    }

    /// The marks from sequence number `pos` on, without moving any reader;
    /// None when they were dropped already (or everything was marked).
    pub fn marks_since(&self, pos: u64) -> Option<&[Mark]> {
        let j = &self.journal;
        (pos >= j.base).then(|| &j.marks[((pos - j.base) as usize).min(j.marks.len())..])
    }

    /// The marks since the joint graph last looked (All the first time or
    /// after it fell behind). Works through `&self` so property reads can
    /// keep the graph current without a mutable document.
    pub fn graph_marks(&self) -> Marks {
        use std::sync::atomic::Ordering::Relaxed;
        let j = &self.journal;
        let end = j.base + j.marks.len() as u64;
        let out = match j.graph_pos.load(Relaxed).checked_sub(1) {
            Some(pos) if pos >= j.base => Marks::Some(j.marks[(pos - j.base) as usize..].to_vec()),
            _ => Marks::All,
        };
        j.graph_pos.store(end + 1, Relaxed);
        out
    }

    /// Lends a removed instance (and its subtree) from the undo limbo back
    /// to the DOM, parentless, so code reacting to its removal can still read
    /// it (the plugin host's edit sync). `relimbo` takes it back.
    pub fn unlimbo(&mut self, r: Ref) -> bool {
        if self.limbo.get_by_ref(r).is_some() && r != self.limbo.root_ref() {
            // (transfer needs a parent: in under the root, then out.)
            let root = self.dom.root_ref();
            self.limbo.transfer(r, &mut self.dom, root);
            self.dom.transfer_within(r, Ref::none());
            true
        } else {
            false
        }
    }

    /// Returns an instance `unlimbo` lent, if it is still parentless (a
    /// script that parented it somewhere keeps it there). (The plugin host
    /// no longer returns them: a plugin may keep reading an instance the
    /// person deleted, as in Studio, and undo / redo find it either way.)
    pub fn relimbo(&mut self, r: Ref) {
        if self.dom.get_by_ref(r).is_some_and(|i| i.parent().is_none()) && r != self.dom.root_ref() {
            let lr = self.limbo.root_ref();
            self.dom.transfer(r, &mut self.limbo, lr);
        }
    }

    /// `r` and its descendants, whether in the DOM or removed (in limbo).
    pub fn subtree(&self, r: Ref) -> Vec<Ref> {
        let dom = if self.dom.get_by_ref(r).is_some() {
            &self.dom
        } else {
            &self.limbo
        };
        if dom.get_by_ref(r).is_none() {
            return vec![r];
        }
        dom.descendants_of(r).map(|i| i.referent()).collect()
    }

    /// A fresh place like the starter "Baseplate" template.
    pub fn new_place() -> Self {
        let bp = mech::BASEPLATE_SIZE;
        let workspace = InstanceBuilder::new("Workspace")
            .with_name("Workspace")
            .with_child(InstanceBuilder::new("Camera").with_name("Camera"))
            .with_child(
                new_part(
                    "Baseplate",
                    1,
                    glam::Vec3::new(0.0, -bp[1] / 2.0, 0.0),
                    glam::Vec3::from(bp),
                    mech::BASEPLATE_COLOR,
                )
                .with_property("Locked", true),
            )
            .with_child(
                InstanceBuilder::new("SpawnLocation")
                    .with_name("SpawnLocation")
                    .with_property("Anchored", true)
                    .with_property("Size", Vector3::new(12.0, 1.0, 12.0))
                    .with_property(
                        "CFrame",
                        CFrame::new(Vector3::new(0.0, 0.5, 0.0), CFrame::identity().orientation),
                    )
                    .with_property("Color", Color3uint8::new(163, 162, 165))
                    .with_property("TopSurface", rbx_dom_weak::types::Enum::from_u32(0))
                    .with_property("BottomSurface", rbx_dom_weak::types::Enum::from_u32(0)),
            );
        let lighting = InstanceBuilder::new("Lighting")
            .with_name("Lighting")
            .with_property("ClockTime", mech::CLOCK_TIME)
            .with_property("Brightness", mech::LIGHT_BRIGHTNESS)
            // On in Studio's templates (the constructor's is off).
            .with_property("GlobalShadows", true)
            // Studio's Baseplate template is lit by Future (Realistic).
            .with_property(
                "Technology",
                rbx_dom_weak::types::Enum::from_u32(mech::TECHNOLOGY_FUTURE),
            );
        let player = InstanceBuilder::new("StarterPlayer")
            .with_name("StarterPlayer")
            .with_child(
                InstanceBuilder::new("StarterPlayerScripts").with_name("StarterPlayerScripts"),
            )
            .with_child(
                InstanceBuilder::new("StarterCharacterScripts")
                    .with_name("StarterCharacterScripts"),
            );
        let mut root = InstanceBuilder::new("DataModel").with_name("Game");
        root.add_child(workspace);
        root.add_child(InstanceBuilder::new("Players").with_name("Players"));
        root.add_child(lighting);
        for class in [
            "ReplicatedFirst",
            "ReplicatedStorage",
            "ServerScriptService",
            "ServerStorage",
            "StarterGui",
            "StarterPack",
        ] {
            root.add_child(InstanceBuilder::new(class).with_name(class));
        }
        root.add_child(player);
        for class in ["Teams", "SoundService"] {
            root.add_child(InstanceBuilder::new(class).with_name(class));
        }
        // Studio's new places start with TextChatService (Enum.ChatVersion.TextChatService = 1).
        root.add_child(
            InstanceBuilder::new("TextChatService")
                .with_name("TextChatService")
                .with_property("ChatVersion", Variant::Enum(rbx_dom_weak::types::Enum::from_u32(1))),
        );
        let mut doc = Self::from_dom(
            WeakDom::new(root),
            DocKind::Place,
            None,
            "Untitled place".into(),
        );
        // What every Studio place has (Terrain, the Camera, the services),
        // the same as an opened file gets.
        doc.ensure_services();
        doc
    }

    /// A throwaway document (used while the real one is lent to Lua).
    /// Wraps a DOM built for a play session (the client's copy).
    pub fn from_play_dom(dom: WeakDom, title: String) -> Self {
        Self::from_dom(dom, DocKind::Place, None, title)
    }

    /// A placeholder while the real document is lent to a script world: its two
    /// roots take refs outside the creation counter (RUSTUDIO_DETERMINISTIC), since how
    /// many a frame makes depends on the frame's work.
    pub fn placeholder() -> Self {
        rbx_dom_weak::with_scratch_refs(Self::empty)
    }

    pub fn empty() -> Self {
        Self::from_dom(
            WeakDom::new(InstanceBuilder::new("DataModel")),
            DocKind::Place,
            None,
            String::new(),
        )
    }

    /// A deep copy of the whole DataModel for a play session (new refs; Ref
    /// properties inside the copy point at the copied instances).
    pub fn clone_for_play(&self, title: String) -> Self {
        let root = self.dom.root();
        // (Play's DataModels are "Game" whatever the edit one is called:
        // .)
        let mut builder = InstanceBuilder::new(root.class).with_name("Game");
        for (k, v) in &root.properties {
            builder.add_property(*k, v.clone());
        }
        let mut dom = WeakDom::new(builder);
        // (the table sized once: growing it by doubling rehashed a million
        // instances' entries ~20 times, the old table held alongside)
        dom.reserve(self.dom.len());
        let kids = root.children().to_vec();
        let copies = self.dom.clone_multiple_into_external(&kids, &mut dom);
        let new_root = dom.root_ref();
        for c in copies {
            dom.transfer_within(c, new_root);
        }
        let mut doc = Self::from_dom(dom, DocKind::Place, self.path.clone(), title);
        doc.cloud = self.cloud.clone();
        doc
    }

    pub fn kind_for(path: &Path) -> Option<(DocKind, bool)> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rbxl" => Some((DocKind::Place, false)),
            "rbxlx" => Some((DocKind::Place, true)),
            "rbxm" => Some((DocKind::Model, false)),
            "rbxmx" => Some((DocKind::Model, true)),
            _ => None,
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<WeakDom, String> {
        let xml = bytes.starts_with(b"<roblox") && !bytes.starts_with(b"<roblox!");
        if xml {
            rbx_xml::from_reader_default(Cursor::new(bytes)).map_err(|e| e.to_string())
        } else {
            // RUSTUDIO_KEEP_DEFAULTS=1 stores every value the file has, to
            // rule the leaving-out (implied_default) in or out of a bug.
            static KEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let keep = *KEEP.get_or_init(|| std::env::var_os("RUSTUDIO_KEEP_DEFAULTS").is_some_and(|v| v != "0"));
            let skip: &dyn Fn(&str, &str) -> Option<Variant> = if keep { &|_, _| None } else { &implied_default };
            rbx_binary::Deserializer::new()
                .skip_defaults(skip)
                .deserialize(Cursor::new(bytes))
                .map_err(|e| e.to_string())
        }
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        let (kind, _) = Self::kind_for(path)
            .ok_or("unsupported file type (use .rbxl, .rbxlx, .rbxm or .rbxmx)")?;
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        crate::load_trace::mark(&format!("place read ({:.1} MB)", bytes.len() as f64 / 1e6));
        let dom = Self::decode(&bytes)?;
        if crate::load_trace::on() {
            let n: usize = dom.descendants().map(|i| i.properties.len()).sum();
            crate::load_trace::mark(&format!("place parsed ({n} stored values)"));
        } else {
            crate::load_trace::mark("place parsed");
        }
        let title = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if kind == DocKind::Place {
            crate::assets::note_opened_place(path);
        }
        let mut doc = Self::from_dom(dom, kind, Some(path.to_path_buf()), title);
        doc.ensure_services();
        Ok(doc)
    }

    /// A new, unsaved place from a DataModel built in memory (the Start
    /// Page's built-in templates), with what every place has.
    pub fn from_template_dom(dom: WeakDom, title: String) -> Self {
        let mut doc = Self::from_dom(dom, DocKind::Place, None, title);
        doc.ensure_services();
        doc
    }

    pub fn from_place_bytes(bytes: &[u8], title: String) -> Result<Self, String> {
        let mut doc = Self::from_dom(Self::decode(bytes)?, DocKind::Place, None, title);
        doc.ensure_services();
        Ok(doc)
    }

    /// Every Roblox DataModel has these services, whatever the file lists
    /// (a place file may hold only a few, e.g. ReplicatedStorage,
    /// ServerScriptService and StarterPlayer): Studio makes the missing ones
    /// when it loads the place, and Workspace always has a Terrain and a
    /// Camera that is its CurrentCamera. Returns the services added.
    pub fn ensure_services(&mut self) -> Vec<&'static str> {
        if self.kind != DocKind::Place {
            return Vec::new();
        }
        let root = self.dom.root_ref();
        let mut added = Vec::new();
        for svc in mech::ALWAYS_SERVICES {
            if self.find_child(root, svc).is_none() {
                self.dom
                    .insert(root, InstanceBuilder::new(*svc).with_name(*svc));
                added.push(*svc);
            }
        }
        // The rest of the services a real DataModel is born with
        // (mech::DATAMODEL_SERVICES, measured from Studio's own output):
        // Stats, HttpService, Chat, Debris and the like. They were only ever
        // created on first GetService, so `game:GetChildren()` and
        // `game:FindFirstChild("Stats")` disagreed with a real place, and
        // live sync had to bind the server's singleton to one made on
        // demand. Inserting them here matches the official boot path (the
        // 0.735 dispatch map shows create/createDangerous_DEPRECATED
        // specializations for nearly all of them) and is idempotent, so a
        // file that already carries them never grows a duplicate.
        for svc in mech::DATAMODEL_SERVICES {
            if self.find_child(root, svc).is_none() {
                self.dom
                    .insert(root, InstanceBuilder::new(*svc).with_name(*svc));
                added.push(*svc);
            }
        }
        if let Some(sp) = self.find_child(root, "StarterPlayer") {
            for svc in ["StarterPlayerScripts", "StarterCharacterScripts"] {
                if self.find_child(sp, svc).is_none() {
                    self.dom.insert(sp, InstanceBuilder::new(svc).with_name(svc));
                }
            }
        }
        if let Some(ws) = self.workspace() {
            if self.find_child(ws, "Terrain").is_none() {
                self.dom
                    .insert(ws, InstanceBuilder::new("Terrain").with_name("Terrain"));
            }
        }
        self.ensure_current_camera();
        // A place saved without LightingStyle: Studio takes it from
        // Technology (tools/fidelity: Place A, which saves neither, reads Soft
        // with PrioritizeLightingQuality false; the control place, Future,
        // reads Realistic with it true; Place B, ShadowMap, Soft with it true).
        if let Some(l) = self.find_child(root, "Lighting") {
            if let Some(i) = self.dom.get_by_ref_mut(l) {
                let key = |k: &str| rbx_dom_weak::ustr(k);
                if !i.properties.contains_key(&key("LightingStyle")) {
                    // Neither saved (Place A: its chapel is built at run time)
                    // reads Soft too; a place Studio already migrated keeps
                    // the constructor's (lighting_style_default).
                    let (style, quality) = lighting_style_default(i);
                    i.properties.insert(key("LightingStyle"), Variant::Enum(rbx_dom_weak::types::Enum::from_u32(style)));
                    if !i.properties.contains_key(&key("PrioritizeLightingQuality")) {
                        i.properties.insert(key("PrioritizeLightingQuality"), Variant::Bool(quality));
                    }
                }
            }
        }
        added
    }

    /// Workspace.CurrentCamera: Studio makes the edit camera itself, in every
    /// DataModel (a Team Create server never sends one: the 2026-11-20 FTF
    /// [DEV] join has no Camera record). Made in place, not as an edit.
    pub fn ensure_current_camera(&mut self) -> Option<Ref> {
        let ws = self.workspace()?;
        if let Some(Variant::Ref(c)) = self.prop(ws, "CurrentCamera") {
            if self.exists(c) {
                return Some(c);
            }
        }
        let cam = self.find_child(ws, "Camera").unwrap_or_else(|| {
            self.dom.insert(
                ws,
                InstanceBuilder::new("Camera").with_name("Camera").with_property("FieldOfView", mech::FOV_DEG),
            )
        });
        if let Some(i) = self.dom.get_by_ref_mut(ws) {
            i.properties.insert(rbx_dom_weak::ustr("CurrentCamera"), Variant::Ref(cam));
        }
        Some(cam)
    }

    pub fn encode(&self, refs: &[Ref], xml: bool) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        if xml {
            rbx_xml::to_writer_default(&mut out, &self.dom, refs).map_err(|e| e.to_string())?;
        } else {
            rbx_binary::to_writer(&mut out, &self.dom, refs).map_err(|e| e.to_string())?;
        }
        Ok(out)
    }

    /// The whole document in its file format (place or model). Studio's
    /// session services that plugins fill (PluginGuiService's widgets,
    /// CoreGui) aren't saved, as in Studio.
    pub fn encode_all(&self, xml: bool) -> Result<Vec<u8>, String> {
        self.encode(&self.save_roots(), xml)
    }

    /// Copies the saveable tree so background serialization sees the revision
    /// that was submitted, while the editor keeps working on the original.
    pub fn save_snapshot(&self) -> (WeakDom, Vec<Ref>) {
        let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
        let roots = self.dom.clone_multiple_into_external(&self.save_roots(), &mut dom);
        (dom, roots)
    }

    pub fn save_roots(&self) -> Vec<Ref> {
        self.dom
            .root()
            .children()
            .iter()
            .copied()
            .filter(|c| !self.dom.get_by_ref(*c).is_some_and(|i| UNSAVED_SERVICES.contains(&i.class.as_str())))
            .collect()
    }

    pub fn save_to(&mut self, path: &Path) -> Result<(), String> {
        let (kind, xml) = Self::kind_for(path).ok_or("save as .rbxl, .rbxlx, .rbxm or .rbxmx")?;
        let bytes = self.encode_all(xml)?;
        std::fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))?;
        self.kind = kind;
        self.path = Some(path.to_path_buf());
        self.title = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.saved_revision = self.revision;
        Ok(())
    }

    /// Writes only the given instances as a model file.
    pub fn save_selection_to(&self, refs: &[Ref], path: &Path) -> Result<(), String> {
        let xml = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("rbxmx"));
        let bytes = self.encode(&self.top_level(refs), xml)?;
        std::fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn dirty(&self) -> bool {
        self.revision != self.saved_revision
    }

    /// Marks the document saved as of `revision` (a save that ran in the
    /// background: edits made since stay unsaved).
    pub fn mark_saved_at(&mut self, revision: u64) {
        self.saved_revision = revision;
    }

    // ---------------------------------------------------------------- queries

    fn lookup_child(&self, parent: Ref, find: impl FnOnce(&ChildLookup) -> Option<Ref>) -> Option<Ref> {
        let children = self.dom.get_by_ref(parent)?.children();
        if children.is_empty() { return None; }
        {
            let lookups = self.child_lookups.read().unwrap();
            if let Some(index) = lookups.parents.get(&parent).filter(|i| i.entries.len() == children.len()) {
                return find(index);
            }
        }
        let mut lookups = self.child_lookups.write().unwrap();
        if lookups.parents.get(&parent).is_none_or(|i| i.entries.len() != children.len()) {
            lookups.invalidate(parent);
            let mut index = ChildLookup::default();
            for &r in children {
                if let Some(inst) = self.dom.get_by_ref(r) {
                    index.insert(inst, None);
                    lookups.locations.insert(r, parent);
                }
            }
            lookups.parents.insert(parent, index);
        }
        find(lookups.parents.get(&parent)?)
    }

    pub fn find_child(&self, parent: Ref, class: &str) -> Option<Ref> {
        let key = Ustr::from_existing(class)?;
        self.lookup_child(parent, |i| i.classes.get(&key)?.first.map(|(_, r)| r))
    }

    pub fn find_child_which_is_a(&self, parent: Ref, class: &str, allowed: impl FnMut(Ref) -> bool) -> Option<Ref> {
        self.lookup_child(parent, |i| i.bases.get(&Ustr::from_existing(class)?)?.find(allowed))
    }

    pub fn find_child_named(&self, parent: Ref, name: &str) -> Option<Ref> {
        self.find_child_named_where(parent, name, |_| true)
    }

    pub fn find_child_named_where(&self, parent: Ref, name: &str, allowed: impl FnMut(Ref) -> bool) -> Option<Ref> {
        self.lookup_child(parent, |i| i.names.get(name)?.find(allowed))
    }

    /// First descendant of `ancestor` with this name.
    pub fn find_named(&self, ancestor: Ref, name: &str) -> Option<Ref> {
        // (A ref from the other DataModel, or a removed one: nothing here.)
        self.dom.get_by_ref(ancestor)?;
        self.dom
            .descendants_of(ancestor)
            .find(|i| i.referent() != ancestor && i.name == name)
            .map(|i| i.referent())
    }

    pub fn workspace(&self) -> Option<Ref> {
        self.find_child(self.dom.root_ref(), "Workspace")
    }

    /// Where new objects go: Workspace for places, the root for models.
    pub fn default_parent(&self) -> Ref {
        match self.kind {
            DocKind::Place => self.workspace().unwrap_or_else(|| self.dom.root_ref()),
            DocKind::Model => self.dom.root_ref(),
        }
    }

    #[inline]
    pub fn exists(&self, r: Ref) -> bool {
        self.dom.get_by_ref(r).is_some()
    }

    /// Whether `r` is in the 3D world under Workspace `ws`: a descendant
    /// not inside a ViewportFrame (whose parts, lights and effects are its
    /// own, vf_render.rs, even on a SurfaceGui under Workspace).
    pub fn in_world(&self, ws: Ref, r: Ref) -> bool {
        let mut cur = self.dom.get_by_ref(r).map(|i| i.parent());
        while let Some(p) = cur {
            if p.is_none() {
                return false;
            }
            if p == ws {
                return true;
            }
            let i = self.dom.get_by_ref(p);
            if i.is_some_and(|i| i.class == "ViewportFrame") {
                return false;
            }
            cur = i.map(|i| i.parent());
        }
        false
    }

    pub fn is_ancestor(&self, ancestor: Ref, of: Ref) -> bool {
        let mut cur = self.dom.get_by_ref(of).map(|i| i.parent());
        while let Some(p) = cur {
            if p.is_none() {
                return false;
            }
            if p == ancestor {
                return true;
            }
            cur = self.dom.get_by_ref(p).map(|i| i.parent());
        }
        false
    }

    /// Drops refs whose ancestor is also in the list (for copy/move/delete).
    pub fn top_level(&self, refs: &[Ref]) -> Vec<Ref> {
        refs.iter()
            .copied()
            .filter(|r| self.exists(*r) && !refs.iter().any(|a| a != r && self.is_ancestor(*a, *r)))
            .collect()
    }

    #[inline]
    pub fn class_of(&self, r: Ref) -> Option<Ustr> {
        self.dom.get_by_ref(r).map(|i| i.class)
    }

    /// **Whose simulation moves this part** — Roblox's network ownership, as a
    /// joined client has to decide it.
    ///
    /// Roblox does not simulate a client's world on the client. The server
    /// simulates every assembly and replicates its `CFrame` / `ReplicationPV`;
    /// a client simulates only what it *owns*, and it owns what the server hands
    /// it: its own character, and (`SetNetworkOwner(player)`) a handful of loose
    /// assemblies — a car's chassis, a pushed crate, a dropped ball. Everything
    /// else arrives as motion, and a local solver under it is a second
    /// simulation of somebody else's world: a part the server is holding still
    /// falls here, and a part the server is dropping hovers because this side's
    /// solver disagreed about the floor.
    ///
    /// So a part is simulated locally when
    ///
    /// 1. this document is not a joined one at all (`owner()` is `None`: an edit
    ///    place, Play Solo's server, a self-test), so every part is this
    ///    process's; or
    /// 2. this client's scripts made it — it is not in `replicated_peer`, so no
    ///    other machine has it and nobody can send its pose; or
    /// 3. its root's `NetworkOwnerV3` matches our known peer, or it is the
    ///    authoritative LocalPlayer.Character's assembly and has a received
    ///    owner different from replicated Terrain's server-local owner. The
    ///    Terrain heuristic never grants authority over unrelated assemblies.
    ///
    /// A part the server owns *and* a part owned by another player are the same
    /// answer here — not ours; their pose arrives from the server, and this side
    /// only draws them.
    ///
    /// `root` is the assembly's root part (`AssemblyRootPart`, or the part
    /// itself), which is what `NetworkOwnerV3` is read from: ownership is an
    /// assembly's, not a part's, and a welded chassis part carries none of its
    /// own.
    pub fn owner(&self) -> Option<Owner> {
        if self.replicated_peer.is_empty() {
            return None;
        }
        let server_owner = self.workspace()
            .and_then(|ws| self.find_child(ws, "Terrain"))
            .filter(|terrain| self.replicated_peer.contains_key(terrain))
            .and_then(|terrain| peer_of(self.prop(terrain, "NetworkOwnerV3")));
        let local_character_root = self.find_child(self.dom.root_ref(), "Players")
            .and_then(|players| match self.prop(players, "LocalPlayer") {
                Some(Variant::Ref(player)) if self.exists(player) => Some(player),
                _ => None,
            })
            .and_then(|player| match self.prop(player, "Character") {
                Some(Variant::Ref(character)) if self.exists(character) => Some(character),
                _ => None,
            })
            .and_then(|character| {
                let root = self.character_root(character)?;
                let assembly = self.character_assembly_root(character, root);
                self.replicated_peer.contains_key(&assembly).then_some(assembly)
            });
        Some(Owner { self_peer: self.self_peer, local_character_root, server_owner })
    }

    /// Finds the `Humanoid` belonging to a character model (preferring a direct
    /// child, falling back to any descendant).
    pub fn character_humanoid(&self, model: Ref) -> Option<Ref> {
        let inst = self.dom.get_by_ref(model)?;
        inst.children()
            .iter()
            .copied()
            .find(|&c| self.class_of(c).is_some_and(|k| k == "Humanoid"))
            .or_else(|| {
                self.dom
                    .descendants_of(model)
                    .find(|i| i.referent() != model && i.class == "Humanoid")
                    .map(|i| i.referent())
            })
    }

    /// Finds a `BasePart` named `name` inside `model` (direct child first, then
    /// descendant).
    fn find_named_part(&self, model: Ref, name: &str) -> Option<Ref> {
        let inst = self.dom.get_by_ref(model)?;
        inst.children()
            .iter()
            .copied()
            .find(|&c| {
                self.dom
                    .get_by_ref(c)
                    .is_some_and(|i| i.name == name && is_a(&i.class, "BasePart"))
            })
            .or_else(|| {
                self.dom
                    .descendants_of(model)
                    .find(|i| i.referent() != model && i.name == name && is_a(&i.class, "BasePart"))
                    .map(|i| i.referent())
            })
    }

    /// Whether `model` is an R15 character rig.
    ///
    /// Honors an explicitly set `Humanoid.RigType` property first (so custom
    /// R15 rigs without `UpperTorso` stay R15 and custom R6 rigs stay R6), and
    /// falls back to the presence of `UpperTorso` / `LowerTorso` when `RigType`
    /// was omitted.
    pub fn character_is_r15(&self, model: Ref) -> bool {
        if let Some(h) = self.character_humanoid(model) {
            if let Some(Variant::Enum(e)) = self
                .dom
                .get_by_ref(h)
                .and_then(|i| i.properties.get(&ustr("RigType")))
            {
                return e.to_u32() != 0;
            }
        }
        self.find_named_part(model, "UpperTorso").is_some()
            || self.find_named_part(model, "LowerTorso").is_some()
    }

    /// Resolves the root `BasePart` of a character model, supporting standard
    /// R6/R15 rigs as well as custom rigs:
    /// 1. Explicit `Humanoid.RootPart` inside `model`
    /// 2. `HumanoidRootPart` inside `model`
    /// 3. `UpperTorso` / `LowerTorso` (only when `Humanoid.RigType` is
    ///    explicitly `R15`), otherwise `Torso`
    /// 4. `Model.PrimaryPart` inside `model`
    pub fn character_root(&self, model: Ref) -> Option<Ref> {
        let valid_part = |r: Ref| -> Option<Ref> {
            (self.exists(r)
                && self.is_ancestor(model, r)
                && self.class_of(r).is_some_and(|c| is_a(&c, "BasePart")))
            .then_some(r)
        };
        let humanoid = self.character_humanoid(model);
        if let Some(h) = humanoid {
            if let Some(Variant::Ref(r)) = self.prop(h, "RootPart") {
                if let Some(part) = valid_part(r) {
                    return Some(part);
                }
            }
        }
        if let Some(hrp) = self.find_named_part(model, "HumanoidRootPart") {
            return Some(hrp);
        }
        let explicit_r15 = humanoid
            .and_then(|h| self.dom.get_by_ref(h)?.properties.get(&ustr("RigType")))
            .and_then(|v| match v {
                Variant::Enum(e) => Some(e.to_u32() != 0),
                _ => None,
            })
            .unwrap_or(false);
        if explicit_r15 {
            if let Some(ut) = self
                .find_named_part(model, "UpperTorso")
                .or_else(|| self.find_named_part(model, "LowerTorso"))
            {
                return Some(ut);
            }
        } else if let Some(torso) = self.find_named_part(model, "Torso") {
            return Some(torso);
        }
        if let Some(Variant::Ref(primary)) = self.prop(model, "PrimaryPart") {
            if let Some(part) = valid_part(primary) {
                return Some(part);
            }
        }
        None
    }

    /// Returns the server-replicated `BasePart.PhysicsRepRootPart` for `part`
    /// when set to a live `BasePart` (Roblox 0.735 `WorkspaceSynchHelper` /
    /// `PhysicsReceiverS2` authoritative assembly replication root).
    pub fn physics_rep_root(&self, part: Ref) -> Option<Ref> {
        let rep_key = ustr("PhysicsRepRootPart");
        match self.dom.get_by_ref(part)?.properties.get(&rep_key) {
            Some(Variant::Ref(r))
                if r.is_some()
                    && self.exists(*r)
                    && self.class_of(*r).is_some_and(|c| is_a(&c, "BasePart")) =>
            {
                Some(*r)
            }
            _ => None,
        }
    }

    /// Resolves the physics assembly root for a character's `root` part (the
    /// part carrying `NetworkOwnerV3` on live servers).
    ///
    /// On live Roblox servers `AssemblyRootPart` is `NotReplicated`, while
    /// `PhysicsRepRootPart` explicitly identifies the replicated assembly root
    /// when set. Custom rigs whose largest/highest-`RootPriority` welded part
    /// is not `HumanoidRootPart` carry their ownership grant on that part.
    pub fn character_assembly_root(&self, model: Ref, root: Ref) -> Ref {
        if let Some(Variant::Ref(a)) = self.prop(root, "AssemblyRootPart") {
            if self.exists(a) && self.class_of(a).is_some_and(|c| is_a(&c, "BasePart")) {
                return a;
            }
        }
        // An explicit `NetworkOwnerV3` stamp on `root` itself identifies the
        // part this client (or the server) simulates the assembly from — the
        // preference the component walk below has always had. It must outrank
        // `PhysicsRepRootPart`: that property only says whose CFrame the
        // server replicates for the assembly, and returning an unstamped rep
        // part here breaks every ownership check that reads the stamp back
        // off the returned root (`Owner::owns`, `live_character_owned`), so a
        // locally owned character starts being treated as a remote one and
        // its HumanoidRootPart is posed from the wrong part.
        if peer_of(self.prop(root, "NetworkOwnerV3")).is_some() {
            return root;
        }
        if let Some(rep_root) = self.physics_rep_root(root) {
            if self.is_ancestor(model, rep_root)
                || self.workspace().is_some_and(|ws| self.is_ancestor(ws, rep_root))
            {
                return rep_root;
            }
        }
        if !self.exists(model) || !self.exists(root) {
            return root;
        }
        // Collect enabled rigid/motor joints inside `model` to find the
        // connected welded assembly containing `root`.
        let mut edges: Vec<(Ref, Ref)> = Vec::new();
        for inst in self.dom.descendants_of(model) {
            let jr = inst.referent();
            if crate::body::joint_enabled(self, jr) {
                if let Some((a, b)) = crate::body::joint_parts(self, jr) {
                    if self.exists(a) && self.exists(b) {
                        edges.push((a, b));
                    }
                }
            }
        }
        let mut component: Vec<Ref> = vec![root];
        let mut cursor = 0usize;
        while cursor < component.len() {
            let cur = component[cursor];
            cursor += 1;
            for &(a, b) in &edges {
                let next = if a == cur {
                    Some(b)
                } else if b == cur {
                    Some(a)
                } else {
                    None
                };
                if let Some(n) = next {
                    if !component.contains(&n)
                        && self.class_of(n).is_some_and(|c| is_a(&c, "BasePart"))
                    {
                        component.push(n);
                    }
                }
            }
        }
        if component.len() <= 1 {
            return root;
        }
        // Any anchored part anchors the entire welded assembly.
        if let Some(&anchored) = component
            .iter()
            .find(|&&p| matches!(self.prop(p, "Anchored"), Some(Variant::Bool(true))))
        {
            return anchored;
        }
        let has_explicit_owner = |p: Ref| -> bool {
            self.dom
                .get_by_ref(p)
                .and_then(|i| i.properties.get(&ustr("NetworkOwnerV3")))
                .and_then(|v| peer_of(Some(v.clone())))
                .is_some()
        };
        // In a replicated session, the server stamps `NetworkOwnerV3` on its
        // chosen assembly root. Prefer `root` if it carries an explicit owner,
        // otherwise pick the highest-priority welded part carrying one.
        let candidates: Vec<Ref> = if !self.replicated_peer.is_empty() {
            if has_explicit_owner(root) {
                return root;
            }
            let owned: Vec<Ref> = component
                .iter()
                .copied()
                .filter(|&p| has_explicit_owner(p))
                .collect();
            if owned.is_empty() {
                component
            } else {
                owned
            }
        } else {
            component
        };
        let rank = |p: Ref| -> (bool, i32, bool, f32, f32) {
            let massless = matches!(self.prop(p, "Massless"), Some(Variant::Bool(true)));
            let priority = match self.prop(p, "RootPriority") {
                Some(Variant::Int32(n)) => n,
                Some(Variant::Int64(n)) => n as i32,
                Some(Variant::Float32(f)) => f as i32,
                Some(Variant::Float64(f)) => f as i32,
                _ => 0,
            };
            let size = match self.prop(p, "Size") {
                Some(Variant::Vector3(v)) => Vec3::new(v.x, v.y, v.z),
                _ => Vec3::ONE,
            };
            (
                !massless,
                priority,
                p == root,
                size.x * size.y * size.z,
                size.max_element(),
            )
        };
        let mut best = candidates[0];
        let mut best_rank = rank(best);
        for &p in &candidates[1..] {
            let r = rank(p);
            let better = (r.0, r.1, r.2) > (best_rank.0, best_rank.1, best_rank.2)
                || ((r.0, r.1, r.2) == (best_rank.0, best_rank.1, best_rank.2)
                    && (r.3 > best_rank.3 + 1e-6
                        || ((r.3 - best_rank.3).abs() <= 1e-6 && r.4 > best_rank.4)));
            if better {
                best = p;
                best_rank = r;
            }
        }
        best
    }

    /// Advance the batch counter at the start of a `Live::apply` batch so
    /// simultaneous spawn writes share a batch id while subsequent server
    /// movement updates stand out cleanly.
    pub fn begin_replicated_batch(&mut self) {
        self.replicated_batch = self.replicated_batch.wrapping_add(1).max(1);
    }

    /// Record a server-replicated `BasePart.CFrame` write (`physics = true`
    /// when it arrived via `_physics_fields` / `0x85` physics datagrams).
    pub fn note_replicated_cframe(&mut self, part: Ref, physics: bool) {
        self.replicated_cframe_counter = self.replicated_cframe_counter.wrapping_add(1).max(1);
        let batch = self.replicated_batch.max(1);
        self.replicated_cframe_seq.insert(part, batch);
        if physics {
            self.physics_cframe_seq
                .insert(part, self.replicated_cframe_counter);
        }
    }

    /// Drop replicated `CFrame` tracking for a destroyed or replaced instance.
    pub fn forget_replicated_cframe(&mut self, part: Ref) {
        self.replicated_cframe_seq.remove(&part);
        self.physics_cframe_seq.remove(&part);
    }

    /// True when `model` is a `Model` directly holding a `Humanoid` or
    /// `AnimationController` (avatars, NPCs, and animated custom rigs).
    pub fn is_rig_model(&self, model: Ref) -> bool {
        let Some(inst) = self.dom.get_by_ref(model) else {
            return false;
        };
        inst.class == "Model"
            && inst.children().iter().any(|&c| {
                self.class_of(c)
                    .is_some_and(|k| k == "Humanoid" || k == "AnimationController")
            })
    }

    /// Nominal root `BasePart` of a `Humanoid` or `AnimationController` rig,
    /// supporting standard R6/R15 rigs and custom rigs (e.g. non-standard part
    /// names, nested `PrimaryPart`, or single-`MeshPart` skinned rigs).
    pub fn rig_nominal_root(&self, model: Ref) -> Option<Ref> {
        if let Some(root) = self.character_root(model) {
            return Some(root);
        }
        if let Some(part) = self
            .find_named_part(model, "RootPart")
            .or_else(|| self.find_named_part(model, "Root"))
        {
            return Some(part);
        }
        let mut jointed: Vec<Ref> = Vec::new();
        for inst in self.dom.descendants_of(model) {
            let jr = inst.referent();
            if crate::body::joint_enabled(self, jr) {
                if let Some((a, b)) = crate::body::joint_parts(self, jr) {
                    for p in [a, b] {
                        if self.exists(p)
                            && self.is_ancestor(model, p)
                            && self.class_of(p).is_some_and(|c| is_a(&c, "BasePart"))
                            && !jointed.contains(&p)
                        {
                            jointed.push(p);
                        }
                    }
                }
            }
        }
        let candidates: Vec<Ref> = if !jointed.is_empty() {
            jointed
        } else {
            self.dom
                .descendants_of(model)
                .filter(|i| is_a(&i.class, "BasePart") && i.class != "Terrain")
                .map(|i| i.referent())
                .collect()
        };
        if candidates.is_empty() {
            return None;
        }
        let rank = |p: Ref| -> (bool, bool, i32, f32, f32) {
            let anchored = matches!(self.prop(p, "Anchored"), Some(Variant::Bool(true)));
            let massless = matches!(self.prop(p, "Massless"), Some(Variant::Bool(true)));
            let priority = match self.prop(p, "RootPriority") {
                Some(Variant::Int32(n)) => n,
                Some(Variant::Int64(n)) => n as i32,
                Some(Variant::Float32(f)) => f as i32,
                Some(Variant::Float64(f)) => f as i32,
                _ => 0,
            };
            let size = match self.prop(p, "Size") {
                Some(Variant::Vector3(v)) => Vec3::new(v.x, v.y, v.z),
                _ => Vec3::ONE,
            };
            (
                anchored,
                !massless,
                priority,
                size.x * size.y * size.z,
                size.max_element(),
            )
        };
        let mut best = candidates[0];
        let mut best_rank = rank(best);
        for &p in &candidates[1..] {
            let r = rank(p);
            let better = (r.0, r.1, r.2) > (best_rank.0, best_rank.1, best_rank.2)
                || ((r.0, r.1, r.2) == (best_rank.0, best_rank.1, best_rank.2)
                    && (r.3 > best_rank.3 + 1e-6
                        || ((r.3 - best_rank.3).abs() <= 1e-6 && r.4 > best_rank.4)));
            if better {
                best = p;
                best_rank = r;
            }
        }
        Some(best)
    }

    /// Selects the live server-driven root among `candidates` (parts belonging
    /// to one rig) using received `0x85` physics and `0x83` `CFrame` updates.
    /// Returns `None` when none of `candidates` has received a server `CFrame`
    /// update yet.
    pub fn pick_replicated_root(&self, candidates: &[Ref], nominal: Option<Ref>) -> Option<Ref> {
        let mut best_phys: Option<(u64, bool, Ref)> = None;
        for &p in candidates {
            if let Some(&seq) = self.physics_cframe_seq.get(&p) {
                if seq > 0 && self.exists(p) {
                    let key = (seq, Some(p) == nominal);
                    if best_phys.is_none_or(|(bseq, bnom, _)| key > (bseq, bnom)) {
                        best_phys = Some((seq, Some(p) == nominal, p));
                    }
                }
            }
        }
        if let Some((_, _, p)) = best_phys {
            return Some(p);
        }
        let mut best_set: Option<(u64, bool, bool, Ref)> = None;
        for &p in candidates {
            if let Some(&batch) = self.replicated_cframe_seq.get(&p) {
                if batch > 0 && self.exists(p) {
                    let anchored = matches!(self.prop(p, "Anchored"), Some(Variant::Bool(true)));
                    let key = (batch, anchored, Some(p) == nominal);
                    if best_set.is_none_or(|(bb, ba, bn, _)| key > (bb, ba, bn)) {
                        best_set = Some((batch, anchored, Some(p) == nominal, p));
                    }
                }
            }
        }
        best_set.map(|(_, _, _, p)| p)
    }

    /// Live server-driven root `BasePart` for a replicated `Humanoid` or
    /// `AnimationController` rig.
    ///
    /// On custom rigs (e.g. dragons/creatures/bosses) the server's physics
    /// `AssemblyRootPart` or script-moved `Anchored` body part is frequently
    /// NOT `HumanoidRootPart`. Solving joints or interpolating from an
    /// un-updated `HumanoidRootPart` pins the entire rig at its join/spawn
    /// position every frame; this resolves the actual part the server moves.
    pub fn rig_live_root(&self, model: Ref) -> Option<Ref> {
        let nominal = self.rig_nominal_root(model);
        // The local character is posed by this client from its nominal root;
        // never re-root it onto the server's `PhysicsRepRootPart`. Posing
        // from the rep part reads ownership and CFrames off the wrong part
        // and makes the camera subject (bound to the nominal root) chase a
        // character that no longer moves. Remote rigs keep the rep root.
        // Only in a replicated session, and only for the model
        // `LocalPlayer.Character` actually names. Indexed child lookup +
        // two prop reads — deliberately not `owner()`, whose assembly
        // resolution walks the character subtree and would run per rig
        // per frame here.
        if !self.replicated_peer.is_empty() {
            let local_char = self.find_child(self.dom.root_ref(), "Players")
                .and_then(|players| match self.prop(players, "LocalPlayer") {
                    Some(Variant::Ref(player)) if self.exists(player) => Some(player),
                    _ => None,
                })
                .and_then(|player| match self.prop(player, "Character") {
                    Some(Variant::Ref(c)) if self.exists(c) => Some(c),
                    _ => None,
                });
            if local_char == Some(model) {
                return nominal;
            }
        }
        if let Some(nom) = nominal {
            if let Some(rep_root) = self.physics_rep_root(nom) {
                if self.is_ancestor(model, rep_root) {
                    return Some(rep_root);
                }
            }
        }
        if !self.physics_cframe_seq.is_empty() || !self.replicated_cframe_seq.is_empty() {
            let mut jointed: Vec<Ref> = Vec::new();
            let mut rep_root_hint: Option<Ref> = None;
            for inst in self.dom.descendants_of(model) {
                let jr = inst.referent();
                if rep_root_hint.is_none() && is_a(&inst.class, "BasePart") {
                    if let Some(rr) = self.physics_rep_root(jr) {
                        if self.is_ancestor(model, rr) {
                            rep_root_hint = Some(rr);
                        }
                    }
                }
                if crate::body::joint_enabled(self, jr) {
                    if let Some((a, b)) = crate::body::joint_parts(self, jr) {
                        for p in [a, b] {
                            if self.exists(p)
                                && self.is_ancestor(model, p)
                                && self.class_of(p).is_some_and(|c| is_a(&c, "BasePart"))
                                && !jointed.contains(&p)
                            {
                                jointed.push(p);
                            }
                        }
                    }
                }
            }
            if !jointed.is_empty() {
                if let Some(p) = self.pick_replicated_root(&jointed, rep_root_hint.or(nominal)) {
                    return Some(p);
                }
            } else {
                let parts: Vec<Ref> = self
                    .dom
                    .descendants_of(model)
                    .filter(|i| is_a(&i.class, "BasePart") && i.class != "Terrain")
                    .map(|i| i.referent())
                    .collect();
                if let Some(p) = self.pick_replicated_root(&parts, rep_root_hint.or(nominal)) {
                    return Some(p);
                }
            }
            if let Some(rr) = rep_root_hint {
                return Some(rr);
            }
        }
        if let Some(nom) = nominal {
            if !self.replicated_peer.is_empty() && self.replicated_peer.contains_key(&nom) {
                return Some(self.character_assembly_root(model, nom));
            }
            return Some(nom);
        }
        None
    }

    /// Whether physics should integrate `r` (with `root` its assembly root):
    /// [`Document::owner`]'s rule 2 and 3.
    ///
    /// A caller that has already established `owner().is_some()` passes the
    /// `Owner` it took; the two-argument form is for the places that read a
    /// part without one.
    pub fn is_local_physics(&self, r: Ref, root: Ref) -> bool {
        let Some(owner) = self.owner() else { return true };
        owner.owns(self, r, root)
    }

    /// `class_of`, also for an instance removed to limbo.
    pub fn class_any(&self, r: Ref) -> Option<Ustr> {
        self.dom.get_by_ref(r).or_else(|| self.limbo.get_by_ref(r)).map(|i| i.class)
    }

    /// Reads a property, falling back to the class default.
    #[inline]
    pub fn prop(&self, r: Ref, name: &str) -> Option<Variant> {
        self.prop_key(r, ustr(name))
    }

    /// `prop` by an already interned name (the runtime's member routes).
    pub fn prop_key(&self, r: Ref, key: rbx_dom_weak::Ustr) -> Option<Variant> {
        let name = key.as_str();
        let inst = self.dom.get_by_ref(r)?;
        if inst.class == "ScreenGui" && matches!(name, "IgnoreGuiInset" | "ScreenInsets") {
            return Some(screen_insets_read(inst, name));
        }
        if let Some(v) = inst.properties.get(&key) {
            return Some(v.clone());
        }
        // Reflection's Terrain.MaterialColors default describes the legacy
        // palette. A modern place with no saved blob uses the 2022 tints.
        if inst.class == "Terrain" && name == "MaterialColors" && use_2022_materials(self) {
            return Some(Variant::MaterialColors(crate::terrain_mat::default_colors_2022()));
        }
        if inst.class == "Lighting" && matches!(name, "LightingStyle" | "PrioritizeLightingQuality") {
            let (style, quality) = lighting_style_default(inst);
            return Some(if name == "LightingStyle" {
                Variant::Enum(rbx_dom_weak::types::Enum::from_u32(style))
            } else {
                Variant::Bool(quality)
            });
        }
        // What doesn't depend on the instance (aliases, class defaults) is
        // worked out once per (class, name): the reflection walks it takes
        // were ~50 µs a part when a 50k-part map was cloned in.
        let plan = prop_plan(inst.class, key)?;
        if let Some(alt) = plan.stored_as {
            if let Some(v) = inst.properties.get(&alt) {
                return Some(v.clone());
            }
        }
        // Newer files keep asset ids in Content twins (MeshId → MeshContent …);
        // a saved twin wins over any class default.
        match plan.twin.and_then(|t| inst.properties.get(&t)) {
            Some(Variant::Content(c)) => {
                if let Some(uri) = c.as_uri() {
                    return Some(Variant::ContentId(rbx_dom_weak::types::ContentId::from(
                        uri.to_string(),
                    )));
                }
                // An EditableImage / EditableMesh (runtime/editable.rs): its
                // current generated id; this instance redraws on its writes.
                if let Some(uri) = c
                    .as_object()
                    .and_then(|o| crate::editable_source::content_uri(o, Some((r, name))))
                {
                    return Some(Variant::ContentId(rbx_dom_weak::types::ContentId::from(uri)));
                }
                // Stored empty (Team Create sends SunTextureContent ""): the
                // empty id, not the constructor's texture.
                if c.as_object().is_none() {
                    return Some(Variant::ContentId(rbx_dom_weak::types::ContentId::from(String::new())));
                }
            }
            // Team Create's live stream gives Content twins as plain strings.
            Some(Variant::String(uri)) => {
                return Some(Variant::ContentId(rbx_dom_weak::types::ContentId::from(
                    uri.clone(),
                )));
            }
            _ => {}
        }
        if let Some(v) = &plan.fixed {
            return Some(v.clone());
        }
        // Not serialised itself: the value lives in its XML twin
        // (Humanoid.Health → Health_XML) or, for deprecated lowercase names,
        // in the current property (maxHealth → MaxHealth).
        if let Some(v) = inst.properties.get(&plan.xml) {
            return Some(v.clone());
        }
        if let Some(v) = &plan.xml_default {
            return Some(v.clone());
        }
        match &plan.upper {
            Some(u) => self.prop(r, u),
            None => None,
        }
    }

    pub fn can_edit_structure(&self, r: Ref) -> bool {
        r != self.dom.root_ref() && self.class_of(r).is_some_and(|c| !is_service(&c))
    }

    // ----------------------------------------------------------- undo / redo

    fn mark_change(&mut self, c: &Change) {
        match c {
            Change::Prop { r, name, .. } => self.mark_prop(*r, *name),
            Change::Name { r, .. } => self.mark_prop(*r, ustr("Name")),
            Change::Parent { r, .. }
            | Change::Create { r, .. }
            | Change::Remove { r, .. }
            | Change::Enter { r, .. }
            | Change::Destroy { r } => self.mark_tree(*r),
        }
    }

    fn apply(&mut self, c: &Change, forward: bool) {
        self.apply_inner(c, forward);
        self.mark_change(c);
    }

    fn apply_inner(&mut self, c: &Change, forward: bool) {
        match c {
            Change::Prop { r, name, old, new } => {
                let v = if forward { new } else { old };
                if let Some(inst) = self.dom.get_by_ref_mut(*r) {
                    match v {
                        Some(v) => {
                            inst.properties.insert(*name, v.clone());
                        }
                        None => {
                            inst.properties.remove(name);
                        }
                    }
                }
            }
            Change::Name { r, old, new } => {
                if let Some(inst) = self.dom.get_by_ref_mut(*r) {
                    inst.name = if forward { new.clone() } else { old.clone() };
                }
            }
            Change::Parent { r, old, new } | Change::Enter { r, old, new } => {
                let mut to = if forward { *new } else { *old };
                // Undoing an arrival whose old (orphan) parent is gone leaves
                // the DataModel parentless: Brushtool brushes clones through a
                // temporary Model it destroys right after.
                if !forward && matches!(c, Change::Enter { .. }) && to.is_some() && !self.exists(to) {
                    to = Ref::none();
                }
                // (A script's instance can go back to no parent at all.)
                if self.exists(*r) && (self.exists(to) || to.is_none()) && !(to.is_some() && self.is_ancestor(*r, to)) {
                    self.dom.transfer_within(*r, to);
                }
            }
            Change::Destroy { .. } => {}
            Change::Create { r, parent } | Change::Remove { r, parent } => {
                let into_dom = matches!(c, Change::Create { .. }) == forward;
                if into_dom {
                    if self.limbo.get_by_ref(*r).is_some() && self.exists(*parent) {
                        self.limbo.transfer(*r, &mut self.dom, *parent);
                    } else if self.exists(*r) && self.exists(*parent) && !self.is_ancestor(*r, *parent) {
                        // (Lent back to the document, parentless, because a
                        // plugin still holds it: plugin_host/edit_sync.rs.)
                        self.dom.transfer_within(*r, *parent);
                    }
                } else if self.exists(*r) {
                    let lr = self.limbo.root_ref();
                    self.dom.transfer(*r, &mut self.limbo, lr);
                }
            }
        }
    }

    /// Records an already-applied command. Commands with the same merge key
    /// within a short window fold together (dragging a number, typing).
    fn push(&mut self, label: impl Into<String>, changes: Vec<Change>, merge_key: Option<String>) {
        if changes.is_empty() {
            return;
        }
        for c in &changes {
            self.mark_change(c);
        }
        if self.is_live_replica() {
            // A live-join replica keeps no undo (doc_history.rs): the edit
            // stays applied, and what it removed is freed, not kept in limbo.
            for c in &changes {
                if let Change::Remove { r, .. } = c {
                    if self.limbo.get_by_ref(*r).is_some() {
                        self.limbo.destroy(*r);
                    }
                }
            }
            return;
        }
        // What scripts changed since their last waypoint joins the
        // person's step (Studio: Ctrl+Z after a plugin's change and a
        // Delete reverts both).
        let mut changes = changes;
        let pending = self.take_pending_for_step();
        if !pending.is_empty() {
            changes.splice(0..0, pending);
        }
        self.redo.clear();
        let now = Instant::now();
        if let (Some(key), Some(last)) = (&merge_key, self.undo.last_mut()) {
            if last.merge_key.as_ref() == Some(key)
                && now.duration_since(last.at) < Duration::from_millis(mech::UNDO_MERGE_MS)
            {
                for c in changes {
                    if let Change::Prop { r, name, new, .. } = &c {
                        if let Some(Change::Prop { new: n, .. }) = last.changes.iter_mut().find(|e| matches!(e, Change::Prop { r: r2, name: n2, .. } if r2 == r && n2 == name)) {
                            *n = new.clone();
                            continue;
                        }
                    }
                    last.changes.push(c);
                }
                last.at = now;
                return;
            }
        }
        let sel_before = self.selection.clone();
        self.undo.push(Command {
            label: label.into(),
            changes,
            merge_key,
            at: now,
            sel_before,
            sel_after: Vec::new(),
            display: None,
        });
        if self.undo.len() > mech::UNDO_LIMIT {
            self.undo.remove(0);
        }
    }

    /// How many undo steps there are.
    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    pub fn can_undo(&self) -> Option<&str> {
        self.undo.last().map(|c| c.label.as_str())
    }

    pub fn can_redo(&self) -> Option<&str> {
        self.redo.last().map(|c| c.label.as_str())
    }

    pub fn undo(&mut self) -> Option<String> {
        self.history_undo_begin();
        let mut cmd = self.undo.pop()?;
        cmd.sel_after = self.selection.clone();
        for c in cmd.changes.iter().rev() {
            self.apply(c, false);
        }
        self.revision += 1;
        self.selection = cmd.sel_before.clone();
        self.prune_selection();
        let label = cmd.display.clone().unwrap_or_else(|| cmd.label.clone());
        self.history_after(true, &cmd);
        self.redo.push(cmd);
        Some(label)
    }

    pub fn redo(&mut self) -> Option<String> {
        let mut cmd = self.redo.pop()?;
        for c in cmd.changes.iter() {
            self.apply(c, true);
        }
        self.revision += 1;
        self.selection = cmd.sel_after.clone();
        self.prune_selection();
        let label = cmd.display.clone().unwrap_or_else(|| cmd.label.clone());
        cmd.merge_key = None;
        self.history_after(false, &cmd);
        self.undo.push(cmd);
        Some(label)
    }

    /// Forgets undo history and marks the document unchanged.
    pub fn clear_history(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.chs_reset();
        self.saved_revision = self.revision;
    }

    fn prune_selection(&mut self) {
        let sel = std::mem::take(&mut self.selection);
        self.selection = sel
            .into_iter()
            .filter(|r| self.dom.get_by_ref(*r).is_some())
            .collect();
    }

    // ---------------------------------------------------------------- edits

    /// Sets properties on many instances as one undo step.
    pub fn set_props(
        &mut self,
        label: &str,
        edits: Vec<(Ref, Ustr, Variant)>,
        merge_key: Option<String>,
    ) {
        let mut changes = Vec::new();
        let mut edits = edits;
        let twins: Vec<_> = edits
            .iter()
            .filter_map(|(r, name, value)| {
                let class = self.dom.get_by_ref(*r)?.class;
                screen_insets_twin(class.as_str(), name.as_str(), value)
                    .or_else(|| lighting_time_twin(class.as_str(), name.as_str(), value))
                    .map(|(n, v)| (*r, ustr(n), v))
            })
            .collect();
        edits.extend(twins);
        for (r, name, value) in edits {
            let Some(inst) = self.dom.get_by_ref_mut(r) else {
                continue;
            };
            let old = inst.properties.insert(name, value.clone());
            if old.as_ref() != Some(&value) {
                changes.push(Change::Prop {
                    r,
                    name,
                    old,
                    new: Some(value),
                });
            }
        }
        self.push(label, changes, merge_key);
    }

    /// Records property values that were already changed live (gizmo drags).
    pub fn record_props(
        &mut self,
        label: &str,
        changes: Vec<(Ref, Ustr, Option<Variant>, Variant)>,
    ) {
        let changes = changes
            .into_iter()
            .filter(|(_, _, old, new)| old.as_ref() != Some(new))
            .map(|(r, name, old, new)| Change::Prop {
                r,
                name,
                old,
                new: Some(new),
            })
            .collect();
        self.push(label, changes, None);
    }

    /// Records a drag as one step: property values already changed live and
    /// instances already inserted (`(instance, parent)`, e.g. Join Surfaces welds).
    pub fn record_drag(
        &mut self,
        label: &str,
        changes: Vec<(Ref, Ustr, Option<Variant>, Variant)>,
        created: Vec<(Ref, Ref)>,
    ) {
        let mut all: Vec<Change> = changes
            .into_iter()
            .filter(|(_, _, old, new)| old.as_ref() != Some(new))
            .map(|(r, name, old, new)| Change::Prop { r, name, old, new: Some(new) })
            .collect();
        all.extend(created.into_iter().map(|(r, parent)| Change::Create { r, parent }));
        self.push(label, all, None);
    }

    /// Changes a property without recording undo (live preview while dragging).
    pub fn set_prop_live(&mut self, r: Ref, name: Ustr, value: Variant) {
        if let Some(inst) = self.dom.get_by_ref_mut(r) {
            inst.properties.insert(name, value);
            self.mark_prop(r, name);
        }
    }

    pub fn rename(&mut self, r: Ref, name: &str) {
        let Some(inst) = self.dom.get_by_ref_mut(r) else {
            return;
        };
        if inst.name == name {
            return;
        }
        let old = std::mem::replace(&mut inst.name, name.to_string());
        self.push(
            format!("Rename to {name}"),
            vec![Change::Name {
                r,
                old,
                new: name.into(),
            }],
            None,
        );
    }

    /// Moves instances under a new parent. Refuses cycles, services and the root.
    pub fn reparent(&mut self, refs: &[Ref], new_parent: Ref) -> usize {
        if !self.exists(new_parent) {
            return 0;
        }
        let mut changes = Vec::new();
        for r in self.top_level(refs) {
            if r == new_parent || self.is_ancestor(r, new_parent) || !self.can_edit_structure(r) {
                continue;
            }
            let old = self
                .dom
                .get_by_ref(r)
                .map(|i| i.parent())
                .unwrap_or_else(Ref::none);
            if old == new_parent {
                continue;
            }
            self.dom.transfer_within(r, new_parent);
            changes.push(Change::Parent {
                r,
                old,
                new: new_parent,
            });
        }
        let n = changes.len();
        self.push("Reparent", changes, None);
        n
    }

    pub fn insert(&mut self, parent: Ref, builder: InstanceBuilder) -> Ref {
        let parent = if self.exists(parent) {
            parent
        } else {
            self.default_parent()
        };
        let r = self.dom.insert(parent, builder);
        let class = self.class_of(r).map(|c| c.to_string()).unwrap_or_default();
        self.push(
            format!("Insert {class}"),
            vec![Change::Create { r, parent }],
            None,
        );
        r
    }

    pub fn remove(&mut self, refs: &[Ref]) -> usize {
        let mut changes = Vec::new();
        for r in self.top_level(refs) {
            if !self.can_edit_structure(r) {
                continue;
            }
            let parent = self
                .dom
                .get_by_ref(r)
                .map(|i| i.parent())
                .unwrap_or_else(Ref::none);
            let lr = self.limbo.root_ref();
            self.dom.transfer(r, &mut self.limbo, lr);
            changes.push(Change::Remove { r, parent });
        }
        let n = changes.len();
        self.push("Delete", changes, None);
        self.prune_selection();
        n
    }

    /// Serialises instances into clipboard bytes (binary model format).
    pub fn copy(&self, refs: &[Ref]) -> Option<Vec<u8>> {
        let top: Vec<Ref> = self
            .top_level(refs)
            .into_iter()
            .filter(|r| self.can_edit_structure(*r))
            .collect();
        if top.is_empty() {
            return None;
        }
        self.encode(&top, false).ok()
    }

    /// Gives every script in these subtrees a new ScriptGuid, as Studio does
    /// for a paste, duplicate or insert (Studio parity; tools that track
    /// scripts by ScriptGuid need them unique).
    pub fn renew_script_guids(&mut self, roots: &[Ref]) {
        let mut targets = Vec::new();
        for &root in roots {
            for r in self.subtree(root) {
                if matches!(self.dom.get_by_ref(r).and_then(|i| i.properties.get(&Ustr::from("ScriptGuid"))), Some(Variant::String(g)) if !g.is_empty()) {
                    targets.push(r);
                }
            }
        }
        for r in targets {
            if let Some(i) = self.dom.get_by_ref_mut(r) {
                i.properties.insert("ScriptGuid".into(), Variant::String(new_script_guid()));
            }
        }
    }

    /// Inserts clipboard bytes under `parent`; returns the new top-level refs.
    pub fn paste(&mut self, bytes: &[u8], parent: Ref, label: &str) -> Vec<Ref> {
        let Ok(mut tmp) = Self::decode(bytes) else {
            return Vec::new();
        };
        let parent = if self.exists(parent) {
            parent
        } else {
            self.default_parent()
        };
        let roots = tmp.root().children().to_vec();
        let mut changes = Vec::new();
        for r in &roots {
            tmp.transfer(*r, &mut self.dom, parent);
            changes.push(Change::Create { r: *r, parent });
        }
        self.renew_script_guids(&roots);
        self.push(label, changes, None);
        roots
    }

    /// Inserts several groups of model bytes, each under its own parent,
    /// as one undo step (the Toolbox's insert: a Sky goes to Lighting, the
    /// rest to Workspace, one waypoint). Returns the new top-level refs.
    pub fn paste_groups(&mut self, groups: Vec<(Vec<u8>, Ref)>, label: &str) -> Vec<Ref> {
        let mut changes = Vec::new();
        let mut out = Vec::new();
        for (bytes, parent) in groups {
            let Ok(mut tmp) = Self::decode(&bytes) else { continue };
            let parent = if self.exists(parent) { parent } else { self.default_parent() };
            let roots = tmp.root().children().to_vec();
            for r in &roots {
                tmp.transfer(*r, &mut self.dom, parent);
                changes.push(Change::Create { r: *r, parent });
            }
            out.extend(roots);
        }
        self.renew_script_guids(&out);
        self.push(label, changes, None);
        out
    }

    /// Duplicates each instance next to the original.
    pub fn duplicate(&mut self, refs: &[Ref]) -> Vec<Ref> {
        let mut out = Vec::new();
        let mut changes = Vec::new();
        for r in self.top_level(refs) {
            if !self.can_edit_structure(r) {
                continue;
            }
            let parent = self
                .dom
                .get_by_ref(r)
                .map(|i| i.parent())
                .unwrap_or_else(Ref::none);
            let Ok(bytes) = self.encode(&[r], false) else {
                continue;
            };
            let Ok(mut tmp) = Self::decode(&bytes) else {
                continue;
            };
            for nr in tmp.root().children().to_vec() {
                tmp.transfer(nr, &mut self.dom, parent);
                changes.push(Change::Create { r: nr, parent });
                out.push(nr);
            }
        }
        self.renew_script_guids(&out);
        self.push("Duplicate", changes, None);
        out
    }

    /// Studio `GroupSelectionAction` (`Studio.SystemMenu.Title.GroupAsFrame`):
    /// groups into a `Frame` when at least one selected instance is a `GuiObject`
    /// and none is a `BasePart`; otherwise groups into a `Model`.
    pub fn should_group_as_frame(&self, refs: &[Ref]) -> bool {
        let mut any_gui = false;
        for r in self.top_level(refs) {
            if !self.can_edit_structure(r) {
                continue;
            }
            if let Some(c) = self.class_of(r) {
                if is_a(&c, "BasePart") {
                    return false;
                }
                if is_a(&c, "GuiObject") {
                    any_gui = true;
                }
            }
        }
        any_gui
    }

    /// Lowest common ancestor of `refs`' parents.
    fn common_parent(&self, refs: &[Ref]) -> Option<Ref> {
        let first = *refs.first()?;
        let mut lca = self.dom.get_by_ref(first)?.parent();
        for &r in &refs[1..] {
            let mut p = self.dom.get_by_ref(r).map(|i| i.parent()).unwrap_or_else(Ref::none);
            while lca.is_some() && lca != p && !self.is_ancestor(lca, p) {
                lca = self.dom.get_by_ref(lca).map(|i| i.parent()).unwrap_or_else(Ref::none);
            }
            if lca.is_none() {
                p = self.dom.get_by_ref(first)?.parent();
                return Some(p);
            }
        }
        if lca == self.dom.root_ref() || lca.is_none() {
            Some(self.dom.get_by_ref(first)?.parent())
        } else {
            Some(lca)
        }
    }

    /// Wraps the instances in a new Frame (if GuiObjects with no BaseParts) or
    /// Model under their lowest common parent (Studio `GroupSelectionAction`).
    pub fn group(&mut self, refs: &[Ref]) -> Option<Ref> {
        let class = if self.should_group_as_frame(refs) { "Frame" } else { "Model" };
        self.group_as(refs, class)
    }

    /// Groups into a new `class` (Model, Frame, or Folder: Studio's Group as Folder).
    pub fn group_as(&mut self, refs: &[Ref], class: &str) -> Option<Ref> {
        let top: Vec<Ref> = self
            .top_level(refs)
            .into_iter()
            .filter(|r| self.can_edit_structure(*r))
            .collect();
        if top.is_empty() {
            return None;
        }
        let parent = self.common_parent(&top)?;
        let mut builder = InstanceBuilder::new(class).with_name(class);
        if class == "Frame" {
            // Studio `GroupSelectionAction`:
            // default Frame properties (100x100 offset, white bg, 0 border px).
            use rbx_dom_weak::types::{Color3, UDim, UDim2};
            builder = builder
                .with_property("Size", Variant::UDim2(UDim2::new(UDim::new(0.0, 100), UDim::new(0.0, 100))))
                .with_property("Position", Variant::UDim2(UDim2::new(UDim::new(0.0, 0), UDim::new(0.0, 0))))
                .with_property("BackgroundColor3", Variant::Color3(Color3::new(1.0, 1.0, 1.0)))
                .with_property("BorderColor3", Variant::Color3(Color3::new(0.0, 0.0, 0.0)))
                .with_property("BorderSizePixel", Variant::Int32(0))
                .with_property("BackgroundTransparency", Variant::Float32(0.0))
                .with_property("Active", Variant::Bool(false))
                .with_property("LayoutOrder", Variant::Int32(0));
        }
        let model = self.dom.insert(parent, builder);
        let mut changes = vec![Change::Create { r: model, parent }];
        for r in top {
            let old = self
                .dom
                .get_by_ref(r)
                .map(|i| i.parent())
                .unwrap_or_else(Ref::none);
            self.dom.transfer_within(r, model);
            changes.push(Change::Parent { r, old, new: model });
        }
        self.push("Group", changes, None);
        Some(model)
    }

    /// Moves a Model/Folder's children up and removes it.
    pub fn ungroup(&mut self, refs: &[Ref]) -> Vec<Ref> {
        let mut out = Vec::new();
        let mut changes = Vec::new();
        for r in self.top_level(refs) {
            let Some(class) = self.class_of(r) else {
                continue;
            };
            if !(class == "Model" || class == "Folder") || !self.can_edit_structure(r) {
                continue;
            }
            let parent = self
                .dom
                .get_by_ref(r)
                .map(|i| i.parent())
                .unwrap_or_else(Ref::none);
            for c in self
                .dom
                .get_by_ref(r)
                .map(|i| i.children().to_vec())
                .unwrap_or_default()
            {
                self.dom.transfer_within(c, parent);
                changes.push(Change::Parent {
                    r: c,
                    old: r,
                    new: parent,
                });
                out.push(c);
            }
            let lr = self.limbo.root_ref();
            self.dom.transfer(r, &mut self.limbo, lr);
            changes.push(Change::Remove { r, parent });
        }
        self.push("Ungroup", changes, None);
        out
    }

    /// Counts instances of a class (IsA) in the whole document.
    /// Sources of scripts whose full name contains `pattern`.
    /// (full name, source) of every script (development: --dump-scripts).
    pub fn all_script_sources(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for i in self.dom.descendants() {
            if !matches!(i.class.as_str(), "Script" | "LocalScript" | "ModuleScript") {
                continue;
            }
            let mut path = Vec::new();
            let mut cur = i.referent();
            while let Some(x) = self.dom.get_by_ref(cur) {
                if x.parent().is_none() {
                    break;
                }
                path.push(x.name.replace(['/', '\\'], "_"));
                cur = x.parent();
            }
            path.reverse();
            if let Some(Variant::String(src)) = i.properties.get(&ustr("Source")) {
                out.push((path.join("."), src.clone()));
            }
        }
        out
    }

    pub fn script_sources(&self, pattern: &str) -> String {
        let mut out = String::new();
        for i in self.dom.descendants() {
            if !matches!(i.class.as_str(), "Script" | "LocalScript" | "ModuleScript") {
                continue;
            }
            let mut path = Vec::new();
            let mut cur = i.referent();
            while let Some(x) = self.dom.get_by_ref(cur) {
                if x.parent().is_none() {
                    break;
                }
                path.push(x.name.clone());
                cur = x.parent();
            }
            path.reverse();
            let full = path.join(".");
            if !full.contains(pattern) {
                continue;
            }
            let src = match i.properties.get(&ustr("Source")) {
                Some(Variant::String(s)) => s.clone(),
                _ => String::new(),
            };
            out.push_str(&format!("==== {full} ({})\n", i.class));
            for (n, line) in src.lines().enumerate().take(60) {
                out.push_str(&format!("{:4} {line}\n", n + 1));
            }
        }
        out
    }

    /// A text summary of the place: instance counts by class and part flags.
    pub fn stats(&self) -> String {
        let mut by_class: std::collections::HashMap<String, usize> = Default::default();
        let (mut parts, mut anchored, mut collide_off, mut in_ws) = (0, 0, 0, 0);
        let ws = self.workspace();
        for i in self.dom.descendants() {
            *by_class.entry(i.class.to_string()).or_default() += 1;
            if is_a(&i.class, "BasePart") {
                parts += 1;
                if matches!(
                    self.prop(i.referent(), "Anchored"),
                    Some(Variant::Bool(true))
                ) {
                    anchored += 1;
                }
                if matches!(
                    self.prop(i.referent(), "CanCollide"),
                    Some(Variant::Bool(false))
                ) {
                    collide_off += 1;
                }
                if ws.is_some_and(|w| self.is_ancestor(w, i.referent())) {
                    in_ws += 1;
                }
            }
        }
        let mut v: Vec<_> = by_class.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1));
        let mut out = format!("parts {parts} (in Workspace {in_ws}, anchored {anchored}, CanCollide off {collide_off})\n");
        for (c, n) in v.iter().take(60) {
            out.push_str(&format!("{n:>8} {c}\n"));
        }
        out
    }

    pub fn count_class(&self, base: &str) -> usize {
        self.dom
            .descendants()
            .filter(|i| is_a(&i.class, base))
            .count()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn prompt_service_reflection_defaults_match_engine() {
        let mut d = super::Document::new_place();
        let root = d.dom.root_ref();
        let service = d.dom.insert(root, rbx_dom_weak::InstanceBuilder::new("ProximityPromptService"));
        use rbx_dom_weak::types::Variant;
        assert_eq!(d.prop(service, "Enabled"), Some(Variant::Bool(true)));
        assert_eq!(d.prop(service, "MaxPromptsVisible"), Some(Variant::Int32(16)));
        assert_eq!(d.prop(service, "MaxIndicatorsVisible"), Some(Variant::Int32(16)));
    }
    use super::*;

    #[test]
    fn child_lookups_preserve_order_across_mutations() {
        let mut doc = Document::empty();
        let root = doc.dom.root_ref();
        let a = doc.dom.insert(root, InstanceBuilder::new("Folder"));
        let b = doc.dom.insert(root, InstanceBuilder::new("Folder"));
        let first = doc.dom.insert(a, InstanceBuilder::new("WedgePart").with_name("Shared"));
        let second = doc.dom.insert(a, InstanceBuilder::new("Part").with_name("Shared"));
        assert_eq!(doc.find_child_named(a, "Shared"), Some(first));
        assert_eq!(doc.find_child(a, "Part"), Some(second));
        assert_eq!(doc.find_child_which_is_a(a, "BasePart", |_| true), Some(first));
        assert_eq!(doc.find_child_which_is_a(a, "BasePart", |r| r != first), Some(second));
        assert_eq!(doc.find_child_which_is_a(a, "WedgePart", |_| true), Some(first));

        doc.dom.get_by_ref_mut(first).unwrap().name = "Renamed".into();
        doc.mark_prop(first, ustr("Name"));
        assert_eq!(doc.find_child_named(a, "Shared"), Some(second));
        assert_eq!(doc.find_child_named(a, "Renamed"), Some(first));

        let third = doc.dom.insert(a, InstanceBuilder::new("Part").with_name("Shared"));
        doc.mark_tree(third);
        doc.dom.transfer_within(first, b);
        doc.mark_tree(first);
        assert_eq!(doc.find_child_which_is_a(a, "BasePart", |_| true), Some(second));
        assert_eq!(doc.find_child_named(b, "Renamed"), Some(first));
        assert_eq!(doc.find_child_named(a, "Renamed"), None);

        doc.dom.destroy(second);
        doc.mark_tree(second);
        assert_eq!(doc.find_child(a, "Part"), Some(third));
        assert_eq!(doc.find_child_named(a, "Shared"), Some(third));
    }

    #[test]
    fn replicated_player_uses_player_constructor_zoom_defaults_when_omitted() {
        let mut doc = Document::new_place();
        let root = doc.dom.root_ref();
        let p = doc.dom.insert(root, InstanceBuilder::new("Player"));
        assert_eq!(doc.prop(p, "CameraMinZoomDistance"), Some(Variant::Float32(0.5)));
        assert_eq!(doc.prop(p, "CameraMaxZoomDistance"), Some(Variant::Float32(400.0)));
        doc.dom.get_by_ref_mut(p).unwrap().properties.insert(ustr("CameraMaxZoomDistance"), Variant::Float32(27.0));
        assert_eq!(doc.prop(p, "CameraMaxZoomDistance"), Some(Variant::Float32(27.0)));
    }

    #[test]
    fn idle_queries_keep_spatial_marks_through_unrelated_journal_churn() {
        let mut doc = Document::new_place();
        let root = doc.dom.root_ref();
        let changed = Mark::Prop(root, ustr("Size"));
        assert!(matches!(doc.marks_for(Reader::Query), Marks::All));
        let _ = doc.marks_for(Reader::Physics);
        doc.mark_prop(root, ustr("Size"));
        for _ in 0..=mech::JOURNAL_READER_LAG {
            doc.mark_prop(root, ustr("Text"));
        }
        let _ = doc.marks_for(Reader::Physics);
        assert!(matches!(doc.marks_for(Reader::Query), Marks::Some(m) if m == [changed]));
        doc.mark_all();
        assert!(matches!(doc.marks_for(Reader::Query), Marks::All));
    }

    #[test]
    fn stylesheet_marks_survive_general_journal_consumption() {
        let mut doc = Document::new_place();
        let root = doc.dom.root_ref();
        assert!(matches!(doc.take_style_marks(), Marks::All));
        let _ = doc.marks_for(Reader::Physics);
        let tag = ustr("Tags");
        let interactable = ustr("Interactable");
        doc.mark_prop(root, tag);
        doc.mark_prop(root, interactable);
        let rev = doc.style_revision;
        for _ in 0..=mech::JOURNAL_LIMIT {
            doc.mark_prop(root, ustr("CFrame"));
        }
        let _ = doc.marks_for(Reader::Physics);
        assert_eq!(doc.style_revision, rev);
        assert!(matches!(
            doc.take_style_marks(),
            Marks::Some(m) if m == [Mark::Prop(root, tag), Mark::Prop(root, interactable)]
        ));
        doc.mark_all();
        assert!(matches!(doc.take_style_marks(), Marks::All));
    }

    /// Studio's constructor names, where they aren't the class name.
    #[test]
    fn default_instance_names_are_studios() {
        for (class, name) in [
            ("SpecialMesh", "Mesh"),
            ("BlockMesh", "Mesh"),
            ("StringValue", "Value"),
            ("IntValue", "Value"),
            ("ObjectValue", "Value"),
            ("BindableEvent", "Event"),
            ("BindableFunction", "Function"),
            ("WedgePart", "Wedge"),
            ("TrussPart", "Truss"),
            ("UnionOperation", "Union"),
            ("BloomEffect", "Bloom"),
            ("ColorCorrectionEffect", "ColorCorrection"),
            ("BodyColors", "Body Colors"),
            ("ShirtGraphic", "Shirt Graphic"),
            ("RunService", "RunService"),
            ("Part", "Part"),
            ("MeshPart", "MeshPart"),
            ("Folder", "Folder"),
            ("Decal", "Decal"),
            ("LocalScript", "LocalScript"),
        ] {
            assert_eq!(default_instance_name(class), name, "{class}");
        }
    }

    /// ScreenGui.IgnoreGuiInset is ScreenInsets ≠ CoreUISafeInsets, both ways
    /// (measured in Studio 0.744 on Laser Tag's GameplayGui / ReticleGui).
    #[test]
    fn screen_gui_inset_is_screen_insets() {
        use rbx_dom_weak::types::Enum;
        let mut d = Document::new_place();
        let sg = d.find_child(d.dom.root_ref(), "StarterGui").unwrap();
        let fresh = d.insert(sg, InstanceBuilder::new("ScreenGui"));
        assert_eq!(d.prop(fresh, "ScreenInsets"), Some(Variant::Enum(Enum::from_u32(2))));
        assert_eq!(d.prop(fresh, "IgnoreGuiInset"), Some(Variant::Bool(false)));
        for (si, ignore) in [(0, true), (1, true), (2, false), (3, true)] {
            let g = d.insert(
                sg,
                InstanceBuilder::new("ScreenGui")
                    .with_property("ScreenInsets", Enum::from_u32(si))
                    .with_property("IgnoreGuiInset", !ignore),
            );
            assert_eq!(d.prop(g, "IgnoreGuiInset"), Some(Variant::Bool(ignore)), "ScreenInsets {si}");
        }
        let legacy = d.insert(sg, InstanceBuilder::new("ScreenGui").with_property("IgnoreGuiInset", true));
        assert_eq!(d.prop(legacy, "ScreenInsets"), Some(Variant::Enum(Enum::from_u32(1))));
        d.set_props("t", vec![(legacy, ustr("IgnoreGuiInset"), Variant::Bool(false))], None);
        assert_eq!(d.prop(legacy, "ScreenInsets"), Some(Variant::Enum(Enum::from_u32(2))));
        d.set_props("t", vec![(legacy, ustr("ScreenInsets"), Variant::Enum(Enum::from_u32(0)))], None);
        assert_eq!(d.prop(legacy, "IgnoreGuiInset"), Some(Variant::Bool(true)));
    }

    /// A Toolbox model (a Model with a Part) inserted as one step, as the
    /// Toolbox does: its roots and everything it made.
    fn toolbox_insert(d: &mut Document, label: &str) -> (Vec<Ref>, std::collections::HashSet<Ref>) {
        let ws = d.workspace().unwrap();
        let mut tmp = rbx_dom_weak::WeakDom::new(InstanceBuilder::new("DataModel"));
        let root = tmp.root_ref();
        let m = tmp.insert(root, InstanceBuilder::new("Model").with_name("Dragged"));
        tmp.insert(m, new_part("Inside", 1, glam::Vec3::new(0.0, 5.0, 0.0), glam::Vec3::ONE, [1, 2, 3]));
        let mut bytes = Vec::new();
        rbx_binary::to_writer(&mut bytes, &tmp, &[m]).unwrap();
        let roots = d.paste_groups(vec![(bytes, ws)], label);
        let mut made: std::collections::HashSet<Ref> = roots.iter().copied().collect();
        for r in &roots {
            made.extend(d.dom.descendants_of(*r).map(|i| i.referent()));
        }
        (roots, made)
    }

    /// A plugin's change (applied, then noted for the next waypoint).
    fn script_prop(d: &mut Document, r: Ref, name: &str, v: Variant) {
        let name = ustr(name);
        let old = d.dom.get_by_ref(r).and_then(|i| i.properties.get(&name).cloned());
        d.set_prop_live(r, name, v.clone());
        d.note_script_change(Change::Prop { r, name, old, new: Some(v) });
    }

    fn inside_of(d: &Document, made: &std::collections::HashSet<Ref>) -> Ref {
        *made.iter().find(|r| d.dom.get_by_ref(**r).is_some_and(|i| i.class == "Part")).unwrap()
    }

    /// Dragged back out: the insert is gone with no undo / redo step left,
    /// the step before it untouched; something never inserted isn't taken.
    #[test]
    fn retract_inserted_takes_back_only_the_insert() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let first = d.insert(ws, new_part("Keep", 1, glam::Vec3::ZERO, glam::Vec3::ONE, [1, 2, 3]));
        let before = d.undo_len();
        let (roots, made) = toolbox_insert(&mut d, "After insert asset 5");
        assert!(!d.retract_inserted(&[Ref::none()], &[Ref::none()].into_iter().collect()), "not an insert");
        assert!(d.exists(first) && d.exists(roots[0]));
        assert!(d.retract_inserted(&roots, &made));
        assert!(!d.exists(roots[0]));
        assert!(d.exists(first));
        assert_eq!(d.undo_len(), before);
        assert_eq!(d.can_redo(), None);
        assert!(d.selection.iter().all(|r| !made.contains(r)));
    }

    /// A script edit of something else between the insert and the drag-out
    /// (and the plugin moving the dragged instance): the edit stays pending
    /// and becomes the next waypoint; the dragged instance's changes go.
    #[test]
    fn retract_inserted_keeps_an_independent_script_edit() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let keep = d.insert(ws, new_part("Keep", 1, glam::Vec3::ZERO, glam::Vec3::ONE, [1, 2, 3]));
        let before = d.undo_len();
        let (roots, made) = toolbox_insert(&mut d, "After insert asset 5");
        let inside = inside_of(&d, &made);
        script_prop(&mut d, keep, "Transparency", Variant::Float32(0.5));
        script_prop(&mut d, inside, "Transparency", Variant::Float32(0.25));
        assert!(d.retract_inserted(&roots, &made));
        assert!(!d.exists(roots[0]) && !d.exists(inside));
        assert_eq!(d.prop(keep, "Transparency"), Some(Variant::Float32(0.5)));
        assert_eq!(d.undo_len(), before);
        d.chs_set_waypoint("Plugin edit");
        assert_eq!(d.undo_len(), before + 1);
        assert_eq!(d.can_undo(), Some("Plugin edit"));
        d.undo();
        assert_ne!(d.prop(keep, "Transparency"), Some(Variant::Float32(0.5)));
        assert!(!d.exists(roots[0]), "undo of the edit doesn't bring the insert back");
        d.redo();
        assert_eq!(d.prop(keep, "Transparency"), Some(Variant::Float32(0.5)));
        assert!(!d.exists(roots[0]));
    }

    /// A script edit pending when the card entered (swept into the insert's
    /// step) is pending again after the drag-out: not reverted, not lost.
    #[test]
    fn retract_inserted_returns_earlier_pending_edits() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let keep = d.insert(ws, new_part("Keep", 1, glam::Vec3::ZERO, glam::Vec3::ONE, [1, 2, 3]));
        let before = d.undo_len();
        script_prop(&mut d, keep, "Transparency", Variant::Float32(0.5));
        let (roots, made) = toolbox_insert(&mut d, "After insert asset 5");
        assert!(d.retract_inserted(&roots, &made));
        assert_eq!(d.prop(keep, "Transparency"), Some(Variant::Float32(0.5)));
        assert_eq!(d.undo_len(), before);
        d.chs_set_waypoint("Plugin edit");
        assert_eq!(d.undo_len(), before + 1);
        d.undo();
        assert_ne!(d.prop(keep, "Transparency"), Some(Variant::Float32(0.5)));
        assert!(!d.exists(roots[0]));
    }

    /// An undo step made on top of the insert mid-drag (the person's edit,
    /// a plugin's waypoint) stays and still undoes / redoes; the insert
    /// beneath it goes and never comes back.
    #[test]
    fn retract_inserted_under_another_step() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let keep = d.insert(ws, new_part("Keep", 1, glam::Vec3::ZERO, glam::Vec3::ONE, [1, 2, 3]));
        let before = d.undo_len();
        let (roots, made) = toolbox_insert(&mut d, "After insert asset 5");
        let inside = inside_of(&d, &made);
        d.set_props("Transparency", vec![(keep, ustr("Transparency"), Variant::Float32(0.5))], None);
        script_prop(&mut d, inside, "Reflectance", Variant::Float32(0.9));
        script_prop(&mut d, keep, "Reflectance", Variant::Float32(0.3));
        d.chs_set_waypoint("Plugin step");
        assert_eq!(d.undo_len(), before + 3);
        assert!(d.retract_inserted(&roots, &made));
        assert!(!d.exists(roots[0]));
        assert_eq!(d.undo_len(), before + 2, "only the insert's step goes");
        assert_eq!(d.can_undo(), Some("Plugin step"));
        assert_eq!(d.prop(keep, "Transparency"), Some(Variant::Float32(0.5)));
        d.undo();
        assert_ne!(d.prop(keep, "Reflectance"), Some(Variant::Float32(0.3)));
        d.undo();
        assert_ne!(d.prop(keep, "Transparency"), Some(Variant::Float32(0.5)));
        assert!(!d.exists(roots[0]));
        assert_eq!(d.undo_len(), before);
        d.redo();
        d.redo();
        assert_eq!(d.prop(keep, "Transparency"), Some(Variant::Float32(0.5)));
        assert_eq!(d.prop(keep, "Reflectance"), Some(Variant::Float32(0.3)));
        assert!(!d.exists(roots[0]) && !d.exists(inside));
        assert_eq!(d.can_redo(), None);
    }

    #[test]
    fn commit_pending_script_changes_isolates_manual_delete_and_preserves_redo() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let a = d.insert(ws, new_part("A", 1, glam::Vec3::ZERO, glam::Vec3::ONE, [1, 2, 3]));
        let b = d.insert(ws, new_part("B", 1, glam::Vec3::ZERO, glam::Vec3::ONE, [1, 2, 3]));
        let before = d.undo_len();

        // Simulate a script (e.g. MCP run_luau) mutating A without SetWaypoint.
        script_prop(&mut d, a, "Transparency", Variant::Float32(0.5));
        assert!(d.commit_pending_script_changes("Run Luau (MCP)"));
        assert_eq!(d.undo_len(), before + 1);
        assert_eq!(d.can_undo(), Some("Run Luau (MCP)"));

        // Deleting B next must create its own step without absorbing the script edit.
        assert_eq!(d.remove(&[b]), 1);
        assert!(!d.exists(b));
        assert_eq!(d.can_undo(), Some("Delete"));

        // First undo reverts only the Delete of B; A's scripted edit remains.
        assert_eq!(d.undo().as_deref(), Some("Delete"));
        assert!(d.exists(b));
        assert_eq!(d.prop(a, "Transparency"), Some(Variant::Float32(0.5)));
        assert_eq!(d.can_undo(), Some("Run Luau (MCP)"));
        assert_eq!(d.can_redo(), Some("Delete"));

        // A no-op commit (read-only run_luau) does not clear the redo stack.
        assert!(!d.commit_pending_script_changes("Run Luau (MCP)"));
        assert_eq!(d.can_redo(), Some("Delete"));

        // Second undo cleanly reverts the scripted edit.
        assert_eq!(d.undo().as_deref(), Some("Run Luau (MCP)"));
        assert_ne!(d.prop(a, "Transparency"), Some(Variant::Float32(0.5)));

        // An open CHS recording is left alone.
        let rec = d.chs_begin_recording("CustomRec", None).expect("recording");
        script_prop(&mut d, a, "Transparency", Variant::Float32(0.25));
        assert!(!d.commit_pending_script_changes("Run Luau (MCP)"));
        d.chs_finish_recording(&rec, FinishOp::Commit).expect("commit");
        assert_eq!(d.can_undo(), Some("CustomRec"));
    }

    /// Ctrl+Z mid-drag took the insert to the redo stack: the drag-out
    /// clears it there, so a redo can't put the leaked instance back.
    #[test]
    fn retract_inserted_after_its_undo() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        d.insert(ws, new_part("Keep", 1, glam::Vec3::ZERO, glam::Vec3::ONE, [1, 2, 3]));
        let before = d.undo_len();
        let (roots, made) = toolbox_insert(&mut d, "After insert asset 5");
        d.undo();
        assert!(!d.exists(roots[0]));
        assert!(d.can_redo().is_some());
        assert!(d.retract_inserted(&roots, &made));
        assert_eq!(d.can_redo(), None);
        assert!(d.redo().is_none());
        assert!(!d.exists(roots[0]));
        assert_eq!(d.undo_len(), before);
    }

    /// Something a script moved into the dragged model mid-drag isn't taken
    /// with it: it goes back where it was.
    #[test]
    fn retract_inserted_leaves_a_foreign_child() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let keep = d.insert(ws, new_part("Keep", 1, glam::Vec3::ZERO, glam::Vec3::ONE, [1, 2, 3]));
        let (roots, made) = toolbox_insert(&mut d, "After insert asset 5");
        d.dom.transfer_within(keep, roots[0]);
        d.note_script_change(Change::Parent { r: keep, old: ws, new: roots[0] });
        assert!(d.retract_inserted(&roots, &made));
        assert!(d.exists(keep));
        assert_eq!(d.dom.get_by_ref(keep).unwrap().parent(), ws);
    }

    fn parent_of(d: &Document, r: Ref) -> Option<Ref> {
        d.dom.get_by_ref(r).map(|i| i.parent())
    }

    fn in_place(d: &Document, r: Ref) -> bool {
        d.is_ancestor(d.dom.root_ref(), r)
    }

    /// The finding: a plugin moves an inserted child out of the dragged
    /// model (to Workspace, during DragEnter) and moves a foreign model
    /// (with a part nested in it) into that child. The drag-out takes the
    /// model and the child out of the DataModel; the foreign model survives
    /// back where it was, its part still in it; no undo or redo brings the
    /// model or the child back or puts the foreign model into them, also
    /// while a plugin still holds them (lent back to the DOM parentless, as
    /// plugin_host/edit_sync.rs does); unrelated steps still undo and redo.
    #[test]
    fn retract_inserted_takes_a_moved_out_child() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let keep = d.insert(ws, new_part("Keep", 1, glam::Vec3::ZERO, glam::Vec3::ONE, [1, 2, 3]));
        let home = d.insert(ws, InstanceBuilder::new("Folder").with_name("Home"));
        let foreign = d.insert(home, InstanceBuilder::new("Model").with_name("Foreign"));
        let nested = d.insert(foreign, new_part("Nested", 1, glam::Vec3::ZERO, glam::Vec3::ONE, [1, 2, 3]));
        let before = d.undo_len();
        let (roots, made) = toolbox_insert(&mut d, "After insert asset 5");
        let m = roots[0];
        let child = inside_of(&d, &made);
        // DragEnter: the plugin takes the child out to Workspace, puts the
        // foreign model under it and edits something else: one waypoint.
        d.dom.transfer_within(child, ws);
        d.note_script_change(Change::Parent { r: child, old: m, new: ws });
        d.dom.transfer_within(foreign, child);
        d.note_script_change(Change::Parent { r: foreign, old: home, new: child });
        script_prop(&mut d, keep, "Transparency", Variant::Float32(0.5));
        d.chs_set_waypoint("Plugin drag");
        // the person's unrelated edit on top
        d.set_props("Reflectance", vec![(keep, ustr("Reflectance"), Variant::Float32(0.3))], None);
        assert_eq!(d.undo_len(), before + 3);

        assert!(d.retract_inserted(&roots, &made));
        for r in &made {
            assert!(d.dom.get_by_ref(*r).is_none(), "every inserted instance left the DOM, the moved-out child too");
        }
        assert_eq!(parent_of(&d, foreign), Some(home), "the foreign model goes home");
        assert_eq!(parent_of(&d, nested), Some(foreign), "with its part");
        assert_eq!(d.prop(keep, "Transparency"), Some(Variant::Float32(0.5)));
        assert_eq!(d.prop(keep, "Reflectance"), Some(Variant::Float32(0.3)));
        assert_eq!(d.undo_len(), before + 2, "only the insert's step goes");

        // A plugin still holding them: lent back, parentless.
        assert!(d.unlimbo(m) && d.unlimbo(child));
        let check = |d: &Document, what: &str| {
            assert!(!in_place(d, m) && !in_place(d, child), "{what}: the insert stays out");
            assert!(d.dom.get_by_ref(child).unwrap().children().is_empty(), "{what}: nothing goes into the child");
            assert!(in_place(d, foreign), "{what}: the foreign model stays in the place");
            assert_eq!(parent_of(d, foreign), Some(home), "{what}");
            assert_eq!(parent_of(d, nested), Some(foreign), "{what}");
        };
        check(&d, "after the drag-out");
        assert_eq!(d.can_undo(), Some("Reflectance"));
        d.undo();
        assert_ne!(d.prop(keep, "Reflectance"), Some(Variant::Float32(0.3)));
        check(&d, "undo of the person's edit");
        assert_eq!(d.can_undo(), Some("Plugin drag"));
        d.undo();
        assert_ne!(d.prop(keep, "Transparency"), Some(Variant::Float32(0.5)));
        check(&d, "undo of the plugin's step");
        assert_eq!(d.undo_len(), before);
        d.redo();
        assert_eq!(d.prop(keep, "Transparency"), Some(Variant::Float32(0.5)));
        check(&d, "redo of the plugin's step");
        d.redo();
        assert_eq!(d.prop(keep, "Reflectance"), Some(Variant::Float32(0.3)));
        check(&d, "redo of the person's edit");
        assert_eq!(d.can_redo(), None);
        // (all the way back, the test's own setup steps too)
        let out = |d: &Document, what: &str| {
            assert!(!in_place(d, m) && !in_place(d, child), "{what}: the insert stays out");
            assert!(d.dom.get_by_ref(child).unwrap().children().is_empty(), "{what}");
            assert!(d.dom.get_by_ref(m).unwrap().children().is_empty(), "{what}");
        };
        while d.undo().is_some() {
            out(&d, "undo all");
        }
        while d.redo().is_some() {
            out(&d, "redo all");
        }
        check(&d, "after redo all");
        assert_eq!(d.prop(keep, "Reflectance"), Some(Variant::Float32(0.3)));
    }

    /// The same left pending (no waypoint yet) and nobody holding the
    /// instances: they stay in limbo, and the foreign move through the
    /// child is no move at all.
    #[test]
    fn retract_inserted_takes_a_moved_out_child_pending() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let home = d.insert(ws, InstanceBuilder::new("Folder").with_name("Home"));
        let other = d.insert(ws, InstanceBuilder::new("Folder").with_name("Other"));
        let foreign = d.insert(home, InstanceBuilder::new("Model").with_name("Foreign"));
        let before = d.undo_len();
        let (roots, made) = toolbox_insert(&mut d, "After insert asset 5");
        let child = inside_of(&d, &made);
        d.dom.transfer_within(child, other);
        d.note_script_change(Change::Parent { r: child, old: roots[0], new: other });
        d.dom.transfer_within(foreign, child);
        d.note_script_change(Change::Parent { r: foreign, old: home, new: child });
        assert!(d.retract_inserted(&roots, &made));
        assert!(made.iter().all(|r| d.dom.get_by_ref(*r).is_none()));
        assert_eq!(parent_of(&d, foreign), Some(home));
        d.chs_set_waypoint("Nothing left");
        assert_eq!(d.undo_len(), before, "no step: nothing of it is left to record");
        while d.undo().is_some() {}
        while d.redo().is_some() {}
        assert!(made.iter().all(|r| d.dom.get_by_ref(*r).is_none()));
        assert_eq!(parent_of(&d, foreign), Some(home));
    }

    /// A foreign part moved into the dragged model and on out to B (two
    /// steps): after the drag-out its history reads A to B, so undo and redo
    /// never put it into the removed model, even one a plugin still holds.
    #[test]
    fn retract_inserted_rewrites_foreign_moves_through_it() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let a = d.insert(ws, InstanceBuilder::new("Folder").with_name("A"));
        let b = d.insert(ws, InstanceBuilder::new("Folder").with_name("B"));
        let f = d.insert(a, new_part("Foreign", 1, glam::Vec3::ZERO, glam::Vec3::ONE, [1, 2, 3]));
        let (roots, made) = toolbox_insert(&mut d, "After insert asset 5");
        let m = roots[0];
        d.dom.transfer_within(f, m);
        d.note_script_change(Change::Parent { r: f, old: a, new: m });
        d.chs_set_waypoint("Into the model");
        d.dom.transfer_within(f, b);
        d.note_script_change(Change::Parent { r: f, old: m, new: b });
        d.chs_set_waypoint("Out to B");
        assert!(d.retract_inserted(&roots, &made));
        assert!(d.unlimbo(m), "a plugin still holds the model");
        assert_eq!(parent_of(&d, f), Some(b));
        assert_eq!(d.can_undo(), Some("Out to B"));
        d.undo();
        assert_eq!(parent_of(&d, f), Some(a), "undo: back to A, not into the model");
        assert_ne!(d.can_undo(), Some("Into the model"), "that step moved only into the model: gone");
        d.redo();
        assert_eq!(parent_of(&d, f), Some(b));
        while d.undo().is_some() {
            assert!(!in_place(&d, m) && parent_of(&d, f) != Some(m));
        }
        while d.redo().is_some() {
            assert!(!in_place(&d, m) && parent_of(&d, f) != Some(m));
        }
        assert_eq!(parent_of(&d, f), Some(b));
    }

    /// Entering, leaving, entering again: each drag-out takes back only its
    /// own insert; a final drop stays as one undoable step.
    #[test]
    fn retract_inserted_repeated_reentry() {
        let mut d = Document::new_place();
        let before = d.undo_len();
        for n in 0..3 {
            let (roots, made) = toolbox_insert(&mut d, "After insert asset 5");
            assert_eq!(d.undo_len(), before + 1, "entry {n}");
            assert!(d.retract_inserted(&roots, &made));
            assert!(!d.exists(roots[0]));
            assert_eq!(d.undo_len(), before);
            assert_eq!(d.can_redo(), None);
        }
        let (roots, _) = toolbox_insert(&mut d, "After insert asset 5");
        assert_eq!(d.undo_len(), before + 1);
        d.undo();
        assert!(!d.exists(roots[0]));
        d.redo();
        assert!(d.exists(roots[0]));
    }

    /// A live-join replica records nothing: earlier history is freed, script
    /// and editor edits apply in place, removals don't wait in limbo.
    #[test]
    fn live_replica_records_no_history() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let p = d.insert(ws, new_part("P", 1, glam::Vec3::ZERO, glam::Vec3::ONE, [1, 2, 3]));
        script_prop(&mut d, p, "Transparency", Variant::Float32(0.5));
        d.set_live_replica(true);
        assert!(d.is_live_replica());
        assert_eq!(d.undo_len(), 0);
        assert!(d.history_refs().is_empty());
        assert!(!d.records_change(p));
        script_prop(&mut d, p, "Transparency", Variant::Float32(0.25));
        d.set_props("Transparency", vec![(p, ustr("Transparency"), Variant::Float32(0.75))], None);
        assert_eq!(d.prop(p, "Transparency"), Some(Variant::Float32(0.75)));
        assert_eq!(d.undo_len(), 0);
        assert!(d.history_refs().is_empty());
        assert_eq!(d.remove(&[p]), 1);
        assert!(!d.exists(p));
        assert!(d.limbo.get_by_ref(p).is_none(), "nothing waits for an undo");
        assert!(d.undo().is_none());
    }

    #[test]
    fn undo_redo_insert_delete() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let n0 = d.count_class("BasePart");
        let p = d.insert(
            ws,
            new_part("P", 1, glam::Vec3::ZERO, glam::Vec3::ONE, [1, 2, 3]),
        );
        assert_eq!(d.count_class("BasePart"), n0 + 1);
        d.remove(&[p]);
        assert_eq!(d.count_class("BasePart"), n0);
        d.undo();
        assert!(d.exists(p));
        d.undo();
        assert!(!d.exists(p));
        d.redo();
        assert!(d.exists(p));
        let dup = d.duplicate(&[p]);
        assert_eq!(dup.len(), 1);
        let bytes = d.encode_all(false).unwrap();
        let back = Document::from_place_bytes(&bytes, "t".into()).unwrap();
        assert_eq!(back.count_class("BasePart"), d.count_class("BasePart"));
        let xml = d.encode_all(true).unwrap();
        let back = Document::from_place_bytes(&xml, "t".into()).unwrap();
        assert_eq!(back.count_class("BasePart"), d.count_class("BasePart"));
    }
}

/// ScreenGui.IgnoreGuiInset is ScreenInsets seen as a bool in Studio 0.744
/// (Studio, Laser Tag template): IgnoreGuiInset = ScreenInsets ≠
/// CoreUISafeInsets (2); a new ScreenGui is CoreUISafeInsets. Files save
/// ScreenInsets (older ones only IgnoreGuiInset), so a saved ScreenInsets wins.
fn screen_insets_read(inst: &rbx_dom_weak::Instance, name: &str) -> Variant {
    use rbx_dom_weak::types::Enum;
    let si = match inst.properties.get(&ustr("ScreenInsets")) {
        Some(Variant::Enum(e)) => e.to_u32(),
        _ => match inst.properties.get(&ustr("IgnoreGuiInset")) {
            Some(Variant::Bool(true)) => 1,
            _ => 2,
        },
    };
    if name == "IgnoreGuiInset" {
        Variant::Bool(si != 2)
    } else {
        Variant::Enum(Enum::from_u32(si))
    }
}

/// The other half of a ScreenGui inset write: IgnoreGuiInset true/false sets
/// ScreenInsets DeviceSafeInsets / CoreUISafeInsets, and ScreenInsets sets
/// IgnoreGuiInset (measured in Studio: assignments either way stay in step).
pub fn screen_insets_twin(class: &str, name: &str, value: &Variant) -> Option<(&'static str, Variant)> {
    use rbx_dom_weak::types::Enum;
    if class != "ScreenGui" {
        return None;
    }
    match (name, value) {
        ("IgnoreGuiInset", Variant::Bool(b)) => {
            Some(("ScreenInsets", Variant::Enum(Enum::from_u32(if *b { 1 } else { 2 }))))
        }
        ("ScreenInsets", Variant::Enum(e)) => Some(("IgnoreGuiInset", Variant::Bool(e.to_u32() != 2))),
        _ => None,
    }
}

/// Lighting.ClockTime and TimeOfDay are one value in Studio (the time of day
/// in whole seconds; files and Team Create carry only TimeOfDay): setting
/// either sets the other.
pub fn lighting_time_twin(class: &str, name: &str, value: &Variant) -> Option<(&'static str, Variant)> {
    if class != "Lighting" {
        return None;
    }
    match (name, value) {
        ("ClockTime", Variant::Float32(h)) => Some(("TimeOfDay", Variant::String(crate::mech::format_time_of_day(*h)))),
        ("ClockTime", Variant::Float64(h)) => Some(("TimeOfDay", Variant::String(crate::mech::format_time_of_day(*h as f32)))),
        ("TimeOfDay", Variant::String(s)) => crate::mech::parse_time_of_day(s).map(|h| ("ClockTime", Variant::Float32(crate::mech::clock_time(h)))),
        _ => None,
    }
}

/// The Content twin newer files keep a legacy asset-id property in
/// (MeshId → MeshContent …). Roblox treats the pair as one property: setting
/// either changes both.
pub fn content_twin(name: &str) -> Option<&'static str> {
    Some(match name {
        "MeshId" => "MeshContent",
        "TextureID" | "TextureId" | "Texture" => "TextureContent",
        "ShirtTemplate" => "ShirtTemplateContent",
        "PantsTemplate" => "PantsTemplateContent",
        "Graphic" => "GraphicContent",
        "Image" => "ImageContent",
        "ColorMap" => "ColorMapContent",
        "NormalMap" => "NormalMapContent",
        "MetalnessMap" => "MetalnessMapContent",
        "RoughnessMap" => "RoughnessMapContent",
        "SoundId" => "AudioContent",
        // AudioPlayer (the only class with Asset): files keep AudioContent,
        // scripts read Asset ("rbxassetid://…" in Studio, not "").
        "Asset" => "AudioContent",
        "AnimationId" => "AnimationContent",
        // Sky (2026-11-05: Place B saves only these; rustudio
        // drew the default sky instead of its own).
        "SkyboxBk" => "SkyboxBackContent",
        "SkyboxDn" => "SkyboxDownContent",
        "SkyboxFt" => "SkyboxFrontContent",
        "SkyboxLf" => "SkyboxLeftContent",
        "SkyboxRt" => "SkyboxRightContent",
        "SkyboxUp" => "SkyboxUpContent",
        "SunTextureId" => "SunTextureContent",
        "MoonTextureId" => "MoonTextureContent",
        _ => return None,
    })
}

/// The legacy names whose Content twin is `twin` (TextureContent → Texture,
/// TextureID, TextureId).
pub fn content_legacy_names(twin: &str) -> Vec<&'static str> {
    const LEGACY: [&str; 23] = [
        "MeshId", "TextureID", "TextureId", "Texture", "ShirtTemplate", "PantsTemplate", "Graphic",
        "Image", "ColorMap", "NormalMap", "MetalnessMap", "RoughnessMap", "SoundId", "Asset", "AnimationId",
        "SkyboxBk", "SkyboxDn", "SkyboxFt", "SkyboxLf", "SkyboxRt", "SkyboxUp", "SunTextureId",
        "MoonTextureId",
    ];
    LEGACY.into_iter().filter(|l| content_twin(l) == Some(twin)).collect()
}

/// The instances of some classes, kept current from a document's change
/// journal instead of walking the whole DataModel: a full scan only the first
/// time (or when the reader fell behind), then just the subtrees that were
/// added, moved or removed. Full scans list in DOM order; later finds are
/// appended.
pub struct ClassIndex {
    reader: Reader,
    doc_id: u64,
    list: Vec<Ref>,
    set: std::collections::HashSet<Ref>,
}

impl ClassIndex {
    pub fn new(reader: Reader) -> Self {
        ClassIndex { reader, doc_id: 0, list: Vec::new(), set: Default::default() }
    }

    pub fn list(&self) -> &[Ref] {
        &self.list
    }

    /// Brings the index up to date with `d`; `want` picks classes. Returns
    /// whether the membership changed.
    pub fn update(&mut self, d: &mut Document, want: impl Fn(&str) -> bool) -> bool {
        let marks = d.marks_for(self.reader);
        let marks = match marks {
            Marks::Some(m) if self.doc_id == d.id => m,
            _ => {
                let list: Vec<Ref> = d
                    .dom
                    .descendants()
                    .filter(|i| want(i.class.as_str()))
                    .map(|i| i.referent())
                    .collect();
                let changed = list != self.list || self.doc_id != d.id;
                self.doc_id = d.id;
                self.set = list.iter().copied().collect();
                self.list = list;
                return changed;
            }
        };
        let mut changed = false;
        let mut removed = false;
        let mut tree = false;
        for m in marks {
            let Mark::Tree(t) = m else { continue };
            tree = true;
            if d.dom.get_by_ref(t).is_none() {
                // Limbo and freed instances are pruned from the live list below.
                continue;
            }
            for instance in d.dom.descendants_of(t) {
                let r = instance.referent();
                if want(instance.class.as_str()) {
                    if self.set.insert(r) {
                        self.list.push(r);
                        changed = true;
                    }
                } else if self.set.remove(&r) {
                    removed = true;
                }
            }
        }
        // Instances freed outright (no longer in the DOM or in limbo) don't
        // come back through `subtree`: drop whatever has left the DOM.
        if removed || tree {
            let before = self.list.len();
            self.list.retain(|r| self.set.contains(r) && d.dom.get_by_ref(*r).is_some());
            if removed || self.list.len() != before {
                self.set = self.list.iter().copied().collect();
                changed = true;
            }
        }
        changed
    }
}


#[cfg(test)]
mod surface_default_tests {
    use rbx_dom_weak::{types::Variant, InstanceBuilder};

    #[test]
    fn new_parts_have_studios_constructor_surfaces() {
        let mut d = super::Document::empty();
        let root = d.dom.root_ref();
        let e = |v| Some(Variant::Enum(rbx_dom_weak::types::Enum::from_u32(v)));
        // Instance.new in Studio (measured in Studio):
        // Part a Studs top and an Inlet bottom, WedgePart an Inlet bottom,
        // the rest smooth.
        for (class, top, bottom) in [("Part", 3, 4), ("SpawnLocation", 3, 4), ("WedgePart", 0, 4), ("CornerWedgePart", 0, 0), ("MeshPart", 0, 0)] {
            let r = d.dom.insert(root, InstanceBuilder::new(class));
            assert_eq!(d.prop(r, "TopSurface"), e(top), "{class}.TopSurface");
            assert_eq!(d.prop(r, "BottomSurface"), e(bottom), "{class}.BottomSurface");
            assert_eq!(d.prop(r, "FrontSurface"), e(0), "{class}.FrontSurface");
        }
        // Insert Part's are smooth.
        let r = d.dom.insert(root, super::new_part("Part", 1, glam::Vec3::ZERO, glam::Vec3::ONE, [1, 2, 3]));
        assert_eq!(d.prop(r, "TopSurface"), e(0));
        assert_eq!(d.prop(r, "BottomSurface"), e(0));
        // A saved Studs surface still shows.
        let r = d.dom.insert(root, InstanceBuilder::new("Part").with_property("TopSurface", Variant::Enum(rbx_dom_weak::types::Enum::from_u32(3))));
        assert_eq!(d.prop(r, "TopSurface"), Some(Variant::Enum(rbx_dom_weak::types::Enum::from_u32(3))));
    }
}

#[cfg(test)]
mod lighting_time_tests {
    use super::*;

    #[test]
    fn clock_time_and_time_of_day_stay_one_value() {
        let mut d = Document::empty();
        d.ensure_services();
        let l = d.find_child(d.dom.root_ref(), "Lighting").unwrap();
        d.set_props("t", vec![(l, ustr("ClockTime"), Variant::Float32(20.3))], None);
        assert_eq!(d.prop(l, "TimeOfDay"), Some(Variant::String("20:18:00".into())));
        d.set_props("t", vec![(l, ustr("TimeOfDay"), Variant::String("02:48:00".into()))], None);
        assert_eq!(d.prop(l, "ClockTime"), Some(Variant::Float32(2.8)));
        // Clamped and cut to whole seconds, as Studio stores it.
        d.set_props("t", vec![(l, ustr("ClockTime"), Variant::Float32(30.0))], None);
        assert_eq!(d.prop(l, "TimeOfDay"), Some(Variant::String("24:00:00".into())));
        assert_eq!(lighting_time_twin("Part", "ClockTime", &Variant::Float32(1.0)), None);
        assert_eq!(crate::mech::parse_time_of_day("07:45:30"), Some(7.0 + 45.0 / 60.0 + 30.0 / 3600.0));
    }
}

#[cfg(test)]
mod studio_defaults_tests {
    use super::*;

    fn lighting(attrs: Option<bool>, tech: Option<u32>) -> (Document, Ref) {
        let mut d = Document::empty();
        let mut b = InstanceBuilder::new("Lighting").with_name("Lighting");
        if let Some(t) = tech {
            b = b.with_property("Technology", Variant::Enum(rbx_dom_weak::types::Enum::from_u32(t)));
        }
        if let Some(m) = attrs {
            let mut a = rbx_dom_weak::types::Attributes::new();
            a.insert(LIGHTING_MIGRATED_ATTRIBUTE.into(), Variant::Bool(m));
            b = b.with_property("Attributes", Variant::Attributes(a));
        }
        let root = d.dom.root_ref();
        let l = d.dom.insert(root, b);
        (d, l)
    }

    #[test]
    fn lighting_style_follows_studio_migration_and_constructor() {
        let style = |d: &Document, l| d.prop(l, "LightingStyle");
        let quality = |d: &Document, l| d.prop(l, "PrioritizeLightingQuality");
        let e = |v| Some(Variant::Enum(rbx_dom_weak::types::Enum::from_u32(v)));
        // Migrated (a Team Create server's Lighting): the constructor's
        // Realistic / true whatever Technology says.
        for tech in [None, Some(1), Some(3), Some(4)] {
            let (d, l) = lighting(Some(true), tech);
            assert_eq!(style(&d, l), e(0), "{tech:?}");
            assert_eq!(quality(&d, l), Some(Variant::Bool(true)));
        }
        // Not migrated: derived from Technology.
        for (tech, s, q) in [(Some(4), 0, true), (Some(3), 1, true), (Some(1), 1, false), (None, 1, false), (Some(0), 1, false)] {
            let (d, l) = lighting(None, tech);
            assert_eq!((style(&d, l), quality(&d, l)), (e(s), Some(Variant::Bool(q))), "{tech:?}");
        }
    }

    #[test]
    fn content_twins_fall_back_to_the_constructor_textures() {
        let mut d = Document::empty();
        let root = d.dom.root_ref();
        let sky = d.dom.insert(root, InstanceBuilder::new("Sky"));
        let id = |s: &str| Some(Variant::ContentId(rbx_dom_weak::types::ContentId::from(s.to_string())));
        assert_eq!(d.prop(sky, "MoonTextureId"), id("rbxasset://sky/moon.jpg"));
        assert_eq!(d.prop(sky, "SunTextureId"), id("rbxasset://sky/sun.jpg"));
        // Sent empty (Team Create: SunTextureContent ""), as a string or as
        // the empty Content the live model stores: empty.
        d.dom.get_by_ref_mut(sky).unwrap().properties.insert(ustr("SunTextureContent"), Variant::String(String::new()));
        assert_eq!(d.prop(sky, "SunTextureId"), id(""));
        d.dom.get_by_ref_mut(sky).unwrap().properties.insert(ustr("SunTextureContent"), Variant::Content(rbx_dom_weak::types::Content::none()));
        assert_eq!(d.prop(sky, "SunTextureId"), id(""));
        assert_eq!(d.prop(sky, "MoonTextureId"), id("rbxasset://sky/moon.jpg"), "the omitted moon keeps its default");
        assert_eq!(default_instance_name("DepthOfFieldEffect"), "DepthOfField");
        assert_eq!(default_instance_name("Atmosphere"), "Atmosphere");
    }

    #[test]
    fn gui_group_creates_frame_with_studio_defaults_and_lca() {
        use rbx_dom_weak::types::{Color3, UDim, UDim2};
        let mut d = Document::new_place();
        let sg_svc = d.find_child(d.dom.root_ref(), "StarterGui").unwrap();
        let sg = d.insert(sg_svc, InstanceBuilder::new("ScreenGui").with_name("ScreenGui"));
        let a = d.insert(sg, InstanceBuilder::new("TextLabel").with_name("A"));
        let b = d.insert(sg, InstanceBuilder::new("TextButton").with_name("B"));

        assert!(d.should_group_as_frame(&[a, b]));
        let g = d.group(&[a, b]).expect("grouped into Frame");
        assert_eq!(d.class_of(g).as_deref(), Some("Frame"));
        assert_eq!(d.dom.get_by_ref(g).unwrap().parent(), sg);
        assert_eq!(d.dom.get_by_ref(a).unwrap().parent(), g);
        assert_eq!(d.dom.get_by_ref(b).unwrap().parent(), g);
        assert_eq!(d.prop(g, "Size"), Some(Variant::UDim2(UDim2::new(UDim::new(0.0, 100), UDim::new(0.0, 100)))));
        assert_eq!(d.prop(g, "BackgroundColor3"), Some(Variant::Color3(Color3::new(1.0, 1.0, 1.0))));
        assert_eq!(d.prop(g, "BorderSizePixel"), Some(Variant::Int32(0)));

        // Undo restores original parents and removes the grouping Frame.
        assert!(d.undo().is_some());
        assert!(!d.exists(g));
        assert_eq!(d.dom.get_by_ref(a).unwrap().parent(), sg);
        assert_eq!(d.dom.get_by_ref(b).unwrap().parent(), sg);

        // Redo re-creates the grouping Frame.
        assert!(d.redo().is_some());
        assert!(d.exists(g));
        assert_eq!(d.dom.get_by_ref(a).unwrap().parent(), g);
        assert_eq!(d.dom.get_by_ref(b).unwrap().parent(), g);

        // Grouping GuiObjects across sibling containers uses their LCA (ScreenGui).
        let f1 = d.insert(sg, InstanceBuilder::new("Frame").with_name("F1"));
        let f2 = d.insert(sg, InstanceBuilder::new("Frame").with_name("F2"));
        let c1 = d.insert(f1, InstanceBuilder::new("TextLabel").with_name("C1"));
        let c2 = d.insert(f2, InstanceBuilder::new("TextLabel").with_name("C2"));
        let lca_g = d.group(&[c1, c2]).expect("grouped across frames");
        assert_eq!(d.class_of(lca_g).as_deref(), Some("Frame"));
        assert_eq!(d.dom.get_by_ref(lca_g).unwrap().parent(), sg);

        // Mixed selection (GuiObject + BasePart) groups into a Model.
        let ws = d.workspace().unwrap();
        let part = d.insert(ws, InstanceBuilder::new("Part").with_name("P"));
        assert!(!d.should_group_as_frame(&[c1, part]));
        let mixed = d.group(&[c1, part]).expect("mixed group");
        assert_eq!(d.class_of(mixed).as_deref(), Some("Model"));
    }

    #[test]
    fn gui_copy_paste_duplicate_delete_rename_reparent_and_udim2_undo() {
        use rbx_dom_weak::types::{UDim, UDim2};
        let mut d = Document::new_place();
        let sg_svc = d.find_child(d.dom.root_ref(), "StarterGui").unwrap();
        let sg1 = d.insert(sg_svc, InstanceBuilder::new("ScreenGui").with_name("Gui1"));
        let sg2 = d.insert(sg_svc, InstanceBuilder::new("ScreenGui").with_name("Gui2"));
        let pos0 = UDim2::new(UDim::new(0.25, 12), UDim::new(0.5, -8));
        let size0 = UDim2::new(UDim::new(0.1, 120), UDim::new(0.0, 44));
        let btn = d.insert(
            sg1,
            InstanceBuilder::new("TextButton")
                .with_name("PlayBtn")
                .with_property("Position", Variant::UDim2(pos0))
                .with_property("Size", Variant::UDim2(size0)),
        );

        // Duplicate: same parent, same name, exact same Position (no offset in Studio).
        let dups = d.duplicate(&[btn]);
        assert_eq!(dups.len(), 1);
        let dup = dups[0];
        assert_eq!(d.dom.get_by_ref(dup).unwrap().parent(), sg1);
        assert_eq!(d.dom.get_by_ref(dup).unwrap().name, "PlayBtn");
        assert_eq!(d.prop(dup, "Position"), Some(Variant::UDim2(pos0)));
        assert_eq!(d.prop(dup, "Size"), Some(Variant::UDim2(size0)));
        assert!(d.undo().is_some());
        assert!(!d.exists(dup));

        // Copy + Paste Into another ScreenGui preserves name and UDim2 values.
        let bytes = d.copy(&[btn]).expect("copy gui");
        let pasted = d.paste(&bytes, sg2, "Paste");
        assert_eq!(pasted.len(), 1);
        let p = pasted[0];
        assert_eq!(d.dom.get_by_ref(p).unwrap().parent(), sg2);
        assert_eq!(d.dom.get_by_ref(p).unwrap().name, "PlayBtn");
        assert_eq!(d.prop(p, "Position"), Some(Variant::UDim2(pos0)));
        assert!(d.undo().is_some());
        assert!(!d.exists(p));

        // Rename + undo/redo.
        d.rename(btn, "StartBtn");
        assert_eq!(d.dom.get_by_ref(btn).unwrap().name, "StartBtn");
        assert!(d.undo().is_some());
        assert_eq!(d.dom.get_by_ref(btn).unwrap().name, "PlayBtn");
        assert!(d.redo().is_some());
        assert_eq!(d.dom.get_by_ref(btn).unwrap().name, "StartBtn");

        // Drag-reparent between ScreenGuis + undo.
        assert_eq!(d.reparent(&[btn], sg2), 1);
        assert_eq!(d.dom.get_by_ref(btn).unwrap().parent(), sg2);
        assert!(d.undo().is_some());
        assert_eq!(d.dom.get_by_ref(btn).unwrap().parent(), sg1);

        // Property edit of UDim2 + undo/redo restores exact UDim2 values.
        let pos1 = UDim2::new(UDim::new(0.75, -30), UDim::new(0.125, 42));
        d.set_props("Set Position", vec![(btn, ustr("Position"), Variant::UDim2(pos1))], None);
        assert_eq!(d.prop(btn, "Position"), Some(Variant::UDim2(pos1)));
        assert!(d.undo().is_some());
        assert_eq!(d.prop(btn, "Position"), Some(Variant::UDim2(pos0)));
        assert!(d.redo().is_some());
        assert_eq!(d.prop(btn, "Position"), Some(Variant::UDim2(pos1)));

        // Delete + undo restores GuiObject with its exact UDim2.
        assert_eq!(d.remove(&[btn]), 1);
        assert!(!d.exists(btn));
        assert!(d.undo().is_some());
        assert!(d.exists(btn));
        assert_eq!(d.dom.get_by_ref(btn).unwrap().parent(), sg1);
        assert_eq!(d.prop(btn, "Position"), Some(Variant::UDim2(pos1)));
    }
}

/// A new ScriptGuid in Studio's form (`{8-4-4-4-12}` upper-case hex, v4).
pub fn new_script_guid() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut word = || {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
        h.finish()
    };
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&word().to_le_bytes());
    b[8..].copy_from_slice(&word().to_le_bytes());
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02X}")).collect();
    format!("{{{}-{}-{}-{}-{}}}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

#[cfg(test)]
mod implied_default_tests {
    use super::*;
    use rbx_dom_weak::types::{Color3, NumberSequence, NumberSequenceKeypoint};

    fn decode_with(bytes: &[u8], lean: bool) -> WeakDom {
        let keep = |_: &str, _: &str| -> Option<Variant> { None };
        let skip: &dyn Fn(&str, &str) -> Option<Variant> = if lean { &implied_default } else { &keep };
        rbx_binary::Deserializer::new().skip_defaults(skip).deserialize(Cursor::new(bytes)).unwrap()
    }

    /// A place as Studio saves one: every instance carries every property
    /// its class has (the defaults included), some changed.
    fn studio_like_place() -> Vec<u8> {
        let db = db();
        let full = |class: &str| {
            let mut b = InstanceBuilder::new(class);
            let c = db.classes.get(class).unwrap();
            for cl in db.superclasses_iter(c) {
                for (k, v) in &cl.default_properties {
                    let k: &str = k.as_ref();
                    if !b.has_property(k) {
                        b.add_property(k, v.clone());
                    }
                }
            }
            b
        };
        let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
        let root = dom.root_ref();
        let ws = dom.insert(root, full("Workspace").with_name("Workspace"));
        let ss = dom.insert(root, full("ServerStorage").with_name("ServerStorage"));
        for i in 0..40 {
            let model = dom.insert(ws, full("Model").with_name(format!("M{i}")));
            let mut p = full("Part").with_name(format!("P{i}"));
            if i % 3 == 0 {
                p.add_property("Transparency", Variant::Float32(0.5));
                p.add_property("Anchored", Variant::Bool(true));
                p.add_property("Color", Variant::Color3uint8(rbx_dom_weak::types::Color3uint8::new(10, 20, 30)));
            }
            let part = dom.insert(model, p);
            let mut e = full("ParticleEmitter");
            if i % 2 == 0 {
                e.add_property("Rate", Variant::Float32(40.0));
                e.add_property(
                    "Transparency",
                    Variant::NumberSequence(NumberSequence {
                        keypoints: vec![NumberSequenceKeypoint::new(0.0, 0.2, 0.0), NumberSequenceKeypoint::new(1.0, 1.0, 0.0)],
                    }),
                );
                e.add_property("Color", Variant::ColorSequence(rbx_dom_weak::types::ColorSequence {
                    keypoints: vec![
                        rbx_dom_weak::types::ColorSequenceKeypoint::new(0.0, Color3::new(1.0, 0.0, 0.0)),
                        rbx_dom_weak::types::ColorSequenceKeypoint::new(1.0, Color3::new(0.0, 0.0, 1.0)),
                    ],
                }));
            }
            dom.insert(part, e);
            dom.insert(part, full("Decal"));
            dom.insert(part, full("Attachment").with_name("A"));
            let mut v = full("NumberValue");
            if i % 4 == 0 {
                v.add_property("Value", Variant::Float64(7.0));
            }
            dom.insert(model, v);
            dom.insert(model, full("Humanoid"));
            dom.insert(ss, full("Sound").with_name(format!("S{i}")));
            let mut g = full("ScreenGui");
            if i % 5 == 0 {
                g.add_property("IgnoreGuiInset", Variant::Bool(true));
            }
            let gui = dom.insert(ss, g);
            let mut l = full("TextLabel");
            l.add_property("Text", Variant::String(format!("label {i}")));
            dom.insert(gui, l);
        }
        let kids = dom.root().children().to_vec();
        let mut out = Vec::new();
        rbx_binary::to_writer(&mut out, &dom, &kids).unwrap();
        out
    }

    /// Both documents walked in the same order: every `stride`-th instance's
    /// reflected properties must read the same through `Document::prop`.
    /// Returns (values compared, values stored kept / full).
    fn same_reads(bytes: &[u8], stride: usize) -> (usize, usize, usize) {
        let full = Document::from_dom(decode_with(bytes, false), DocKind::Place, None, "full".into());
        let lean = Document::from_dom(decode_with(bytes, true), DocKind::Place, None, "lean".into());
        let db = db();
        let (mut a, mut b) = (vec![full.dom.root_ref()], vec![lean.dom.root_ref()]);
        let (mut checked, mut n, mut stored_full, mut stored_lean) = (0, 0usize, 0, 0);
        while let (Some(ra), Some(rb)) = (a.pop(), b.pop()) {
            let ia = full.dom.get_by_ref(ra).unwrap();
            let ib = lean.dom.get_by_ref(rb).unwrap();
            assert_eq!((ia.class, &ia.name, ia.children().len()), (ib.class, &ib.name, ib.children().len()));
            stored_full += ia.properties.len();
            stored_lean += ib.properties.len();
            if n % stride == 0 {
                if let Some(c) = db.classes.get(ia.class.as_str()) {
                    for cl in db.superclasses_iter(c) {
                        for k in cl.properties.keys() {
                            let (va, vb) = (full.prop(ra, k), lean.prop(rb, k));
                            // (refs differ between two decodes, and so do UniqueIds a
                            // file repeats, made anew on insert; NaN isn't equal to itself)
                            if matches!(va, Some(Variant::Ref(_) | Variant::UniqueId(_))) || va != va {
                                continue;
                            }
                            assert_eq!(va, vb, "{}.{k} ({})", ia.class, ia.name);
                            checked += 1;
                        }
                    }
                }
            }
            n += 1;
            a.extend_from_slice(ia.children());
            b.extend_from_slice(ib.children());
        }
        assert!(a.is_empty() && b.is_empty());
        (checked, stored_lean, stored_full)
    }

    #[test]
    fn leaving_out_defaults_reads_the_same() {
        let bytes = studio_like_place();
        let (checked, lean, full) = same_reads(&bytes, 1);
        assert!(checked > 10_000, "{checked}");
        // (and far less is stored)
        assert!(lean * 2 < full, "{lean} of {full}");
    }

    #[test]
    fn leaving_out_defaults_saves_the_same() {
        let bytes = studio_like_place();
        let save = |lean: bool| {
            let dom = decode_with(&bytes, lean);
            let kids = dom.root().children().to_vec();
            let mut out = Vec::new();
            rbx_binary::to_writer(&mut out, &dom, &kids).unwrap();
            decode_with(&out, false)
        };
        let (full, lean) = (save(false), save(true));
        let (mut a, mut b) = (vec![full.root_ref()], vec![lean.root_ref()]);
        while let (Some(ra), Some(rb)) = (a.pop(), b.pop()) {
            let ia = full.get_by_ref(ra).unwrap();
            let ib = lean.get_by_ref(rb).unwrap();
            for (k, v) in ia.properties.iter() {
                if matches!(v, Variant::Ref(_) | Variant::UniqueId(_)) {
                    continue;
                }
                // A property no instance of the class kept isn't written:
                // Roblox reads it as the default, as implied_default says.
                let got = ib.properties.get(k).cloned().or_else(|| implied_default(ia.class.as_str(), k.as_str()));
                assert_eq!(got.as_ref(), Some(v), "{}.{k}", ia.class);
            }
            a.extend_from_slice(ia.children());
            b.extend_from_slice(ib.children());
        }
    }

    #[test]
    fn implied_default_keeps_direct_reads() {
        // Read straight from the map by name elsewhere: always stored.
        for (class, key) in [("Part", "Size"), ("Part", "CFrame"), ("Folder", "Attributes"), ("Script", "Source"), ("Sound", "Playing")] {
            assert_eq!(implied_default(class, key), None, "{class}.{key}");
        }
        // Content twins and references: stored.
        assert_eq!(implied_default("MeshPart", "MeshId"), None);
        assert_eq!(implied_default("Weld", "Part0"), None);
        // A plain default is left out.
        assert_eq!(implied_default("Part", "Transparency"), Some(Variant::Float32(0.0)));
    }

    #[test]
    fn batch_set_cframes_updates_changed_and_skips_unchanged() {
        use glam::{Mat3, Vec3};
        let mut doc = Document::empty();
        let ws = doc.dom.insert(doc.dom.root_ref(), rbx_dom_weak::InstanceBuilder::new("Workspace"));
        let p1 = doc.dom.insert(ws, rbx_dom_weak::InstanceBuilder::new("Part"));
        let p2 = doc.dom.insert(ws, rbx_dom_weak::InstanceBuilder::new("Part"));
        let xf1 = Xform { pos: Vec3::new(1.0, 2.0, 3.0), rot: Mat3::IDENTITY };
        let xf2 = Xform { pos: Vec3::new(4.0, 5.0, 6.0), rot: Mat3::IDENTITY };
        let _ = doc.marks_for(Reader::Scene);
        let _ = doc.marks_for(Reader::Query);
        let _ = doc.marks_for(Reader::Prompts);

        let rev0 = doc.revision;
        let mut changed = Vec::new();
        let n = doc.batch_set_cframes_collecting(&[(p1, xf1), (p2, xf2)], Some(&mut changed));
        assert_eq!(n, 2);
        assert_eq!(changed, vec![p1, p2]);
        assert_eq!(doc.revision, rev0 + 1);
        assert_eq!(xform_of(&doc, p1), Some(xf1));
        assert_eq!(xform_of(&doc, p2), Some(xf2));
        match doc.marks_for(Reader::Scene) {
            Marks::Some(m) => assert_eq!(m.len(), 2),
            Marks::All => panic!("expected incremental scene marks"),
        }
        match doc.marks_for(Reader::Query) {
            Marks::Some(m) => assert_eq!(m.len(), 2),
            Marks::All => panic!("expected incremental query marks"),
        }
        match doc.marks_for(Reader::Prompts) {
            Marks::Some(m) => assert_eq!(m.len(), 2),
            Marks::All => panic!("expected incremental prompt marks"),
        }

        // Re-writing identical/epsilon-equal transforms emits zero marks and does not bump revision.
        let xf1_tiny = Xform { pos: Vec3::new(1.0 + 1e-6, 2.0, 3.0), rot: Mat3::IDENTITY };
        let xf2_moved = Xform { pos: Vec3::new(9.0, 5.0, 6.0), rot: Mat3::IDENTITY };
        changed.clear();
        let n2 = doc.batch_set_cframes_collecting(&[(p1, xf1_tiny), (p2, xf2_moved)], Some(&mut changed));
        assert_eq!(n2, 1);
        assert_eq!(changed, vec![p2]);
        match doc.marks_for(Reader::Scene) {
            Marks::Some(m) => assert_eq!(m.len(), 1),
            Marks::All => panic!("expected single scene mark"),
        }
    }

    #[test]
    fn physics_rep_root_part_is_honored_by_rig_and_assembly_root_resolution() {
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let model = doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("Dragon"));
        doc.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let hrp = doc.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart"));
        let body = doc.dom.insert(model, InstanceBuilder::new("Part").with_name("DragonBody"));
        doc.dom
            .get_by_ref_mut(hrp)
            .unwrap()
            .properties
            .insert(ustr("PhysicsRepRootPart"), Variant::Ref(body));
        assert_eq!(doc.physics_rep_root(hrp), Some(body));
        assert_eq!(doc.rig_live_root(model), Some(body));
        assert_eq!(doc.character_assembly_root(model, hrp), body);
    }

    /// An explicit owner stamp on the nominal root outranks the rep root:
    /// `PhysicsRepRootPart` is where the server took the assembly's CFrame
    /// from, not who simulates it. Returning the rep part instead would
    /// make `Owner::owns` read a stamp off an unstamped part and treat a
    /// locally owned character as remote.
    #[test]
    fn explicit_owner_stamp_outranks_physics_rep_root() {
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let model = doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("Dragon"));
        doc.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let hrp = doc.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart"));
        let body = doc.dom.insert(model, InstanceBuilder::new("Part").with_name("DragonBody"));
        doc.dom
            .get_by_ref_mut(hrp)
            .unwrap()
            .properties
            .insert(ustr("PhysicsRepRootPart"), Variant::Ref(body));
        doc.dom
            .get_by_ref_mut(hrp)
            .unwrap()
            .properties
            .insert(ustr("NetworkOwnerV3"), Variant::Int64(5));
        assert_eq!(doc.physics_rep_root(hrp), Some(body));
        assert_eq!(doc.character_assembly_root(model, hrp), hrp);
        // The stamp belongs to the nominal root only: without one the rep
        // root still resolves, as before.
        let bare = doc.dom.insert(ws, InstanceBuilder::new("Part").with_name("Bare"));
        doc.dom
            .get_by_ref_mut(bare)
            .unwrap()
            .properties
            .insert(ustr("PhysicsRepRootPart"), Variant::Ref(body));
        assert_eq!(doc.character_assembly_root(model, bare), body);
    }

    /// The local character is posed from its nominal root even when the
    /// server named a `PhysicsRepRootPart`; every other rig keeps using it.
    #[test]
    fn rig_live_root_stays_nominal_for_the_local_character() {
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let players = doc.dom.insert(doc.dom.root_ref(), InstanceBuilder::new("Players"));
        let player = doc.dom.insert(players, InstanceBuilder::new("Player"));
        let model = doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("Hero"));
        doc.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let hrp = doc.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart"));
        let body = doc.dom.insert(model, InstanceBuilder::new("Part").with_name("HeroBody"));
        doc.dom
            .get_by_ref_mut(hrp)
            .unwrap()
            .properties
            .insert(ustr("PhysicsRepRootPart"), Variant::Ref(body));
        doc.dom
            .get_by_ref_mut(player)
            .unwrap()
            .properties
            .insert(ustr("Character"), Variant::Ref(model));
        doc.dom
            .get_by_ref_mut(players)
            .unwrap()
            .properties
            .insert(ustr("LocalPlayer"), Variant::Ref(player));
        doc.self_peer = Some(5);
        // Replicated session marker so `owner()` resolves (Terrain under
        // Workspace with a peer stamp).
        let terrain = doc.dom.insert(ws, InstanceBuilder::new("Terrain"));
        doc.replicated_peer.insert(terrain, 5);
        doc.dom
            .get_by_ref_mut(terrain)
            .unwrap()
            .properties
            .insert(ustr("NetworkOwnerV3"), Variant::Int64(5));
        assert!(doc.owner().is_some());
        assert_eq!(doc.rig_live_root(model), Some(hrp));
        // A remote character model still resolves to its rep root.
        let remote = doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("Other"));
        doc.dom.insert(remote, InstanceBuilder::new("Humanoid"));
        let other_hrp = doc.dom.insert(remote, InstanceBuilder::new("Part").with_name("HumanoidRootPart"));
        let other_body = doc.dom.insert(remote, InstanceBuilder::new("Part").with_name("OtherBody"));
        doc.dom
            .get_by_ref_mut(other_hrp)
            .unwrap()
            .properties
            .insert(ustr("PhysicsRepRootPart"), Variant::Ref(other_body));
        assert_eq!(doc.rig_live_root(remote), Some(other_body));
    }

    #[test]
    fn is_a_dfs_matches_reflection_and_api() {
        assert!(is_a("Part", "BasePart"));
        assert!(is_a("Part", "PVInstance"));
        assert!(is_a("Part", "Instance"));
        assert!(is_a("Part", "Part"));
        assert!(!is_a("Part", "GuiObject"));
        assert!(is_a("Frame", "GuiObject"));
        assert!(is_a("TextButton", "GuiButton"));
        assert!(is_a("SameCustom", "SameCustom"));
        assert!(!is_a("UnknownClass", "Instance"));
        assert!(is_a_ustr(ustr("Part"), ustr("BasePart")));
        assert!(!is_a_ustr(ustr("Part"), ustr("GuiObject")));
    }

    /// RUSTUDIO_TEST_PLACE=<a .rbxl>: the same check over a real place
    /// (every 37th instance; `cargo test -p rustudio-core real_place -- --ignored`).
    #[test]
    #[ignore]
    fn real_place_reads_the_same() {
        let Some(path) = std::env::var_os("RUSTUDIO_TEST_PLACE") else { return };
        let bytes = std::fs::read(path).unwrap();
        let (checked, lean, full) = same_reads(&bytes, 37);
        eprintln!("{checked} values compared; stored {lean} of {full}");
    }
}

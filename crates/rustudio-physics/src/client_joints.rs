//! Assemblies a client builds for itself (a game's display models: Place A's
//! lobby crew is a server-made avatar cloned into the client's menu scene,
//! its root anchored and moved by script). Studio's client simulates those;
//! here each frame places their parts from their joints, outward from the
//! anchored part: Part1 = Part0 · C0 · Transform · C1⁻¹ (and the inverse
//! when the anchored side is Part1). Parts the server also has are left
//! alone: server physics and replication own them.
//!
//! WeldConstraint and RigidConstraint hold their parts too (one assembly in
//! Studio): a WeldConstraint consumes the offset captured at activation
//! (before physics can move its parts), a RigidConstraint Attachment0 ·
//! Attachment1⁻¹. It never derives a WeldConstraint offset on first inspection:
//! that could bake in a fallen pose. Without them a
//! Laser Tag view model's Trim pieces, welded to its animated Body, stayed in
//! the rest pose while the Body swung through Reload.

use std::collections::{HashMap, HashSet, VecDeque};

use rbx_dom_weak::types::{Ref, Variant};
use rbx_dom_weak::{Instance, Ustr};
use rustudio_core::ukey;

use rustudio_core::doc::{self, Document};
use rustudio_core::math::Xform;

/// Joint classes that hold two parts by C0 / C1.
const JOINTS: [&str; 7] = ["Motor6D", "Weld", "Motor", "ManualWeld", "Snap", "Glue", "AnimationConstraint"];
/// Rigid constraints without C0 / C1 (see the module note).
const RIGID: [&str; 2] = ["WeldConstraint", "RigidConstraint"];

fn joint_class(class: &str) -> bool {
    JOINTS.contains(&class) || RIGID.contains(&class)
}

/// Edges are linked from each endpoint, in the rig's joint order, so a
/// traversal visits only the edges incident to the part it is posing.
struct RigEdge {
    parts: [Ref; 2],
    /// Raw joint `(C0, C1)` frames before `Transform` / `CurrentAngle` motion.
    frames: [Xform; 2],
    joint: Ref,
    has_motion: bool,
    has_angle: bool,
    next: [usize; 2],
}

/// One pre-compiled forward-kinematics step in topological BFS order from a
/// rig's root part outward. Built once per rig topology and reused across every
/// animation frame without rebuilding adjacency maps, queues, or re-reading
/// `Part0`/`Part1`/`C0`/`C1`/`Enabled`/`Anchored`.
#[derive(Clone, Copy)]
struct CompiledStep {
    parent_slot: u16,
    child_slot: u16,
    part: Ref,
    joint: Ref,
    /// When `has_motion` is true: `C0` (forward) or `C1` (reverse).
    /// When `has_motion` is false (static weld/attachment): pre-baked
    /// `frame_from · frame_to⁻¹` so steady-state solving needs zero DOM reads.
    c0: Xform,
    /// When `has_motion` is true: `C1⁻¹` (forward) or `C0⁻¹` (reverse).
    c1_inv: Xform,
    forward: bool,
    has_motion: bool,
    has_angle: bool,
}

struct CompiledRig {
    root: Ref,
    restrict: bool,
    slot_count: usize,
    joint_count: u64,
    steps: Vec<CompiledStep>,
    /// All instances whose structural edit (anything other than `Transform`,
    /// `CurrentAngle`, or non-Attachment `CFrame`/velocity) invalidates this
    /// compiled topology.
    deps: Vec<Ref>,
}

#[derive(Default)]
struct RigPoseScratch {
    joints: Vec<Ref>,
    edges: Vec<RigEdge>,
    heads: rustc_hash::FxHashMap<Ref, usize>,
    placed: rustc_hash::FxHashMap<Ref, u16>,
    queue: VecDeque<(Ref, u16)>,
    poses: Vec<Xform>,
    writes: Vec<(Ref, Xform)>,
    /// Per write: from a rig kept as posed (RUSTUDIO_CJ_CHECK only).
    kept: Vec<bool>,
}

/// RUSTUDIO_CJ_CHECK=1: rigs kept as posed are posed anyway and every part
/// that would have moved is counted (`cj_check_moved`) and printed; the
/// kept rigs' writes are still not applied.
fn check_kept() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTUDIO_CJ_CHECK").is_some())
}

#[derive(Default)]
pub struct ClientJoints {
    doc_id: u64,
    /// The client-only joints under Workspace, kept up to date from the
    /// document's journal (a full scan of Place B's 116k instances on every
    /// tree change was 3 ms a frame).
    joints: HashSet<Ref>,
    /// `(model, nominal_root)` pairs for animated rigs (`Humanoid` or
    /// `AnimationController` models), refreshed every 60 frames or on
    /// controller tree changes.
    rigs: Vec<(Ref, Ref)>,
    frame: u64,
    /// Each posed rig's model → its joints (descendant order), kept until
    /// a tree change inside the model; and each listed joint → its model.
    /// (Walking 230 NPC models' descendants every frame was ~4 M
    /// instructions on the NPC test place.)
    rig_joints: rustc_hash::FxHashMap<Ref, Vec<Ref>>,
    joint_rig: rustc_hash::FxHashMap<Ref, Ref>,
    pose_scratch: RigPoseScratch,
    /// Rigs whose parts hold the pose `pose_rigs` last computed for them
    /// (model → root it was posed from): nothing it read has changed since,
    /// so posing them again would only find every part where it is. A large test place
    /// had ~1,400 rig joints re-read every frame for ~240 parts that moved.
    posed: rustc_hash::FxHashMap<Ref, Ref>,
    /// Everything a posed rig's pose was read from (its root, joints, their
    /// parts and attachments) → the rigs read from it; a journal mark on
    /// any of them poses those rigs again.
    read_by: rustc_hash::FxHashMap<Ref, Vec<Ref>>,
    reads_of: rustc_hash::FxHashMap<Ref, Vec<Ref>>,
    /// `rig_controllers` as last walked, and whether a tree change since
    /// then had a Humanoid / AnimationController in it.
    controllers: Vec<Ref>,
    controllers_dirty: bool,
    /// Per rig: whether its reads are tracked (`posed`), and how often it was
    /// dirty again by its next pose. A rig animating every frame (a test place's
    /// NPCs) gains nothing from tracking and pays for it; after a few dirty
    /// poses in a row it is posed untracked (every frame, as before) for a
    /// while, then tried again.
    tracks: rustc_hash::FxHashMap<Ref, RigTrack>,
    /// Pre-compiled topological forward-kinematics plans keyed by rig model.
    /// Reused across every animation frame so animating rigs read only
    /// `Motor6D.Transform` / `CurrentAngle` in a flat slice loop.
    compiled_rigs: rustc_hash::FxHashMap<Ref, CompiledRig>,
    /// Reverse index from structural dependency Ref → compiled rig models that
    /// must be invalidated if that dependency's structural properties change.
    compiled_dep_by: rustc_hash::FxHashMap<Ref, Vec<Ref>>,
}

#[derive(Default, Clone, Copy)]
struct RigTrack {
    tracked: bool,
    dirty_streak: u8,
    untracked_until: u64,
}

fn is_joint(cd: &Document, r: Ref) -> bool {
    cd.dom
        .get_by_ref(r)
        .is_some_and(|i| joint_class(i.class.as_str()))
}

fn compose(a: &Xform, b: &Xform) -> Xform {
    Xform {
        pos: a.apply(b.pos),
        rot: a.rot * b.rot,
    }
}

fn cframe(d: &Document, r: Ref, k: Ustr) -> Option<Xform> {
    cframe_for(d.dom.get_by_ref(r)?, k)
}

fn cframe_for(i: &Instance, k: Ustr) -> Option<Xform> {
    match i.properties.get(&k) {
        Some(Variant::CFrame(c)) => Some(Xform::from_cframe(c)),
        _ => None,
    }
}

/// Decodes Roblox 0.735 ISR kinematic Motor6D replication properties
/// (`ReplicateCurrentOffset6D` + `ReplicateCurrentAngle6D` axis-angle vector,
/// mirroring `RBX::AnimationKinematicJoint::calculateChildInParent`).
fn replicated_motor6d_transform(joint: &Instance) -> Option<Xform> {
    let offset = match joint.properties.get(&ukey!("ReplicateCurrentOffset6D")) {
        Some(Variant::Vector3(v)) => {
            let p = glam::Vec3::new(v.x, v.y, v.z);
            p.is_finite().then_some(p)
        }
        _ => None,
    };
    let angle_vec = match joint.properties.get(&ukey!("ReplicateCurrentAngle6D")) {
        Some(Variant::Vector3(v)) => {
            let a = glam::Vec3::new(v.x, v.y, v.z);
            a.is_finite().then_some(a)
        }
        _ => None,
    };
    if offset.is_none() && angle_vec.is_none() {
        return None;
    }
    let pos = offset.unwrap_or(glam::Vec3::ZERO);
    let rot = if let Some(a) = angle_vec {
        let theta = a.length();
        if theta > 1e-6 {
            glam::Mat3::from_axis_angle(a / theta, theta)
        } else {
            glam::Mat3::IDENTITY
        }
    } else {
        glam::Mat3::IDENTITY
    };
    Some(Xform { pos, rot })
}

#[inline]
fn is_identity_xform(xf: &Xform) -> bool {
    xf.pos.length_squared() <= 1e-10
        && xf.rot.abs_diff_eq(glam::Mat3::IDENTITY, 1e-6)
}

#[inline]
fn motor_current_angle(joint: &Instance) -> f32 {
    match joint
        .properties
        .get(&ukey!("CurrentAngle"))
        .or_else(|| joint.properties.get(&ukey!("ReplicateCurrentAngle")))
    {
        Some(Variant::Float32(a)) => *a,
        Some(Variant::Float64(a)) => *a as f32,
        _ => 0.0,
    }
}

/// Motor / Motor6D local motion between C0 and C1: `Rz(CurrentAngle) · Transform`.
/// Matches Studio's `Motor6D` kinematics so classic R6 `DesiredAngle` / `CurrentAngle`
/// scripts and Roblox 0.735 ISR `ReplicateCurrentOffset6D`/`ReplicateCurrentAngle6D`
/// updates animate alongside `Animator`-driven `Transform` writes.
fn joint_motion(joint: &Instance, ident: Xform) -> Xform {
    let mut t = cframe_for(joint, ukey!("Transform")).unwrap_or(ident);
    let class = joint.class.as_str();
    if class == "Motor6D" && is_identity_xform(&t) {
        if let Some(rep) = replicated_motor6d_transform(joint) {
            t = rep;
        }
    }
    if matches!(class, "Motor" | "Motor6D") {
        let angle = motor_current_angle(joint);
        if angle.is_finite() && angle.abs() > 1e-7 {
            let rz = Xform {
                pos: glam::Vec3::ZERO,
                rot: glam::Mat3::from_rotation_z(angle),
            };
            return compose(&rz, &t);
        }
    }
    t
}

/// True when `r` sits under a `WorldModel` (for example inside a `ViewportFrame`).
fn in_world_model(cd: &Document, r: Ref) -> bool {
    let mut cur = r;
    while let Some(i) = cd.dom.get_by_ref(cur) {
        if i.class == "WorldModel" {
            return true;
        }
        cur = i.parent();
    }
    false
}

/// True when `(root, model)` is a replicated remote rig in Workspace whose
/// assembly root is not owned by this client. Live servers send `ReplicationPV`
/// only for assembly roots, never for internal limbs or welded accessories, so
/// remote rigs (especially R6 characters without active mirrored Animator tracks)
/// must still be posed from their replicated root via internal frame-defined joints.
fn is_remote_workspace_rig(cd: &Document, root: Ref, model: Ref, local_model: Option<Ref>) -> bool {
    if Some(model) == local_model || !cd.replicated_peer.contains_key(&root) {
        return false;
    }
    let Some(ws) = cd.workspace() else {
        return false;
    };
    if !cd.is_ancestor(ws, root) {
        return false;
    }
    if let Some(owner) = cd.owner() {
        let assembly_root = cd.character_assembly_root(model, root);
        if owner.local_character_root == Some(assembly_root)
            || owner.owns(cd, root, assembly_root)
        {
            return false;
        }
    }
    true
}

fn part_ref(d: &Document, j: Ref, k: Ustr) -> Option<Ref> {
    match d.dom.get_by_ref(j)?.properties.get(&k) {
        Some(Variant::Ref(r)) if r.is_some() && d.dom.get_by_ref(*r).is_some() => Some(*r),
        _ => None,
    }
}

fn anchored(d: &Document, p: Ref) -> bool {
    matches!(d.prop_key(p, ukey!("Anchored")), Some(Variant::Bool(true)))
}

impl ClientJoints {
    /// Places the client-only parts of `cd` (the client's DataModel) from
    /// their joints. `c2s` maps client instances the server also has.
    pub fn solve(&mut self, cd: &mut Document, c2s: &rustudio_core::RefMap) {
        // (Read first: pose_rigs keeps its rigs' joint lists by it. Its own
        // writes are CFrames, which only matter here as tree changes.)
        let marks = cd.marks_for(doc::Reader::ClientJoints);
        self.note_rig_trees(cd, &marks);
        self.rig_marks(cd, &marks);
        self.pose_rigs_with(cd, |doc, root, _model| c2s.contains_key(&root) || in_world_model(doc, root), false);
        self.solve_rest(cd, |_, r| c2s.contains_key(&r), marks);
        // What this solve wrote is its own output, not news to it: only the
        // CFrames of the parts it placed (no tree changes), all already in
        // the poses it keeps (`posed`).
        cd.discard_marks_for(doc::Reader::ClientJoints);
    }

    /// Joined client: place only locally-created joints and parts, using
    /// replicated parts as fixed inputs. In live play there is no Solo c2s
    /// map; the document's provenance marks the server's instances instead.
    /// Do not pose replicated rigs here: their ownership and animation have a
    /// separate live path, and their network poses must not be overwritten.
    pub fn solve_live_local(&mut self, doc: &mut Document) {
        self.solve_live_animated(doc, &Default::default());
    }

    /// Additionally present rigs with active live-mirrored Animator tracks (and
    /// any `WorldModel` rig inside a `ViewportFrame`). This is a client-side
    /// pose, not ownership of the assembly and not an outbound physics update.
    /// Frame-defined joints internal to the chosen Workspace rig carry welded
    /// accessories too; roots, anchored parts and other models remain fixed.
    pub fn solve_live_animated(&mut self, doc: &mut Document, models: &rustc_hash::FxHashSet<Ref>) {
        let marks = doc.marks_for(doc::Reader::ClientJoints);
        self.note_rig_trees(doc, &marks);
        self.rig_marks(doc, &marks);
        self.pose_rigs_with(doc, |d, root, model| models.contains(&model) || in_world_model(d, root), true);
        self.solve_rest(doc, |d, r| d.replicated_peer.contains_key(&r), marks);
        doc.discard_marks_for(doc::Reader::ClientJoints);
    }

    /// Live-play client joint presentation: poses rigs with active mirrored
    /// Animator tracks, all `WorldModel` (`ViewportFrame`) rigs, and all
    /// replicated remote rigs in Workspace whose assembly root is not locally
    /// owned (so remote R6/R15 characters whose server `ReplicationPV` only
    /// updates the assembly root still carry their limbs, accessories, and
    /// `CurrentAngle` / `Transform` poses).
    pub fn solve_live(
        &mut self,
        doc: &mut Document,
        animated_models: &rustc_hash::FxHashSet<Ref>,
        local_model: Option<Ref>,
    ) {
        let marks = doc.marks_for(doc::Reader::ClientJoints);
        self.note_rig_trees(doc, &marks);
        self.rig_marks(doc, &marks);
        self.pose_rigs_with(
            doc,
            |d, root, model| {
                in_world_model(d, root)
                    || animated_models.contains(&model)
                    || is_remote_workspace_rig(d, root, model, local_model)
            },
            true,
        );
        self.solve_remote_physics_assemblies(doc, &marks, local_model);
        self.solve_rest(doc, |d, r| d.replicated_peer.contains_key(&r), marks);
        doc.discard_marks_for(doc::Reader::ClientJoints);
        self.diagnostic_camera_rig(doc);
    }

    /// TEMPORARY DIAGNOSTIC (remove after the cutscene investigation):
    /// every 30th solve, dump the DOM poses of any rig whose model name
    /// contains "Camera" — its parts' CFrames and its joints' frames — so a
    /// log captured during a broken cutscene shows which value Lua is
    /// composing its camera from.
    fn diagnostic_camera_rig(&self, cd: &Document) {
        if self.frame % 30 != 0 {
            return;
        }
        // Position AND orientation: a dash can leave the position right
        // while the yaw/pitch the cutscene composes from is stale.
        let pose = |x: &Xform| {
            format!(
                "at=({:.2},{:.2},{:.2}) look=({:.2},{:.2},{:.2}) up=({:.2},{:.2},{:.2})",
                x.pos.x, x.pos.y, x.pos.z,
                -x.rot.z_axis.x, -x.rot.z_axis.y, -x.rot.z_axis.z,
                x.rot.y_axis.x, x.rot.y_axis.y, x.rot.y_axis.z
            )
        };
        let pos = |r: Ref| match cframe(cd, r, ukey!("CFrame")) {
            Some(x) => pose(&x),
            None => "?".to_string(),
        };
        for &(model, _root) in &self.rigs {
            let Some(mi) = cd.dom.get_by_ref(model) else { continue };
            if !mi.name.as_str().to_lowercase().contains("camera") {
                continue;
            }
            eprintln!("CAMDIAG rig {} root={}", mi.name, pos(_root));
            // The render camera Lua is driving this frame.
            if let Some(ws) = cd.find_child(cd.dom.root_ref(), "Workspace") {
                let cam = match cd.prop(ws, "CurrentCamera") {
                    Some(Variant::Ref(r)) if cd.dom.get_by_ref(r).is_some() => Some(r),
                    _ => cd.find_child(ws, "Camera"),
                };
                if let Some(cam) = cam {
                    let ctype = doc::enum_u32(cd.prop(cam, "CameraType"));
                    let subj = match cd.prop(cam, "CameraSubject") {
                        Some(Variant::Ref(r)) => cd.dom.get_by_ref(r)
                            .map(|i| format!("{}:{}", i.class, i.name))
                            .unwrap_or_default(),
                        _ => String::new(),
                    };
                    let cf = cframe(cd, cam, ukey!("CFrame")).map(|x| pose(&x)).unwrap_or_default();
                    eprintln!("CAMDIAG camera type={ctype:?} subject={subj} {cf}");
                }
            }
            for i in cd.dom.descendants_of(model) {
                let r = i.referent();
                let cls = i.class.as_str();
                if doc::is_a(cls, "BasePart") {
                    let vel = ["Velocity", "AssemblyLinearVelocity"]
                        .iter()
                        .filter_map(|k| match cd.prop(r, *k) {
                            Some(Variant::Vector3(v)) => {
                                Some(format!(" {k}=({:.2},{:.2},{:.2})", v.x, v.y, v.z))
                            }
                            _ => None,
                        })
                        .collect::<String>();
                    eprintln!("CAMDIAG part {} {} {} anchored={}{}", cls, i.name, pos(r),
                        matches!(cd.prop_key(r, ukey!("Anchored")), Some(Variant::Bool(true))), vel);
                } else if matches!(cls, "Motor6D" | "Motor" | "WeldConstraint" | "Weld") {
                    let ends = rustudio_core::body::joint_parts(cd, r)
                        .map(|(a, b)| format!("{}@{} -> {}@{}", cd.dom.get_by_ref(a).map(|x| x.name.clone()).unwrap_or_default(), pos(a),
                            cd.dom.get_by_ref(b).map(|x| x.name.clone()).unwrap_or_default(), pos(b)))
                        .unwrap_or_else(|| "?".to_string());
                    let mut extra = String::new();
                    for k in ["C0", "Transform", "CFrame0"] {
                        if let Some(x) = cframe(cd, r, rbx_dom_weak::ustr(k)) {
                            extra += &format!(" {k}={}", pose(&x));
                        }
                    }
                    eprintln!("CAMDIAG joint {} {} {} enabled={}{}", cls, i.name, ends,
                        rustudio_core::body::joint_enabled(cd, r), extra);
                }
            }
        }
    }

    /// Server-side rigs that physics / NPC humanoids do not pose themselves
    /// (AnimationController rigs and anchored Humanoid rigs): places their
    /// unanchored limbs from Motor6D / AnimationConstraint Transforms so
    /// server scripts read the animated Part.CFrames just like Studio.
    pub fn solve_server_rigs(
        &mut self,
        doc: &mut Document,
        skip_models: &rustc_hash::FxHashSet<Ref>,
        live_client: bool,
    ) {
        let marks = doc.marks_for(doc::Reader::ServerJoints);
        self.note_rig_trees(doc, &marks);
        self.rig_marks(doc, &marks);
        // In live play this is the actual replicated document, not Solo's
        // server world. Never apply the unrestricted server solver to a
        // remote rig: it writes network poses and disrupts presentation
        // buffers. The restricted live animation solver handles its visuals.
        // Local-only animation rigs still need their ordinary posing.
        self.pose_rigs_with(doc, |d, root, model| !skip_models.contains(&model)
            && (!live_client || (!d.replicated_peer.contains_key(&root) && !d.replicated_peer.contains_key(&model))), false);
        self.doc_id = doc.id;
        doc.discard_marks_for(doc::Reader::ServerJoints);
    }

    fn note_rig_trees(&mut self, cd: &Document, marks: &doc::Marks) {
        if self.controllers_dirty {
            return;
        }
        match marks {
            doc::Marks::Some(list) => {
                for m in list {
                    if let doc::Mark::Tree(t) = *m {
                        // (A removed subtree is read from limbo.)
                        if cd.subtree(t).into_iter().any(|r| {
                            cd.class_any(r).is_some_and(|c| {
                                is_rig_controller(c.as_str()) || c == "WorldModel"
                            })
                        }) {
                            self.controllers_dirty = true;
                            return;
                        }
                    }
                }
            }
            doc::Marks::All => self.controllers_dirty = true,
        }
    }

    /// Drops a posed rig: its next frame poses it again.
    fn unpose(&mut self, model: Ref) {
        self.posed.remove(&model);
        if let Some(reads) = self.reads_of.remove(&model) {
            for r in reads {
                if let Some(v) = self.read_by.get_mut(&r) {
                    v.retain(|m| *m != model);
                    if v.is_empty() {
                        self.read_by.remove(&r);
                    }
                }
            }
        }
    }

    fn solve_rest(&mut self, cd: &mut Document, shared: impl Fn(&Document, Ref) -> bool, marks: doc::Marks) {
        let ws = cd.find_child(cd.dom.root_ref(), "Workspace");
        // Under Workspace, or under a WorldModel (a ViewportFrame's world:
        // Studio solves joints and plays animations there, not elsewhere
        // in a ViewportFrame).
        let in_world = |cd: &Document, r: Ref| {
            let mut cur = r;
            while let Some(i) = cd.dom.get_by_ref(cur) {
                if Some(cur) == ws || i.class == "WorldModel" {
                    return true;
                }
                cur = i.parent();
            }
            false
        };
        let wanted = |cd: &Document, r: Ref| !shared(cd, r) && is_joint(cd, r) && in_world(cd, r);
        match marks {
            doc::Marks::Some(marks) if cd.id == self.doc_id => {
                for m in marks {
                    let doc::Mark::Tree(t) = m else { continue };
                    for r in cd.subtree(t) {
                        if wanted(cd, r) {
                            self.joints.insert(r);
                        } else {
                            self.joints.remove(&r);
                        }
                    }
                }
            }
            _ => {
                self.doc_id = cd.id;
                self.joints = cd
                    .dom
                    .descendants_of(cd.dom.root_ref())
                    .filter(|i| joint_class(i.class.as_str()))
                    .map(|i| i.referent())
                    .filter(|r| wanted(cd, *r))
                    .collect();
            }
        }
        if self.joints.is_empty() {
            return;
        }
        // (joint, part0, part1, C0 · Transform, C1)
        let mut edges: Vec<(Ref, Ref, Xform, Xform)> = Vec::new();
        let mut by_part: HashMap<Ref, Vec<usize>> = HashMap::new();
        let joints: Vec<Ref> = self.joints.iter().copied().collect();
        rustudio_core::bench::add("cj_joints", 0.0, joints.len() as u64);
        for j in joints {
            let Some(joint) = cd.dom.get_by_ref(j) else { continue };
            let Some((p0, p1, c0, c1)) = self.frames(cd, joint) else {
                continue;
            };
            let is_part = |r: Ref| {
                cd.dom
                    .get_by_ref(r)
                    .is_some_and(|i| doc::is_a(&i.class, "BasePart"))
            };
            if p0 == p1 || !is_part(p0) || !is_part(p1) {
                continue;
            }
            let ident = Xform::from_cframe(&rbx_dom_weak::types::CFrame::identity());
            let t = joint_motion(joint, ident);
            let i = edges.len();
            edges.push((p0, p1, compose(&c0, &t), c1));
            by_part.entry(p0).or_default().push(i);
            by_part.entry(p1).or_default().push(i);
        }
        // Outward from each anchored part, and from each part the server
        // has (its place comes from the server's simulation and
        // replication; a client-only part welded to it rides along, as a
        // massless part welded into a server assembly does in Studio: a
        // game's aura clones and FakeHead accessories welded to the
        // character's limbs from a client script). Parts with neither in
        // their assembly would fall in Studio and are left where they are.
        let mut placed: HashMap<Ref, Xform> = HashMap::new();
        let mut queue: VecDeque<Ref> = VecDeque::new();
        for &p in by_part.keys() {
            if anchored(cd, p) || shared(cd, p) {
                if let Some(xf) = cframe(cd, p, ukey!("CFrame")) {
                    placed.insert(p, xf);
                    queue.push_back(p);
                }
            }
        }
        let mut moved: HashSet<Ref> = HashSet::new();
        while let Some(p) = queue.pop_front() {
            let at = placed[&p];
            for &i in by_part.get(&p).map(|v| v.as_slice()).unwrap_or(&[]) {
                let (p0, p1, c0t, c1) = edges[i];
                let (other, xf) = if p == p0 {
                    (p1, compose(&compose(&at, &c0t), &c1.inverse()))
                } else {
                    (p0, compose(&compose(&at, &c1), &c0t.inverse()))
                };
                if placed.contains_key(&other) || anchored(cd, other) || shared(cd, other) {
                    continue;
                }
                placed.insert(other, xf);
                queue.push_back(other);
                moved.insert(other);
            }
        }
        if !moved.is_empty() {
            let writes: Vec<(Ref, Xform)> = moved.into_iter().map(|p| (p, placed[&p])).collect();
            cd.batch_set_cframes(&writes);
        }
    }
}

/// Property marks that NEVER change a rig's compiled joint topology,
/// anchor flags, or static `C0`/`C1`/attachment offsets.
fn is_non_structural_rig_prop(cd: &Document, r: Ref, name: Ustr) -> bool {
    match name.as_str() {
        "Transform"
        | "CurrentAngle"
        | "DesiredAngle"
        | "MaxVelocity"
        | "ReplicateCurrentAngle"
        | "ReplicateCurrentAngle6D"
        | "ReplicateCurrentOffset6D"
        | "ReplicationPV"
        | "AssemblyLinearVelocity"
        | "AssemblyAngularVelocity"
        | "Velocity"
        | "RotVelocity" => true,
        "CFrame" | "Position" | "Orientation" => {
            // Attachment.CFrame changes RigidConstraint frames, whereas
            // BasePart.CFrame moves never change a rig's joint topology.
            cd.dom.get_by_ref(r).is_some_and(|i| i.class != "Attachment")
        }
        _ => false,
    }
}

fn joint_motion_compiled(joint: &Instance, has_angle: bool, ident: Xform) -> Xform {
    let mut t = cframe_for(joint, ukey!("Transform")).unwrap_or(ident);
    if has_angle {
        if joint.class == "Motor6D" && is_identity_xform(&t) {
            if let Some(rep) = replicated_motor6d_transform(joint) {
                t = rep;
            }
        }
        let angle = motor_current_angle(joint);
        if angle.is_finite() && angle.abs() > 1e-7 {
            let rz = Xform {
                pos: glam::Vec3::ZERO,
                rot: glam::Mat3::from_rotation_z(angle),
            };
            return compose(&rz, &t);
        }
    }
    t
}

impl ClientJoints {
    fn drop_compiled(&mut self, model: Ref) {
        if let Some(compiled) = self.compiled_rigs.remove(&model) {
            for dep in compiled.deps {
                if let Some(v) = self.compiled_dep_by.get_mut(&dep) {
                    v.retain(|m| *m != model);
                    if v.is_empty() {
                        self.compiled_dep_by.remove(&dep);
                    }
                }
            }
        }
    }
    /// A joint's (Part0, Part1, C0, C1), or None when it is off or not
    /// between two parts.
    fn frames(&mut self, cd: &Document, joint: &Instance) -> Option<(Ref, Ref, Xform, Xform)> {
        let class = joint.class;
        let j = joint.referent();
        if !RIGID.contains(&class.as_str()) {
            let enabled = ukey!("Enabled");
            let disabled = match joint.properties.get(&enabled) {
                Some(v) => matches!(v, Variant::Bool(false)),
                None => matches!(cd.prop_key(j, enabled), Some(Variant::Bool(false))),
            };
            if disabled {
                return None;
            }
            return rustudio_core::body::joint_frames_for(cd, joint);
        }
        if !rustudio_core::body::joint_enabled(cd, j) {
            return None;
        }
        let (p0, p1) = rustudio_core::body::joint_parts(cd, j)?;
        let ident = Xform::from_cframe(&rbx_dom_weak::types::CFrame::identity());
        if class == "RigidConstraint" {
            let a = |k: Ustr| part_ref(cd, j, k).and_then(|a| cframe(cd, a, ukey!("CFrame"))).unwrap_or(ident);
            return Some((p0, p1, a(ukey!("Attachment0")), a(ukey!("Attachment1"))));
        }
        if let Some(rel) = rustudio_core::body::weld_offset(cd, j) {
            return Some((p0, p1, rel, ident));
        }
        // `activate_weld_offsets` stores the relative pose before Physics::sync.
        // If no active offset exists, do not infer one from the parts' current
        // frames here: this may be the first inspection after they fell apart.
        None
    }

    /// Drops the joint lists of rigs a tree change reached: something added
    /// or moved under the model (its ancestors), or a listed joint (or an
    /// ancestor of one) taken out or moved.
    fn rig_marks(&mut self, cd: &Document, marks: &doc::Marks) {
        let list = match marks {
            doc::Marks::Some(m) if cd.id == self.doc_id => m,
            _ => {
                self.rig_joints.clear();
                self.joint_rig.clear();
                self.posed.clear();
                self.read_by.clear();
                self.reads_of.clear();
                self.compiled_rigs.clear();
                self.compiled_dep_by.clear();
                return;
            }
        };
        if self.rig_joints.is_empty() && self.compiled_rigs.is_empty() {
            return;
        }
        if !self.posed.is_empty() || !self.compiled_dep_by.is_empty() {
            for m in list {
                let r = match *m {
                    doc::Mark::Prop(r, _) | doc::Mark::Tree(r) => r,
                };
                if let Some(models) = self.read_by.get(&r) {
                    for model in models.clone() {
                        self.unpose(model);
                    }
                }
                if !self.compiled_dep_by.is_empty() {
                    let structural = match *m {
                        doc::Mark::Tree(_) => true,
                        doc::Mark::Prop(r, prop) => !is_non_structural_rig_prop(cd, r, prop),
                    };
                    if structural {
                        if let Some(models) = self.compiled_dep_by.get(&r) {
                            for model in models.clone() {
                                self.drop_compiled(model);
                            }
                        }
                    }
                }
            }
        }
        let drop_rig = |me: &mut Self, model: Ref| {
            me.unpose(model);
            me.drop_compiled(model);
            if let Some(js) = me.rig_joints.remove(&model) {
                for j in js {
                    me.joint_rig.remove(&j);
                }
            }
        };
        for m in list {
            let doc::Mark::Tree(t) = *m else { continue };
            let mut cur = t;
            while let Some(i) = cd.dom.get_by_ref(cur) {
                if self.rig_joints.contains_key(&cur) {
                    drop_rig(self, cur);
                }
                cur = i.parent();
            }
            for r in cd.subtree(t) {
                if let Some(model) = self.joint_rig.get(&r).copied() {
                    drop_rig(self, model);
                }
            }
        }
        if self.rig_joints.len() > self.rigs.len() * 2 + 64 {
            let live: HashSet<Ref> = self.rigs.iter().map(|&(model, _)| model).collect();
            let gone: Vec<Ref> = self.rig_joints.keys().copied().filter(|m| !live.contains(m)).collect();
            for m in gone {
                drop_rig(self, m);
            }
        }
    }

    /// Compiles a rig's topological forward-kinematics plan once so steady-state
    /// animation frames solve all `Motor6D`/weld joints in one flat slice pass
    /// without rebuilding adjacency graphs, queues, or reading `C0`/`C1`/`Part0`/`Part1`.
    fn compile_rig(
        &mut self,
        cd: &Document,
        model: Ref,
        root: Ref,
        restrict: bool,
        scratch: &mut RigPoseScratch,
    ) -> CompiledRig {
        scratch.joints.clear();
        if let Some(list) = self.rig_joints.get(&model) {
            scratch.joints.extend_from_slice(list);
        } else {
            let list: Vec<Ref> = cd
                .dom
                .descendants_of(model)
                .filter(|i| joint_class(i.class.as_str()))
                .map(|i| i.referent())
                .collect();
            for &j in &list {
                self.joint_rig.insert(j, model);
            }
            scratch.joints.extend_from_slice(&list);
            self.rig_joints.insert(model, list);
        }
        scratch.edges.clear();
        let joint_count = scratch.joints.len() as u64;
        let mut deps: Vec<Ref> = Vec::with_capacity(scratch.joints.len() * 3 + 1);
        deps.push(root);
        for &j in &scratch.joints {
            deps.push(j);
            let Some(joint) = cd.dom.get_by_ref(j) else { continue };
            if restrict {
                let supported = matches!(
                    joint.class.as_str(),
                    "Motor6D"
                        | "Motor"
                        | "AnimationConstraint"
                        | "Weld"
                        | "ManualWeld"
                        | "Snap"
                        | "Glue"
                        | "RigidConstraint"
                ) || (joint.class == "WeldConstraint"
                    && rustudio_core::body::weld_offset(cd, j).is_some());
                if !supported {
                    continue;
                }
            }
            for k in [
                ukey!("Part0"),
                ukey!("Part1"),
                ukey!("Part0Internal"),
                ukey!("Part1Internal"),
                ukey!("Attachment0"),
                ukey!("Attachment1"),
            ] {
                if let Some(Variant::Ref(r)) = joint.properties.get(&k) {
                    if r.is_some() {
                        deps.push(*r);
                    }
                }
            }
            let Some((p0, p1, c0, c1)) = self.frames(cd, joint) else {
                continue;
            };
            if restrict && (!cd.is_ancestor(model, p0) || !cd.is_ancestor(model, p1)) {
                continue;
            }
            deps.extend([p0, p1]);
            let has_motion = matches!(
                joint.class.as_str(),
                "Motor6D" | "Motor" | "AnimationConstraint"
            );
            let has_angle = matches!(joint.class.as_str(), "Motor" | "Motor6D");
            scratch.edges.push(RigEdge {
                parts: [p0, p1],
                frames: [c0, c1],
                joint: j,
                has_motion,
                has_angle,
                next: [usize::MAX; 2],
            });
        }
        scratch.heads.clear();
        for (edge_index, edge) in scratch.edges.iter_mut().enumerate().rev() {
            for side in 0..=usize::from(edge.parts[0] != edge.parts[1]) {
                edge.next[side] = scratch
                    .heads
                    .insert(edge.parts[side], edge_index * 2 + side)
                    .unwrap_or(usize::MAX);
            }
        }
        scratch.placed.clear();
        scratch.queue.clear();
        scratch.placed.insert(root, 0);
        scratch.queue.push_back((root, 0));
        let mut next_slot: u16 = 1;
        let mut steps = Vec::with_capacity(scratch.edges.len());
        while let Some((p, parent_slot)) = scratch.queue.pop_front() {
            let mut link = *scratch.heads.get(&p).unwrap_or(&usize::MAX);
            while link != usize::MAX {
                let edge = &scratch.edges[link / 2];
                let side = link % 2;
                link = edge.next[side];
                let other_side = 1 - side;
                let other = edge.parts[other_side];
                if scratch.placed.contains_key(&other) {
                    continue;
                }
                if anchored(cd, other) {
                    // Mark anchored endpoints visited so no later edge visits them,
                    // matching the original BFS semantics.
                    scratch.placed.insert(other, u16::MAX);
                    continue;
                }
                if next_slot == u16::MAX {
                    continue;
                }
                let child_slot = next_slot;
                next_slot += 1;
                scratch.placed.insert(other, child_slot);
                scratch.queue.push_back((other, child_slot));
                let forward = side == 0;
                let (c0, c1_inv) = if edge.has_motion {
                    (edge.frames[side], edge.frames[other_side].inverse())
                } else {
                    (
                        compose(&edge.frames[side], &edge.frames[other_side].inverse()),
                        Xform::from_cframe(&rbx_dom_weak::types::CFrame::identity()),
                    )
                };
                steps.push(CompiledStep {
                    parent_slot,
                    child_slot,
                    part: other,
                    joint: edge.joint,
                    c0,
                    c1_inv,
                    forward,
                    has_motion: edge.has_motion,
                    has_angle: edge.has_angle,
                });
            }
        }
        deps.sort_unstable_by_key(|r| rbx_dom_weak::ref_order(*r));
        deps.dedup();
        CompiledRig {
            root,
            restrict,
            slot_count: next_slot as usize,
            joint_count,
            steps,
            deps,
        }
    }

    /// Server-owned rigs as the client sees them: each frame its own
    /// simulation poses them from their Motor6D.Transform (what the
    /// Animator wrote, replicated), outward from the root part the server
    /// moves. Studio animates NPCs on every peer; without this a server
    /// NPC's limbs stayed in the rest pose on the client.
    fn pose_rigs_with(&mut self, cd: &mut Document, include_rig: impl Fn(&Document, Ref, Ref) -> bool, live_internal_only: bool) {
        if self.controllers_dirty || self.frame % 60 == 0 || cd.id != self.doc_id {
            // The controllers in document order move only by a tree change
            // that has one in it (`note_rig_trees`); otherwise only the roots
            // are looked up again (a full walk of a large test place's client Workspace
            // every 60 frames was ~2% of the Play step).
            if self.controllers_dirty || cd.id != self.doc_id {
                self.controllers = rig_controllers(cd);
                self.controllers_dirty = false;
            } else if check_kept() {
                let live: Vec<Ref> = self.controllers.iter().copied().filter(|c| cd.dom.get_by_ref(*c).is_some()).collect();
                if live != rig_controllers(cd) {
                    rustudio_core::bench::add("cj_check_controllers", 0.0, 1);
                    eprintln!("CJ_CHECK rig controllers differ from a walk at frame {}", self.frame);
                }
            }
            self.rigs = rig_roots(cd, &self.controllers);
            if self.tracks.len() > self.rigs.len() * 2 + 64 {
                self.tracks.clear();
            }
        }
        self.frame += 1;
        let ident = Xform::from_cframe(&rbx_dom_weak::types::CFrame::identity());
        let mut scratch = std::mem::take(&mut self.pose_scratch);
        let rigs = std::mem::take(&mut self.rigs);
        let (mut kept_count, mut joint_count) = (0u64, 0u64);
        let check = check_kept();
        let has_replicated_cframes =
            !cd.physics_cframe_seq.is_empty() || !cd.replicated_cframe_seq.is_empty();
        let owner = if live_internal_only && has_replicated_cframes {
            cd.owner()
        } else {
            None
        };
        for &(model, nominal_root) in &rigs {
            // (A rig left unparented when its character was destroyed:
            // the rig list is refreshed only every 60 frames.)
            if cd.dom.get_by_ref(model).is_none() || cd.dom.get_by_ref(nominal_root).is_none() {
                continue;
            }
            let restrict = live_internal_only && !in_world_model(cd, nominal_root);
            let root = if restrict && has_replicated_cframes {
                let locally_owned = owner.is_some_and(|o| {
                    let a = cd.character_assembly_root(model, nominal_root);
                    o.local_character_root == Some(a) || o.owns(cd, nominal_root, a)
                });
                if locally_owned {
                    nominal_root
                } else if let Some(compiled) = self.compiled_rigs.get(&model) {
                    cd.pick_replicated_root(&compiled.deps, Some(nominal_root))
                        .unwrap_or(nominal_root)
                } else {
                    cd.rig_live_root(model).unwrap_or(nominal_root)
                }
            } else {
                nominal_root
            };
            if !include_rig(cd, root, model) {
                continue;
            }
            let Some(at) = cframe(cd, root, ukey!("CFrame")) else { continue };
            let kept = self.posed.get(&model) == Some(&root);
            if kept {
                kept_count += 1;
                if let Some(t) = self.tracks.get_mut(&model) {
                    t.dirty_streak = 0;
                }
                if !check {
                    continue;
                }
            } else {
                self.unpose(model);
            }
            let track = !kept && {
                let frame = self.frame;
                let t = self.tracks.entry(model).or_default();
                if frame < t.untracked_until {
                    false
                } else {
                    if t.tracked {
                        t.dirty_streak = t.dirty_streak.saturating_add(1);
                    }
                    if t.dirty_streak >= 4 {
                        *t = RigTrack { tracked: false, dirty_streak: 0, untracked_until: frame + 64 };
                        false
                    } else {
                        t.tracked = true;
                        true
                    }
                }
            };
            let needs_compile = !self
                .compiled_rigs
                .get(&model)
                .is_some_and(|c| c.root == root && c.restrict == restrict);
            if needs_compile {
                self.drop_compiled(model);
                let compiled = self.compile_rig(cd, model, root, restrict, &mut scratch);
                for &dep in &compiled.deps {
                    self.compiled_dep_by.entry(dep).or_default().push(model);
                }
                self.compiled_rigs.insert(model, compiled);
            }
            let compiled = &self.compiled_rigs[&model];
            joint_count += compiled.joint_count;
            if track {
                let reads = compiled.deps.clone();
                for &r in &reads {
                    self.read_by.entry(r).or_default().push(model);
                }
                self.reads_of.insert(model, reads);
                self.posed.insert(model, root);
            }
            scratch.poses.clear();
            scratch.poses.resize(compiled.slot_count, ident);
            scratch.poses[0] = at;
            for step in &compiled.steps {
                let parent_xf = scratch.poses[step.parent_slot as usize];
                let xf = if !step.has_motion {
                    compose(&parent_xf, &step.c0)
                } else {
                    let motion = cd
                        .dom
                        .get_by_ref(step.joint)
                        .map(|j| joint_motion_compiled(j, step.has_angle, ident))
                        .unwrap_or(ident);
                    if step.forward {
                        compose(&compose(&compose(&parent_xf, &step.c0), &motion), &step.c1_inv)
                    } else {
                        compose(
                            &compose(&compose(&parent_xf, &step.c0), &motion.inverse()),
                            &step.c1_inv,
                        )
                    }
                };
                scratch.poses[step.child_slot as usize] = xf;
                scratch.writes.push((step.part, xf));
                if check {
                    scratch.kept.push(kept);
                }
            }
        }
        rustudio_core::bench::add("cj_rigs_kept", 0.0, kept_count);
        rustudio_core::bench::add("cj_rig_joints", 0.0, joint_count);
        rustudio_core::bench::add("cj_rig_writes", 0.0, scratch.writes.len() as u64);
        if check {
            let mut kept = std::mem::take(&mut scratch.kept).into_iter();
            for (p, xf) in scratch.writes.drain(..) {
                let cframe = ukey!("CFrame");
                let part = cd.dom.get_by_ref_mut(p);
                let same = part.as_deref().and_then(|i| cframe_for(i, cframe)).is_some_and(|o| {
                    (o.pos - xf.pos).length() < 1e-4 && o.rot.abs_diff_eq(xf.rot, 1e-5)
                });
                if kept.next() == Some(true) {
                    if !same {
                        rustudio_core::bench::add("cj_check_moved", 0.0, 1);
                        let name = cd.dom.get_by_ref(p).map(|i| i.name.clone()).unwrap_or_default();
                        eprintln!("CJ_CHECK kept rig part would move: {name} {p:?} frame {}", self.frame);
                    }
                    continue;
                }
                if same {
                    continue;
                }
                if let Some(inst) = part {
                    inst.properties.insert(cframe, Variant::CFrame(xf.to_cframe()));
                }
                cd.mark_prop(p, cframe);
            }
        } else {
            cd.batch_set_cframes(&scratch.writes);
            scratch.writes.clear();
            scratch.kept.clear();
        }
        self.pose_scratch = scratch;
        self.rigs = rigs;
    }

    /// Poses non-rig replicated `Model` assemblies (vehicles, mounts, props,
    /// custom creatures without a `Humanoid` or `AnimationController`) whose
    /// server-owned root moved via `0x85` physics (`Document::physics_cframe_seq`).
    ///
    /// Live servers only replicate `ReplicationPV` for the assembly root, so
    /// welded/jointed child parts inside a non-rig remote `Model` would stay
    /// frozen at their spawn position without this restricted internal FK pass.
    fn solve_remote_physics_assemblies(
        &mut self,
        cd: &mut Document,
        marks: &doc::Marks,
        local_model: Option<Ref>,
    ) {
        if cd.physics_cframe_seq.is_empty() {
            return;
        }
        let Some(ws) = cd.workspace() else {
            return;
        };
        let mut moved_roots: Vec<Ref> = Vec::new();
        let mut dirty_models: Vec<Ref> = Vec::new();
        match marks {
            doc::Marks::All => {
                moved_roots.extend(cd.physics_cframe_seq.keys().copied());
            }
            doc::Marks::Some(list) => {
                for m in list {
                    match *m {
                        doc::Mark::Prop(r, prop) => {
                            if prop == ukey!("CFrame") && cd.physics_cframe_seq.contains_key(&r) {
                                moved_roots.push(r);
                            } else if (prop == ukey!("Transform") || prop == ukey!("CurrentAngle"))
                                && self.joint_rig.contains_key(&r)
                            {
                                if let Some(&model) = self.joint_rig.get(&r) {
                                    dirty_models.push(model);
                                }
                            }
                        }
                        doc::Mark::Tree(r) => {
                            if cd.physics_cframe_seq.contains_key(&r) {
                                moved_roots.push(r);
                            }
                        }
                    }
                }
            }
        }
        if !dirty_models.is_empty() {
            dirty_models.sort_unstable_by_key(|r| rbx_dom_weak::ref_order(*r));
            dirty_models.dedup();
            for &r in cd.physics_cframe_seq.keys() {
                if dirty_models.iter().any(|&m| cd.is_ancestor(m, r)) {
                    moved_roots.push(r);
                }
            }
        }
        if moved_roots.is_empty() {
            return;
        }
        moved_roots.sort_unstable_by_key(|r| rbx_dom_weak::ref_order(*r));
        moved_roots.dedup();
        let owner = cd.owner();
        let ident = Xform::from_cframe(&rbx_dom_weak::types::CFrame::identity());
        let mut scratch = std::mem::take(&mut self.pose_scratch);
        scratch.writes.clear();
        for root in moved_roots {
            if !cd.replicated_peer.contains_key(&root)
                || !cd.is_ancestor(ws, root)
                || !cd
                    .class_of(root)
                    .is_some_and(|c| doc::is_a(c.as_str(), "BasePart"))
            {
                continue;
            }
            if let Some(o) = owner {
                if o.local_character_root == Some(root) || o.owns(cd, root, root) {
                    continue;
                }
            }
            // Find the nearest enclosing non-rig `Model` under Workspace. Any
            // `Humanoid` or `AnimationController` ancestor is already handled
            // by `pose_rigs_with` via `rig_live_root`.
            let mut nearest_model = None;
            let mut skip_rig = false;
            let mut cur = cd.dom.get_by_ref(root).map(|i| i.parent());
            while let Some(a) = cur {
                if a == ws || !a.is_some() {
                    break;
                }
                if Some(a) == local_model || cd.is_rig_model(a) {
                    skip_rig = true;
                    break;
                }
                if nearest_model.is_none()
                    && cd.class_of(a).is_some_and(|c| c == "Model")
                {
                    nearest_model = Some(a);
                }
                cur = cd.dom.get_by_ref(a).map(|i| i.parent());
            }
            if skip_rig {
                continue;
            }
            let Some(model) = nearest_model else {
                continue;
            };
            let Some(at) = cframe(cd, root, ukey!("CFrame")) else {
                continue;
            };
            scratch.joints.clear();
            if let Some(list) = self.rig_joints.get(&model) {
                scratch.joints.extend_from_slice(list);
            } else {
                let list: Vec<Ref> = cd
                    .dom
                    .descendants_of(model)
                    .filter(|i| joint_class(i.class.as_str()))
                    .map(|i| i.referent())
                    .collect();
                for &j in &list {
                    self.joint_rig.insert(j, model);
                }
                scratch.joints.extend_from_slice(&list);
                self.rig_joints.insert(model, list);
            }
            if scratch.joints.is_empty() {
                continue;
            }
            scratch.edges.clear();
            for &j in &scratch.joints {
                let Some(joint) = cd.dom.get_by_ref(j) else {
                    continue;
                };
                let supported = matches!(
                    joint.class.as_str(),
                    "Motor6D"
                        | "Motor"
                        | "AnimationConstraint"
                        | "Weld"
                        | "ManualWeld"
                        | "Snap"
                        | "Glue"
                        | "RigidConstraint"
                ) || (joint.class == "WeldConstraint"
                    && rustudio_core::body::weld_offset(cd, j).is_some());
                if !supported {
                    continue;
                }
                let Some((p0, p1, c0, c1)) = self.frames(cd, joint) else {
                    continue;
                };
                if !cd.is_ancestor(model, p0) || !cd.is_ancestor(model, p1) {
                    continue;
                }
                let has_motion = matches!(
                    joint.class.as_str(),
                    "Motor6D" | "Motor" | "AnimationConstraint"
                );
                let has_angle = matches!(joint.class.as_str(), "Motor" | "Motor6D");
                scratch.edges.push(RigEdge {
                    parts: [p0, p1],
                    frames: [c0, c1],
                    joint: j,
                    has_motion,
                    has_angle,
                    next: [usize::MAX; 2],
                });
            }
            if scratch.edges.is_empty() {
                continue;
            }
            scratch.heads.clear();
            for (edge_index, edge) in scratch.edges.iter_mut().enumerate().rev() {
                for side in 0..=usize::from(edge.parts[0] != edge.parts[1]) {
                    edge.next[side] = scratch
                        .heads
                        .insert(edge.parts[side], edge_index * 2 + side)
                        .unwrap_or(usize::MAX);
                }
            }
            scratch.placed.clear();
            scratch.queue.clear();
            scratch.poses.clear();
            scratch.placed.insert(root, 0);
            scratch.poses.push(at);
            scratch.queue.push_back((root, 0));
            let root_seq = cd.physics_cframe_seq.get(&root).copied().unwrap_or(0);
            while let Some((p, parent_slot)) = scratch.queue.pop_front() {
                let parent_xf = scratch.poses[parent_slot as usize];
                let mut link = *scratch.heads.get(&p).unwrap_or(&usize::MAX);
                while link != usize::MAX {
                    let edge = &scratch.edges[link / 2];
                    let side = link % 2;
                    link = edge.next[side];
                    let other_side = 1 - side;
                    let other = edge.parts[other_side];
                    if scratch.placed.contains_key(&other) {
                        continue;
                    }
                    if anchored(cd, other)
                        || cd
                            .physics_cframe_seq
                            .get(&other)
                            .is_some_and(|&seq| seq >= root_seq)
                    {
                        scratch.placed.insert(other, u16::MAX);
                        continue;
                    }
                    let next_slot = scratch.poses.len();
                    if next_slot >= u16::MAX as usize {
                        continue;
                    }
                    let xf = if !edge.has_motion {
                        compose(
                            &parent_xf,
                            &compose(&edge.frames[side], &edge.frames[other_side].inverse()),
                        )
                    } else {
                        let motion = cd
                            .dom
                            .get_by_ref(edge.joint)
                            .map(|j| joint_motion_compiled(j, edge.has_angle, ident))
                            .unwrap_or(ident);
                        let m = if side == 0 { motion } else { motion.inverse() };
                        compose(
                            &compose(&compose(&parent_xf, &edge.frames[side]), &m),
                            &edge.frames[other_side].inverse(),
                        )
                    };
                    scratch.placed.insert(other, next_slot as u16);
                    scratch.poses.push(xf);
                    scratch.queue.push_back((other, next_slot as u16));
                    scratch.writes.push((other, xf));
                }
            }
        }
        if !scratch.writes.is_empty() {
            cd.batch_set_cframes(&scratch.writes);
            scratch.writes.clear();
        }
        self.pose_scratch = scratch;
    }
}

/// `(model, nominal_root)` pairs for animated rigs under Workspace.
#[allow(dead_code)]
fn find_rigs(cd: &Document) -> Vec<(Ref, Ref)> {
    rig_roots(cd, &rig_controllers(cd))
}

fn is_rig_controller(class: &str) -> bool {
    class == "Humanoid" || class == "AnimationController"
}

/// The Humanoids and AnimationControllers under Workspace, plus those under
/// any WorldModel elsewhere in the DataModel (ViewportFrame previews), in
/// document order.
fn rig_controllers(cd: &Document) -> Vec<Ref> {
    let root = cd.dom.root_ref();
    let ws = cd.find_child(root, "Workspace");
    let mut out = Vec::new();
    if let Some(ws) = ws {
        out.extend(
            cd.dom
                .descendants_of(ws)
                .filter(|i| is_rig_controller(i.class.as_str()))
                .map(|i| i.referent()),
        );
    }
    if let Some(root_inst) = cd.dom.get_by_ref(root) {
        for &service in root_inst.children() {
            if Some(service) == ws || cd.class_of(service).as_deref() == Some("CorePackages") {
                // CorePackages is an engine-owned module tree (Battlegrounds
                // places can replicate 38k+ CoreScript modules here), not a
                // game animation scene. It has no Workspace / preview rigs.
                continue;
            }
            for i in cd.dom.descendants_of(service) {
                if is_rig_controller(i.class.as_str()) && in_world_model(cd, i.referent()) {
                    out.push(i.referent());
                }
            }
        }
    }
    out
}

/// Each controller's `(model, nominal_root)` pair, supporting standard R6/R15
/// rigs as well as custom rigs (custom root names, `Humanoid.RootPart`,
/// nested `PrimaryPart`, or single-part skinned rigs), once per model.
fn rig_roots(cd: &Document, controllers: &[Ref]) -> Vec<(Ref, Ref)> {
    let mut out: Vec<(Ref, Ref)> = Vec::new();
    for &c in controllers {
        let Some(i) = cd.dom.get_by_ref(c) else { continue };
        let model = i.parent();
        if out.iter().any(|&(m, _)| m == model) {
            continue;
        }
        if let Some(root) = cd.rig_nominal_root(model) {
            out.push((model, root));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use glam::Vec3;
    use rbx_dom_weak::types::{CFrame, Matrix3, Vector3};
    use rbx_dom_weak::{ustr, InstanceBuilder};

    fn at(x: f32, y: f32, z: f32) -> CFrame {
        CFrame::new(Vector3::new(x, y, z), Matrix3::identity())
    }

    /// A Laser Tag view model: anchored Root → Motor6D (animated) → Body,
    /// with a Trim held to Body by a WeldConstraint and a Sight by a
    /// RigidConstraint. Both follow Body's animated pose.
    #[test]
    fn rigid_constraints_follow_an_animated_part() {
        let mut d = Document::new_place();
        let ws = d.find_child(d.dom.root_ref(), "Workspace").unwrap();
        let model = d.dom.insert(ws, InstanceBuilder::new("Model"));
        let root = d.dom.insert(
            model,
            InstanceBuilder::new("Part").with_property("Anchored", true).with_property("CFrame", at(0.0, 10.0, 0.0)),
        );
        let body = d.dom.insert(model, InstanceBuilder::new("Part").with_property("CFrame", at(0.0, 10.0, -1.0)));
        let trim = d.dom.insert(model, InstanceBuilder::new("Part").with_property("CFrame", at(0.0, 11.0, -1.0)));
        let sight = d.dom.insert(model, InstanceBuilder::new("Part").with_property("CFrame", at(0.0, 0.0, 0.0)));
        // Transform: 90° about X, so Body's +Y (where Trim sits) turns to +Z.
        let quarter = CFrame::new(
            Vector3::new(0.0, 0.0, 0.0),
            Matrix3 { x: Vector3::new(1.0, 0.0, 0.0), y: Vector3::new(0.0, 0.0, -1.0), z: Vector3::new(0.0, 1.0, 0.0) },
        );
        d.dom.insert(
            body,
            InstanceBuilder::new("Motor6D")
                .with_property("Part0", root)
                .with_property("Part1", body)
                .with_property("C0", at(0.0, 0.0, -1.0))
                .with_property("C1", at(0.0, 0.0, 0.0))
                .with_property("Transform", quarter),
        );
        d.dom.insert(
            trim,
            InstanceBuilder::new("WeldConstraint").with_property("Part0", body).with_property("Part1", trim),
        );
        let a0 = d.dom.insert(body, InstanceBuilder::new("Attachment").with_property("CFrame", at(0.0, 2.0, 0.0)));
        let a1 = d.dom.insert(sight, InstanceBuilder::new("Attachment").with_property("CFrame", at(0.0, 0.0, 0.0)));
        d.dom.insert(
            sight,
            InstanceBuilder::new("RigidConstraint").with_property("Attachment0", a0).with_property("Attachment1", a1),
        );
        d.mark_all();
        let mut cj = ClientJoints::default();
        cj.solve(&mut d, &Default::default());
        let pos = |p| cframe(&d, p, ukey!("CFrame")).unwrap().pos;
        assert!((pos(body) - Vec3::new(0.0, 10.0, -1.0)).length() < 1e-4, "{:?}", pos(body));
        // Body's local +Y is world +Z after the quarter turn.
        assert!((pos(trim) - Vec3::new(0.0, 10.0, 0.0)).length() < 1e-4, "{:?}", pos(trim));
        assert!((pos(sight) - Vec3::new(0.0, 10.0, 1.0)).length() < 1e-4, "{:?}", pos(sight));
    }

    #[test]
    fn replicated_rig_follows_joint_transform_changes() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let model = d.dom.insert(ws, InstanceBuilder::new("Model"));
        d.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let root = d.dom.insert(
            model,
            InstanceBuilder::new("Part")
                .with_name("HumanoidRootPart")
                .with_property("CFrame", at(0.0, 5.0, 0.0)),
        );
        let limb = d.dom.insert(model, InstanceBuilder::new("Part").with_property("CFrame", at(0.0, 0.0, 0.0)));
        let joint = d.dom.insert(
            limb,
            InstanceBuilder::new("Motor6D")
                .with_property("Part0", limb)
                .with_property("Part1", root)
                .with_property("Transform", at(-1.0, 0.0, 0.0)),
        );
        let replicated = [root, limb, joint].into_iter().map(|r| (r, r)).collect();
        d.mark_all();
        let mut joints = ClientJoints::default();
        joints.solve(&mut d, &replicated);
        assert_eq!(cframe(&d, limb, ukey!("CFrame")).unwrap().pos, Vec3::new(1.0, 5.0, 0.0));

        d.dom.get_by_ref_mut(joint).unwrap().properties.insert(ustr("Transform"), Variant::CFrame(at(-2.0, 0.0, 0.0)));
        d.mark_prop(joint, ustr("Transform"));
        joints.solve(&mut d, &replicated);
        assert_eq!(cframe(&d, limb, ukey!("CFrame")).unwrap().pos, Vec3::new(2.0, 5.0, 0.0));
    }

    /// A client script's aura part, welded to the character's (server-owned,
    /// unanchored) limb from a folder outside the character: it rides with
    /// the limb as the server moves it, like a massless part welded into a
    /// server assembly in Studio. The limb itself is never moved.
    #[test]
    fn client_parts_welded_to_a_server_part_ride_with_it() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let character = d.dom.insert(ws, InstanceBuilder::new("Model"));
        let limb = d.dom.insert(character, InstanceBuilder::new("Part").with_property("CFrame", at(5.0, 3.0, 0.0)));
        let vfx = d.dom.insert(ws, InstanceBuilder::new("Folder"));
        let aura = d.dom.insert(vfx, InstanceBuilder::new("Part").with_property("CFrame", at(0.0, 0.0, 0.0)));
        d.dom.insert(
            aura,
            InstanceBuilder::new("Weld")
                .with_property("Part0", limb)
                .with_property("Part1", aura)
                .with_property("C0", at(0.0, 2.0, 0.0))
                .with_property("C1", at(0.0, 0.0, 0.0)),
        );
        let replicated: rustudio_core::RefMap = [(character, character), (limb, limb)].into_iter().collect();
        d.mark_all();
        let mut cj = ClientJoints::default();
        cj.solve(&mut d, &replicated);
        let pos = |d: &Document, p| cframe(d, p, ukey!("CFrame")).unwrap().pos;
        assert!((pos(&d, aura) - Vec3::new(5.0, 5.0, 0.0)).length() < 1e-4, "{:?}", pos(&d, aura));
        assert_eq!(pos(&d, limb), Vec3::new(5.0, 3.0, 0.0));
        // The server moved the limb (replication wrote its CFrame).
        d.dom.get_by_ref_mut(limb).unwrap().properties.insert(ustr("CFrame"), Variant::CFrame(at(25.0, 3.0, -4.0)));
        d.mark_prop(limb, ustr("CFrame"));
        cj.solve(&mut d, &replicated);
        assert!((pos(&d, aura) - Vec3::new(25.0, 5.0, -4.0)).length() < 1e-4, "{:?}", pos(&d, aura));
    }

    #[test]
    fn live_server_solver_skips_replicated_rigs_but_keeps_local_and_solo_rigs() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let make_rig = |d: &mut Document, name: &str| {
            let model = d.dom.insert(ws, InstanceBuilder::new("Model").with_name(name));
            d.dom.insert(model, InstanceBuilder::new("Humanoid"));
            let root = d.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart")
                .with_property("CFrame", at(10.0, 0.0, 0.0)));
            let limb = d.dom.insert(model, InstanceBuilder::new("Part").with_property("CFrame", at(0.0, 0.0, 0.0)));
            d.dom.insert(model, InstanceBuilder::new("Motor6D").with_property("Part0", root)
                .with_property("Part1", limb).with_property("Transform", at(0.0, 2.0, 0.0)));
            (model, root, limb)
        };
        let (remote, remote_root, remote_limb) = make_rig(&mut d, "Remote");
        let (_local, _local_root, local_limb) = make_rig(&mut d, "Local");
        d.replicated_peer.insert(remote, 1);
        d.replicated_peer.insert(remote_root, 1);
        d.replicated_peer.insert(remote_limb, 1);
        d.mark_all();
        let mut live = ClientJoints::default();
        live.solve_server_rigs(&mut d, &Default::default(), true);
        let pos = |d: &Document, p| cframe(d, p, ukey!("CFrame")).unwrap().pos;
        assert_eq!(pos(&d, remote_limb), Vec3::ZERO, "live remote network poses stay authoritative");
        assert_eq!(pos(&d, local_limb), Vec3::new(10.0, 2.0, 0.0));
        d.mark_all();
        let mut solo = ClientJoints::default();
        solo.solve_server_rigs(&mut d, &Default::default(), false);
        assert_eq!(pos(&d, remote_limb), Vec3::new(10.0, 2.0, 0.0), "Solo retains server rig posing");
    }

    #[test]
    fn live_animated_rigs_pose_only_selected_internal_motors() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let model = d.dom.insert(ws, InstanceBuilder::new("Model"));
        let root = d.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart")
            .with_property("Anchored", true).with_property("CFrame", at(10.0, 0.0, 0.0)));
        let limb = d.dom.insert(model, InstanceBuilder::new("Part").with_property("CFrame", at(0.0, 0.0, 0.0)));
        let other = d.dom.insert(ws, InstanceBuilder::new("Part").with_property("CFrame", at(50.0, 0.0, 0.0)));
        d.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let motor = d.dom.insert(root, InstanceBuilder::new("Motor6D").with_property("Part0", root)
            .with_property("Part1", limb).with_property("C0", at(0.0, 0.0, 0.0))
            .with_property("C1", at(0.0, 0.0, 0.0)).with_property("Transform", at(0.0, 2.0, 0.0)));
        let outside = d.dom.insert(root, InstanceBuilder::new("Motor6D").with_property("Part0", root)
            .with_property("Part1", other).with_property("C0", at(0.0, 3.0, 0.0)));
        for r in [model, root, limb, other, motor, outside] { d.replicated_peer.insert(r, 1); }
        d.mark_all();
        let mut cj = ClientJoints::default();
        cj.solve_live_animated(&mut d, &Default::default());
        assert_eq!(cframe(&d, limb, ukey!("CFrame")).unwrap().pos, Vec3::ZERO);
        cj.solve_live_animated(&mut d, &[model].into_iter().collect());
        assert_eq!(cframe(&d, root, ukey!("CFrame")).unwrap().pos, Vec3::new(10.0, 0.0, 0.0));
        assert_eq!(cframe(&d, limb, ukey!("CFrame")).unwrap().pos, Vec3::new(10.0, 2.0, 0.0));
        assert_eq!(cframe(&d, other, ukey!("CFrame")).unwrap().pos, Vec3::new(50.0, 0.0, 0.0));
    }

    #[test]
    fn live_animated_rig_carries_internal_replicated_welds_only() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let model = d.dom.insert(ws, InstanceBuilder::new("Model"));
        let root = d.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart")
            .with_property("CFrame", at(10.0, 0.0, 0.0)));
        let limb = d.dom.insert(model, InstanceBuilder::new("Part").with_property("CFrame", at(0.0, 0.0, 0.0)));
        let attached = d.dom.insert(model, InstanceBuilder::new("Part").with_property("CFrame", at(0.0, 0.0, 0.0)));
        let outside = d.dom.insert(ws, InstanceBuilder::new("Part").with_property("CFrame", at(50.0, 0.0, 0.0)));
        d.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let motor = d.dom.insert(root, InstanceBuilder::new("Motor6D")
            .with_property("Part0", root).with_property("Part1", limb).with_property("Transform", at(0.0, 2.0, 0.0)));
        let weld = d.dom.insert(attached, InstanceBuilder::new("Weld")
            .with_property("Part0", limb).with_property("Part1", attached).with_property("C0", at(1.0, 0.0, 0.0)));
        let external_weld = d.dom.insert(limb, InstanceBuilder::new("Weld")
            .with_property("Part0", limb).with_property("Part1", outside).with_property("C0", at(3.0, 0.0, 0.0)));
        for r in [model, root, limb, attached, outside, motor, weld, external_weld] { d.replicated_peer.insert(r, 1); }
        d.mark_all();
        let mut cj = ClientJoints::default();
        let models = [model].into_iter().collect();
        cj.solve_live_animated(&mut d, &models);
        let pos = |d: &Document, p| cframe(d, p, ukey!("CFrame")).unwrap().pos;
        assert_eq!(pos(&d, root), Vec3::new(10.0, 0.0, 0.0));
        assert_eq!(pos(&d, limb), Vec3::new(10.0, 2.0, 0.0));
        assert_eq!(pos(&d, attached), Vec3::new(11.0, 2.0, 0.0));
        assert_eq!(pos(&d, outside), Vec3::new(50.0, 0.0, 0.0));
        d.set_prop_live(weld, ustr("C0"), Variant::CFrame(at(2.0, 0.0, 0.0)));
        cj.solve_live_animated(&mut d, &models);
        assert_eq!(pos(&d, attached), Vec3::new(12.0, 2.0, 0.0), "property-only weld updates invalidate the pose");
        d.set_prop_live(weld, ustr("Enabled"), Variant::Bool(false));
        d.set_prop_live(motor, ustr("Transform"), Variant::CFrame(at(0.0, 3.0, 0.0)));
        cj.solve_live_animated(&mut d, &models);
        assert_eq!(pos(&d, attached), Vec3::new(12.0, 2.0, 0.0), "disabled weld no longer follows");
        assert_eq!(pos(&d, outside), Vec3::new(50.0, 0.0, 0.0));
    }

    #[test]
    fn live_animated_weld_constraint_uses_only_received_saved_offset() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let model = d.dom.insert(ws, InstanceBuilder::new("Model"));
        d.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let root = d.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart").with_property("CFrame", at(10.0, 0.0, 0.0)));
        let part = d.dom.insert(model, InstanceBuilder::new("Part").with_property("CFrame", at(50.0, 0.0, 0.0)));
        let joint = d.dom.insert(model, InstanceBuilder::new("WeldConstraint")
            .with_property("Part0Internal", root).with_property("Part1Internal", part)
            .with_property("State", 1i32).with_property("CFrame0", at(0.0, 0.0, 0.0)));
        for r in [model, root, part, joint] { d.replicated_peer.insert(r, 1); }
        d.mark_all();
        let mut solver = ClientJoints::default();
        let models = [model].into_iter().collect();
        solver.solve_live_animated(&mut d, &models);
        let pos = |d: &Document| cframe(d, part, ukey!("CFrame")).unwrap().pos;
        assert_eq!(pos(&d), Vec3::new(50.0, 0.0, 0.0), "unactivated identity is not a usable offset");
        d.set_prop_live(joint, ustr("CFrame0"), Variant::CFrame(at(1.0, 2.0, 0.0)));
        solver.solve_live_animated(&mut d, &models);
        assert_eq!(pos(&d), Vec3::new(11.0, 2.0, 0.0));
        d.set_prop_live(joint, ustr("CFrame0"), Variant::CFrame(at(3.0, 0.0, 0.0)));
        solver.solve_live_animated(&mut d, &models);
        assert_eq!(pos(&d), Vec3::new(13.0, 0.0, 0.0), "late offset updates invalidate the pose");
    }

    #[test]
    fn live_local_welds_follow_replicated_parts_without_moving_server_parts() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let limb = d.dom.insert(ws, InstanceBuilder::new("Part").with_property("CFrame", at(5.0, 3.0, 0.0)));
        let other_server = d.dom.insert(ws, InstanceBuilder::new("Part").with_property("CFrame", at(50.0, 0.0, 0.0)));
        let local_part = d.dom.insert(ws, InstanceBuilder::new("Part").with_property("CFrame", at(0.0, 0.0, 0.0)));
        let weld = d.dom.insert(local_part, InstanceBuilder::new("Weld")
            .with_property("Part0", limb)
            .with_property("C0", at(0.0, 2.0, 0.0)).with_property("C1", at(0.0, 0.0, 0.0)));
        // A local weld between two replicated parts must not move either.
        d.dom.insert(ws, InstanceBuilder::new("Weld")
            .with_property("Part0", limb).with_property("Part1", other_server)
            .with_property("C0", at(1.0, 0.0, 0.0)));
        // A server-created weld is not a client-only joint, even if one of
        // its endpoints is a local object.
        let untouched = d.dom.insert(ws, InstanceBuilder::new("Part").with_property("CFrame", at(7.0, 8.0, 9.0)));
        let remote_weld = d.dom.insert(ws, InstanceBuilder::new("Weld")
            .with_property("Part0", limb).with_property("Part1", untouched)
            .with_property("C0", at(0.0, 1.0, 0.0)));
        for r in [limb, other_server, remote_weld] { d.replicated_peer.insert(r, 1); }
        d.mark_all();
        let mut cj = ClientJoints::default();
        let pos = |doc: &Document, p| cframe(doc, p, ukey!("CFrame")).unwrap().pos;
        cj.solve_live_local(&mut d);
        assert_eq!(pos(&d, local_part), Vec3::ZERO, "an incomplete weld must not move the part");
        // Property-only updates must take effect without a new tree mark.
        d.set_prop_live(weld, ustr("Part1"), Variant::Ref(local_part));
        cj.solve_live_local(&mut d);
        assert_eq!(pos(&d, local_part), Vec3::new(5.0, 5.0, 0.0));
        assert_eq!(pos(&d, limb), Vec3::new(5.0, 3.0, 0.0));
        assert_eq!(pos(&d, other_server), Vec3::new(50.0, 0.0, 0.0));
        assert_eq!(pos(&d, untouched), Vec3::new(7.0, 8.0, 9.0));
        d.set_prop_live(limb, ustr("CFrame"), Variant::CFrame(at(25.0, 3.0, -4.0)));
        d.set_prop_live(weld, ustr("C0"), Variant::CFrame(at(0.0, 3.0, 0.0)));
        cj.solve_live_local(&mut d);
        assert_eq!(pos(&d, local_part), Vec3::new(25.0, 6.0, -4.0));
        assert_eq!(pos(&d, limb), Vec3::new(25.0, 3.0, -4.0));
        d.set_prop_live(weld, ustr("Enabled"), Variant::Bool(false));
        d.set_prop_live(limb, ustr("CFrame"), Variant::CFrame(at(35.0, 3.0, -4.0)));
        cj.solve_live_local(&mut d);
        assert_eq!(pos(&d, local_part), Vec3::new(25.0, 6.0, -4.0));
    }

    /// An anchored root moved by script carries a client-made limb with it.
    #[test]
    fn limbs_follow_an_anchored_root() {
        let mut d = Document::new_place();
        let root = d.dom.root_ref();
        let ws = d.find_child(root, "Workspace").unwrap();
        let model = d.dom.insert(ws, InstanceBuilder::new("Model"));
        let hrp = d.dom.insert(
            model,
            InstanceBuilder::new("Part")
                .with_property("Anchored", true)
                .with_property("CFrame", at(10.0, 3.0, 9000.0)),
        );
        let torso = d.dom.insert(
            model,
            InstanceBuilder::new("Part").with_property("CFrame", at(0.0, 0.0, 0.0)),
        );
        let arm = d.dom.insert(
            model,
            InstanceBuilder::new("Part").with_property("CFrame", at(0.0, 0.0, 0.0)),
        );
        d.dom.insert(
            torso,
            InstanceBuilder::new("Motor6D")
                .with_property("Part0", hrp)
                .with_property("Part1", torso)
                .with_property("C0", at(0.0, 1.0, 0.0))
                .with_property("C1", at(0.0, 0.0, 0.0)),
        );
        // Joined the other way round: the limb is Part0.
        d.dom.insert(
            arm,
            InstanceBuilder::new("Weld")
                .with_property("Part0", arm)
                .with_property("Part1", torso)
                .with_property("C0", at(0.0, 0.5, 0.0))
                .with_property("C1", at(1.5, 0.0, 0.0)),
        );
        d.mark_all();
        let mut cj = ClientJoints::default();
        cj.solve(&mut d, &Default::default());
        let pos = |p| cframe(&d, p, ukey!("CFrame")).unwrap().pos;
        assert!((pos(torso) - Vec3::new(10.0, 4.0, 9000.0)).length() < 1e-4);
        assert!((pos(arm) - Vec3::new(11.5, 3.5, 9000.0)).length() < 1e-4);
        assert!((pos(hrp) - Vec3::new(10.0, 3.0, 9000.0)).length() < 1e-4);
    }

    #[test]
    fn live_remote_r6_rig_follows_replicated_root_without_mirrored_tracks() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let model = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("RemoteR6"));
        d.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let hrp = d.dom.insert(
            model,
            InstanceBuilder::new("Part")
                .with_name("HumanoidRootPart")
                .with_property("CFrame", at(20.0, 5.0, -3.0)),
        );
        let torso = d.dom.insert(
            model,
            InstanceBuilder::new("Part")
                .with_name("Torso")
                .with_property("CFrame", at(0.0, 0.0, 0.0)),
        );
        let arm = d.dom.insert(
            model,
            InstanceBuilder::new("Part")
                .with_name("Right Arm")
                .with_property("CFrame", at(0.0, 0.0, 0.0)),
        );
        let root_joint = d.dom.insert(
            hrp,
            InstanceBuilder::new("Motor6D")
                .with_name("RootJoint")
                .with_property("Part0", hrp)
                .with_property("Part1", torso),
        );
        let shoulder = d.dom.insert(
            torso,
            InstanceBuilder::new("Motor6D")
                .with_name("Right Shoulder")
                .with_property("Part0", torso)
                .with_property("Part1", arm)
                .with_property("C0", at(1.0, 0.5, 0.0))
                .with_property("C1", at(-0.5, 0.5, 0.0)),
        );
        for r in [model, hrp, torso, arm, root_joint, shoulder] {
            d.replicated_peer.insert(r, 1);
        }
        d.mark_all();
        let mut cj = ClientJoints::default();
        // Empty mirrored set: remote R6 player still moves with its replicated root.
        cj.solve_live(&mut d, &Default::default(), None);
        let pos = |doc: &Document, p| cframe(doc, p, ukey!("CFrame")).unwrap().pos;
        assert!((pos(&d, torso) - Vec3::new(20.0, 5.0, -3.0)).length() < 1e-4);
        assert!((pos(&d, arm) - Vec3::new(21.5, 5.0, -3.0)).length() < 1e-4);
        // Classic R6 CurrentAngle rotates the arm around the joint's local Z axis.
        d.set_prop_live(shoulder, ustr("CurrentAngle"), Variant::Float32(std::f32::consts::FRAC_PI_2));
        cj.solve_live(&mut d, &Default::default(), None);
        // C0 = (1, 0.5, 0), Rz(+90 deg) * (-C1 = (0.5, -0.5, 0)) = (0.5, 0.5, 0) => (1.5, 1.0, 0) relative to torso.
        assert!((pos(&d, arm) - Vec3::new(21.5, 6.0, -3.0)).length() < 1e-3);
        // Subsequent ReplicationPV on HumanoidRootPart carries Torso and Right Arm along.
        d.set_prop_live(hrp, ustr("CFrame"), Variant::CFrame(at(40.0, 5.0, -3.0)));
        cj.solve_live(&mut d, &Default::default(), None);
        assert!((pos(&d, torso) - Vec3::new(40.0, 5.0, -3.0)).length() < 1e-4);
        assert!((pos(&d, arm) - Vec3::new(41.5, 6.0, -3.0)).length() < 1e-3);
    }

    #[test]
    fn viewport_frame_world_model_unanchored_rig_animates_in_live_and_solo() {
        let mut d = Document::new_place();
        let root = d.dom.root_ref();
        let gui = d.dom.insert(root, InstanceBuilder::new("ScreenGui"));
        let vf = d.dom.insert(gui, InstanceBuilder::new("ViewportFrame"));
        let wm = d.dom.insert(vf, InstanceBuilder::new("WorldModel"));
        let rig = d.dom.insert(wm, InstanceBuilder::new("Model").with_name("EmotePreview"));
        d.dom.insert(rig, InstanceBuilder::new("Humanoid"));
        // Cloned avatars inside a WorldModel are frequently unanchored.
        let hrp = d.dom.insert(
            rig,
            InstanceBuilder::new("Part")
                .with_name("HumanoidRootPart")
                .with_property("Anchored", false)
                .with_property("CFrame", at(0.0, 3.0, 0.0)),
        );
        let limb = d.dom.insert(
            rig,
            InstanceBuilder::new("Part")
                .with_name("UpperTorso")
                .with_property("Anchored", false)
                .with_property("CFrame", at(0.0, 0.0, 0.0)),
        );
        let motor = d.dom.insert(
            hrp,
            InstanceBuilder::new("Motor6D")
                .with_property("Part0", hrp)
                .with_property("Part1", limb)
                .with_property("Transform", at(0.0, 1.5, 0.0)),
        );
        d.mark_all();
        let mut live_cj = ClientJoints::default();
        live_cj.solve_live(&mut d, &Default::default(), None);
        let pos = |doc: &Document, p| cframe(doc, p, ukey!("CFrame")).unwrap().pos;
        assert!((pos(&d, limb) - Vec3::new(0.0, 4.5, 0.0)).length() < 1e-4);
        // Animator updates Transform on the next frame.
        d.set_prop_live(motor, ustr("Transform"), Variant::CFrame(at(1.0, 2.0, 0.0)));
        live_cj.solve_live(&mut d, &Default::default(), None);
        assert!((pos(&d, limb) - Vec3::new(1.0, 5.0, 0.0)).length() < 1e-4);
        // Play Solo solves unanchored WorldModel rigs too.
        d.set_prop_live(motor, ustr("Transform"), Variant::CFrame(at(-1.0, 2.5, 0.0)));
        d.mark_all();
        let mut solo_cj = ClientJoints::default();
        solo_cj.solve(&mut d, &Default::default());
        assert!((pos(&d, limb) - Vec3::new(-1.0, 5.5, 0.0)).length() < 1e-4);
    }

    #[test]
    fn r6_torso_fallback_without_humanoid_root_part() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let model = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("LegacyR6"));
        d.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let torso = d.dom.insert(
            model,
            InstanceBuilder::new("Part")
                .with_name("Torso")
                .with_property("CFrame", at(5.0, 4.0, 0.0)),
        );
        let head = d.dom.insert(
            model,
            InstanceBuilder::new("Part")
                .with_name("Head")
                .with_property("CFrame", at(0.0, 0.0, 0.0)),
        );
        let neck = d.dom.insert(
            torso,
            InstanceBuilder::new("Motor6D")
                .with_name("Neck")
                .with_property("Part0", torso)
                .with_property("Part1", head)
                .with_property("C0", at(0.0, 1.5, 0.0)),
        );
        for r in [model, torso, head, neck] {
            d.replicated_peer.insert(r, 1);
        }
        d.mark_all();
        let mut cj = ClientJoints::default();
        cj.solve_live(&mut d, &Default::default(), None);
        let pos = |doc: &Document, p| cframe(doc, p, ukey!("CFrame")).unwrap().pos;
        assert!((pos(&d, head) - Vec3::new(5.0, 5.5, 0.0)).length() < 1e-4);
    }

    #[test]
    fn compiled_rig_reuses_plan_for_transform_and_invalidates_on_structural_edits() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let model = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("AnimChar"));
        d.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let root = d.dom.insert(
            model,
            InstanceBuilder::new("Part")
                .with_name("HumanoidRootPart")
                .with_property("CFrame", at(0.0, 3.0, 0.0)),
        );
        let limb = d.dom.insert(
            model,
            InstanceBuilder::new("Part")
                .with_name("UpperTorso")
                .with_property("CFrame", at(0.0, 0.0, 0.0)),
        );
        let hat = d.dom.insert(
            model,
            InstanceBuilder::new("Part")
                .with_name("Handle")
                .with_property("CFrame", at(0.0, 0.0, 0.0)),
        );
        let motor = d.dom.insert(
            root,
            InstanceBuilder::new("Motor6D")
                .with_name("Waist")
                .with_property("Part0", root)
                .with_property("Part1", limb)
                .with_property("C0", at(0.0, 1.0, 0.0))
                .with_property("Transform", at(0.0, 0.5, 0.0)),
        );
        let weld = d.dom.insert(
            limb,
            InstanceBuilder::new("Weld")
                .with_name("HatWeld")
                .with_property("Part0", limb)
                .with_property("Part1", hat)
                .with_property("C0", at(0.0, 2.0, 0.0)),
        );
        for r in [model, root, limb, hat, motor, weld] {
            d.replicated_peer.insert(r, 1);
        }
        d.mark_all();
        let mut cj = ClientJoints::default();
        cj.solve_live(&mut d, &Default::default(), None);
        let pos = |doc: &Document, p| cframe(doc, p, ukey!("CFrame")).unwrap().pos;
        assert!((pos(&d, limb) - Vec3::new(0.0, 4.5, 0.0)).length() < 1e-4);
        assert!((pos(&d, hat) - Vec3::new(0.0, 6.5, 0.0)).length() < 1e-4);
        assert!(cj.compiled_rigs.contains_key(&model));

        // Transform-only update keeps the compiled rig cached and updates both limb & static weld child.
        d.set_prop_live(motor, ustr("Transform"), Variant::CFrame(at(2.0, 1.0, 0.0)));
        cj.solve_live(&mut d, &Default::default(), None);
        assert!(cj.compiled_rigs.contains_key(&model));
        assert!((pos(&d, limb) - Vec3::new(2.0, 5.0, 0.0)).length() < 1e-4);
        assert!((pos(&d, hat) - Vec3::new(2.0, 7.0, 0.0)).length() < 1e-4);

        // Structural edit to C0 invalidates and recompiles cleanly.
        d.set_prop_live(motor, ustr("C0"), Variant::CFrame(at(0.0, 3.0, 0.0)));
        cj.solve_live(&mut d, &Default::default(), None);
        assert!((pos(&d, limb) - Vec3::new(2.0, 7.0, 0.0)).length() < 1e-4);
        assert!((pos(&d, hat) - Vec3::new(2.0, 9.0, 0.0)).length() < 1e-4);

        // Structural edit to Anchored prevents moving the anchored limb on recompile.
        d.set_prop_live(hat, ustr("Anchored"), Variant::Bool(true));
        d.set_prop_live(motor, ustr("Transform"), Variant::CFrame(at(5.0, 1.0, 0.0)));
        cj.solve_live(&mut d, &Default::default(), None);
        assert!((pos(&d, limb) - Vec3::new(5.0, 7.0, 0.0)).length() < 1e-4);
        assert!((pos(&d, hat) - Vec3::new(2.0, 9.0, 0.0)).length() < 1e-4);
    }

    #[test]
    fn custom_rig_moves_from_server_physics_body_root_not_spawn_hrp() {
        let mut d = Document::new_place();
        let ws = d.find_child(d.dom.root_ref(), "Workspace").unwrap();
        let dragon = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("Dragon"));
        d.dom.insert(dragon, InstanceBuilder::new("Humanoid"));
        // Tiny HumanoidRootPart sits untouched at join/spawn origin while the
        // server sends 0x85 physics ReplicationPV for the larger DragonBody.
        let hrp = d.dom.insert(
            dragon,
            InstanceBuilder::new("Part")
                .with_name("HumanoidRootPart")
                .with_property("Size", Vector3::new(1.0, 1.0, 1.0))
                .with_property("CFrame", at(0.0, 0.0, 0.0)),
        );
        let body = d.dom.insert(
            dragon,
            InstanceBuilder::new("Part")
                .with_name("DragonBody")
                .with_property("Size", Vector3::new(10.0, 8.0, 16.0))
                .with_property("CFrame", at(50.0, 20.0, -30.0)),
        );
        let wing = d.dom.insert(
            dragon,
            InstanceBuilder::new("Part")
                .with_name("Wing")
                .with_property("Size", Vector3::new(6.0, 1.0, 4.0))
                .with_property("CFrame", at(0.0, 0.0, 0.0)),
        );
        let root_joint = d.dom.insert(
            hrp,
            InstanceBuilder::new("Motor6D")
                .with_property("Part0", hrp)
                .with_property("Part1", body)
                .with_property("C0", at(0.0, 2.0, 0.0)),
        );
        let wing_joint = d.dom.insert(
            body,
            InstanceBuilder::new("Motor6D")
                .with_property("Part0", body)
                .with_property("Part1", wing)
                .with_property("C0", at(4.0, 1.0, 0.0))
                .with_property("Transform", at(0.0, 0.5, 0.0)),
        );
        for r in [dragon, hrp, body, wing, root_joint, wing_joint] {
            d.replicated_peer.insert(r, 1);
        }
        d.begin_replicated_batch();
        d.note_replicated_cframe(body, true);
        d.mark_all();

        let mut cj = ClientJoints::default();
        cj.solve_live(&mut d, &Default::default(), None);
        let pos = |doc: &Document, p| cframe(doc, p, ukey!("CFrame")).unwrap().pos;
        assert!(
            (pos(&d, body) - Vec3::new(50.0, 20.0, -30.0)).length() < 1e-4,
            "server-driven body root must not snap back to spawn HRP"
        );
        assert!(
            (pos(&d, hrp) - Vec3::new(50.0, 18.0, -30.0)).length() < 1e-4,
            "HRP must ride with the server-driven body root"
        );
        assert!(
            (pos(&d, wing) - Vec3::new(54.0, 21.5, -30.0)).length() < 1e-4,
            "animated wing must follow the moving body root plus Motor6D.Transform"
        );
    }

    #[test]
    fn non_rig_remote_physics_assembly_carries_welded_parts() {
        let mut d = Document::new_place();
        let ws = d.find_child(d.dom.root_ref(), "Workspace").unwrap();
        let ship = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("SkyShip"));
        let hull = d.dom.insert(
            ship,
            InstanceBuilder::new("Part")
                .with_name("Hull")
                .with_property("CFrame", at(40.0, 10.0, 0.0)),
        );
        let mast = d.dom.insert(
            ship,
            InstanceBuilder::new("Part")
                .with_name("Mast")
                .with_property("CFrame", at(0.0, 0.0, 0.0)),
        );
        let weld = d.dom.insert(
            hull,
            InstanceBuilder::new("Weld")
                .with_property("Part0", hull)
                .with_property("Part1", mast)
                .with_property("C0", at(0.0, 5.0, 0.0)),
        );
        for r in [ship, hull, mast, weld] {
            d.replicated_peer.insert(r, 1);
        }
        d.begin_replicated_batch();
        d.note_replicated_cframe(hull, true);
        d.mark_all();

        let mut cj = ClientJoints::default();
        cj.solve_live(&mut d, &Default::default(), None);
        let pos = |doc: &Document, p| cframe(doc, p, ukey!("CFrame")).unwrap().pos;
        assert!((pos(&d, hull) - Vec3::new(40.0, 10.0, 0.0)).length() < 1e-4);
        assert!(
            (pos(&d, mast) - Vec3::new(40.0, 15.0, 0.0)).length() < 1e-4,
            "welded child part must follow its non-rig server physics root"
        );
    }

    #[test]
    fn motor6d_isr_replicate_offset_and_axis_angle_pose_remote_limb() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let model = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("RemoteBot"));
        let hum = d.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let root = d.dom.insert(
            model,
            InstanceBuilder::new("Part")
                .with_name("HumanoidRootPart")
                .with_property("CFrame", at(0.0, 0.0, 0.0)),
        );
        let limb = d.dom.insert(
            model,
            InstanceBuilder::new("Part")
                .with_name("RightArm")
                .with_property("CFrame", at(0.0, 0.0, 0.0)),
        );
        // Roblox 0.735 ISR Motor6D replication: offset=(1, 2, 0), axis-angle = pi/2 around +Y.
        let m6d = d.dom.insert(
            root,
            InstanceBuilder::new("Motor6D")
                .with_property("Part0", root)
                .with_property("Part1", limb)
                .with_property("C0", at(0.0, 0.0, 0.0))
                .with_property("C1", at(0.0, 0.0, 1.0))
                .with_property(
                    "ReplicateCurrentOffset6D",
                    rbx_dom_weak::types::Vector3::new(1.0, 2.0, 0.0),
                )
                .with_property(
                    "ReplicateCurrentAngle6D",
                    rbx_dom_weak::types::Vector3::new(0.0, std::f32::consts::FRAC_PI_2, 0.0),
                ),
        );
        for r in [model, hum, root, limb, m6d] {
            d.replicated_peer.insert(r, 1);
        }
        d.mark_all();

        let mut cj = ClientJoints::default();
        cj.solve_live(&mut d, &Default::default(), None);
        let limb_xf = cframe(&d, limb, ukey!("CFrame")).unwrap();
        // C0 * T(offset=(1,2,0), rot=Ry(+pi/2)) * C1^-1(0,0,-1):
        // Ry(+pi/2) * (0,0,-1) = (-1, 0, 0), + (1, 2, 0) = (0, 2, 0).
        assert!(
            (limb_xf.pos - Vec3::new(0.0, 2.0, 0.0)).length() < 1e-4,
            "expected limb pos (0, 2, 0) from ISR Motor6D offset+axis-angle, got {:?}",
            limb_xf.pos
        );
    }

    /// A cutscene-style camera rig built entirely by client script (the
    /// recorded-frames path: no Animator tracks, the script writes
    /// `Motor6D.C0` every step and composes the camera itself from the DOM
    /// values `anchor.CFrame`, `Motor6D.C0` and `Motor6D.Transform`).
    /// `solve_live_local` must not disturb those DOM reads, and the Camera
    /// part must follow the C0 the script wrote — not a stale or
    /// ISR-derived motion.
    #[test]
    fn local_camera_rig_dom_reads_survive_c0_spam() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let vfx = d.dom.insert(ws, InstanceBuilder::new("Folder").with_name("Vfx"));
        let rig = d.dom.insert(vfx, InstanceBuilder::new("Model").with_name("CameraRig"));
        d.dom.insert(rig, InstanceBuilder::new("AnimationController"));
        let anchor = d.dom.insert(
            rig,
            InstanceBuilder::new("Part")
                .with_name("Anchor")
                .with_property("Anchored", true)
                .with_property("CFrame", at(10.0, 20.0, 30.0)),
        );
        let hrp = d.dom.insert(
            rig,
            InstanceBuilder::new("Part")
                .with_name("HumanoidRootPart")
                .with_property("CFrame", at(10.0, 20.0, 30.0)),
        );
        let cam = d.dom.insert(
            rig,
            InstanceBuilder::new("Part")
                .with_name("Camera")
                .with_property("CFrame", at(0.0, 0.0, 0.0)),
        );
        d.dom.insert(
            rig,
            InstanceBuilder::new("WeldConstraint")
                .with_property("Part0", anchor)
                .with_property("Part1", hrp)
                .with_property("CFrame0", at(0.0, 0.0, 0.0))
                .with_property("State", 3i32),
        );
        let m6d = d.dom.insert(
            rig,
            InstanceBuilder::new("Motor6D")
                .with_property("Part0", hrp)
                .with_property("Part1", cam)
                .with_property("C0", at(0.0, 5.0, 0.0))
                .with_property("C1", at(0.0, 0.0, 0.0)),
        );
        d.mark_all();

        fn pos(d: &Document, p: Ref) -> Vec3 {
            cframe(d, p, ukey!("CFrame")).unwrap().pos
        }
        let mut cj = ClientJoints::default();
        cj.solve_live_local(&mut d);
        // The values the cutscene script composes its camera from.
        assert!((pos(&d, anchor) - Vec3::new(10.0, 20.0, 30.0)).length() < 1e-4, "anchor {:?}", pos(&d, anchor));
        assert!((pos(&d, hrp) - Vec3::new(10.0, 20.0, 30.0)).length() < 1e-4, "hrp {:?}", pos(&d, hrp));
        assert!((pos(&d, cam) - Vec3::new(10.0, 25.0, 30.0)).length() < 1e-4, "cam {:?}", pos(&d, cam));

        // Per-step C0 write, as the recorded-frames cutscene does.
        d.dom.get_by_ref_mut(m6d).unwrap().properties.insert(ustr("C0"), Variant::CFrame(at(1.0, 5.0, 0.0)));
        d.mark_prop(m6d, ustr("C0"));
        cj.solve_live_local(&mut d);
        assert!((pos(&d, cam) - Vec3::new(11.0, 25.0, 30.0)).length() < 1e-4, "cam after C0 write {:?}", pos(&d, cam));
        // The DOM reads themselves are untouched by the solve.
        let c0 = cframe(&d, m6d, ukey!("C0")).unwrap();
        assert!((c0.pos - Vec3::new(1.0, 5.0, 0.0)).length() < 1e-4, "C0 {:?}", c0.pos);
        assert!((pos(&d, anchor) - Vec3::new(10.0, 20.0, 30.0)).length() < 1e-4, "anchor after {:?}", pos(&d, anchor));
    }
}

//! Render-only presentation of a joined client's remote characters, local
//! prediction rewind smoothing, and camera follow on the interpolated root.
//!
//! Remote characters are not simulated here: their roots arrive as replicated
//! `CFrame` writes. `PhysicsPresentation` (`live_physics_presentation.rs`)
//! keeps a cubic Hermite spline history with adaptive jitter delay per received
//! root and samples it at `now - delay`; this module applies that sample to the
//! whole rig as one rigid transform — position *and* rotation — so welded gear,
//! accessories and tool handles turn with the body instead of snapping on each
//! packet.
//!
//! When the active `CurrentCamera.CameraSubject` follows a smoothed/interpolated
//! Humanoid or BasePart (either a local character under smooth prediction rewind
//! or a spectated remote rig/part), the render camera shifts by the exact
//! `displayed_root.pos - authoritative_root.pos` delta for the duration of the
//! draw passes and is restored immediately afterward so input/scripts always see
//! authoritative coordinates.

use std::collections::HashMap;
use std::time::Instant;

use glam::{Mat3, Vec3};
use rbx_dom_weak::types::{Ref, Variant};
use rustc_hash::{FxHashMap, FxHashSet};
use rustudio_core::doc::{Document, Mark, Marks, Reader};
use rustudio_core::math::Xform;
use rustudio_render::scene::Scene;

const MIN_TWEEN: f32 = 0.05;
const MAX_TWEEN: f32 = 0.20;
const INITIAL_TWEEN: f32 = 0.10;
const TELEPORT_DISTANCE: f32 = 24.0;
const MAX_VISUAL_LAG: f32 = 3.0;


#[derive(Clone, Copy)]
struct Motion {
    root: Ref,
    pos: Vec3,
    from: Vec3,
    target: Vec3,
    elapsed: f32,
    duration: f32,
    since_update: f32,
}

impl Motion {
    fn new(root: Ref, pos: Vec3) -> Self {
        Self { root, pos, from: pos, target: pos, elapsed: 0.0, duration: INITIAL_TWEEN, since_update: 0.0 }
    }

    fn step(&mut self, target: Vec3, dt: f32) -> Vec3 {
        if !target.is_finite() { return self.pos; }
        if !self.pos.is_finite() || !dt.is_finite() || dt > 0.25
            || (target - self.pos).length() > TELEPORT_DISTANCE {
            *self = Self::new(self.root, target);
            return target;
        }
        let dt = dt.clamp(0.0, 0.1);
        self.since_update += dt;
        if target != self.target {
            self.from = self.pos;
            self.target = target;
            self.duration = self.since_update.clamp(MIN_TWEEN, MAX_TWEEN);
            self.since_update = 0.0;
            self.elapsed = 0.0;
        }
        self.elapsed += dt;
        self.pos = self.from.lerp(self.target, (self.elapsed / self.duration).clamp(0.0, 1.0));
        let lag = self.pos - target;
        if lag.length_squared() > MAX_VISUAL_LAG * MAX_VISUAL_LAG {
            self.pos = target + lag.normalize() * MAX_VISUAL_LAG;
            // Continue from the bounded position, without jumping backwards
            // on the next frame if no newer packet has arrived.
            self.from = self.pos;
            self.elapsed = 0.0;
        }
        self.pos
    }
}


#[derive(Clone, Copy)]
struct CachedRigMeta {
    root: Option<Ref>,
    assembly_root: Option<Ref>,
}

/// Render-only presentation state for remote characters: fallback motion,
/// external attachments, draw offsets and camera shift.
#[derive(Default)]
pub(crate) struct RemotePresentation {
    doc_id: u64,
    initialized: bool,
    controllers: FxHashSet<Ref>,
    motions: HashMap<Ref, Motion>,
    /// Cached `BasePart` descendants per character model, invalidated
    /// incrementally per model via `Reader::LiveRemotePresentation` marks
    /// instead of globally on unrelated Workspace `tree_revision` churn.
    rig_parts: FxHashMap<Ref, Vec<Ref>>,
    /// Reverse index `part -> rig model` for O(1) per-model invalidation on
    /// property writes and removals.
    part_to_rig: FxHashMap<Ref, Ref>,
    /// Cached `(rig_live_root, character_assembly_root)` per rig model,
    /// avoiding repeated per-frame `descendants_of` + joint BFS scans across
    /// every `Humanoid` / `AnimationController` in the server.
    rig_meta: FxHashMap<Ref, CachedRigMeta>,
    /// Reused batch buffer for `Renderer::move_items_batch` (zero per-frame allocs).
    move_batch: Vec<(Ref, Xform, Xform)>,
    applied_batch: Vec<(Ref, Xform, Xform)>,
    pub(crate) external_attachments: crate::live_external_attachments::ExternalAttachments,
    /// Draws offset last frame; restore their authoritative scene transforms
    /// before the incremental renderer sync (also handles removal/ownership).
    pub(crate) offset_parts: Vec<Ref>,
    /// Render-only camera shift `(delta, shifted_pos, shifted_focus)` applied so
    /// the camera follows the displayed interpolated/smoothed root.
    pub(crate) saved_camera_shift: Option<(Vec3, Vec3, Vec3)>,
}

impl RemotePresentation {
    pub(crate) fn clear(&mut self) {
        self.doc_id = 0;
        self.initialized = false;
        self.controllers.clear();
        self.motions.clear();
        self.rig_parts.clear();
        self.part_to_rig.clear();
        self.rig_meta.clear();
        self.move_batch.clear();
        self.applied_batch.clear();
        self.offset_parts.clear();
        self.external_attachments.clear();
        self.saved_camera_shift = None;
    }

    fn invalidate_rig_parts(&mut self, model: Ref) {
        if let Some(old_parts) = self.rig_parts.remove(&model) {
            for p in old_parts {
                if self.part_to_rig.get(&p) == Some(&model) {
                    self.part_to_rig.remove(&p);
                }
            }
        }
        self.rig_meta.remove(&model);
    }

    fn invalidate_ancestors(&mut self, doc: &Document, start: Ref) {
        if self.rig_parts.is_empty() && self.rig_meta.is_empty() {
            return;
        }
        let mut cur = start;
        for _ in 0..64 {
            if self.rig_parts.contains_key(&cur) || self.rig_meta.contains_key(&cur) {
                self.invalidate_rig_parts(cur);
            }
            let Some(inst) = doc.dom.get_by_ref(cur) else { break };
            let parent = inst.parent();
            if parent.is_none() {
                break;
            }
            cur = parent;
        }
    }

    fn sync_marks(&mut self, doc: &mut Document) {
        let marks = doc.marks_for(Reader::LiveRemotePresentation);
        if !self.initialized || self.doc_id != doc.id || matches!(marks, Marks::All) {
            self.doc_id = doc.id;
            self.initialized = true;
            self.controllers.clear();
            self.rig_parts.clear();
            self.part_to_rig.clear();
            self.rig_meta.clear();
            for inst in doc.dom.descendants() {
                if matches!(inst.class.as_str(), "Humanoid" | "AnimationController") {
                    self.controllers.insert(inst.referent());
                }
            }
            return;
        }
        let Marks::Some(list) = marks else { return };
        let mut saw_removed = false;
        for mark in list {
            match mark {
                Mark::Tree(t) => {
                    if let Some(m) = self.part_to_rig.get(&t).copied() {
                        self.invalidate_rig_parts(m);
                    }
                    if self.rig_parts.contains_key(&t) || self.rig_meta.contains_key(&t) {
                        self.invalidate_rig_parts(t);
                    }
                    if doc.dom.get_by_ref(t).is_some() {
                        self.invalidate_ancestors(doc, t);
                        for r in doc.subtree(t) {
                            if let Some(inst) = doc.dom.get_by_ref(r) {
                                if matches!(inst.class.as_str(), "Humanoid" | "AnimationController")
                                {
                                    self.controllers.insert(r);
                                }
                            }
                            if let Some(m) = self.part_to_rig.get(&r).copied() {
                                self.invalidate_rig_parts(m);
                            }
                        }
                    } else {
                        self.controllers.remove(&t);
                        saw_removed = true;
                    }
                }
                Mark::Prop(r, prop) => {
                    let s = prop.as_str();
                    match s {
                        "PhysicsRepRootPart"
                        | "AssemblyRootPart"
                        | "NetworkOwnerV3"
                        | "RootPart"
                        | "PrimaryPart"
                        | "RootPriority"
                        | "Anchored"
                        | "Part0"
                        | "Part1"
                        | "Enabled" => {
                            if let Some(m) = self.part_to_rig.get(&r).copied() {
                                self.rig_meta.remove(&m);
                            } else if self.rig_meta.contains_key(&r) {
                                self.rig_meta.remove(&r);
                            } else if let Some(parent) =
                                doc.dom.get_by_ref(r).map(|i| i.parent())
                            {
                                if self.rig_meta.contains_key(&parent) {
                                    self.rig_meta.remove(&parent);
                                } else if let Some(gp) =
                                    doc.dom.get_by_ref(parent).map(|i| i.parent())
                                {
                                    if self.rig_meta.contains_key(&gp) {
                                        self.rig_meta.remove(&gp);
                                    }
                                }
                            }
                        }
                        "CFrame" => {
                            if let Some(&m) = self.part_to_rig.get(&r) {
                                if let Some(meta) = self.rig_meta.get(&m).copied() {
                                    if let Some(lr) = meta.root {
                                        if lr != r {
                                            let r_phys = doc
                                                .physics_cframe_seq
                                                .get(&r)
                                                .copied()
                                                .unwrap_or(0);
                                            let lr_phys = doc
                                                .physics_cframe_seq
                                                .get(&lr)
                                                .copied()
                                                .unwrap_or(0);
                                            let outranks = r_phys > lr_phys
                                                || (r_phys == 0
                                                    && lr_phys == 0
                                                    && doc
                                                        .replicated_cframe_seq
                                                        .get(&r)
                                                        .copied()
                                                        .unwrap_or(0)
                                                        > doc
                                                            .replicated_cframe_seq
                                                            .get(&lr)
                                                            .copied()
                                                            .unwrap_or(0));
                                            if outranks {
                                                self.rig_meta.remove(&m);
                                            }
                                        }
                                    } else {
                                        self.rig_meta.remove(&m);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        if saw_removed {
            self.controllers.retain(|&c| doc.dom.get_by_ref(c).is_some());
            let dead_models: Vec<Ref> = self
                .rig_parts
                .keys()
                .copied()
                .filter(|&m| doc.dom.get_by_ref(m).is_none())
                .collect();
            for m in dead_models {
                self.invalidate_rig_parts(m);
            }
            self.rig_meta.retain(|&m, _| doc.dom.get_by_ref(m).is_some());
        }
    }

    fn parts_of(&mut self, doc: &Document, model: Ref) -> &[Ref] {
        if self.doc_id != doc.id {
            self.rig_parts.clear();
            self.part_to_rig.clear();
            self.rig_meta.clear();
            self.doc_id = doc.id;
        }
        if !self.rig_parts.contains_key(&model) {
            let parts: Vec<Ref> = doc
                .dom
                .descendants_of(model)
                .filter(|p| rustudio_core::doc::is_a(p.class.as_str(), "BasePart"))
                .map(|p| p.referent())
                .collect();
            for &p in &parts {
                self.part_to_rig.insert(p, model);
            }
            self.rig_parts.insert(model, parts);
        }
        self.rig_parts.get(&model).map(Vec::as_slice).unwrap_or(&[])
    }

    fn rig_roots(&mut self, doc: &Document, model: Ref) -> CachedRigMeta {
        if let Some(&meta) = self.rig_meta.get(&model) {
            return meta;
        }
        // Populate `part_to_rig` alongside `rig_meta` so future `Mark::Prop` /
        // `Mark::Tree` events on any part inside `model` invalidate O(1).
        let _ = self.parts_of(doc, model);
        let root = doc.rig_live_root(model).or_else(|| doc.character_root(model));
        let assembly_root = root.map(|r| doc.character_assembly_root(model, r));
        let meta = CachedRigMeta { root, assembly_root };
        self.rig_meta.insert(model, meta);
        meta
    }

    /// Keep the fallback tween anchored to the exact pose currently displayed
    /// by `PhysicsPresentation`, so handing off when a jitter buffer expires
    /// continues smoothly instead of snapping +100 ms forward.
    pub(crate) fn sync_buffered(&mut self, model: Ref, root: Ref, displayed_pos: Vec3) {
        if !displayed_pos.is_finite() {
            return;
        }
        self.motions.insert(model, Motion::new(root, displayed_pos));
    }

    /// Return per-part offsets. Rotations are deliberately not interpolated:
    /// a backwards turn in a received pose is shown immediately. Local or
    /// client-owned bodies and anchored roots are never presentation-driven.
    pub(crate) fn offsets(&mut self, doc: &mut Document, local: Option<Ref>, dt: f32) -> Vec<(Ref, Vec3)> {
        self.offsets_skipping(doc, local, dt, &FxHashSet::default())
    }

    pub(crate) fn offsets_skipping(
        &mut self,
        doc: &mut Document,
        local: Option<Ref>,
        dt: f32,
        skip_models: &FxHashSet<Ref>,
    ) -> Vec<(Ref, Vec3)> {
        if self.doc_id != doc.id {
            self.clear();
        }
        self.sync_marks(doc);
        let Some(ws) = doc.workspace() else { self.motions.clear(); return Vec::new() };
        let Some(owner) = doc.owner() else { self.motions.clear(); return Vec::new() };
        let mut alive = FxHashSet::default();
        let mut offsets = Vec::new();
        let cframe_key = rustudio_core::ukey!("CFrame");
        let anchored_key = rustudio_core::ukey!("Anchored");
        let controllers: Vec<Ref> = self.controllers.iter().copied().collect();
        for h in controllers {
            let Some(instance) = doc.dom.get_by_ref(h) else { continue };
            let model = instance.parent();
            if alive.contains(&model) || Some(model) == local || !doc.is_ancestor(ws, model) || !doc.class_of(model).is_some_and(|c| c == "Model") { continue; }
            if skip_models.contains(&model) {
                alive.insert(model);
                continue;
            }
            let meta = self.rig_roots(doc, model);
            let Some(root) = meta.root else { continue };
            let assembly_root = meta.assembly_root.unwrap_or(root);
            if !doc.replicated_peer.contains_key(&root)
                || owner.local_character_root == Some(assembly_root)
                || owner.owns(doc, root, assembly_root)
                || matches!(doc.prop_key(root, anchored_key), Some(Variant::Bool(true))) { continue; }
            // Do not start at an implied/default origin while a root is still streaming.
            let Some(Variant::CFrame(frame)) = doc.dom.get_by_ref(root).and_then(|i| i.properties.get(&cframe_key)) else { continue };
            let target = rustudio_core::math::Xform::from_cframe(frame).pos;
            if !target.is_finite() { continue; }
            let motion = self.motions.entry(model).or_insert_with(|| Motion::new(root, target));
            if motion.root != root { *motion = Motion::new(root, target); }
            let delta = motion.step(target, dt) - target;
            alive.insert(model);
            if delta.length_squared() < 1e-8 { continue; }
            // Move each visible rig part by the same offset; preserve its own
            // replicated/animated rotation and all relative weld offsets.
            let parts = self.parts_of(doc, model);
            for &r in parts {
                if !matches!(doc.prop_key(r, anchored_key), Some(Variant::Bool(true))) {
                    offsets.push((r, delta));
                }
            }
        }
        self.motions.retain(|model, _| alive.contains(model));
        offsets
    }
}

/// Move a part from the current root pose to the displayed buffered root pose,
/// retaining its animated pose relative to that root. Render transforms only.
#[inline]
fn rigid_presentation_with_turn(
    part: Xform,
    root_pos: Vec3,
    desired_pos: Vec3,
    turn: Mat3,
) -> Xform {
    Xform {
        pos: desired_pos + turn * (part.pos - root_pos),
        rot: turn * part.rot,
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn rigid_presentation(
    part: Xform,
    root: Xform,
    desired: Xform,
) -> Xform {
    let turn = desired.rot * root.rot.transpose();
    rigid_presentation_with_turn(part, root.pos, desired.pos, turn)
}

/// Resolve the `BasePart` currently tracked by `Workspace.CurrentCamera.CameraSubject`
/// (or fall back to the local character root when no explicit subject is set).
fn camera_subject_part(doc: &Document, local_root: Option<Ref>) -> Option<Ref> {
    let ws = doc.workspace()?;
    let cam = match doc.prop(ws, "CurrentCamera") {
        Some(Variant::Ref(r)) if doc.exists(r) => r,
        _ => doc.find_child(ws, "Camera")?,
    };
    let subj = match doc.prop(cam, "CameraSubject") {
        Some(Variant::Ref(r)) if doc.exists(r) => r,
        _ => return local_root,
    };
    let inst = doc.dom.get_by_ref(subj)?;
    if rustudio_core::doc::is_a(inst.class.as_str(), "BasePart") {
        return Some(subj);
    }
    if inst.class == "Humanoid" || inst.class == "AnimationController" {
        let parent = inst.parent();
        if doc.exists(parent) {
            return doc
                .rig_live_root(parent)
                .or_else(|| doc.character_root(parent))
                .or(local_root);
        }
    }
    local_root
}

/// Compute the render-only camera shift needed to follow the displayed
/// (interpolated or prediction-smoothed) transform of the camera subject.
fn camera_subject_delta(
    doc: &Document,
    scene: &Scene,
    drawn: &HashMap<Ref, Xform>,
    local_root: Option<Ref>,
) -> Option<Vec3> {
    // A script-owned camera (Scriptable cutscenes above all) must never be
    // translated by the subject's smoothing lag: Lua authors its CFrame
    // from the authoritative poses, and adding `shown - auth` here sinks
    // or flings the drawn camera while its rotation stays script-fixed.
    if let Some(ws) = doc.workspace() {
        let cam = match doc.prop(ws, "CurrentCamera") {
            Some(Variant::Ref(r)) if doc.exists(r) => Some(r),
            _ => doc.find_child(ws, "Camera"),
        };
        if let Some(cam) = cam {
            if let Some(t) = rustudio_render::scene::enum_u32(doc.prop(cam, "CameraType")) {
                if t != rustudio_core::mech::CAMERA_TYPE_CUSTOM {
                    return None;
                }
            }
        }
    }
    let part = camera_subject_part(doc, local_root)?;
    let auth = scene.get(part)?.xf.pos;
    let shown = drawn.get(&part)?.pos;
    let delta = shown - auth;
    // TEMPORARY DIAGNOSTIC (remove after the cutscene investigation): a
    // large shift under a non-Custom (e.g. Scriptable) camera displaces a
    // script-authored camera by the subject's smoothing lag.
    if delta.is_finite() && delta.length_squared() > 1.0 {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static LOGGED: AtomicUsize = AtomicUsize::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 200 {
            let ws = doc.workspace();
            let cam = ws.and_then(|ws| match doc.prop(ws, "CurrentCamera") {
                Some(Variant::Ref(r)) if doc.exists(r) => Some(r),
                _ => doc.find_child(ws, "Camera"),
            });
            let ctype = cam.and_then(|c| rustudio_render::scene::enum_u32(doc.prop(c, "CameraType")));
            let subj = doc.dom.get_by_ref(part).map(|i| format!("{}:{}", i.class, i.name)).unwrap_or_default();
            log::info!(
                "CAMDIAG delta={delta:?} subject={subj} auth={auth:?} shown={shown:?} camera_type={ctype:?}"
            );
        }
    }
    (delta.is_finite() && delta.length_squared() > 1e-8).then_some(delta)
}

impl crate::game::Game {
    /// Restore the render-only camera shift applied by `apply_remote_presentation`.
    /// Safe to call both at the end of draw (`finish_view_gui`) and before the
    /// next frame's sync (`restore_remote_presentation`).
    pub fn restore_remote_camera(&mut self) {
        if let Some((delta, shifted_pos, shifted_focus)) =
            self.remote_presentation.saved_camera_shift.take()
        {
            if self.cam.pos.abs_diff_eq(shifted_pos, 1e-4)
                && self.cam.focus.abs_diff_eq(shifted_focus, 1e-4)
            {
                self.cam.pos -= delta;
                self.cam.focus -= delta;
            }
        }
    }

    /// Undo last frame's render-only offsets before synchronizing scene draws.
    pub fn restore_remote_presentation(&mut self) {
        self.restore_remote_camera();
        let parts = std::mem::take(&mut self.remote_presentation.offset_parts);
        if parts.is_empty() {
            return;
        }
        let Some(renderer) = self.renderer.as_mut() else { return };
        let mut batch = std::mem::take(&mut self.remote_presentation.move_batch);
        let mut applied = std::mem::take(&mut self.remote_presentation.applied_batch);
        batch.clear();
        applied.clear();
        for r in parts {
            let (Some(sp), Some(old)) = (self.scene.get(r), self.draw_cache.xf.get(&r).copied()) else { continue };
            batch.push((r, old, sp.xf));
        }
        renderer.move_items_batch(&batch, Some(&mut applied));
        for &(r, _, new) in &applied {
            self.draw_cache.xf.insert(r, new);
        }
        batch.clear();
        applied.clear();
        self.remote_presentation.move_batch = batch;
        self.remote_presentation.applied_batch = applied;
    }

    /// Apply joined-client render-only character transforms after draw sync.
    ///
    /// - Remote roots come from `PhysicsPresentation` (Cubic Hermite Spline +
    ///   adaptive delay) and move each rig as one rigid transform.
    /// - If the local character has an active `LivePrediction` rewind visual
    ///   offset, it shifts every movable part of the local rig smoothly.
    /// - Finally, `self.cam` follows the displayed (interpolated/smoothed)
    ///   `CameraSubject` root so camera motion never stutters against the rig.
    pub fn apply_remote_presentation(&mut self, dt: f32) {
        let _scope = rustudio_core::bench::scope("live_buffer_draw");
        let client = self
            .play
            .as_ref()
            .is_some_and(|s| s.mode == rustudio_engine::runtime::RunMode::Client);
        if !client {
            self.restore_remote_camera();
            self.remote_presentation.clear();
            self.physics_presentation.clear();
            self.live_prediction.clear();
            return;
        }
        if self.renderer.is_none() {
            return;
        }
        let local_info = self
            .play
            .as_ref()
            .and_then(|s| s.character.as_ref().map(|c| (c.model, c.rig.root)));
        let local = local_info.map(|(m, _)| m);
        let local_root = local_info.map(|(_, r)| r);
        let physics = self.physics_presentation.transforms(&self.doc, local, Instant::now());
        let mut buffered_models: FxHashSet<Ref> = FxHashSet::default();
        for &(_, model, _) in &physics {
            if let Some(m) = model {
                buffered_models.insert(m);
            }
        }
        let fallback_offsets =
            self.remote_presentation
                .offsets_skipping(&mut self.doc, local, dt, &buffered_models);
        let local_visual_offset = local
            .map(|m| self.live_prediction.visual_offset_for(m))
            .unwrap_or(Vec3::ZERO);
        let anchored_key = rustudio_core::ukey!("Anchored");
        let mut batch = std::mem::take(&mut self.remote_presentation.move_batch);
        let mut applied = std::mem::take(&mut self.remote_presentation.applied_batch);
        batch.clear();
        applied.clear();
        let mut buffered_rig_parts: FxHashSet<Ref> = FxHashSet::default();
        for (r, model, desired) in physics {
            if let Some(model) = model {
                self.remote_presentation.sync_buffered(model, r, desired.pos);
                // A remote Humanoid's root: one rigid transform moves the body,
                // its welded parts and the gear it holds together.
                let Some(root) = self.scene.get(r) else { continue };
                let root_xf = root.xf;
                if !self.doc.exists(model) { continue; }
                let turn = desired.rot * root_xf.rot.transpose();
                let parts = self.remote_presentation.parts_of(&self.doc, model);
                for &part_ref in parts {
                    if matches!(self.doc.prop_key(part_ref, anchored_key), Some(Variant::Bool(true))) {
                        continue;
                    }
                    buffered_rig_parts.insert(part_ref);
                    let (Some(sp), Some(old)) =
                        (self.scene.get(part_ref), self.draw_cache.xf.get(&part_ref).copied())
                    else {
                        continue;
                    };
                    let pose = rigid_presentation_with_turn(sp.xf, root_xf.pos, desired.pos, turn);
                    if pose == sp.xf { continue; }
                    batch.push((part_ref, old, pose));
                }
            } else {
                let (Some(_sp), Some(old)) = (self.scene.get(r), self.draw_cache.xf.get(&r).copied()) else { continue };
                batch.push((r, old, desired));
            }
        }
        // When no physics-buffer sample is available, retain the short
        // position-only fallback tween. Buffered parts take precedence.
        for (r, delta) in fallback_offsets {
            if buffered_rig_parts.contains(&r) { continue; }
            let (Some(sp), Some(old)) = (self.scene.get(r), self.draw_cache.xf.get(&r).copied()) else { continue };
            let pose = Xform { pos: sp.xf.pos + delta, rot: sp.xf.rot };
            batch.push((r, old, pose));
        }
        // Apply decaying prediction-rewind visual offset to the local character
        // rig (render-only; DataModel keeps the authoritative reconciled pose).
        if let Some(model) = local {
            if local_visual_offset.length_squared() > 1e-8
                && local_visual_offset.is_finite()
                && self.doc.exists(model)
            {
                let parts = self.remote_presentation.parts_of(&self.doc, model);
                for &part_ref in parts {
                    if matches!(self.doc.prop_key(part_ref, anchored_key), Some(Variant::Bool(true))) {
                        continue;
                    }
                    let (Some(sp), Some(old)) =
                        (self.scene.get(part_ref), self.draw_cache.xf.get(&part_ref).copied())
                    else {
                        continue;
                    };
                    let pose = Xform { pos: sp.xf.pos + local_visual_offset, rot: sp.xf.rot };
                    batch.push((part_ref, old, pose));
                }
            }
        }
        let renderer = self.renderer.as_mut().expect("renderer checked above");
        if !batch.is_empty() {
            renderer.move_items_batch(&batch, Some(&mut applied));
            for &(r, _, new) in &applied {
                self.draw_cache.xf.insert(r, new);
                self.remote_presentation.offset_parts.push(r);
            }
            batch.clear();
            applied.clear();
        }
        // Use the character's displayed limb, after smoothing, not its raw
        // network pose. These corrections are restored before the next sync.
        let attached = self
            .remote_presentation
            .external_attachments
            .poses(&mut self.doc, |r| self.draw_cache.xf.get(&r).copied());
        if !attached.is_empty() {
            for (r, desired) in attached {
                let (Some(_sp), Some(old)) = (self.scene.get(r), self.draw_cache.xf.get(&r).copied()) else { continue };
                if desired != old {
                    batch.push((r, old, desired));
                }
            }
            if !batch.is_empty() {
                renderer.move_items_batch(&batch, Some(&mut applied));
                for &(r, _, new) in &applied {
                    self.draw_cache.xf.insert(r, new);
                    self.remote_presentation.offset_parts.push(r);
                }
                batch.clear();
                applied.clear();
            }
        }
        self.remote_presentation.move_batch = batch;
        self.remote_presentation.applied_batch = applied;
        // Shift the render camera to follow the displayed (interpolated or
        // prediction-smoothed) CameraSubject root, restored right after draw.
        if let Some(delta) =
            camera_subject_delta(&self.doc, &self.scene, &self.draw_cache.xf, local_root)
        {
            self.cam.pos += delta;
            self.cam.focus += delta;
            self.remote_presentation.saved_camera_shift =
                Some((delta, self.cam.pos, self.cam.focus));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xf(x: f32, rot: Mat3) -> Xform {
        Xform { pos: Vec3::new(x, 0.0, 0.0), rot }
    }

    #[test]
    fn rigid_presentation_turns_the_whole_rig_with_the_root() {
        let root = xf(0.0, Mat3::IDENTITY);
        let part = Xform { pos: Vec3::new(0.0, 0.0, -1.0), rot: Mat3::IDENTITY };
        let desired = xf(4.0, Mat3::from_rotation_y(std::f32::consts::FRAC_PI_2));
        let shown = rigid_presentation(part, root, desired);
        // The part stays one stud from the root, in the direction the buffered
        // root faces — this is what keeps a turning character's limbs, welded
        // accessories and held gear together.
        let from_root = shown.pos - desired.pos;
        assert!((from_root.length() - 1.0).abs() < 1e-5, "the part keeps its distance: {shown:?}");
        assert!((shown.pos.x - 3.0).abs() < 1e-5, "the part turned with the root: {shown:?}");
        assert!(shown.rot.abs_diff_eq(desired.rot, 1e-5));
    }

    #[test]
    fn an_unchanged_root_leaves_every_part_where_it_is() {
        let root = xf(2.0, Mat3::from_rotation_y(0.7));
        let part = Xform { pos: Vec3::new(1.5, 2.0, -0.25), rot: Mat3::from_rotation_x(0.3) };
        let shown = rigid_presentation(part, root, root);
        assert!((shown.pos - part.pos).length() < 1e-5);
        assert!(shown.rot.abs_diff_eq(part.rot, 1e-5));
    }

    #[test]
    fn clear_forgets_last_frames_offsets() {
        let mut presentation = RemotePresentation::default();
        presentation.offset_parts.push(Ref::none());
        presentation.saved_camera_shift = Some((Vec3::X, Vec3::X, Vec3::X));
        presentation.clear();
        assert!(presentation.offset_parts.is_empty());
        assert!(presentation.saved_camera_shift.is_none());
    }

    #[test]
    fn fallback_motion_converges_retargets_and_snaps_teleports() {
        let mut motion = Motion::new(Ref::none(), Vec3::ZERO);
        let target = Vec3::new(2.0, 0.0, 0.0);
        let first = motion.step(target, 1.0 / 60.0);
        assert!(first.x > 0.0 && first.x < target.x);
        for _ in 0..120 { motion.step(target, 1.0 / 60.0); }
        assert!(motion.pos.abs_diff_eq(target, 0.001));

        for i in 1..=120 {
            let before = motion.pos.x;
            let moving_target = Vec3::new(2.0 + i as f32 * 0.01, 0.0, 0.0);
            let now = motion.step(moving_target, 1.0 / 60.0);
            assert!(now.x > before && now.x <= moving_target.x);
        }
        let teleport = Vec3::new(100.0, 2.0, 0.0);
        assert_eq!(motion.step(teleport, 1.0 / 60.0), teleport);
        assert_eq!(motion.step(Vec3::ZERO, 0.5), Vec3::ZERO);
    }

    #[test]
    fn fallback_offsets_handle_torso_and_exclude_owned_or_local_rigs() {
        use rbx_dom_weak::{ustr, InstanceBuilder};

        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let model = doc.dom.insert(ws, InstanceBuilder::new("Model"));
        let root = doc.dom.insert(model, InstanceBuilder::new("Part").with_name("Torso"));
        let limb = doc.dom.insert(model, InstanceBuilder::new("Part").with_name("Limb"));
        doc.dom.insert(model, InstanceBuilder::new("Humanoid"));
        doc.replicated_peer.insert(root, 1);
        doc.self_peer = Some(42);
        doc.set_prop_live(root, ustr("NetworkOwnerV3"), Variant::Int64(1));
        let pose = |x| Variant::CFrame(Xform { pos: Vec3::new(x, 0.0, 0.0), rot: Mat3::IDENTITY }.to_cframe());
        doc.set_prop_live(root, ustr("CFrame"), pose(0.0));

        let mut presentation = RemotePresentation::default();
        assert!(presentation.offsets(&mut doc, None, 1.0 / 60.0).is_empty());
        doc.set_prop_live(root, ustr("CFrame"), pose(2.0));
        let offsets = presentation.offsets(&mut doc, None, 1.0 / 60.0);
        let root_offset = offsets.iter().find(|(r, _)| *r == root).unwrap().1;
        let limb_offset = offsets.iter().find(|(r, _)| *r == limb).unwrap().1;
        assert_eq!(root_offset, limb_offset);
        assert!(root_offset.x < 0.0);

        doc.set_prop_live(root, ustr("NetworkOwnerV3"), Variant::Int64(42));
        assert!(presentation.offsets(&mut doc, None, 1.0 / 60.0).is_empty());
        doc.set_prop_live(root, ustr("NetworkOwnerV3"), Variant::Int64(1));
        assert!(presentation.offsets(&mut doc, Some(model), 1.0 / 60.0).is_empty());
    }

    #[test]
    fn camera_subject_resolves_humanoid_root_and_part() {
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let cam = doc.dom.insert(ws, rbx_dom_weak::InstanceBuilder::new("Camera").with_name("Camera"));
        let model = doc.dom.insert(ws, rbx_dom_weak::InstanceBuilder::new("Model").with_name("Remote"));
        let hum = doc.dom.insert(model, rbx_dom_weak::InstanceBuilder::new("Humanoid").with_name("Humanoid"));
        let hrp = doc.dom.insert(model, rbx_dom_weak::InstanceBuilder::new("Part").with_name("HumanoidRootPart"));
        doc.dom.get_by_ref_mut(ws).unwrap().properties.insert(rbx_dom_weak::ustr("CurrentCamera"), Variant::Ref(cam));
        doc.dom.get_by_ref_mut(cam).unwrap().properties.insert(rbx_dom_weak::ustr("CameraSubject"), Variant::Ref(hum));
        assert_eq!(camera_subject_part(&doc, None), Some(hrp));
        doc.dom.get_by_ref_mut(cam).unwrap().properties.insert(rbx_dom_weak::ustr("CameraSubject"), Variant::Ref(hrp));
        assert_eq!(camera_subject_part(&doc, None), Some(hrp));
    }
}

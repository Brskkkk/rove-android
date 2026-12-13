//! Bounded, render-only history for received part transforms.
//! Samples use worker publication time (not a server clock), so this absorbs
//! editor/network arrival jitter without changing the authoritative DataModel.
//! A remote Humanoid's root is tracked here too: it is the one part of the rig
//! the owner sends, and `live_remote_presentation.rs` applies its sample to the
//! whole rig as one rigid transform. One history per rig, so a pose can never
//! alternate between two presenters.
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use glam::{Mat3, Quat};
use rbx_dom_weak::types::{Ref, Variant};
use rustudio_core::{doc::{self, Document}, math::Xform};

const DELAY: Duration = Duration::from_millis(100);
const IDLE: Duration = Duration::from_secs(1);
const MAX_TRACKS: usize = 2048;
const MAX_SAMPLES: usize = 8;
const TELEPORT: f32 = 12.0;
// Prediction is visual only and deliberately short. Cap both time and speed
// so a delayed or bursty worker publication cannot project a rig far away.
const PREDICT_MAX: Duration = Duration::from_millis(80);
const PREDICT_MIN_INTERVAL: Duration = Duration::from_millis(20);
const PREDICT_MAX_SPEED: f32 = 32.0;

#[derive(Clone, Copy)]
struct Sample { at: Instant, xf: Xform, received: bool }

struct Track { samples: VecDeque<Sample> }

fn valid(xf: Xform) -> bool {
    let m = xf.rot;
    xf.pos.is_finite() && m.is_finite()
        && (m.determinant() - 1.0).abs() < 0.01
        && (m.transpose() * m).abs_diff_eq(Mat3::IDENTITY, 0.01)
}

impl Track {
    fn new(at: Instant, old: Xform, new: Xform) -> Self {
        let mut samples = VecDeque::new();
        samples.push_back(Sample { at: at.checked_sub(DELAY).unwrap_or(at), xf: old, received: false });
        samples.push_back(Sample { at, xf: new, received: true });
        Self { samples }
    }

    fn push(&mut self, at: Instant, old: Xform, new: Xform) {
        let last = *self.samples.back().expect("track has a sample");
        // Teleports and gaps are discontinuities, not movement to replay.
        if (last.xf.pos - new.pos).length() > TELEPORT
            || at.saturating_duration_since(last.at) > IDLE {
            self.samples.clear();
            self.samples.push_back(Sample { at, xf: new, received: true });
            return;
        }
        if at <= last.at {
            // A batch can have the same publication time. Retain only its
            // final pose; never reorder an older observation ahead of a newer one.
            if at == last.at { self.samples.back_mut().unwrap().xf = new; }
            return;
        }
        // If the document changed independently since the previous received
        // sample, start a fresh segment instead of undoing a local script.
        if !last.xf.pos.abs_diff_eq(old.pos, 0.001) || !last.xf.rot.abs_diff_eq(old.rot, 0.001) {
            *self = Self::new(at, old, new);
            return;
        }
        self.samples.push_back(Sample { at, xf: new, received: true });
        while self.samples.len() > MAX_SAMPLES { self.samples.pop_front(); }
    }

    fn sample(&mut self, now: Instant, predict: bool) -> Option<Xform> {
        let last = *self.samples.back()?;
        if now.saturating_duration_since(last.at) > IDLE { return None; }
        let render_at = now.checked_sub(DELAY).unwrap_or(now);
        while self.samples.len() > 2 && self.samples[1].at <= render_at { self.samples.pop_front(); }
        let a = *self.samples.front()?;
        let Some(b) = self.samples.get(1).copied() else { return Some(a.xf) };
        let span = b.at.saturating_duration_since(a.at).as_secs_f32();
        if span <= f32::EPSILON { return Some(b.xf); }
        let elapsed = render_at.saturating_duration_since(a.at).as_secs_f32();
        if predict && render_at > b.at && a.received && b.received
            && b.at.saturating_duration_since(a.at) >= PREDICT_MIN_INTERVAL {
            let velocity = (b.xf.pos - a.xf.pos) / span;
            let velocity = velocity.clamp_length_max(PREDICT_MAX_SPEED);
            let dt = render_at.saturating_duration_since(b.at).min(PREDICT_MAX).as_secs_f32();
            // Keep authoritative rotation; only predict short translational gaps.
            return Some(Xform { pos: b.xf.pos + velocity * dt, rot: b.xf.rot });
        }
        let t = (elapsed / span).clamp(0.0, 1.0);
        let q0 = Quat::from_mat3(&a.xf.rot);
        let q1 = Quat::from_mat3(&b.xf.rot);
        Some(Xform { pos: a.xf.pos.lerp(b.xf.pos, t), rot: Mat3::from_quat(q0.slerp(q1, t).normalize()) })
    }
}

#[derive(Default)]
pub(crate) struct PhysicsPresentation {
    doc_id: u64,
    tracks: HashMap<Ref, Track>,
}

/// `Some(None)` is a regular part, `Some(Some(model))` is a remote
/// humanoid root. All other parts of humanoid models use the root's offset.
fn eligible(doc: &Document, part: Ref, local: Option<Ref>, ws: Ref, owner: doc::Owner) -> Option<Option<Ref>> {
    if !doc.replicated_peer.contains_key(&part) || !doc.is_ancestor(ws, part)
        || local.is_some_and(|m| m == part || doc.is_ancestor(m, part)) { return None; }
    let inst = doc.dom.get_by_ref(part)?;
    if !doc::is_a(inst.class.as_str(), "BasePart") || inst.class == "Terrain" { return None; }
    let root = match doc.prop(part, "AssemblyRootPart") {
        Some(Variant::Ref(r)) if doc.exists(r) => r,
        _ => part,
    };
    if owner.local_character_root == Some(root) || owner.owns(doc, part, root) { return None; }
    let mut ancestor = inst.parent();
    for _ in 0..128 {
        if ancestor == ws || ancestor.is_none() { return Some(None); }
        if doc.class_of(ancestor).is_some_and(|c| c == "Model")
            && doc.find_child(ancestor, "Humanoid").is_some() {
            if inst.name != "HumanoidRootPart" && inst.name != "Torso" { return None; }
            let humanoid_root = doc.find_named(ancestor, "HumanoidRootPart")
                .or_else(|| doc.find_named(ancestor, "Torso"));
            return (humanoid_root == Some(part)).then_some(Some(ancestor));
        }
        ancestor = doc.dom.get_by_ref(ancestor)?.parent();
    }
    None
}

fn frame(doc: &Document, part: Ref) -> Option<Xform> {
    let Variant::CFrame(cf) = doc.dom.get_by_ref(part)?.properties.get(&rbx_dom_weak::ustr("CFrame"))? else { return None };
    let xf = Xform::from_cframe(cf);
    valid(xf).then_some(xf)
}

impl PhysicsPresentation {
    pub(crate) fn clear(&mut self) { self.doc_id = 0; self.tracks.clear(); }
    pub(crate) fn record(&mut self, doc: &Document, local: Option<Ref>, before: &[(Ref, Xform)], at: Instant) {
        let _scope = rustudio_core::bench::scope("live_buffer_record");
        if self.doc_id != doc.id { self.clear(); self.doc_id = doc.id; }
        if before.is_empty() { return; }
        let (Some(ws), Some(owner)) = (doc.workspace(), doc.owner()) else { self.tracks.clear(); return };
        for &(part, old) in before {
            // Both a loose part and a remote Humanoid's root: the root's
            // sample drives its whole rig (live_remote_presentation.rs). A
            // limb of a humanoid model is posed from the rig, not tracked.
            if eligible(doc, part, local, ws, owner).is_none() {
                self.tracks.remove(&part);
                continue;
            }
            let Some(new) = frame(doc, part) else { self.tracks.remove(&part); continue };
            if !valid(old) || old == new { continue; }
            if let Some(track) = self.tracks.get_mut(&part) {
                track.push(at, old, new);
            } else if self.tracks.len() < MAX_TRACKS {
                if (old.pos - new.pos).length() <= TELEPORT {
                    self.tracks.insert(part, Track::new(at, old, new));
                }
            }
        }
    }

    pub(crate) fn transforms(&mut self, doc: &Document, local: Option<Ref>, now: Instant) -> Vec<(Ref, Option<Ref>, Xform)> {
        if self.doc_id != doc.id { self.clear(); return Vec::new(); }
        if self.tracks.is_empty() { return Vec::new(); }
        let (Some(ws), Some(owner)) = (doc.workspace(), doc.owner()) else { self.tracks.clear(); return Vec::new() };
        let mut out = Vec::new();
        self.tracks.retain(|&part, track| {
            let Some(model) = eligible(doc, part, local, ws, owner) else { return false };
            let Some(current) = frame(doc, part) else { return false };
            let Some(last) = track.samples.back() else { return false };
            // A client-side write after replication must win immediately.
            if !last.xf.pos.abs_diff_eq(current.pos, 0.001) || !last.xf.rot.abs_diff_eq(current.rot, 0.001) { return false; }
            let Some(xf) = track.sample(now, model.is_some()) else { return false };
            // A humanoid root is always emitted: its sample is what places the
            // rig, even at zero offset at the end of a segment.
            if model.is_some() || xf != current { out.push((part, model, xf)); }
            true
        });
        out
    }
}

impl crate::game::Game {
    /// Snapshot the last authoritative pose before a batch writes it.
    pub fn live_physics_before(&self, parts: &[Ref]) -> Vec<(Ref, Xform)> {
        parts.iter().filter_map(|&r| frame(&self.doc, r).map(|xf| (r, xf))).collect()
    }
    /// Called once per received batch, not per draw; bursts retain their own
    /// publication times even when the UI drains several batches in one frame.
    pub fn live_physics_after(&mut self, before: &[(Ref, Xform)], at: Instant) {
        let local = self.play.as_ref().and_then(|p| p.character.as_ref().map(|c| c.model));
        self.physics_presentation.record(&self.doc, local, before, at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glam::Vec3;
    fn at(x: f32) -> Xform { Xform { pos: Vec3::new(x, 0.0, 0.0), rot: Mat3::IDENTITY } }
    #[test]
    fn buffer_interpolates_arrivals_and_snaps_teleports() {
        let t = Instant::now();
        let mut track = Track::new(t, at(0.0), at(1.0));
        track.push(t + Duration::from_millis(80), at(1.0), at(2.0));
        let mid = track.sample(t + Duration::from_millis(140), false).unwrap();
        assert!((mid.pos.x - 1.5).abs() < 0.001);
        assert_eq!(track.sample(t + Duration::from_millis(300), false).unwrap().pos.x, 2.0);
        track.push(t + Duration::from_millis(310), at(2.0), at(50.0));
        assert_eq!(track.sample(t + Duration::from_millis(310), true).unwrap().pos.x, 50.0);
        assert!(track.sample(t + Duration::from_secs(2), true).is_none());
    }
    #[test]
    fn prediction_is_bounded_and_only_uses_two_real_updates() {
        let t = Instant::now();
        let mut track = Track::new(t, at(0.0), at(1.0));
        // The seed is an old document pose with an invented timestamp, not a
        // measured network update. Never infer velocity from it.
        assert_eq!(track.sample(t + Duration::from_millis(150), true).unwrap().pos.x, 1.0);
        track.push(t + Duration::from_millis(100), at(1.0), at(2.0));
        assert!((track.sample(t + Duration::from_millis(250), true).unwrap().pos.x - 2.5).abs() < 0.001);
        assert!((track.sample(t + Duration::from_millis(400), true).unwrap().pos.x - 2.8).abs() < 0.001);
        assert_eq!(track.sample(t + Duration::from_millis(400), false).unwrap().pos.x, 2.0);
        track.push(t + Duration::from_millis(410), at(2.0), at(50.0));
        assert_eq!(track.sample(t + Duration::from_millis(600), true).unwrap().pos.x, 50.0);
    }
    #[test]
    fn received_parts_only_and_ownership_is_rechecked() {
        use rbx_dom_weak::{ustr, InstanceBuilder};
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let model = doc.dom.insert(ws, InstanceBuilder::new("Model"));
        let part = doc.dom.insert(model, InstanceBuilder::new("Part"));
        doc.replicated_peer.insert(part, 1);
        doc.self_peer = Some(42);
        doc.set_prop_live(part, ustr("NetworkOwnerV3"), Variant::Int64(1));
        doc.set_prop_live(part, ustr("CFrame"), Variant::CFrame(at(0.0).to_cframe()));
        let t = Instant::now();
        let mut presentation = PhysicsPresentation::default();
        doc.set_prop_live(part, ustr("CFrame"), Variant::CFrame(at(1.0).to_cframe()));
        presentation.record(&doc, None, &[(part, at(0.0))], t);
        let result = presentation.transforms(&doc, None, t + Duration::from_millis(50));
        assert_eq!(result.len(), 1);
        assert!((result[0].2.pos.x - 0.5).abs() < 0.001);
        assert_eq!(frame(&doc, part).unwrap().pos.x, 1.0, "rendering never changes the document");
        doc.set_prop_live(part, ustr("NetworkOwnerV3"), Variant::Int64(42));
        assert!(presentation.transforms(&doc, None, t + Duration::from_millis(60)).is_empty());
        doc.set_prop_live(part, ustr("NetworkOwnerV3"), Variant::Int64(1));
        presentation.record(&doc, Some(model), &[(part, at(0.0))], t);
        assert!(presentation.tracks.is_empty(), "local character is excluded");
        // A Humanoid model's *root* is the part a remote owner sends; it is
        // tracked here and the whole rig follows its sample. It takes a rig to
        // be one: `eligible` asks the Model for a Humanoid, and a root part in
        // a Model without one is an ordinary part (which is what keeps its
        // siblings from being dragged along).
        doc.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let root = doc.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart"));
        doc.replicated_peer.insert(root, 1);
        doc.set_prop_live(root, ustr("NetworkOwnerV3"), Variant::Int64(1));
        doc.set_prop_live(root, ustr("CFrame"), Variant::CFrame(at(1.0).to_cframe()));
        presentation.record(&doc, None, &[(root, at(0.0))], t);
        assert_eq!(presentation.tracks.len(), 1, "a remote character root has one presenter");
        let roots: Vec<_> = presentation
            .transforms(&doc, None, t + Duration::from_millis(50))
            .into_iter()
            .filter(|(_, model, _)| model.is_some())
            .collect();
        assert_eq!(roots.len(), 1, "the root sample is emitted with its model");
        assert_eq!(roots[0].1, Some(model));
    }
    #[test]
    fn humanoid_root_drives_its_rig_but_its_limbs_are_not_tracked() {
        use rbx_dom_weak::{ustr, InstanceBuilder};
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let model = doc.dom.insert(ws, InstanceBuilder::new("Model"));
        doc.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let root = doc.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart"));
        let limb = doc.dom.insert(model, InstanceBuilder::new("Part").with_name("Limb"));
        doc.self_peer = Some(42);
        for r in [root, limb] {
            doc.replicated_peer.insert(r, 1);
            doc.set_prop_live(r, ustr("NetworkOwnerV3"), Variant::Int64(1));
            doc.set_prop_live(r, ustr("CFrame"), Variant::CFrame(at(1.0).to_cframe()));
        }
        let t = Instant::now();
        let mut presentation = PhysicsPresentation::default();
        presentation.record(&doc, None, &[(root, at(0.0)), (limb, at(0.0))], t);
        // Only the root gets a history; the limb is posed from the rig, so a
        // second history for it would fight the one the rig produces.
        assert_eq!(presentation.tracks.len(), 1);
        assert!(presentation.tracks.contains_key(&root));
        let result = presentation.transforms(&doc, None, t + Duration::from_millis(50));
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0, root);
        assert_eq!(result[0].1, Some(model));
        assert!((result[0].2.pos.x - 0.5).abs() < 0.001, "sampled at now - 100 ms");
        // The local character is never presented, whichever part is asked for.
        assert!(presentation.transforms(&doc, Some(model), t + Duration::from_millis(60)).is_empty());
    }
    #[test]
    fn buffer_coalesces_equal_times_and_bounds_history() {
        let t = Instant::now();
        let mut track = Track::new(t, at(0.0), at(1.0));
        track.push(t, at(1.0), at(2.0));
        assert_eq!(track.samples.back().unwrap().xf.pos.x, 2.0);
        for i in 1..30 {
            track.push(t + Duration::from_millis(i * 10), at(i as f32 + 1.0), at(i as f32 + 2.0));
        }
        assert!(track.samples.len() <= MAX_SAMPLES);
    }
}

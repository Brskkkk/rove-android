//! Bounded, render-only history for received part transforms using Studio's
//! Cubic Hermite Spline `Interpolator` and an adaptive jitter delay estimator.
//! Samples use worker publication time (not a server clock), so this absorbs
//! editor/network arrival jitter without changing the authoritative DataModel.
//! A remote Humanoid's root is tracked here too: it is the one part of the rig
//! the owner sends, and `live_remote_presentation.rs` applies its sample to the
//! whole rig as one rigid transform (and moves the camera with the interpolated
//! root when `CameraSubject` follows it). One history per rig, so a pose can
//! never alternate between two presenters.
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use glam::{Mat3, Quat, Vec3};
use rbx_dom_weak::types::{Ref, Variant};
use rustudio_core::{doc::{self, Document}, math::Xform};

const DELAY: Duration = Duration::from_millis(100);
const MIN_ADAPTIVE_DELAY_S: f32 = 0.040;
const MAX_ADAPTIVE_DELAY_S: f32 = 0.250;
/// Maximum delay adjustment slew rate (seconds per second) so playback never
/// visibly accelerates or steps backwards while adapting to network jitter.
const DELAY_SLEW_PER_SEC: f32 = 0.030;
const IDLE: Duration = Duration::from_secs(2);
const MAX_TRACKS: usize = 2048;
const MAX_SAMPLES: usize = 32;
const TELEPORT: f32 = 24.0;
// Prediction is visual only and deliberately short. Cap both time and speed
// so a delayed or bursty worker publication cannot project a rig far away.
const PREDICT_MAX: Duration = Duration::from_millis(80);
const PREDICT_MIN_INTERVAL: Duration = Duration::from_millis(20);
const PREDICT_MAX_SPEED: f32 = 32.0;

#[derive(Clone, Copy)]
struct Sample {
    at: Instant,
    xf: Xform,
    vel: Option<Vec3>,
    received: bool,
}

/// Adaptive jitter delay estimator: tracks EWMA of packet arrival spacing and
/// jitter so smooth streams run with tighter latency (~40-65 ms) while jittery
/// mobile connections automatically expand buffer headroom (up to 250 ms).
#[derive(Clone, Copy, Debug)]
struct AdaptiveDelay {
    current_s: f32,
    mean_interval_s: f32,
    jitter_s: f32,
    updates: u32,
}

impl Default for AdaptiveDelay {
    fn default() -> Self {
        Self {
            current_s: DELAY.as_secs_f32(),
            mean_interval_s: DELAY.as_secs_f32() * 0.5,
            jitter_s: 0.02,
            updates: 0,
        }
    }
}

impl AdaptiveDelay {
    fn observe(&mut self, interval_s: f32) {
        if !interval_s.is_finite() || interval_s <= 0.001 || interval_s > 0.5 {
            return;
        }
        self.updates = self.updates.saturating_add(1);
        if self.updates == 1 {
            self.mean_interval_s = interval_s;
            self.jitter_s = interval_s * 0.25;
            return;
        }
        let alpha = 0.125f32;
        let err = (interval_s - self.mean_interval_s).abs();
        self.mean_interval_s += alpha * (interval_s - self.mean_interval_s);
        self.jitter_s += alpha * (err - self.jitter_s);
        // Wait for at least 3 real arrival intervals before slewing away from
        // the initial 100 ms baseline so short bursts stay calm and predictable.
        if self.updates >= 3 {
            let target = (self.mean_interval_s * 1.25 + 2.5 * self.jitter_s)
                .clamp(MIN_ADAPTIVE_DELAY_S, MAX_ADAPTIVE_DELAY_S);
            let max_step = DELAY_SLEW_PER_SEC * interval_s;
            self.current_s += (target - self.current_s).clamp(-max_step, max_step);
        }
    }

    fn duration(&self) -> Duration {
        Duration::from_secs_f32(self.current_s.clamp(MIN_ADAPTIVE_DELAY_S, MAX_ADAPTIVE_DELAY_S))
    }
}

/// Studio-style Cubic Hermite Spline evaluation for position on `u in [0, 1]`
/// with overshoot clamping so sudden stops or impacts never rubber-band.
fn hermite_position(p0: Vec3, v0: Vec3, p1: Vec3, v1: Vec3, span: f32, u: f32) -> Vec3 {
    let seg_vel = (p1 - p0) / span;
    let max_speed = (seg_vel.length() * 2.5 + 0.5).min(PREDICT_MAX_SPEED * 4.0);
    let m0 = v0.clamp_length_max(max_speed) * span;
    let m1 = v1.clamp_length_max(max_speed) * span;
    let u2 = u * u;
    let u3 = u2 * u;
    let h00 = 2.0 * u3 - 3.0 * u2 + 1.0;
    let h10 = u3 - 2.0 * u2 + u;
    let h01 = -2.0 * u3 + 3.0 * u2;
    let h11 = u3 - u2;
    let p = p0 * h00 + m0 * h10 + p1 * h01 + m1 * h11;
    if p.is_finite() { p } else { p0.lerp(p1, u) }
}

struct Track {
    samples: VecDeque<Sample>,
    delay: AdaptiveDelay,
}

fn valid(xf: Xform) -> bool {
    let m = xf.rot;
    xf.pos.is_finite() && m.is_finite()
        && (m.determinant() - 1.0).abs() < 0.01
        && (m.transpose() * m).abs_diff_eq(Mat3::IDENTITY, 0.01)
}

impl Track {
    fn new(at: Instant, old: Xform, new: Xform) -> Self {
        Self::new_with_vel(at, old, new, None)
    }

    fn new_with_vel(at: Instant, old: Xform, new: Xform, vel: Option<Vec3>) -> Self {
        let mut samples = VecDeque::new();
        samples.push_back(Sample {
            at: at.checked_sub(DELAY).unwrap_or(at),
            xf: old,
            vel: None,
            received: false,
        });
        samples.push_back(Sample {
            at,
            xf: new,
            vel: vel.filter(|v| v.is_finite()),
            received: true,
        });
        Self { samples, delay: AdaptiveDelay::default() }
    }

    fn push(&mut self, at: Instant, old: Xform, new: Xform) {
        self.push_with_vel(at, old, new, None);
    }

    fn push_with_vel(&mut self, at: Instant, old: Xform, new: Xform, vel: Option<Vec3>) {
        let last = *self.samples.back().expect("track has a sample");
        // Teleports and gaps are discontinuities, not movement to replay.
        if (last.xf.pos - new.pos).length() > TELEPORT
            || at.saturating_duration_since(last.at) > IDLE
        {
            self.samples.clear();
            self.samples.push_back(Sample {
                at,
                xf: new,
                vel: vel.filter(|v| v.is_finite()),
                received: true,
            });
            self.delay = AdaptiveDelay::default();
            return;
        }
        if at <= last.at {
            // A batch can have the same publication time. Retain only its
            // final pose; never reorder an older observation ahead of a newer one.
            if at == last.at {
                let back = self.samples.back_mut().unwrap();
                back.xf = new;
                back.vel = vel.filter(|v| v.is_finite());
            }
            return;
        }
        // If the document changed independently since the previous received
        // sample, start a fresh segment instead of undoing a local script.
        if !last.xf.pos.abs_diff_eq(old.pos, 0.001) || !last.xf.rot.abs_diff_eq(old.rot, 0.001) {
            *self = Self::new_with_vel(at, old, new, vel);
            return;
        }
        if last.received {
            let interval_s = at.saturating_duration_since(last.at).as_secs_f32();
            self.delay.observe(interval_s);
        }
        self.samples.push_back(Sample {
            at,
            xf: new,
            vel: vel.filter(|v| v.is_finite()),
            received: true,
        });
        while self.samples.len() > MAX_SAMPLES {
            self.samples.pop_front();
        }
    }

    fn sample(&mut self, now: Instant, predict: bool) -> Option<Xform> {
        let last = *self.samples.back()?;
        if now.saturating_duration_since(last.at) > IDLE {
            return None;
        }
        let delay = self.delay.duration();
        let render_at = now.checked_sub(delay).unwrap_or(now);
        // Keep one sample before the active segment when available so
        // Catmull-Rom / Hermite tangents stay C1-continuous across segment boundaries.
        while self.samples.len() > 3 && self.samples[2].at <= render_at {
            self.samples.pop_front();
        }
        let idx = if self.samples.len() >= 3 && self.samples[1].at <= render_at { 1 } else { 0 };
        let a = self.samples[idx];
        let Some(b) = self.samples.get(idx + 1).copied() else {
            return Some(a.xf);
        };
        let span = b.at.saturating_duration_since(a.at).as_secs_f32();
        if span <= f32::EPSILON {
            return Some(b.xf);
        }
        let elapsed = render_at.saturating_duration_since(a.at).as_secs_f32();
        if predict
            && render_at > b.at
            && a.received
            && b.received
            && b.at.saturating_duration_since(a.at) >= PREDICT_MIN_INTERVAL
        {
            let velocity = b
                .vel
                .unwrap_or_else(|| (b.xf.pos - a.xf.pos) / span)
                .clamp_length_max(PREDICT_MAX_SPEED);
            let dt = render_at.saturating_duration_since(b.at).min(PREDICT_MAX).as_secs_f32();
            // Keep authoritative rotation; only predict short translational gaps.
            return Some(Xform { pos: b.xf.pos + velocity * dt, rot: b.xf.rot });
        }
        let t = (elapsed / span).clamp(0.0, 1.0);
        let seg_vel = (b.xf.pos - a.xf.pos) / span;
        let v0 = a.vel.unwrap_or_else(|| {
            if idx > 0 {
                let prev = self.samples[idx - 1];
                let prev_span = b.at.saturating_duration_since(prev.at).as_secs_f32();
                if prev.received && prev_span > f32::EPSILON {
                    (b.xf.pos - prev.xf.pos) / prev_span
                } else {
                    seg_vel
                }
            } else {
                seg_vel
            }
        });
        let v1 = b.vel.unwrap_or_else(|| {
            if let Some(next) = self.samples.get(idx + 2).copied() {
                let next_span = next.at.saturating_duration_since(a.at).as_secs_f32();
                if next.received && next_span > f32::EPSILON {
                    (next.xf.pos - a.xf.pos) / next_span
                } else {
                    seg_vel
                }
            } else {
                seg_vel
            }
        });
        let pos = hermite_position(a.xf.pos, v0, b.xf.pos, v1, span, t);
        let q0 = Quat::from_mat3(&a.xf.rot);
        let mut q1 = Quat::from_mat3(&b.xf.rot);
        if q0.dot(q1) < 0.0 {
            q1 = -q1;
        }
        Some(Xform { pos, rot: Mat3::from_quat(q0.slerp(q1, t).normalize()) })
    }
}

#[derive(Clone, Copy)]
struct RigRootCacheEntry {
    tree_revision: u64,
    live_root: Option<Ref>,
    assembly_root: Option<Ref>,
}

#[derive(Default)]
pub(crate) struct PhysicsPresentation {
    doc_id: u64,
    tracks: HashMap<Ref, Track>,
    rig_cache: HashMap<Ref, RigRootCacheEntry>,
}

/// `Some(None)` is a regular part, `Some(Some(model))` is a remote rig root
/// (`Humanoid` or `AnimationController`). All other parts of rig models use
/// the root's offset.
fn eligible(
    doc: &Document,
    part: Ref,
    local: Option<Ref>,
    ws: Ref,
    owner: doc::Owner,
    rig_cache: &mut HashMap<Ref, RigRootCacheEntry>,
) -> Option<Option<Ref>> {
    if !doc.replicated_peer.contains_key(&part) || !doc.is_ancestor(ws, part)
        || local.is_some_and(|m| m == part || doc.is_ancestor(m, part)) { return None; }
    let inst = doc.dom.get_by_ref(part)?;
    if !doc::is_a(inst.class.as_str(), "BasePart") || inst.class == "Terrain" { return None; }
    let root = match doc.prop(part, "AssemblyRootPart") {
        Some(Variant::Ref(r)) if doc.exists(r) => r,
        _ => doc.physics_rep_root(part).unwrap_or(part),
    };
    if owner.local_character_root == Some(root) || owner.owns(doc, part, root) { return None; }
    let mut ancestor = inst.parent();
    for _ in 0..128 {
        if ancestor == ws || ancestor.is_none() { return Some(None); }
        if doc.is_rig_model(ancestor) {
            let cached = rig_cache.get(&ancestor).copied().filter(|e| {
                if e.tree_revision != doc.tree_revision {
                    return false;
                }
                match e.live_root {
                    Some(lr) if lr == part => {
                        // Moving the current live root itself only confirms it;
                        // re-resolve only if the server reassigned PhysicsRepRootPart.
                        doc.physics_rep_root(part).is_none_or(|rr| rr == part)
                    }
                    Some(lr) => {
                        // Another part in the same rig arrived: only invalidate
                        // if this part actually outranks the cached live root in
                        // replicated CFrame recency or PhysicsRepRootPart.
                        let part_phys = doc.physics_cframe_seq.get(&part).copied().unwrap_or(0);
                        let lr_phys = doc.physics_cframe_seq.get(&lr).copied().unwrap_or(0);
                        if part_phys > lr_phys {
                            return false;
                        }
                        if part_phys == 0 && lr_phys == 0 {
                            let part_seq = doc.replicated_cframe_seq.get(&part).copied().unwrap_or(0);
                            let lr_seq = doc.replicated_cframe_seq.get(&lr).copied().unwrap_or(0);
                            if part_seq > lr_seq {
                                return false;
                            }
                        }
                        doc.physics_rep_root(part).is_none_or(|rr| rr == lr)
                    }
                    None => false,
                }
            });
            let entry = match cached {
                Some(e) => e,
                None => {
                    let live_root = doc.rig_live_root(ancestor);
                    let assembly_root =
                        live_root.map(|r| doc.character_assembly_root(ancestor, r));
                    let e = RigRootCacheEntry {
                        tree_revision: doc.tree_revision,
                        live_root,
                        assembly_root,
                    };
                    if rig_cache.len() > 1024 {
                        rig_cache.clear();
                    }
                    rig_cache.insert(ancestor, e);
                    e
                }
            };
            if entry.live_root != Some(part) {
                return None;
            }
            let assembly_root = entry.assembly_root.unwrap_or(part);
            if owner.local_character_root == Some(assembly_root)
                || owner.owns(doc, part, assembly_root)
            {
                return None;
            }
            return Some(Some(ancestor));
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

fn linear_velocity(doc: &Document, part: Ref) -> Option<Vec3> {
    let props = &doc.dom.get_by_ref(part)?.properties;
    let v = match props
        .get(&rbx_dom_weak::ustr("AssemblyLinearVelocity"))
        .or_else(|| props.get(&rbx_dom_weak::ustr("Velocity")))
    {
        Some(Variant::Vector3(v)) => Vec3::new(v.x, v.y, v.z),
        _ => return None,
    };
    v.is_finite().then_some(v)
}

impl PhysicsPresentation {
    pub(crate) fn clear(&mut self) { self.doc_id = 0; self.tracks.clear(); self.rig_cache.clear(); }
    pub(crate) fn record(&mut self, doc: &Document, local: Option<Ref>, before: &[(Ref, Xform)], at: Instant) {
        let _scope = rustudio_core::bench::scope("live_buffer_record");
        if self.doc_id != doc.id { self.clear(); self.doc_id = doc.id; }
        if before.is_empty() { return; }
        let (Some(ws), Some(owner)) = (doc.workspace(), doc.owner()) else { self.tracks.clear(); self.rig_cache.clear(); return };
        for &(part, old) in before {
            // Both a loose part and a remote rig's live root: the root's
            // sample drives its whole rig (live_remote_presentation.rs). A
            // limb of a rig model is posed from the rig, not tracked.
            if eligible(doc, part, local, ws, owner, &mut self.rig_cache).is_none() {
                self.tracks.remove(&part);
                continue;
            }
            let Some(new) = frame(doc, part) else { self.tracks.remove(&part); continue };
            if !valid(old) || old == new { continue; }
            let vel = linear_velocity(doc, part);
            if let Some(track) = self.tracks.get_mut(&part) {
                track.push_with_vel(at, old, new, vel);
            } else if self.tracks.len() < MAX_TRACKS {
                if (old.pos - new.pos).length() <= TELEPORT {
                    self.tracks.insert(part, Track::new_with_vel(at, old, new, vel));
                }
            }
        }
    }

    pub(crate) fn transforms(&mut self, doc: &Document, local: Option<Ref>, now: Instant) -> Vec<(Ref, Option<Ref>, Xform)> {
        if self.doc_id != doc.id { self.clear(); return Vec::new(); }
        if self.tracks.is_empty() { return Vec::new(); }
        let (Some(ws), Some(owner)) = (doc.workspace(), doc.owner()) else { self.tracks.clear(); self.rig_cache.clear(); return Vec::new() };
        let mut out = Vec::new();
        let rig_cache = &mut self.rig_cache;
        self.tracks.retain(|&part, track| {
            let Some(model) = eligible(doc, part, local, ws, owner, rig_cache) else { return false };
            let Some(current) = frame(doc, part) else { return false };
            let Some(last) = track.samples.back() else { return false };
            // Only discard the buffer on a genuine client-side override, not on
            // quantization drift between 0x83 and ISR 161 poses. This avoids
            // dropping a track and ejecting the rig into the fallback tween.
            if !last.xf.pos.abs_diff_eq(current.pos, 0.05) || !last.xf.rot.abs_diff_eq(current.rot, 0.02) { return false; }
            let Some(xf) = track.sample(now, model.is_some()) else { return false };
            // A rig root is always emitted: its sample is what places the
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
        let local_info = self
            .play
            .as_ref()
            .filter(|p| p.mode == rustudio_engine::runtime::RunMode::Client)
            .and_then(|p| p.character.as_ref().map(|c| (c.model, c.rig.root)));
        let local = local_info.map(|(m, _)| m);
        self.physics_presentation.record(&self.doc, local, before, at);
        // Feed authoritative server root updates for our local character into
        // Rove-style prediction rewind so server corrections reconcile cleanly
        // with smooth visual/camera decay instead of fighting or snapping.
        if let Some((model, root)) = local_info {
            if !self.live_character_owned() {
                self.live_prediction.clear();
                return;
            }
            if before.iter().any(|(part, _)| *part == root) {
                if let Some(server_xf) = frame(&self.doc, root) {
                    let server_vel = linear_velocity(&self.doc, root).unwrap_or(Vec3::ZERO);
                    if let Some((reconciled, reconciled_vel)) =
                        self.live_prediction.observe_server_pose(model, server_xf, server_vel)
                    {
                        if let Some(s) = self.play.as_mut() {
                            s.physics.teleport_humanoid(model, &reconciled);
                            s.physics.set_humanoid_velocity(model, Some(reconciled_vel), Some(Vec3::ZERO));
                            if let Some(ch) = s.character.as_mut() {
                                ch.last_root = Some(reconciled);
                            }
                        }
                        self.doc.set_prop_live(
                            root,
                            rbx_dom_weak::ustr("CFrame"),
                            Variant::CFrame(reconciled.to_cframe()),
                        );
                    } else if let Some(last) = self
                        .play
                        .as_ref()
                        .and_then(|s| s.character.as_ref())
                        .and_then(|ch| ch.last_root)
                    {
                        // Keep the document CFrame aligned with our accepted
                        // predicted root so `hum_written_root` does not treat a
                        // matching/rejected server echo as a script teleport.
                        if last != server_xf {
                            self.doc.set_prop_live(
                                root,
                                rbx_dom_weak::ustr("CFrame"),
                                Variant::CFrame(last.to_cframe()),
                            );
                        }
                    }
                }
            }
        }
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
        assert_eq!(track.sample(t + Duration::from_secs(2), true).unwrap().pos.x, 50.0);
        assert!(track.sample(t + Duration::from_millis(310) + IDLE + Duration::from_millis(1), true).is_none());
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

    #[test]
    fn hermite_curves_with_velocity_and_clamps_overshoot() {
        let p0 = Vec3::ZERO;
        let p1 = Vec3::new(10.0, 0.0, 0.0);
        // Zero start velocity, forward exit velocity -> eases in smoothly (< 5.0 at midpoint).
        let mid = hermite_position(p0, Vec3::ZERO, p1, Vec3::new(20.0, 0.0, 0.0), 1.0, 0.5);
        assert!(mid.x > 0.0 && mid.x < 5.0, "expected ease-in curve, got {mid:?}");
        // Huge noisy velocity spike must be clamped so position does not explode.
        let clamped = hermite_position(p0, Vec3::new(10_000.0, 0.0, 0.0), p1, Vec3::ZERO, 1.0, 0.5);
        assert!(clamped.is_finite() && clamped.x < 50.0, "overshoot not clamped: {clamped:?}");
    }

    #[test]
    fn adaptive_delay_tightens_on_steady_stream_and_expands_on_jitter() {
        let mut clean = AdaptiveDelay::default();
        for _ in 0..80 {
            clean.observe(0.02); // steady 50 Hz
        }
        assert!(clean.duration() < Duration::from_millis(75), "steady stream should tighten delay: {:?}", clean.duration());
        assert!(clean.duration() >= Duration::from_millis(40));

        let mut jittery = AdaptiveDelay::default();
        for i in 0..80 {
            // Alternating 20ms / 220ms bursty mobile arrival jitter.
            jittery.observe(if i % 2 == 0 { 0.02 } else { 0.22 });
        }
        assert!(jittery.duration() > Duration::from_millis(120), "jittery stream should expand delay: {:?}", jittery.duration());
        assert!(jittery.duration() <= Duration::from_millis(250));
    }

    #[test]
    fn custom_rig_tracks_replicated_body_root_and_animation_controller_rig() {
        use rbx_dom_weak::{ustr, InstanceBuilder};
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        doc.self_peer = Some(42);

        // Custom Humanoid rig where the server drives DragonBody instead of HumanoidRootPart.
        let dragon = doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("Dragon"));
        doc.dom.insert(dragon, InstanceBuilder::new("Humanoid"));
        let hrp = doc.dom.insert(dragon, InstanceBuilder::new("Part").with_name("HumanoidRootPart"));
        let body = doc.dom.insert(dragon, InstanceBuilder::new("Part").with_name("DragonBody"));
        doc.dom.insert(
            hrp,
            InstanceBuilder::new("Motor6D")
                .with_property("Part0", hrp)
                .with_property("Part1", body),
        );
        // Custom AnimationController rig with no Humanoid at all.
        let boss = doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("SkyBoss"));
        doc.dom.insert(boss, InstanceBuilder::new("AnimationController"));
        let boss_core = doc.dom.insert(boss, InstanceBuilder::new("MeshPart").with_name("BossCore"));

        for r in [hrp, body, boss_core] {
            doc.replicated_peer.insert(r, 1);
            doc.set_prop_live(r, ustr("NetworkOwnerV3"), Variant::Int64(1));
            doc.set_prop_live(r, ustr("CFrame"), Variant::CFrame(at(1.0).to_cframe()));
        }
        doc.begin_replicated_batch();
        doc.note_replicated_cframe(body, true);
        doc.note_replicated_cframe(boss_core, true);

        let t = Instant::now();
        let mut presentation = PhysicsPresentation::default();
        presentation.record(
            &doc,
            None,
            &[(hrp, at(0.0)), (body, at(0.0)), (boss_core, at(0.0))],
            t,
        );
        assert!(!presentation.tracks.contains_key(&hrp), "stale HRP must not be tracked when DragonBody is live root");
        assert!(presentation.tracks.contains_key(&body), "server-driven DragonBody must be tracked");
        assert!(presentation.tracks.contains_key(&boss_core), "AnimationController rig root must be tracked");
        let results = presentation.transforms(&doc, None, t + Duration::from_millis(50));
        assert!(results.iter().any(|&(p, m, _)| p == body && m == Some(dragon)));
        assert!(results.iter().any(|&(p, m, _)| p == boss_core && m == Some(boss)));
    }
}

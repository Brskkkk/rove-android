//! Render-only presentation of server-created rigid attachments to characters.
//!
//! Some experiences put weapon displays or props outside the character model.
//! Their RigidConstraint, WeldConstraint, or JointInstance may live under the
//! display model or under the character, so a rig-descendant joint walk alone
//! cannot always see the whole assembly. This deliberately changes draws only:
//! server poses, ownership, physics and replication are untouched.
use std::collections::{HashMap, HashSet, VecDeque};
use rbx_dom_weak::types::{Ref, Variant};
use rustc_hash::FxHashSet;
use rustudio_core::doc::{self, Document, Mark, Marks, Reader};
use rustudio_core::math::Xform;
use rustudio_core::body;

const MAX_DISPLAY_JOINTS: usize = 256;

fn compose(a: Xform, b: Xform) -> Xform {
    Xform { pos: a.apply(b.pos), rot: a.rot * b.rot }
}
fn part(doc: &Document, r: Ref) -> bool {
    doc.class_of(r).is_some_and(|c| doc::is_a(c.as_str(), "BasePart"))
}
fn is_character_model(doc: &Document, model: Ref, ws: Ref) -> bool {
    if !doc.is_ancestor(ws, model) {
        return false;
    }
    let Some(node) = doc.dom.get_by_ref(model) else {
        return false;
    };
    node.class == "Model"
        && node
            .children()
            .iter()
            .any(|r| doc.class_of(*r).is_some_and(|c| c == "Humanoid"))
}
fn character_of_cached(doc: &Document, p: Ref, ws: Ref, characters: &FxHashSet<Ref>) -> Option<Ref> {
    if characters.is_empty() {
        return None;
    }
    let mut current = p;
    while current != ws {
        if characters.contains(&current) {
            return Some(current);
        }
        let node = doc.dom.get_by_ref(current)?;
        current = node.parent();
    }
    None
}
/// Nearest non-Workspace, non-character `Model` holding `target`, falling back
/// to `target` itself when the part sits directly under a Folder or Workspace.
fn display_root_of(doc: &Document, target: Ref, ws: Ref, characters: &FxHashSet<Ref>) -> Ref {
    let mut cur = doc.dom.get_by_ref(target).map(|i| i.parent());
    while let Some(p) = cur.filter(|&p| p.is_some() && p != ws) {
        if let Some(node) = doc.dom.get_by_ref(p) {
            if node.class == "Model" {
                if !characters.contains(&p) {
                    return p;
                }
                break;
            }
            cur = Some(node.parent());
        } else {
            break;
        }
    }
    target
}
fn joint_edge(doc: &Document, joint: Ref) -> Option<(Ref, Ref, Xform, Xform)> {
    let node = doc.dom.get_by_ref(joint)?;
    if !body::is_rigid_joint(node.class.as_str()) || !body::joint_enabled(doc, joint) {
        return None;
    }
    let (p0, p1, mut c0, c1) = body::joint_frames_for(doc, node)?;
    if p0 == p1 || !part(doc, p0) || !part(doc, p1) {
        return None;
    }
    if let Some(Variant::CFrame(t)) = doc.prop(joint, "Transform") {
        c0 = compose(c0, Xform::from_cframe(&t));
    }
    if !c0.pos.is_finite() || !c0.rot.is_finite() || !c1.pos.is_finite() || !c1.rot.is_finite() {
        return None;
    }
    Some((p0, p1, c0, c1))
}
fn movable(doc: &Document, p: Ref) -> bool {
    part(doc, p) && doc.replicated_peer.contains_key(&p)
        && !matches!(doc.prop(p, "Anchored"), Some(Variant::Bool(true)))
}
fn is_bridge_joint(doc: &Document, j: Ref, ws: Ref, characters: &FxHashSet<Ref>) -> bool {
    if characters.is_empty() || !doc.replicated_peer.contains_key(&j) || !doc.is_ancestor(ws, j) {
        return false;
    }
    let Some((p0, p1, _, _)) = joint_edge(doc, j) else {
        return false;
    };
    if !doc.is_ancestor(ws, p0) || !doc.is_ancestor(ws, p1) {
        return false;
    }
    let target = match (
        character_of_cached(doc, p0, ws, characters),
        character_of_cached(doc, p1, ws, characters),
    ) {
        (Some(_), None) => p1,
        (None, Some(_)) => p0,
        _ => return false,
    };
    movable(doc, target)
}

struct CachedBridgePlan {
    source: Ref,
    /// Pre-composed `(part, rel_from_source)` transforms for static rigid
    /// bridges so per-frame `poses()` needs zero DOM/BFS walks.
    parts: Vec<(Ref, Xform)>,
}

#[derive(Default)]
pub(crate) struct ExternalAttachments {
    doc_id: u64,
    initialized: bool,
    all_joints: FxHashSet<Ref>,
    character_models: FxHashSet<Ref>,
    /// Subset of `all_joints` that actually bridge one character endpoint and
    /// one external movable endpoint; updated incrementally on joint/tree edits
    /// and rebuilt only when character membership or `Anchored` state changes.
    bridge_joints: FxHashSet<Ref>,
    bridges_dirty: bool,
    /// Pre-compiled rigid bridge plans for static bridges (no Motor/Motor6D).
    static_plans: Vec<CachedBridgePlan>,
    /// Bridge joints whose assembly contains a dynamic Motor/Motor6D joint.
    dynamic_bridges: Vec<Ref>,
    plans_dirty: bool,
}

impl ExternalAttachments {
    pub(crate) fn clear(&mut self) {
        self.doc_id = 0;
        self.initialized = false;
        self.all_joints.clear();
        self.character_models.clear();
        self.bridge_joints.clear();
        self.bridges_dirty = true;
        self.static_plans.clear();
        self.dynamic_bridges.clear();
        self.plans_dirty = true;
    }

    fn sync_index(&mut self, doc: &mut Document, ws: Ref) {
        let marks = doc.marks_for(Reader::LiveExternalAttachments);
        if !self.initialized || self.doc_id != doc.id || matches!(marks, Marks::All) {
            self.doc_id = doc.id;
            self.initialized = true;
            self.all_joints.clear();
            self.character_models.clear();
            for node in doc.dom.descendants_of(ws) {
                let c = node.class.as_str();
                if body::is_rigid_joint(c) {
                    self.all_joints.insert(node.referent());
                } else if c == "Humanoid" {
                    let parent = node.parent();
                    if doc.class_of(parent).is_some_and(|k| k == "Model") {
                        self.character_models.insert(parent);
                    }
                }
            }
            self.bridges_dirty = true;
            self.plans_dirty = true;
        } else if let Marks::Some(list) = marks {
            let mut saw_tree = false;
            let mut characters_changed = false;
            let mut touched_joints: Vec<Ref> = Vec::new();
            for mark in list {
                match mark {
                    Mark::Tree(t) => {
                        saw_tree = true;
                        self.plans_dirty = true;
                        let in_char = doc.exists(t)
                            && doc.is_ancestor(ws, t)
                            && character_of_cached(doc, t, ws, &self.character_models).is_some();
                        if in_char {
                            self.bridges_dirty = true;
                        }
                        for r in doc.subtree(t) {
                            match doc.dom.get_by_ref(r) {
                                Some(node) if doc.is_ancestor(ws, r) => {
                                    let c = node.class.as_str();
                                    if body::is_rigid_joint(c) {
                                        self.all_joints.insert(r);
                                        touched_joints.push(r);
                                    } else if self.all_joints.remove(&r) {
                                        self.bridge_joints.remove(&r);
                                    }
                                    if c == "Humanoid" {
                                        let parent = node.parent();
                                        if doc.class_of(parent).is_some_and(|k| k == "Model")
                                            && self.character_models.insert(parent)
                                        {
                                            characters_changed = true;
                                        }
                                    } else if c == "Model" && is_character_model(doc, r, ws) {
                                        if self.character_models.insert(r) {
                                            characters_changed = true;
                                        }
                                    }
                                }
                                _ => {
                                    if self.all_joints.remove(&r) {
                                        self.bridge_joints.remove(&r);
                                    }
                                    if self.character_models.remove(&r) {
                                        characters_changed = true;
                                    } else if doc.class_any(r).is_some_and(|c| c == "Humanoid") {
                                        characters_changed = true;
                                    }
                                }
                            }
                        }
                    }
                    Mark::Prop(r, prop) => {
                        let s = prop.as_str();
                        if s == "Anchored" {
                            self.bridges_dirty = true;
                            self.plans_dirty = true;
                        } else if s == "CFrame"
                            && doc.class_of(r).is_some_and(|c| c == "Attachment")
                        {
                            self.plans_dirty = true;
                        } else if self.all_joints.contains(&r)
                            && matches!(
                                s,
                                "Part0"
                                    | "Part1"
                                    | "Part0Internal"
                                    | "Part1Internal"
                                    | "Attachment0"
                                    | "Attachment1"
                                    | "Enabled"
                                    | "State"
                                    | "CFrame0"
                                    | "C0"
                                    | "C1"
                                    | "Transform"
                            )
                        {
                            touched_joints.push(r);
                            self.plans_dirty = true;
                        }
                    }
                }
            }
            if characters_changed {
                self.character_models.retain(|&m| is_character_model(doc, m, ws));
                self.bridges_dirty = true;
                self.plans_dirty = true;
            }
            if !self.bridges_dirty {
                if saw_tree && !self.bridge_joints.is_empty() {
                    let chars = &self.character_models;
                    self.bridge_joints.retain(|&j| {
                        self.all_joints.contains(&j) && is_bridge_joint(doc, j, ws, chars)
                    });
                }
                for j in touched_joints {
                    if self.all_joints.contains(&j)
                        && is_bridge_joint(doc, j, ws, &self.character_models)
                    {
                        self.bridge_joints.insert(j);
                    } else {
                        self.bridge_joints.remove(&j);
                    }
                }
            }
        }

        if self.bridges_dirty {
            self.all_joints.retain(|&j| doc.exists(j) && doc.is_ancestor(ws, j));
            self.character_models.retain(|&m| is_character_model(doc, m, ws));
            self.bridge_joints.clear();
            if !self.character_models.is_empty() {
                for &j in &self.all_joints {
                    if is_bridge_joint(doc, j, ws, &self.character_models) {
                        self.bridge_joints.insert(j);
                    }
                }
            }
            self.bridges_dirty = false;
            self.plans_dirty = true;
        }
    }

    fn rebuild_plans(&mut self, doc: &Document, ws: Ref) {
        self.static_plans.clear();
        self.dynamic_bridges.clear();
        self.plans_dirty = false;
        let is_dynamic_joint = |r: Ref| {
            doc.class_of(r)
                .is_some_and(|c| matches!(c.as_str(), "Motor" | "Motor6D"))
        };
        for &j in &self.bridge_joints {
            if !doc.replicated_peer.contains_key(&j) || !doc.is_ancestor(ws, j) {
                continue;
            }
            let Some((p0, p1, c0, c1)) = joint_edge(doc, j) else { continue };
            if !doc.is_ancestor(ws, p0) || !doc.is_ancestor(ws, p1) { continue; }
            let (source_char, source, source_frame, target, target_frame) = match (
                character_of_cached(doc, p0, ws, &self.character_models),
                character_of_cached(doc, p1, ws, &self.character_models),
            ) {
                (Some(ch), None) => (ch, p0, c0, p1, c1),
                (None, Some(ch)) => (ch, p1, c1, p0, c0),
                _ => continue,
            };
            if !movable(doc, target) { continue; }
            let mut root = display_root_of(doc, target, ws, &self.character_models);
            let mut nodes: Vec<_> = doc.dom.descendants_of(root).take(MAX_DISPLAY_JOINTS + 1).collect();
            if nodes.len() > MAX_DISPLAY_JOINTS && root != target {
                root = target;
                nodes = doc.dom.descendants_of(root).take(MAX_DISPLAY_JOINTS + 1).collect();
            }
            if nodes.len() > MAX_DISPLAY_JOINTS { continue; }
            let joint_in_scope = j == root
                || doc.is_ancestor(root, j)
                || doc.is_ancestor(source_char, j);
            if !joint_in_scope { continue; }

            let mut has_dynamic = is_dynamic_joint(j);
            let mut edges = Vec::new();
            for node in nodes {
                let r = node.referent();
                if r == j { continue; }
                let Some((a, b, c0, c1)) = joint_edge(doc, r) else { continue };
                if !(a == root || doc.is_ancestor(root, a)) || !(b == root || doc.is_ancestor(root, b))
                    || !movable(doc, a) || !movable(doc, b) { continue; }
                if is_dynamic_joint(r) {
                    has_dynamic = true;
                }
                edges.push((a, b, c0, c1));
            }
            if has_dynamic {
                self.dynamic_bridges.push(j);
                continue;
            }
            let target_rel = compose(source_frame, target_frame.inverse());
            let mut seen = HashSet::from([target]);
            let mut queue = VecDeque::from([(target, target_rel)]);
            let mut parts = Vec::new();
            while let Some((p, rel)) = queue.pop_front() {
                parts.push((p, rel));
                for &(a, b, c0, c1) in &edges {
                    let (next, from, to) = if p == a { (b, c0, c1) } else if p == b { (a, c1, c0) } else { continue };
                    if seen.insert(next) {
                        queue.push_back((next, compose(compose(rel, from), to.inverse())));
                    }
                }
            }
            if !parts.is_empty() {
                self.static_plans.push(CachedBridgePlan { source, parts });
            }
        }
    }

    /// Compute displayed transforms from already presented character draws.
    /// Only one character endpoint and one external endpoint are accepted;
    /// ambiguous links, missing nodes and oversized assemblies are ignored.
    pub(crate) fn poses(&mut self, doc: &mut Document, displayed: impl Fn(Ref) -> Option<Xform>) -> Vec<(Ref, Xform)> {
        let Some(ws) = doc.workspace() else { return Vec::new() };
        self.sync_index(doc, ws);
        if self.bridge_joints.is_empty() {
            self.static_plans.clear();
            self.dynamic_bridges.clear();
            self.plans_dirty = false;
            return Vec::new();
        }
        if self.plans_dirty {
            self.rebuild_plans(doc, ws);
        }
        let mut proposals: HashMap<Ref, Xform> = HashMap::new();
        let mut conflicts = HashSet::new();
        for plan in &self.static_plans {
            let Some(source_pose) = displayed(plan.source) else { continue };
            for &(p, rel) in &plan.parts {
                let pose = compose(source_pose, rel);
                if proposals.insert(p, pose).is_some() {
                    conflicts.insert(p);
                }
            }
        }
        for &j in &self.dynamic_bridges {
            if !doc.replicated_peer.contains_key(&j) || !doc.is_ancestor(ws, j) { continue; }
            let Some((p0, p1, c0, c1)) = joint_edge(doc, j) else { continue };
            if !doc.is_ancestor(ws, p0) || !doc.is_ancestor(ws, p1) { continue; }
            let (source_char, source, source_frame, target, target_frame) = match (
                character_of_cached(doc, p0, ws, &self.character_models),
                character_of_cached(doc, p1, ws, &self.character_models),
            ) {
                (Some(ch), None) => (ch, p0, c0, p1, c1),
                (None, Some(ch)) => (ch, p1, c1, p0, c0),
                _ => continue,
            };
            if !movable(doc, target) { continue; }
            let mut root = display_root_of(doc, target, ws, &self.character_models);
            let mut nodes: Vec<_> = doc.dom.descendants_of(root).take(MAX_DISPLAY_JOINTS + 1).collect();
            if nodes.len() > MAX_DISPLAY_JOINTS && root != target {
                root = target;
                nodes = doc.dom.descendants_of(root).take(MAX_DISPLAY_JOINTS + 1).collect();
            }
            if nodes.len() > MAX_DISPLAY_JOINTS { continue; }
            let joint_in_scope = j == root
                || doc.is_ancestor(root, j)
                || doc.is_ancestor(source_char, j);
            if !joint_in_scope { continue; }
            let Some(source_pose) = displayed(source) else { continue };
            let target_pose = compose(compose(source_pose, source_frame), target_frame.inverse());

            // The display may contain sibling or child parts joined by any
            // enabled rigid joint (WeldConstraint, RigidConstraint, Weld,
            // ManualWeld, Motor6D, Snap, Glue). Solve those explicit links,
            // never arbitrary nearby parts or a second character.
            let mut edges = Vec::new();
            for node in nodes {
                let r = node.referent();
                if r == j { continue; }
                let Some((a, b, c0, c1)) = joint_edge(doc, r) else { continue };
                if !(a == root || doc.is_ancestor(root, a)) || !(b == root || doc.is_ancestor(root, b))
                    || !movable(doc, a) || !movable(doc, b) { continue; }
                edges.push((a, b, c0, c1));
            }
            let mut seen = HashSet::from([target]);
            let mut queue = VecDeque::from([(target, target_pose)]);
            while let Some((p, pose)) = queue.pop_front() {
                if proposals.insert(p, pose).is_some() { conflicts.insert(p); }
                for &(a, b, c0, c1) in &edges {
                    let (next, from, to) = if p == a { (b, c0, c1) } else if p == b { (a, c1, c0) } else { continue };
                    if seen.insert(next) { queue.push_back((next, compose(compose(pose, from), to.inverse()))); }
                }
            }
        }
        proposals.retain(|p, _| !conflicts.contains(p));
        proposals.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rbx_dom_weak::{ustr, InstanceBuilder};
    use rbx_dom_weak::types::{CFrame, Matrix3, Vector3};

    fn cf(x: f32) -> CFrame { CFrame::new(Vector3::new(x, 0.0, 0.0), Matrix3::identity()) }
    fn pose(x: f32) -> Xform { Xform::from_cframe(&cf(x)) }

    #[test]
    fn external_rigid_weapon_and_manual_weld_follow_displayed_character_without_document_writes() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let character = d.dom.insert(ws, InstanceBuilder::new("Model"));
        d.dom.insert(character, InstanceBuilder::new("Humanoid"));
        let torso = d.dom.insert(character, InstanceBuilder::new("Part").with_property("CFrame", cf(0.0)));
        let a0 = d.dom.insert(torso, InstanceBuilder::new("Attachment").with_property("CFrame", cf(2.0)));
        let folder = d.dom.insert(ws, InstanceBuilder::new("Folder"));
        let handle = d.dom.insert(folder, InstanceBuilder::new("Part").with_property("CFrame", cf(0.0)));
        let a1 = d.dom.insert(handle, InstanceBuilder::new("Attachment").with_property("CFrame", cf(0.0)));
        let constraint = d.dom.insert(handle, InstanceBuilder::new("RigidConstraint").with_property("Attachment0", a0).with_property("Attachment1", a1));
        let blade = d.dom.insert(handle, InstanceBuilder::new("Part").with_property("CFrame", cf(0.0)));
        let weld = d.dom.insert(blade, InstanceBuilder::new("ManualWeld").with_property("Part0", blade).with_property("Part1", handle).with_property("C0", cf(1.0)));
        for r in [torso, handle, blade, constraint, weld] { d.replicated_peer.insert(r, 1); }
        d.mark_all();
        let mut p = ExternalAttachments::default();
        let result: HashMap<_, _> = p.poses(&mut d, |r| (r == torso).then_some(pose(10.0))).into_iter().collect();
        assert!((result[&handle].pos.x - 12.0).abs() < 1e-5);
        assert!((result[&blade].pos.x - 11.0).abs() < 1e-5);
        assert_eq!(d.prop(handle, "CFrame"), Some(Variant::CFrame(cf(0.0))), "render presentation must not write authoritative poses");
        d.set_prop_live(constraint, ustr("Enabled"), Variant::Bool(false));
        assert!(p.poses(&mut d, |r| (r == torso).then_some(pose(10.0))).is_empty());
        d.set_prop_live(constraint, ustr("Enabled"), Variant::Bool(true));
        d.set_prop_live(handle, ustr("Anchored"), Variant::Bool(true));
        assert!(p.poses(&mut d, |r| (r == torso).then_some(pose(10.0))).is_empty());
    }

    #[test]
    fn external_model_connected_and_assembled_with_weld_constraints_follows_character() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let character = d.dom.insert(ws, InstanceBuilder::new("Model"));
        d.dom.insert(character, InstanceBuilder::new("Humanoid"));
        let torso = d.dom.insert(character, InstanceBuilder::new("Part").with_property("CFrame", cf(0.0)));
        let weapon = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("HolsteredGun"));
        let handle = d.dom.insert(weapon, InstanceBuilder::new("Part").with_name("Handle").with_property("CFrame", cf(0.0)));
        let muzzle = d.dom.insert(weapon, InstanceBuilder::new("Part").with_name("Muzzle").with_property("CFrame", cf(0.0)));
        let mount = d.dom.insert(
            weapon,
            InstanceBuilder::new("WeldConstraint")
                .with_property("Part0Internal", torso)
                .with_property("Part1Internal", handle)
                .with_property("State", 3i32)
                .with_property("CFrame0", cf(1.5)),
        );
        let barrel = d.dom.insert(
            weapon,
            InstanceBuilder::new("WeldConstraint")
                .with_property("Part0Internal", handle)
                .with_property("Part1Internal", muzzle)
                .with_property("State", 3i32)
                .with_property("CFrame0", cf(2.5)),
        );
        for r in [torso, handle, muzzle, mount, barrel] { d.replicated_peer.insert(r, 1); }
        d.mark_all();
        let mut p = ExternalAttachments::default();
        let result: HashMap<_, _> = p.poses(&mut d, |r| (r == torso).then_some(pose(20.0))).into_iter().collect();
        assert!((result[&handle].pos.x - 21.5).abs() < 1e-5);
        assert!((result[&muzzle].pos.x - 24.0).abs() < 1e-5);
    }
}

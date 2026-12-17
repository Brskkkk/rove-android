//! Render-only presentation of server-created rigid attachments to characters.
//!
//! Some experiences put weapon displays or props outside the character model.
//! Their RigidConstraint, WeldConstraint, or JointInstance may live under the
//! display model or under the character, so a rig-descendant joint walk alone
//! cannot always see the whole assembly. This deliberately changes draws only:
//! server poses, ownership, physics and replication are untouched.
use std::collections::{HashMap, HashSet, VecDeque};
use rbx_dom_weak::types::{Ref, Variant};
use rustudio_core::doc::{self, ClassIndex, Document, Reader};
use rustudio_core::math::Xform;
use rustudio_core::body;

const MAX_DISPLAY_JOINTS: usize = 256;

fn compose(a: Xform, b: Xform) -> Xform {
    Xform { pos: a.apply(b.pos), rot: a.rot * b.rot }
}
fn part(doc: &Document, r: Ref) -> bool {
    doc.class_of(r).is_some_and(|c| doc::is_a(c.as_str(), "BasePart"))
}
fn character_of(doc: &Document, p: Ref, ws: Ref) -> Option<Ref> {
    let mut current = p;
    while current != ws {
        let node = doc.dom.get_by_ref(current)?;
        if node.class == "Model" && node.children().iter().any(|r| doc.class_of(*r).is_some_and(|c| c == "Humanoid")) {
            return Some(current);
        }
        current = node.parent();
    }
    None
}
/// Nearest non-Workspace, non-character `Model` holding `target`, falling back
/// to `target` itself when the part sits directly under a Folder or Workspace.
fn display_root_of(doc: &Document, target: Ref, ws: Ref) -> Ref {
    let mut cur = doc.dom.get_by_ref(target).map(|i| i.parent());
    while let Some(p) = cur.filter(|&p| p.is_some() && p != ws) {
        if let Some(node) = doc.dom.get_by_ref(p) {
            if node.class == "Model" {
                let is_character = node
                    .children()
                    .iter()
                    .any(|r| doc.class_of(*r).is_some_and(|c| c == "Humanoid"));
                if !is_character {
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

#[derive(Default)]
pub(crate) struct ExternalAttachments { index: Option<ClassIndex> }

impl ExternalAttachments {
    pub(crate) fn clear(&mut self) { self.index = None; }

    /// Compute displayed transforms from already presented character draws.
    /// Only one character endpoint and one external endpoint are accepted;
    /// ambiguous links, missing nodes and oversized assemblies are ignored.
    pub(crate) fn poses(&mut self, doc: &mut Document, displayed: impl Fn(Ref) -> Option<Xform>) -> Vec<(Ref, Xform)> {
        let Some(ws) = doc.workspace() else { return Vec::new() };
        let index = self.index.get_or_insert_with(|| ClassIndex::new(Reader::LiveExternalAttachments));
        index.update(doc, body::is_rigid_joint);
        let mut proposals: HashMap<Ref, Xform> = HashMap::new();
        let mut conflicts = HashSet::new();
        for &j in index.list() {
            if !doc.replicated_peer.contains_key(&j) || !doc.is_ancestor(ws, j) { continue; }
            let Some((p0, p1, c0, c1)) = joint_edge(doc, j) else { continue };
            if !doc.is_ancestor(ws, p0) || !doc.is_ancestor(ws, p1) { continue; }
            let (source_char, source, source_frame, target, target_frame) = match (character_of(doc, p0, ws), character_of(doc, p1, ws)) {
                (Some(ch), None) => (ch, p0, c0, p1, c1),
                (None, Some(ch)) => (ch, p1, c1, p0, c0),
                _ => continue,
            };
            if !movable(doc, target) { continue; }
            let mut root = display_root_of(doc, target, ws);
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

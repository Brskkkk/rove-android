//! Body parts, rigid joints and humanoid states: the little that the physics
//! simulation, the renderer's skinning and the Engine's rigs all read. Part
//! names are Roblox's, joints hold two parts by Part0 / Part1 (or by
//! attachments), and a Humanoid is in one state at a time.

use glam::{Mat3, Vec3};
use rbx_dom_weak::types::{Ref, Variant};

use crate::doc::{self, Document};
use crate::math::Xform;

/// Which body colour a part takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limb {
    Head,
    Torso,
    LeftArm,
    RightArm,
    LeftLeg,
    RightLeg,
    Root,
}

/// Which body colour an R6 / R15 part name takes.
/// A character body part's name (R6 or R15, Head included).
pub fn is_body_part_name(name: &str) -> bool {
    limb_of(name).is_some()
}

pub fn limb_of(name: &str) -> Option<Limb> {
    Some(match name {
        "Head" => Limb::Head,
        "Torso" | "UpperTorso" | "LowerTorso" => Limb::Torso,
        "Left Arm" | "LeftUpperArm" | "LeftLowerArm" | "LeftHand" => Limb::LeftArm,
        "Right Arm" | "RightUpperArm" | "RightLowerArm" | "RightHand" => Limb::RightArm,
        "Left Leg" | "LeftUpperLeg" | "LeftLowerLeg" | "LeftFoot" => Limb::LeftLeg,
        "Right Leg" | "RightUpperLeg" | "RightLowerLeg" | "RightFoot" => Limb::RightLeg,
        _ => return None,
    })
}

/// Joint classes that hold two parts rigidly together (one assembly).
pub fn is_rigid_joint(class: &str) -> bool {
    matches!(
        class,
        "RigidConstraint"
            | "WeldConstraint"
            | "Weld"
            | "ManualWeld"
            | "Motor6D"
            | "Motor"
            | "AnimationConstraint"
            | "Snap"
            | "Glue"
            | "ManualGlue"
    )
}

/// Whether a joint or constraint is on. WeldConstraint never saves or
/// replicates `Enabled`: files and the live wire carry `State`, where bit 0 is
/// Enabled and bit 1 is initialized (`State` defaults to 3 in Studio's
/// constructor: enabled and initialized). Because `State` is the canonical
/// replicated field, it takes precedence over a stale script-written `Enabled`
/// when both exist on a WeldConstraint.
pub fn joint_enabled(doc: &Document, j: Ref) -> bool {
    let Some(i) = doc.dom.get_by_ref(j) else { return false };
    if i.class == "WeldConstraint" {
        if let Some(Variant::Int32(s)) = i.properties.get(&crate::ukey!("State")) {
            return s & 1 != 0;
        }
        if let Some(Variant::Bool(b)) = i.properties.get(&crate::ukey!("Enabled")) {
            return *b;
        }
        return true;
    }
    match i.properties.get(&crate::ukey!("Enabled")) {
        Some(Variant::Bool(b)) => *b,
        _ => !matches!(doc.prop(j, "Enabled"), Some(Variant::Bool(false))),
    }
}

/// A WeldConstraint's saved Part0-relative offset (`Part0⁻¹ · Part1`), or
/// `None` when the weld has not been initialized yet and must take its offset
/// from the parts' current frames on activation.
///
/// In Roblox Studio's `WeldConstraint`, the constructor defaults to `State = 3`
/// (`Enabled = true`, `initialized = true`) and `CFrame0 = Identity`, and the
/// wire serializer (`NewObjectItem` / `Replicator::canSkipPropertyDefault`)
/// omits properties equal to their constructor defaults. As a result:
/// - An active replicated weld welded at Identity arrives with
///   `Part0Internal` / `Part1Internal` and *neither* `State` nor `CFrame0`
///   present; its wire setters clear the recompute bit while preserving the
///   default `State = 3`, so its offset is `Identity` (it must NOT be
///   re-derived from locally animated part CFrames).
/// - An unactivated replicated template has `State = 1` (or `0` if disabled),
///   which differs from the default `3` and is therefore transmitted explicitly.
/// - A weld authored with script-facing `Part0` / `Part1` and no `State` has
///   not been initialized yet (`Part0` / `Part1` setters call `reinitialize`).
///
/// The hold is `CFrame0` alone (`CFrame1` is `CFrame0⁻¹` for normalized welds
/// and is not multiplied in).
pub fn weld_offset(doc: &Document, joint: Ref) -> Option<Xform> {
    let i = doc.dom.get_by_ref(joint)?;
    if i.class != "WeldConstraint" {
        return None;
    }
    let stored = match i.properties.get(&crate::ukey!("CFrame0")) {
        Some(Variant::CFrame(c)) => Some(Xform::from_cframe(c)),
        _ => None,
    };
    let has_internal_ends = i.properties.contains_key(&crate::ukey!("Part0Internal"))
        || i.properties.contains_key(&crate::ukey!("Part1Internal"));
    let active = match i.properties.get(&crate::ukey!("State")) {
        Some(Variant::Int32(s)) => s & 2 != 0,
        _ => has_internal_ends,
    };
    let ident = Xform { pos: Vec3::ZERO, rot: Mat3::IDENTITY };
    match stored {
        Some(x) if active => Some(x),
        None if active => Some(ident),
        Some(x) if !(x.pos.length() < 1e-6 && x.rot.abs_diff_eq(ident.rot, 1e-6)) => Some(x),
        _ => None,
    }
}

/// The offset a WeldConstraint with no stored one takes now: `Part0⁻¹ · Part1`
/// from where its parts are, the frame the equivalent `Weld` would be given
/// (`C0 = Part0.CFrame:Inverse() * Part1.CFrame`). `None` unless both parts
/// are live parts with a CFrame and the weld is enabled.
pub fn weld_live_offset(doc: &Document, joint: Ref) -> Option<Xform> {
    if !joint_enabled(doc, joint) {
        return None;
    }
    let (p0, p1) = joint_parts(doc, joint)?;
    if p0 == p1 {
        return None;
    }
    let cf = |p: Ref| match doc.prop(p, "CFrame") {
        Some(Variant::CFrame(c)) => Some(Xform::from_cframe(&c)),
        _ => None,
    };
    let (a, b) = (cf(p0)?, cf(p1)?);
    Some(crate::attachment::compose(a.inverse(), b))
}

/// The part an attachment belongs to (its nearest BasePart ancestor).
pub fn attachment_part(doc: &Document, a: Ref) -> Option<Ref> {
    let mut cur = doc.dom.get_by_ref(a)?.parent();
    while let Some(i) = doc.dom.get_by_ref(cur) {
        if doc::is_a(&i.class, "BasePart") {
            return Some(cur);
        }
        cur = i.parent();
    }
    None
}

/// The two parts a rigid joint holds: Part0 / Part1 (alias-aware: files and
/// the live wire keep a WeldConstraint's as Part0Internal / Part1Internal),
/// or a RigidConstraint's attachments' parts.
pub fn joint_parts(doc: &Document, j: Ref) -> Option<(Ref, Ref)> {
    let class = doc.class_of(j)?;
    let pr = |k: rbx_dom_weak::Ustr| match doc.prop_key(j, k) {
        Some(Variant::Ref(x)) if x.is_some() => Some(x),
        _ => None,
    };
    if class == "RigidConstraint" {
        let p0 = attachment_part(doc, pr(crate::ukey!("Attachment0"))?)?;
        let p1 = attachment_part(doc, pr(crate::ukey!("Attachment1"))?)?;
        // A constraint whose ends resolve to one part (a self-weld) holds
        // nothing; posing against itself would walk the part by its own
        // offset every frame.
        return (p0 != p1).then_some((p0, p1));
    }
    let (p0, p1) = (pr(crate::ukey!("Part0"))?, pr(crate::ukey!("Part1"))?);
    (p0 != p1).then_some((p0, p1))
}

/// A joint's two parts and frames, for every class that holds parts by a
/// C0 / C1 pair: JointInstances by Part0 / Part1 / C0 / C1, an
/// AnimationConstraint by its attachments (Studio derives its Part0 /
/// Part1 / C0 / C1 from them).
pub fn joint_frames(doc: &Document, r: Ref) -> Option<(Ref, Ref, Xform, Xform)> {
    joint_frames_for(doc, doc.dom.get_by_ref(r)?)
}

/// Resolve joint frames when the joint instance is already available.
pub fn joint_frames_for(doc: &Document, i: &rbx_dom_weak::Instance) -> Option<(Ref, Ref, Xform, Xform)> {
    // Endpoint aliases (notably WeldConstraint.Part0Internal/Part1Internal)
    // must resolve the same way here as they do in `joint_parts`.
    let refp = |k: rbx_dom_weak::Ustr| match doc.prop_key(i.referent(), k) {
        Some(Variant::Ref(x)) if x.is_some() && doc.dom.get_by_ref(x).is_some() => Some(x),
        _ => None,
    };
    let cf_of = |x: &rbx_dom_weak::Instance, k: rbx_dom_weak::Ustr| match x.properties.get(&k) {
        Some(Variant::CFrame(c)) => Xform::from_cframe(c),
        _ => Xform { pos: Vec3::ZERO, rot: Mat3::IDENTITY },
    };
    if i.class == "AnimationConstraint" || i.class == "RigidConstraint" {
        if let (Some(a0), Some(a1)) = (refp(crate::ukey!("Attachment0")), refp(crate::ukey!("Attachment1"))) {
            let (i0, i1) = (doc.dom.get_by_ref(a0)?, doc.dom.get_by_ref(a1)?);
            let p0 = attachment_part(doc, a0)?;
            let p1 = attachment_part(doc, a1)?;
            if p0 == p1 {
                return None;
            }
            let cframe = crate::ukey!("CFrame");
            return Some((p0, p1, cf_of(i0, cframe), cf_of(i1, cframe)));
        }
        return None;
    }
    // A WeldConstraint holds its parts by the hidden CFrame0 (Part0⁻¹ ·
    // Part1) — never by C0/C1, which it does not have (the wire and the
    // files carry Part0Internal / State / CFrame0 instead). An
    // unactivated weld (State 1, identity CFrame0) holds nothing: no
    // frame pair to pose or walk through.
    if i.class == "WeldConstraint" {
        let (p0, p1) = (refp(crate::ukey!("Part0"))?, refp(crate::ukey!("Part1"))?);
        if p0 == p1 {
            return None;
        }
        let offset = weld_offset(doc, i.referent())?;
        return Some((p0, p1, offset, Xform { pos: Vec3::ZERO, rot: Mat3::IDENTITY }));
    }
    let (p0, p1) = (refp(crate::ukey!("Part0"))?, refp(crate::ukey!("Part1"))?);
    if p0 == p1 {
        return None;
    }
    Some((p0, p1, cf_of(i, crate::ukey!("C0")), cf_of(i, crate::ukey!("C1"))))
}

/// Humanoid states this simulation produces (Enum.HumanoidStateType names).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Running,
    Jumping,
    Freefall,
    Landed,
    Dead,
    Seated,
    Climbing,
    Swimming,
    FallingDown,
    GettingUp,
    PlatformStanding,
    Ragdoll,
    Physics,
}

impl State {
    /// From an Enum.HumanoidStateType name (the states this simulation has).
    pub fn from_name(n: &str) -> Option<State> {
        Some(match n {
            "Running" | "RunningNoPhysics" => State::Running,
            "Jumping" => State::Jumping,
            "Freefall" => State::Freefall,
            "Landed" => State::Landed,
            "Dead" => State::Dead,
            "Seated" => State::Seated,
            "Climbing" => State::Climbing,
            "Swimming" => State::Swimming,
            "FallingDown" => State::FallingDown,
            "GettingUp" => State::GettingUp,
            "PlatformStanding" => State::PlatformStanding,
            "Ragdoll" => State::Ragdoll,
            "Physics" => State::Physics,
            _ => return None,
        })
    }

    pub fn enum_name(self) -> &'static str {
        match self {
            State::Running => "Running",
            State::Jumping => "Jumping",
            State::Freefall => "Freefall",
            State::Landed => "Landed",
            State::Dead => "Dead",
            State::Seated => "Seated",
            State::Climbing => "Climbing",
            State::Swimming => "Swimming",
            State::FallingDown => "FallingDown",
            State::GettingUp => "GettingUp",
            State::PlatformStanding => "PlatformStanding",
            State::Ragdoll => "Ragdoll",
            State::Physics => "Physics",
        }
    }

    /// Numeric `Enum.HumanoidStateType` wire byte sent in physics root frames.
    pub fn wire_value(self) -> u8 {
        match self {
            State::FallingDown => 0,
            State::Ragdoll => 1,
            State::GettingUp => 2,
            State::Jumping => 3,
            State::Swimming => 4,
            State::Freefall => 5,
            State::Landed => 7,
            State::Running => 8,
            State::Climbing => 12,
            State::Seated => 13,
            State::PlatformStanding => 14,
            State::Dead => 15,
            State::Physics => 16,
        }
    }
}

#[cfg(test)]
mod joint_endpoint_tests {
    use super::*;
    use rbx_dom_weak::{ustr, InstanceBuilder};

    #[test]
    fn joint_frames_resolve_weld_constraint_internal_endpoints() {
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let a = doc.dom.insert(ws, InstanceBuilder::new("Part"));
        let b = doc.dom.insert(ws, InstanceBuilder::new("Part"));
        let weld = doc.dom.insert(ws, InstanceBuilder::new("WeldConstraint"));
        let joint = doc.dom.get_by_ref_mut(weld).unwrap();
        joint.properties.insert(ustr("Part0Internal"), Variant::Ref(a));
        joint.properties.insert(ustr("Part1Internal"), Variant::Ref(b));
        assert_eq!(joint_parts(&doc, weld), Some((a, b)));
        // On the live wire, Roblox elides constructor defaults (State = 3,
        // CFrame0 = Identity). A replicated WeldConstraint with
        // Part0Internal/Part1Internal and omitted State/CFrame0 is an active
        // identity weld, NOT an unactivated template.
        let ident_frames = joint_frames(&doc, weld).expect("wire default State=3 holds identity");
        assert_eq!((ident_frames.0, ident_frames.1), (a, b));
        assert!(ident_frames.2.pos.length() < 1e-6);
        assert!(ident_frames.2.rot.abs_diff_eq(Mat3::IDENTITY, 1e-6));
        // An unactivated template explicitly carries State = 1 (not default 3):
        // it holds nothing until activation.
        let joint = doc.dom.get_by_ref_mut(weld).unwrap();
        joint.properties.insert(ustr("State"), Variant::Int32(1));
        assert!(joint_frames(&doc, weld).is_none(), "a State=1 template weld holds nothing");
        // Activated with a non-identity offset, the aliased endpoints resolve
        // with the stored CFrame0.
        let joint = doc.dom.get_by_ref_mut(weld).unwrap();
        joint.properties.insert(ustr("State"), Variant::Int32(3));
        joint.properties.insert(
            ustr("CFrame0"),
            Variant::CFrame(rbx_dom_weak::types::CFrame::new(
                rbx_dom_weak::types::Vector3::new(1.0, 2.0, 0.0),
                rbx_dom_weak::types::Matrix3::identity(),
            )),
        );
        let frames = joint_frames(&doc, weld).expect("aliased endpoints resolve");
        assert_eq!((frames.0, frames.1), (a, b));
        assert_eq!(frames.2.pos, Vec3::new(1.0, 2.0, 0.0));
    }

    #[test]
    fn weld_constraint_state_precedence_and_defaults() {
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let a = doc.dom.insert(ws, InstanceBuilder::new("Part"));
        let b = doc.dom.insert(ws, InstanceBuilder::new("Part"));
        let w = doc.dom.insert(ws, InstanceBuilder::new("WeldConstraint"));
        {
            let j = doc.dom.get_by_ref_mut(w).unwrap();
            j.properties.insert(ustr("Part0Internal"), Variant::Ref(a));
            j.properties.insert(ustr("Part1Internal"), Variant::Ref(b));
        }
        // Constructor/wire defaults: State = 3 (enabled + initialized), CFrame0 = Identity.
        assert!(joint_enabled(&doc, w));
        let off = weld_offset(&doc, w).expect("wire identity weld holds Identity");
        assert!(off.pos.length() < 1e-6 && off.rot.abs_diff_eq(Mat3::IDENTITY, 1e-6));

        // State = 2 (disabled, initialized at Identity) overrides a stale Enabled = true.
        {
            let j = doc.dom.get_by_ref_mut(w).unwrap();
            j.properties.insert(ustr("Enabled"), Variant::Bool(true));
            j.properties.insert(ustr("State"), Variant::Int32(2));
        }
        assert!(!joint_enabled(&doc, w), "State bit 0 overrides stale Enabled");
        assert!(weld_offset(&doc, w).is_some(), "State = 2 preserves saved Identity offset");

        // State = 0 (disabled, uninitialized) holds no offset and is disabled.
        doc.dom.get_by_ref_mut(w).unwrap().properties.insert(ustr("State"), Variant::Int32(0));
        assert!(!joint_enabled(&doc, w));
        assert!(weld_offset(&doc, w).is_none());

        // Wire re-enables with State = 3 even if a stale Enabled = false was stored.
        {
            let j = doc.dom.get_by_ref_mut(w).unwrap();
            j.properties.insert(ustr("Enabled"), Variant::Bool(false));
            j.properties.insert(ustr("State"), Variant::Int32(3));
        }
        assert!(joint_enabled(&doc, w), "State = 3 overrides stale Enabled = false");
        assert!(weld_offset(&doc, w).is_some());
    }

    /// A WeldConstraint holds the relative pose `Part0⁻¹ · Part1`, and a
    /// `CFrame1` written beside it is not part of that hold: the offset is
    /// `CFrame0` alone, and a weld that has none takes the parts' live pose.
    #[test]
    fn weld_offset_is_the_relative_pose_of_the_two_parts() {
        use rbx_dom_weak::InstanceBuilder;
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let a = doc.dom.insert(ws, InstanceBuilder::new("Part"));
        let b = doc.dom.insert(ws, InstanceBuilder::new("Part"));
        let cf = |pos: Vec3| Variant::CFrame(rbx_dom_weak::types::CFrame::new(
            rbx_dom_weak::types::Vector3::new(pos.x, pos.y, pos.z),
            rbx_dom_weak::types::Matrix3::identity(),
        ));
        doc.dom.get_by_ref_mut(a).unwrap().properties.insert(ustr("CFrame"), cf(Vec3::new(10.0, 5.0, 0.0)));
        doc.dom.get_by_ref_mut(b).unwrap().properties.insert(ustr("CFrame"), cf(Vec3::new(10.0, 7.0, 0.0)));
        let w = doc.dom.insert(ws, InstanceBuilder::new("WeldConstraint"));
        let j = doc.dom.get_by_ref_mut(w).unwrap();
        j.properties.insert(ustr("Part0"), Variant::Ref(a));
        j.properties.insert(ustr("Part1"), Variant::Ref(b));
        j.properties.insert(ustr("State"), Variant::Int32(1));
        // A template (State = 1): no offset stored yet, nothing to read.
        assert!(weld_offset(&doc, w).is_none(), "a State=1 template holds nothing");
        // What the activation stores: Part0⁻¹ · Part1, two studs up, State = 3.
        let live = weld_live_offset(&doc, w).expect("both parts are live");
        assert!((live.pos - Vec3::new(0.0, 2.0, 0.0)).length() < 1e-5, "{:?}", live.pos);
        {
            let j = doc.dom.get_by_ref_mut(w).unwrap();
            j.properties.insert(ustr("State"), Variant::Int32(3));
            j.properties.insert(ustr("CFrame0"), Variant::CFrame(live.to_cframe()));
        }
        let stored = weld_offset(&doc, w).expect("an activated weld holds its offset");
        assert!((stored.pos - Vec3::new(0.0, 2.0, 0.0)).length() < 1e-5, "{:?}", stored.pos);
        // A `CFrame1` beside it is not part of the hold (the wire may carry
        // one for the other side; the client's hold is the Weld-equivalent).
        doc.dom.get_by_ref_mut(w).unwrap().properties.insert(ustr("CFrame1"), Variant::CFrame(
            rbx_dom_weak::types::CFrame::new(
                rbx_dom_weak::types::Vector3::new(-3.0, 0.0, 1.0),
                rbx_dom_weak::types::Matrix3::identity(),
            )));
        let again = weld_offset(&doc, w).expect("the offset is still there");
        assert!((again.pos - Vec3::new(0.0, 2.0, 0.0)).length() < 1e-5, "{:?}", again.pos);
    }
}

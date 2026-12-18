//! Humanoid characters: R6 and R15 rigs with the documented joint and
//! attachment names (Motor6D + RigAttachments + HumanoidRootPart), posing
//! through Motor6D C0/C1/Transform, accessories attached by matching
//! attachment names, and a simple procedural walk / idle / jump animation.
//!
//! The default body is rustudio's own blocky design made of plain parts;
//! sizes and joint positions are estimates (see docs/MECHANICS.md).

use std::collections::HashMap;

use glam::{Mat3, Vec3};
use rbx_dom_weak::types::{CFrame, Color3uint8, Enum, Ref, Variant, Vector3};
use rbx_dom_weak::{ustr, InstanceBuilder};

use rustudio_core::body::{joint_frames, limb_of, Limb};
use rustudio_core::doc::{self, Document};
use crate::ltypes::{cf_inv, cf_mul};
use rustudio_core::math::Xform;
use rustudio_core::mech;
use rustudio_render::scene::{f32_of, vec3_of};

pub use rustudio_core::rig_type::RigType;

/// Whether a character part collides on Studio's spawned character.
pub fn studio_collides(name: &str, rig: RigType) -> bool {
    match rig {
        RigType::R15 => matches!(name, "HumanoidRootPart" | "UpperTorso" | "LowerTorso" | "Head"),
        RigType::R6 => matches!(name, "Torso" | "Head"),
    }
}

/// Whether `name` is a part of Studio's R15 or R6 rig (a custom rig's other
/// parts keep the collisions they were saved with).
pub fn is_standard_part(name: &str) -> bool {
    R15_PARTS.iter().chain(R6_PARTS).any(|p| p.name == name)
}

/// Body colours (Roblox BodyColors), as RGB.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BodyColors {
    pub head: [u8; 3],
    pub torso: [u8; 3],
    pub left_arm: [u8; 3],
    pub right_arm: [u8; 3],
    pub left_leg: [u8; 3],
    pub right_leg: [u8; 3],
}

/// A body colour as the Color3 BodyColors' *Color3 properties hold.
fn body_color3(c: [u8; 3]) -> rbx_dom_weak::types::Color3 {
    rbx_dom_weak::types::Color3::new(c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0)
}

impl Default for BodyColors {
    fn default() -> Self {
        let skin = mech::CHARACTER_SKIN;
        BodyColors {
            head: skin,
            torso: mech::CHARACTER_SHIRT,
            left_arm: skin,
            right_arm: skin,
            left_leg: mech::CHARACTER_PANTS,
            right_leg: mech::CHARACTER_PANTS,
        }
    }
}

/// R15 body scales (HumanoidDescription / avatar scales).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scales {
    pub height: f32,
    pub width: f32,
    pub depth: f32,
    pub head: f32,
    /// BodyTypeScale / ProportionScale: how far Classic parts go toward the
    /// ProportionsNormal / ProportionsSlender shapes.
    pub body_type: f32,
    pub proportion: f32,
}

impl Default for Scales {
    /// A default HumanoidDescription's (Studio's own Play character when no
    /// avatar is loaded): BodyTypeScale 0.3, ProportionScale 1.
    fn default() -> Self {
        Scales {
            height: 1.0,
            width: 1.0,
            depth: 1.0,
            head: 1.0,
            body_type: 0.3,
            proportion: 1.0,
        }
    }
}

/// Which R15 body-type proportion row a part takes.
pub(crate) fn part_kind(name: &str) -> Option<usize> {
    Some(match name {
        "UpperTorso" => 0,
        "LowerTorso" => 1,
        "Head" => 2,
        "LeftUpperArm" | "LeftLowerArm" | "RightUpperArm" | "RightLowerArm" => 3,
        "LeftHand" | "RightHand" => 4,
        "LeftUpperLeg" | "RightUpperLeg" => 5,
        "LeftLowerLeg" | "RightLowerLeg" => 6,
        "LeftFoot" | "RightFoot" => 7,
        _ => return None,
    })
}

/// Studio's R15 body-type factors relative to Classic (measured,
/// domains/avatar_apply.luau): BodyType 1 with Proportion 0
/// (ProportionsNormal) and with Proportion 1 (ProportionsSlender).
pub(crate) const PROPORTIONS_NORMAL: [[f32; 3]; 8] = [
    [1.033, 1.309, 1.14],
    [1.033, 1.309, 1.14],
    [0.942, 0.942, 0.942],
    [1.129, 1.342, 1.132],
    [1.066, 1.174, 1.231],
    [1.023, 1.506, 1.023],
    [1.023, 1.506, 1.023],
    [1.079, 1.267, 1.129],
];
pub(crate) const PROPORTIONS_SLENDER: [[f32; 3]; 8] = [
    [0.905346, 1.204232, 1.013333],
    [0.985687, 1.004605, 1.013333],
    [0.896289, 0.942, 0.896289],
    [1.003556, 1.207921, 1.006222],
    [0.947556, 1.174, 1.094222],
    [0.976145, 1.40093, 0.909333],
    [0.976145, 1.300518, 0.909333],
    [1.02958, 1.133274, 1.003556],
];

/// The proportions a body type / proportion pair asks of a part, relative
/// to Classic: lerp(1, lerp(Normal, Slender, proportion), body_type).
pub(crate) fn proportion_target(name: &str, proportion: f32, body_type: f32) -> Vec3 {
    let Some(k) = part_kind(name) else { return Vec3::ONE };
    let n = Vec3::from(PROPORTIONS_NORMAL[k]);
    let sl = Vec3::from(PROPORTIONS_SLENDER[k]);
    Vec3::ONE.lerp(n.lerp(sl, proportion), body_type)
}


/// A body part of the default rig: name, size, centre (relative to the
/// HumanoidRootPart centre), colour slot.
struct PartSpec {
    name: &'static str,
    size: [f32; 3],
    center: [f32; 3],
    limb: Limb,
}

/// A Motor6D: name, Part0, Part1, joint position (relative to the root).
struct JointSpec {
    name: &'static str,
    part0: &'static str,
    part1: &'static str,
    at: [f32; 3],
    /// R15 RigAttachment base name (e.g. "LeftShoulder"); None for R6.
    rig_attachment: Option<&'static str>,
}

const R15_PARTS: &[PartSpec] = &[
    PartSpec {
        name: "HumanoidRootPart",
        size: [2.0, 2.0, 1.0],
        center: [0.0, 0.0, 0.0],
        limb: Limb::Root,
    },
    PartSpec {
        name: "LowerTorso",
        size: [2.0, 0.4, 1.0],
        center: [0.0, -0.2, 0.0],
        limb: Limb::Torso,
    },
    PartSpec {
        name: "UpperTorso",
        size: [2.0, 1.6, 1.0],
        center: [0.0, 0.8, 0.0],
        limb: Limb::Torso,
    },
    PartSpec {
        name: "Head",
        size: [1.2, 1.2, 1.2],
        center: [0.0, 2.2, 0.0],
        limb: Limb::Head,
    },
    PartSpec {
        name: "LeftUpperArm",
        size: [1.0, 1.0, 1.0],
        center: [-1.5, 1.1, 0.0],
        limb: Limb::LeftArm,
    },
    PartSpec {
        name: "LeftLowerArm",
        size: [1.0, 0.95, 1.0],
        center: [-1.5, 0.125, 0.0],
        limb: Limb::LeftArm,
    },
    PartSpec {
        name: "LeftHand",
        size: [1.0, 0.3, 1.0],
        center: [-1.5, -0.5, 0.0],
        limb: Limb::LeftArm,
    },
    PartSpec {
        name: "RightUpperArm",
        size: [1.0, 1.0, 1.0],
        center: [1.5, 1.1, 0.0],
        limb: Limb::RightArm,
    },
    PartSpec {
        name: "RightLowerArm",
        size: [1.0, 0.95, 1.0],
        center: [1.5, 0.125, 0.0],
        limb: Limb::RightArm,
    },
    PartSpec {
        name: "RightHand",
        size: [1.0, 0.3, 1.0],
        center: [1.5, -0.5, 0.0],
        limb: Limb::RightArm,
    },
    PartSpec {
        name: "LeftUpperLeg",
        size: [1.0, 1.15, 1.0],
        center: [-0.5, -0.975, 0.0],
        limb: Limb::LeftLeg,
    },
    PartSpec {
        name: "LeftLowerLeg",
        size: [1.0, 1.15, 1.0],
        center: [-0.5, -2.125, 0.0],
        limb: Limb::LeftLeg,
    },
    PartSpec {
        name: "LeftFoot",
        size: [1.0, 0.3, 1.0],
        center: [-0.5, -2.85, 0.0],
        limb: Limb::LeftLeg,
    },
    PartSpec {
        name: "RightUpperLeg",
        size: [1.0, 1.15, 1.0],
        center: [0.5, -0.975, 0.0],
        limb: Limb::RightLeg,
    },
    PartSpec {
        name: "RightLowerLeg",
        size: [1.0, 1.15, 1.0],
        center: [0.5, -2.125, 0.0],
        limb: Limb::RightLeg,
    },
    PartSpec {
        name: "RightFoot",
        size: [1.0, 0.3, 1.0],
        center: [0.5, -2.85, 0.0],
        limb: Limb::RightLeg,
    },
];

const R15_JOINTS: &[JointSpec] = &[
    JointSpec {
        name: "Root",
        part0: "HumanoidRootPart",
        part1: "LowerTorso",
        at: [0.0, -0.2, 0.0],
        rig_attachment: Some("Root"),
    },
    JointSpec {
        name: "Waist",
        part0: "LowerTorso",
        part1: "UpperTorso",
        at: [0.0, 0.0, 0.0],
        rig_attachment: Some("Waist"),
    },
    JointSpec {
        name: "Neck",
        part0: "UpperTorso",
        part1: "Head",
        at: [0.0, 1.6, 0.0],
        rig_attachment: Some("Neck"),
    },
    JointSpec {
        name: "LeftShoulder",
        part0: "UpperTorso",
        part1: "LeftUpperArm",
        at: [-1.5, 1.4, 0.0],
        rig_attachment: Some("LeftShoulder"),
    },
    JointSpec {
        name: "LeftElbow",
        part0: "LeftUpperArm",
        part1: "LeftLowerArm",
        at: [-1.5, 0.6, 0.0],
        rig_attachment: Some("LeftElbow"),
    },
    JointSpec {
        name: "LeftWrist",
        part0: "LeftLowerArm",
        part1: "LeftHand",
        at: [-1.5, -0.35, 0.0],
        rig_attachment: Some("LeftWrist"),
    },
    JointSpec {
        name: "RightShoulder",
        part0: "UpperTorso",
        part1: "RightUpperArm",
        at: [1.5, 1.4, 0.0],
        rig_attachment: Some("RightShoulder"),
    },
    JointSpec {
        name: "RightElbow",
        part0: "RightUpperArm",
        part1: "RightLowerArm",
        at: [1.5, 0.6, 0.0],
        rig_attachment: Some("RightElbow"),
    },
    JointSpec {
        name: "RightWrist",
        part0: "RightLowerArm",
        part1: "RightHand",
        at: [1.5, -0.35, 0.0],
        rig_attachment: Some("RightWrist"),
    },
    JointSpec {
        name: "LeftHip",
        part0: "LowerTorso",
        part1: "LeftUpperLeg",
        at: [-0.5, -0.4, 0.0],
        rig_attachment: Some("LeftHip"),
    },
    JointSpec {
        name: "LeftKnee",
        part0: "LeftUpperLeg",
        part1: "LeftLowerLeg",
        at: [-0.5, -1.55, 0.0],
        rig_attachment: Some("LeftKnee"),
    },
    JointSpec {
        name: "LeftAnkle",
        part0: "LeftLowerLeg",
        part1: "LeftFoot",
        at: [-0.5, -2.7, 0.0],
        rig_attachment: Some("LeftAnkle"),
    },
    JointSpec {
        name: "RightHip",
        part0: "LowerTorso",
        part1: "RightUpperLeg",
        at: [0.5, -0.4, 0.0],
        rig_attachment: Some("RightHip"),
    },
    JointSpec {
        name: "RightKnee",
        part0: "RightUpperLeg",
        part1: "RightLowerLeg",
        at: [0.5, -1.55, 0.0],
        rig_attachment: Some("RightKnee"),
    },
    JointSpec {
        name: "RightAnkle",
        part0: "RightLowerLeg",
        part1: "RightFoot",
        at: [0.5, -2.7, 0.0],
        rig_attachment: Some("RightAnkle"),
    },
];

const R6_PARTS: &[PartSpec] = &[
    PartSpec {
        name: "HumanoidRootPart",
        size: [2.0, 2.0, 1.0],
        center: [0.0, 0.0, 0.0],
        limb: Limb::Root,
    },
    PartSpec {
        name: "Torso",
        size: [2.0, 2.0, 1.0],
        center: [0.0, 0.0, 0.0],
        limb: Limb::Torso,
    },
    PartSpec {
        name: "Head",
        size: [1.2, 1.2, 1.2],
        center: [0.0, 1.6, 0.0],
        limb: Limb::Head,
    },
    PartSpec {
        name: "Left Arm",
        size: [1.0, 2.0, 1.0],
        center: [-1.5, 0.0, 0.0],
        limb: Limb::LeftArm,
    },
    PartSpec {
        name: "Right Arm",
        size: [1.0, 2.0, 1.0],
        center: [1.5, 0.0, 0.0],
        limb: Limb::RightArm,
    },
    PartSpec {
        name: "Left Leg",
        size: [1.0, 2.0, 1.0],
        center: [-0.5, -2.0, 0.0],
        limb: Limb::LeftLeg,
    },
    PartSpec {
        name: "Right Leg",
        size: [1.0, 2.0, 1.0],
        center: [0.5, -2.0, 0.0],
        limb: Limb::RightLeg,
    },
];

const R6_JOINTS: &[JointSpec] = &[
    JointSpec {
        name: "RootJoint",
        part0: "HumanoidRootPart",
        part1: "Torso",
        at: [0.0, 0.0, 0.0],
        rig_attachment: None,
    },
    JointSpec {
        name: "Neck",
        part0: "Torso",
        part1: "Head",
        at: [0.0, 1.0, 0.0],
        rig_attachment: None,
    },
    JointSpec {
        name: "Left Shoulder",
        part0: "Torso",
        part1: "Left Arm",
        at: [-1.5, 0.5, 0.0],
        rig_attachment: None,
    },
    JointSpec {
        name: "Right Shoulder",
        part0: "Torso",
        part1: "Right Arm",
        at: [1.5, 0.5, 0.0],
        rig_attachment: None,
    },
    JointSpec {
        name: "Left Hip",
        part0: "Torso",
        part1: "Left Leg",
        at: [-0.5, -1.0, 0.0],
        rig_attachment: None,
    },
    JointSpec {
        name: "Right Hip",
        part0: "Torso",
        part1: "Right Leg",
        at: [0.5, -1.0, 0.0],
        rig_attachment: None,
    },
];

/// Accessory attachments (documented names) on the default body: (part, name, offset from the part centre).
const ACCESSORY_ATTACHMENTS: &[(&str, &str, [f32; 3])] = &[
    ("Head", "HatAttachment", [0.0, 0.6, 0.0]),
    ("Head", "HairAttachment", [0.0, 0.6, 0.0]),
    ("Head", "FaceFrontAttachment", [0.0, 0.0, -0.6]),
    ("Head", "FaceCenterAttachment", [0.0, 0.0, 0.0]),
    ("UpperTorso", "NeckAttachment", [0.0, 0.8, 0.0]),
    ("UpperTorso", "BodyFrontAttachment", [0.0, 0.2, -0.5]),
    ("UpperTorso", "BodyBackAttachment", [0.0, 0.2, 0.5]),
    ("UpperTorso", "LeftCollarAttachment", [-1.0, 0.8, 0.0]),
    ("UpperTorso", "RightCollarAttachment", [1.0, 0.8, 0.0]),
    ("LowerTorso", "WaistFrontAttachment", [0.0, 0.0, -0.5]),
    ("LowerTorso", "WaistBackAttachment", [0.0, 0.0, 0.5]),
    ("LowerTorso", "WaistCenterAttachment", [0.0, 0.0, 0.0]),
    ("LeftUpperArm", "LeftShoulderAttachment", [0.0, 0.5, 0.0]),
    ("RightUpperArm", "RightShoulderAttachment", [0.0, 0.5, 0.0]),
    ("LeftHand", "LeftGripAttachment", [0.0, -0.15, 0.0]),
    ("RightHand", "RightGripAttachment", [0.0, -0.15, 0.0]),
    ("LeftFoot", "LeftFootAttachment", [0.0, -0.15, 0.0]),
    ("RightFoot", "RightFootAttachment", [0.0, -0.15, 0.0]),
    ("HumanoidRootPart", "RootAttachment", [0.0, 0.0, 0.0]),
    // R6 equivalents
    ("Torso", "NeckAttachment", [0.0, 1.0, 0.0]),
    ("Torso", "BodyFrontAttachment", [0.0, 0.0, -0.5]),
    ("Torso", "BodyBackAttachment", [0.0, 0.0, 0.5]),
    ("Torso", "WaistFrontAttachment", [0.0, -1.0, -0.5]),
    ("Torso", "WaistBackAttachment", [0.0, -1.0, 0.5]),
    ("Left Arm", "LeftShoulderAttachment", [0.0, 1.0, 0.0]),
    ("Right Arm", "RightShoulderAttachment", [0.0, 1.0, 0.0]),
    ("Left Arm", "LeftGripAttachment", [0.0, -1.0, 0.0]),
    ("Right Arm", "RightGripAttachment", [0.0, -1.0, 0.0]),
];

fn v3(a: [f32; 3]) -> Vec3 {
    Vec3::from(a)
}

fn rv(v: Vec3) -> Vector3 {
    Vector3::new(v.x, v.y, v.z)
}

fn cf_at(p: Vec3) -> CFrame {
    Xform {
        pos: p,
        rot: Mat3::IDENTITY,
    }
    .to_cframe()
}

/// Scales a vector in character space (R15 scaling; the head uses its own scale).
pub(crate) fn scale_vec(v: Vec3, s: &Scales, head: bool) -> Vec3 {
    if head {
        v * s.head
    } else {
        Vec3::new(v.x * s.width, v.y * s.height, v.z * s.depth)
    }
}

/// Builds the default blocky character Model (HumanoidRootPart, body parts,
/// Motor6Ds, RigAttachments, accessory attachments, Humanoid, BodyColors).
/// `humanoid` carries WalkSpeed / jump settings taken from StarterPlayer.
pub fn build_default(
    name: &str,
    rig: RigType,
    colors: &BodyColors,
    scales: &Scales,
    humanoid: InstanceBuilder,
) -> InstanceBuilder {
    let (parts, joints) = match rig {
        RigType::R6 => (R6_PARTS, R6_JOINTS),
        RigType::R15 => (R15_PARTS, R15_JOINTS),
    };
    let s = if rig == RigType::R15 {
        *scales
    } else {
        Scales::default()
    };
    let head_part = |n: &str| n == "Head";
    // Joint positions scale with the parts they join; the neck sits at the torso top.
    let joint_pos = |j: &JointSpec| -> Vec3 { scale_vec(v3(j.at), &s, false) };
    let refs: HashMap<&str, Ref> = parts.iter().map(|p| (p.name, rbx_dom_weak::new_ref())).collect();
    let mut builders: HashMap<&str, InstanceBuilder> = HashMap::new();
    for p in parts {
        let color = match p.limb {
            Limb::Head => colors.head,
            Limb::Torso | Limb::Root => colors.torso,
            Limb::LeftArm => colors.left_arm,
            Limb::RightArm => colors.right_arm,
            Limb::LeftLeg => colors.left_leg,
            Limb::RightLeg => colors.right_leg,
        };
        let size = scale_vec(v3(p.size), &s, head_part(p.name));
        let center = if head_part(p.name) && rig == RigType::R15 {
            // The head rests on the neck whatever its scale.
            let neck = scale_vec(Vec3::new(0.0, 1.6, 0.0), &s, false);
            neck + Vec3::Y * size.y * 0.5
        } else {
            scale_vec(v3(p.center), &s, false)
        };
        let mut b = InstanceBuilder::new("Part")
            .with_referent(refs[p.name])
            .with_name(p.name)
            .with_property("Anchored", false)
            .with_property("CanCollide", false)
            .with_property("Size", rv(size))
            .with_property("CFrame", cf_at(center))
            .with_property("Color", Color3uint8::new(color[0], color[1], color[2]))
            .with_property("Material", Enum::from_u32(272))
            // Smooth like an avatar's parts (a bare Part's are a Studs top
            // and an Inlet bottom: doc::constructor_default).
            .with_property("TopSurface", Enum::from_u32(0))
            .with_property("BottomSurface", Enum::from_u32(0));
        if p.limb == Limb::Root {
            b.add_property("Transparency", 1.0f32);
        }
        if p.name == "Head" {
            b.add_property("Shape", Enum::from_u32(0));
        }
        for (part, att, off) in ACCESSORY_ATTACHMENTS {
            if *part == p.name {
                let off = scale_vec(v3(*off), &s, head_part(p.name));
                b.add_child(
                    InstanceBuilder::new("Attachment")
                        .with_name(*att)
                        .with_property("CFrame", cf_at(off)),
                );
            }
        }
        builders.insert(p.name, b);
    }
    let center_of = |name: &str| -> Vec3 {
        parts
            .iter()
            .find(|p| p.name == name)
            .map(|p| {
                if head_part(name) && rig == RigType::R15 {
                    scale_vec(Vec3::new(0.0, 1.6, 0.0), &s, false)
                        + Vec3::Y * scale_vec(v3(p.size), &s, true).y * 0.5
                } else {
                    scale_vec(v3(p.center), &s, false)
                }
            })
            .unwrap_or(Vec3::ZERO)
    };
    for j in joints {
        let at = joint_pos(j);
        let c0 = at - center_of(j.part0);
        let c1 = at - center_of(j.part1);
        if let Some(base) = j.rig_attachment {
            let att = format!("{base}RigAttachment");
            if let Some(b) = builders.get_mut(j.part0) {
                b.add_child(
                    InstanceBuilder::new("Attachment")
                        .with_name(att.clone())
                        .with_property("CFrame", cf_at(c0)),
                );
            }
            if let Some(b) = builders.get_mut(j.part1) {
                b.add_child(
                    InstanceBuilder::new("Attachment")
                        .with_name(att)
                        .with_property("CFrame", cf_at(c1)),
                );
            }
        }
        let motor = InstanceBuilder::new("Motor6D")
            .with_name(j.name)
            .with_property("Part0", Variant::Ref(refs[j.part0]))
            .with_property("Part1", Variant::Ref(refs[j.part1]))
            .with_property("C0", cf_at(c0))
            .with_property("C1", cf_at(c1));
        // R15 motors live in Part1; R6 motors in the Torso (RootJoint in the root part).
        let host = match rig {
            RigType::R15 => j.part1,
            RigType::R6 if j.name == "RootJoint" => "HumanoidRootPart",
            RigType::R6 => "Torso",
        };
        if let Some(b) = builders.get_mut(host) {
            b.add_child(motor);
        }
    }
    let hip_height = match rig {
        RigType::R6 => 0.0,
        RigType::R15 => mech::R15_HIP_HEIGHT * s.height,
    };
    let rig_type = match rig {
        RigType::R6 => 0,
        RigType::R15 => 1,
    };
    let humanoid = humanoid
        .with_property("HipHeight", hip_height)
        .with_property("RigType", Enum::from_u32(rig_type));
    // (BodyColors' *Color3 are Color3 in the file format — a Color3uint8
    // here fails the save: "Expected BodyColors.HeadColor3 to be of type
    // Color3, but it was of type Color3uint8".)
    let body_colors = InstanceBuilder::new("BodyColors")
        .with_name("Body Colors")
        .with_property("HeadColor3", body_color3(colors.head))
        .with_property("TorsoColor3", body_color3(colors.torso))
        .with_property("LeftArmColor3", body_color3(colors.left_arm))
        .with_property("RightArmColor3", body_color3(colors.right_arm))
        .with_property("LeftLegColor3", body_color3(colors.left_leg))
        .with_property("RightLegColor3", body_color3(colors.right_leg));
    let mut model = InstanceBuilder::new("Model")
        .with_name(name)
        .with_property("PrimaryPart", Variant::Ref(refs["HumanoidRootPart"]))
        .with_child(humanoid)
        .with_child(body_colors);
    for p in parts {
        if let Some(b) = builders.remove(p.name) {
            model.add_child(b);
        }
    }
    model
}

/// Roblox's classic R6 joints (the Humanoid builds them on character.rbxm's
/// loose parts): name, Part0, Part1, C0, C1 as CFrame components (x, y, z,
/// R00..R22). The rotated frames are what R6 animations are authored in.
const R6_CLASSIC_JOINTS: &[(&str, &str, &str, [f32; 12], [f32; 12])] = &[
    (
        "RootJoint",
        "HumanoidRootPart",
        "Torso",
        [0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0],
    ),
    (
        "Neck",
        "Torso",
        "Head",
        [0.0, 1.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0],
        [0.0, -0.5, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0],
    ),
    (
        "Right Shoulder",
        "Torso",
        "Right Arm",
        [1.0, 0.5, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, -1.0, 0.0, 0.0],
        [-0.5, 0.5, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, -1.0, 0.0, 0.0],
    ),
    (
        "Left Shoulder",
        "Torso",
        "Left Arm",
        [-1.0, 0.5, 0.0, 0.0, 0.0, -1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0],
        [0.5, 0.5, 0.0, 0.0, 0.0, -1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0],
    ),
    (
        "Right Hip",
        "Torso",
        "Right Leg",
        [1.0, -1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, -1.0, 0.0, 0.0],
        [0.5, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, -1.0, 0.0, 0.0],
    ),
    (
        "Left Hip",
        "Torso",
        "Left Leg",
        [
            -1.0, -1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0,
        ],
        [-0.5, 1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0],
    ),
];

fn cframe12(c: [f32; 12]) -> CFrame {
    use rbx_dom_weak::types::Matrix3;
    CFrame::new(
        Vector3::new(c[0], c[1], c[2]),
        Matrix3::new(
            Vector3::new(c[3], c[4], c[5]),
            Vector3::new(c[6], c[7], c[8]),
            Vector3::new(c[9], c[10], c[11]),
        ),
    )
}

/// The Studio install's default character file for a rig type
/// (content/avatar, read only).
pub fn studio_character_file(rig: RigType) -> Option<std::path::PathBuf> {
    let dir = rustudio_core::default_scripts::studio_dir()?.join("content/avatar");
    let p = match rig {
        RigType::R15 => dir.join("characterR15DynamicHeadV2.rbxm"),
        RigType::R6 => dir.join("character.rbxm"),
    };
    p.exists().then_some(p)
}

fn dom_child(dom: &rbx_dom_weak::WeakDom, parent: Ref, name: &str) -> Option<Ref> {
    dom.get_by_ref(parent)?
        .children()
        .iter()
        .copied()
        .find(|c| dom.get_by_ref(*c).is_some_and(|i| i.name == name))
}

fn dom_class_child(dom: &rbx_dom_weak::WeakDom, parent: Ref, class: &str) -> Option<Ref> {
    dom.get_by_ref(parent)?
        .children()
        .iter()
        .copied()
        .find(|c| dom.get_by_ref(*c).is_some_and(|i| i.class == class))
}

fn set(dom: &mut rbx_dom_weak::WeakDom, r: Ref, key: &str, v: impl Into<Variant>) {
    if let Some(i) = dom.get_by_ref_mut(r) {
        i.properties.insert(ustr(key), v.into());
    }
}


/// Inserts a character Model under `parent`: Roblox's own default body from
/// the Studio install when there is one (real body-part meshes, cages,
/// attachments and joints), else rustudio's blocky stand-in. `humanoid`
/// replaces the file's Humanoid (it carries StarterPlayer's settings); the
/// file's HipHeight and RigType are kept.
pub fn insert_character(
    dom: &mut rbx_dom_weak::WeakDom,
    parent: Ref,
    name: &str,
    rig: RigType,
    colors: &BodyColors,
    scales: &Scales,
    humanoid: InstanceBuilder,
) -> Ref {
    match studio_character(dom, parent, name, rig, colors, scales, humanoid) {
        Ok(m) => m,
        Err(humanoid) => dom.insert(parent, build_default(name, rig, colors, scales, humanoid)),
    }
}

/// Reads a model file from the Studio install and moves its first Model (or
/// MeshPart) under `parent`.
fn take_from_file(
    path: &std::path::Path,
    dom: &mut rbx_dom_weak::WeakDom,
    parent: Ref,
    class: &str,
) -> Option<Ref> {
    let bytes = std::fs::read(path).ok()?;
    let mut file = Document::decode(&bytes).ok()?;
    let root = file.root_ref();
    let top = dom_class_child(&file, root, class)?;
    // A model made for a script starts without a parent; rbx_dom_weak only
    // moves into an instance, so it waits in a parentless holder.
    let parent = if parent.is_some() {
        parent
    } else {
        dom.insert(
            Ref::none(),
            InstanceBuilder::new("Folder").with_name("CharacterHolder"),
        )
    };
    file.transfer(top, dom, parent);
    Some(top)
}

fn studio_character(
    dom: &mut rbx_dom_weak::WeakDom,
    parent: Ref,
    name: &str,
    rig: RigType,
    colors: &BodyColors,
    scales: &Scales,
    humanoid: InstanceBuilder,
) -> Result<Ref, InstanceBuilder> {
    let Some(path) = studio_character_file(rig) else {
        return Err(humanoid);
    };
    let Some(m) = take_from_file(&path, dom, parent, "Model") else {
        return Err(humanoid);
    };
    if let Some(i) = dom.get_by_ref_mut(m) {
        i.name = name.to_string();
    }
    let Some(root) = dom_child(dom, m, "HumanoidRootPart") else {
        dom.destroy(m);
        return Err(humanoid);
    };
    set(dom, m, "PrimaryPart", Variant::Ref(root));
    // The file's Humanoid gives way to ours (with its HipHeight / RigType).
    let old_h = dom_class_child(dom, m, "Humanoid");
    let hip = old_h
        .and_then(
            |h| match dom.get_by_ref(h)?.properties.get(&ustr("HipHeight")) {
                Some(Variant::Float32(v)) => Some(*v),
                _ => None,
            },
        )
        .unwrap_or(match rig {
            RigType::R6 => 0.0,
            RigType::R15 => mech::R15_HIP_HEIGHT,
        });
    if let Some(h) = old_h {
        dom.destroy(h);
    }
    let rig_type = match rig {
        RigType::R6 => 0,
        RigType::R15 => 1,
    };
    let s = if rig == RigType::R15 {
        *scales
    } else {
        Scales::default()
    };
    dom.insert(
        m,
        humanoid
            .with_property("HipHeight", hip * s.height)
            .with_property("RigType", Enum::from_u32(rig_type)),
    );
    match rig {
        RigType::R15 => {
            // The V2 head's mesh (and cage) are served only to signed-in
            // accounts: kept when the session (or the cache) can supply
            // them; otherwise Studio's defaultDynamicHead (public mesh and
            // face texture) takes its place on the same neck.
            let head_file = path.with_file_name("defaultDynamicHead.rbxm");
            let head_mesh = dom_child(dom, m, "Head")
                .and_then(
                    |h| match dom.get_by_ref(h)?.properties.get(&ustr("MeshContent")) {
                        Some(Variant::Content(c)) => c.as_uri().map(str::to_string),
                        _ => None,
                    },
                )
                .and_then(|s| rustudio_core::assets::asset_ref(&s));
            let keep_v2 = head_mesh.is_some_and(|a| rustudio_core::assets::reachable(a.id));
            if let Some(old) = dom_child(dom, m, "Head").filter(|_| !keep_v2) {
                if let Some(new) = take_from_file(&head_file, dom, m, "MeshPart") {
                    if let Some(neck) = dom_child(dom, old, "Neck") {
                        dom.transfer_within(neck, new);
                        set(dom, neck, "Part1", Variant::Ref(new));
                    }
                    let cf = dom
                        .get_by_ref(old)
                        .and_then(|i| i.properties.get(&ustr("CFrame")).cloned());
                    if let Some(cf) = cf {
                        set(dom, new, "CFrame", cf);
                    }
                    dom.destroy(old);
                }
            }
            apply_r15_scales(dom, m, &s);
        }
        RigType::R6 => {
            for (jn, p0, p1, c0, c1) in R6_CLASSIC_JOINTS {
                let (Some(a), Some(b)) = (dom_child(dom, m, p0), dom_child(dom, m, p1)) else {
                    continue;
                };
                let host = if *jn == "RootJoint" {
                    a
                } else {
                    dom_child(dom, m, "Torso").unwrap_or(a)
                };
                dom.insert(
                    host,
                    InstanceBuilder::new("Motor6D")
                        .with_name(*jn)
                        .with_property("Part0", Variant::Ref(a))
                        .with_property("Part1", Variant::Ref(b))
                        .with_property("C0", cframe12(*c0))
                        .with_property("C1", cframe12(*c1))
                        .with_property("MaxVelocity", 0.1f32),
                );
            }
        }
    }
    // Body colours, and no part collisions of their own (the Humanoid's
    // capsule walks the character).
    let parts: Vec<Ref> = dom
        .get_by_ref(m)
        .map(|i| i.children().to_vec())
        .unwrap_or_default();
    for p in parts {
        let Some(i) = dom.get_by_ref(p) else { continue };
        if !matches!(i.class.as_str(), "Part" | "MeshPart") {
            continue;
        }
        let limb = limb_of(&i.name);
        set(dom, p, "CanCollide", false);
        set(dom, p, "Anchored", false);
        if let Some(l) = limb {
            let c = match l {
                Limb::Head => colors.head,
                Limb::Torso | Limb::Root => colors.torso,
                Limb::LeftArm => colors.left_arm,
                Limb::RightArm => colors.right_arm,
                Limb::LeftLeg => colors.left_leg,
                Limb::RightLeg => colors.right_leg,
            };
            set(dom, p, "Color", Color3uint8::new(c[0], c[1], c[2]));
        }
    }
    dom.insert(
        m,
        InstanceBuilder::new("BodyColors")
            .with_name("Body Colors")
            .with_property("HeadColor3", body_color3(colors.head))
            .with_property("TorsoColor3", body_color3(colors.torso))
            .with_property("LeftArmColor3", body_color3(colors.left_arm))
            .with_property("RightArmColor3", body_color3(colors.right_arm))
            .with_property("LeftLegColor3", body_color3(colors.left_leg))
            .with_property("RightLegColor3", body_color3(colors.right_leg)),
    );
    Ok(m)
}

/// R15 body scaling the way the avatar scale values work on Classic parts:
/// every part's OriginalSize and every attachment's OriginalPosition (both
/// kept in the file) times the body type's proportions for that part
/// (`proportion_target`) and (width, height, depth) — the head by its own
/// scale — and each Motor6D re-seated on its two RigAttachments. With a
/// default HumanoidDescription (BodyTypeScale 0.3, ProportionScale 1) this
/// gives Studio's own Play character's sizes (mech::R15_DEFAULT_PART_SIZES);
/// an avatar with BodyTypeScale 0 keeps the file's sizes.
fn apply_r15_scales(dom: &mut rbx_dom_weak::WeakDom, m: Ref, s: &Scales) {
    let v3_of = |dom: &rbx_dom_weak::WeakDom, r: Ref, k: &str| match dom
        .get_by_ref(r)
        .and_then(|i| i.properties.get(&ustr(k)))
    {
        Some(Variant::Vector3(v)) => Some(Vec3::new(v.x, v.y, v.z)),
        _ => None,
    };
    let parts: Vec<Ref> = dom
        .get_by_ref(m)
        .map(|i| i.children().to_vec())
        .unwrap_or_default();
    let unit_hwd = s.height == 1.0 && s.width == 1.0 && s.depth == 1.0 && s.head == 1.0;
    for p in &parts {
        let name = dom.get_by_ref(*p).map(|i| i.name.clone()).unwrap_or_default();
        let head = name == "Head";
        let orig = dom_child(dom, *p, "OriginalSize").and_then(|o| v3_of(dom, o, "Value"));
        // A part the body type doesn't shape (the HumanoidRootPart) keeps
        // its file CFrames at unit scales: its RootRigAttachment's
        // OriginalPosition in the body file is stale (-0.35 against the
        // real -1.0).
        if part_kind(&name).is_none() && unit_hwd {
            continue;
        }
        let ratio = proportion_target(&name, s.proportion, s.body_type);
        let scale = |v: Vec3| scale_vec(v * ratio, s, head);
        if let Some(orig) = orig {
            set(dom, *p, "Size", rv(scale(orig)));
        }
        let kids: Vec<Ref> = dom
            .get_by_ref(*p)
            .map(|i| i.children().to_vec())
            .unwrap_or_default();
        for a in kids {
            if dom.get_by_ref(a).is_some_and(|i| i.class == "Attachment") {
                if let Some(orig) =
                    dom_child(dom, a, "OriginalPosition").and_then(|o| v3_of(dom, o, "Value"))
                {
                    set(dom, a, "CFrame", cf_at(scale(orig)));
                }
            }
        }
    }
    reseat_r15_joints(dom, m);
}

/// Re-seats each R15 Motor6D on its two RigAttachments and sets the
/// Humanoid's HipHeight from the legs (after body parts change size).
pub fn reseat_r15_joints(dom: &mut rbx_dom_weak::WeakDom, m: Ref) {
    // The HumanoidRootPart's RootRigAttachment follows the legs' parts
    // (Studio 0.747, CreateHumanoidModelFromDescription: default body
    // -1.0, a 1.05 height -1.05, a package body -0.9541): at (0, y, 0) with
    // y = LowerTorso's RootRigAttachment − its LeftHipRigAttachment − half
    // the root's height, so the soles meet the floor when the root stands
    // HipHeight + half its height above it. A package's parts keep the
    // body file's stale -0.35 otherwise (the avatar stood 0.6 low).
    let y_of = |dom: &rbx_dom_weak::WeakDom, r: Ref, k: &str| match dom.get_by_ref(r)?.properties.get(&ustr(k)) {
        Some(Variant::CFrame(c)) => Some(c.position.y),
        Some(Variant::Vector3(v)) => Some(v.y),
        _ => None,
    };
    let root_att = (|| {
        let root = dom_child(dom, m, "HumanoidRootPart")?;
        let lt = dom_child(dom, m, "LowerTorso")?;
        let att = dom_child(dom, root, "RootRigAttachment")?;
        let y = y_of(dom, dom_child(dom, lt, "RootRigAttachment")?, "CFrame")?
            - y_of(dom, dom_child(dom, lt, "LeftHipRigAttachment")?, "CFrame")?
            - y_of(dom, root, "Size")? * 0.5;
        let Some(Variant::CFrame(cf)) = dom.get_by_ref(att)?.properties.get(&ustr("CFrame")).cloned() else { return None };
        Some((att, rbx_dom_weak::types::CFrame::new(rbx_dom_weak::types::Vector3::new(0.0, y, 0.0), cf.orientation)))
    })();
    if let Some((att, cf)) = root_att {
        set(dom, att, "CFrame", cf);
    }
    let parts: Vec<Ref> = dom
        .get_by_ref(m)
        .map(|i| i.children().to_vec())
        .unwrap_or_default();
    for p in &parts {
        let kids: Vec<Ref> = dom
            .get_by_ref(*p)
            .map(|i| i.children().to_vec())
            .unwrap_or_default();
        for j in kids {
            let Some(i) = dom.get_by_ref(j) else { continue };
            if i.class != "Motor6D" {
                continue;
            }
            let att = format!("{}RigAttachment", i.name);
            let ends = ["Part0", "Part1"].map(|k| match i.properties.get(&ustr(k)) {
                Some(Variant::Ref(r)) => *r,
                _ => Ref::none(),
            });
            for (k, part) in ["C0", "C1"].iter().zip(ends) {
                let cf = dom_child(dom, part, &att)
                    .and_then(|a| dom.get_by_ref(a)?.properties.get(&ustr("CFrame")).cloned());
                if let Some(cf) = cf {
                    set(dom, j, k, cf);
                }
            }
        }
    }
    // HipHeight from the legs, as Roblox's automatic scaling sets it: the
    // left leg's length from its hip attachment down to the sole.
    if let Some(hip) = r15_hip_height(dom, m) {
        if let Some(h) = dom_class_child(dom, m, "Humanoid") {
            set(dom, h, "HipHeight", hip);
        }
    }
}

/// An R15 model's HipHeight: the left leg's length, hip attachment → knee
/// → ankle → sole (Studio 0.747 CreateHumanoidModelFromDescription: 2.1924
/// default body, 1.9670 a package body, 2.1 at HeightScale 1.05, each the
/// left leg exactly). None when a part or attachment is missing.
fn r15_hip_height(dom: &rbx_dom_weak::WeakDom, m: Ref) -> Option<f32> {
    let y_of = |r: Ref, k: &str| match dom.get_by_ref(r)?.properties.get(&ustr(k)) {
        Some(Variant::CFrame(c)) => Some(c.position.y),
        Some(Variant::Vector3(v)) => Some(v.y),
        _ => None,
    };
    let att = |part: &str, name: &str| y_of(dom_child(dom, dom_child(dom, m, part)?, name)?, "CFrame");
    let foot = dom_child(dom, m, "LeftFoot")?;
    Some(
        att("LeftUpperLeg", "LeftHipRigAttachment")? - att("LeftUpperLeg", "LeftKneeRigAttachment")?
            + att("LeftLowerLeg", "LeftKneeRigAttachment")? - att("LeftLowerLeg", "LeftAnkleRigAttachment")?
            + att("LeftFoot", "LeftAnkleRigAttachment")? + y_of(foot, "Size")? * 0.5,
    )
}

/// Distance from the HumanoidRootPart centre down to the floor.
pub fn root_height(doc: &Document, model: Ref) -> f32 {
    let humanoid = doc.character_humanoid(model);
    let root = doc.character_root(model);
    let hip = humanoid
        .and_then(|h| f32_of(doc.prop(h, "HipHeight")))
        .unwrap_or(0.0);
    let half = root
        .and_then(|r| vec3_of(doc.prop(r, "Size")))
        .map(|s| s.y * 0.5)
        .unwrap_or(1.0);
    let r6 = !doc.character_is_r15(model);
    // R6 characters stand on 2-stud legs below a 2-stud torso (plus HipHeight).
    // For custom R6 rigs without Left Leg / Right Leg, only apply the +2.0
    // placeholder leg height when HipHeight <= 0 and either a classic Torso
    // exists or no joints have arrived yet (streaming skeleton).
    if r6 {
        let leg = ["Left Leg", "Right Leg"]
            .iter()
            .filter_map(|n| doc.find_named(model, n))
            .filter_map(|r| vec3_of(doc.prop(r, "Size")))
            .map(|s| s.y)
            .fold(0.0f32, f32::max);
        let leg = if leg > 1e-3 {
            leg
        } else if hip <= 0.0
            && (doc.find_named(model, "Torso").is_some()
                || !doc.dom.descendants_of(model).any(|i| {
                    matches!(
                        i.class.as_str(),
                        "Motor6D" | "Motor" | "Weld" | "ManualWeld" | "WeldConstraint" | "AnimationConstraint"
                    ) && rustudio_core::body::joint_enabled(doc, i.referent())
                }))
        {
            2.0
        } else {
            0.0
        };
        half + leg + hip
    } else {
        hip + half
    }
}

/// One Motor6D in a character.
#[derive(Debug, Clone)]
pub struct Joint {
    /// The Motor6D (or Weld) itself.
    pub motor: Ref,
    #[allow(dead_code)] // (read by tests and when debugging a rig)
    pub name: String,
    pub part0: Ref,
    pub part1: Ref,
    pub c0: Xform,
    pub c1: Xform,
    /// True when the authored joint had `Part1` closer to the root than `Part0`
    /// and we reversed `(part0, part1)` and `(c0, c1)` to solve outward from the
    /// root; `Rig::solve` inverts `Motor6D.Transform` so the relative pose stays
    /// exact (`Part0 = Part1 · C1 · Transform⁻¹ · C0⁻¹`).
    pub flipped: bool,
}

/// Something rigidly attached to a body part (accessory handles).
#[derive(Debug, Clone)]
pub struct Attached {
    pub handle: Ref,
    pub part: Ref,
    pub offset: Xform,
    /// How the offset was decided: 0 the joint the part arrived with, 1 an
    /// accessory joint, 2 an accessory attachment matched by name, 3 the legacy
    /// "a hat sits on the head", 4 a base the simulation carries. Only the
    /// live rig map reads it; a wrong face accessory is a `via` question.
    pub via: u8,
    /// A base the rig does not pose: the part it hangs from is driven from
    /// outside the model (a saw Motor6D'd to the hand from the Workspace, whose
    /// animation and simulation carry it). `solve` leaves these to
    /// `place_loose`, which reads the base's *current* CFrame from the document
    /// instead of the joint chain's rest pose.
    pub loose: bool,
}

/// A character's joint tree, solved from its HumanoidRootPart.
#[derive(Debug, Clone)]
pub struct Rig {
    pub root: Ref,
    pub joints: Vec<Joint>,
    pub attached: Vec<Attached>,
}

/// The frames a legacy accessory (one with no joint and no attachment that
/// matches a body attachment) is welded by: `(C0, C1)` = (the accessory's
/// `AttachmentPoint`, the head's top). The handle goes where a Weld with
/// those frames puts it, `head · C1 · C0⁻¹`, which is what
/// `avatar::weld_accessory` writes and what this module's `Attached` offset
/// must agree with.
pub(crate) fn legacy_accessory_frames(dom: &rbx_dom_weak::WeakDom, head: Ref, acc: Ref) -> (Xform, Xform) {
    let cf = |r: Ref, name: &str| match dom.get_by_ref(r).and_then(|i| i.properties.get(&rbx_dom_weak::ustr(name))) {
        Some(Variant::CFrame(c)) => Xform::from_cframe(c),
        _ => Xform { pos: Vec3::ZERO, rot: Mat3::IDENTITY },
    };
    let half = match dom.get_by_ref(head).and_then(|i| i.properties.get(&rbx_dom_weak::ustr("Size"))) {
        Some(Variant::Vector3(s)) => s.y / 2.0,
        // (a Head with no Size yet: R6's 1.2-tall head, the classic hat
        // height — the size is always there for a real BasePart.)
        _ => 0.6,
    };
    (cf(acc, "AttachmentPoint"), Xform { pos: Vec3::Y * half, rot: Mat3::IDENTITY })
}

fn cf_prop(doc: &Document, r: Ref, name: &str) -> Xform {
    match doc.prop(r, name) {
        Some(Variant::CFrame(cf)) => Xform::from_cframe(&cf),
        _ => Xform {
            pos: Vec3::ZERO,
            rot: Mat3::IDENTITY,
        },
    }
}

/// Rigid joints under `root`, as `(Part0, Part1, Part0⁻¹ · Part1 when the
/// joint says)`. `seen` keeps a joint from being read twice when two parts of
/// the same assembly both hang it.
fn rigid_edge(doc: &Document, j: Ref) -> Option<(Ref, Ref, Option<Xform>)> {
    let class = doc.class_of(j)?;
    if !rustudio_core::body::is_rigid_joint(&class) || !rustudio_core::body::joint_enabled(doc, j) {
        return None;
    }
    let (a, b) = rustudio_core::body::joint_parts(doc, j)?;
    let held = match class.as_str() {
        // An offset-less WeldConstraint is not allowed to invent a pose from
        // frames observed after physics. The pre-step activation pass stores
        // the Weld-equivalent offset before it becomes a rig edge.
        "WeldConstraint" => Some(crate::runtime::weld_offset(doc, j)?),
        "RigidConstraint" => {
            let att = |k: &str| match doc.prop(j, k) {
                Some(Variant::Ref(x)) if x.is_some() => Some(cf_prop(doc, x, "CFrame")),
                _ => None,
            };
            Some(cf_mul(&att("Attachment0")?, &cf_inv(&att("Attachment1")?)))
        }
        _ => {
            let (_, _, c0, c1) = joint_frames(doc, j)?;
            Some(cf_mul(&c0, &cf_inv(&c1)))
        }
    };
    Some((a, b, held))
}

fn rigid_edges_under(
    doc: &Document,
    root: Ref,
    motors: &std::collections::HashSet<Ref>,
    seen: &mut std::collections::HashSet<Ref>,
    out: &mut Vec<(Ref, Ref, Option<Xform>)>,
) {
    // A joint's endpoint, the model that holds it, or the rig's own root can
    // be a ref that has been destroyed since the rig was read (a live update
    // removes the root part first), and `descendants_of` panics on one.
    if !doc.exists(root) {
        return;
    }
    for i in doc.dom.descendants_of(root) {
        let j = i.referent();
        if !seen.insert(j) || motors.contains(&j) || i.class == "AnimationConstraint" {
            continue;
        }
        if let Some(edge) = rigid_edge(doc, j) {
            out.push(edge);
        }
    }
}

/// The `Model` a part belongs to: what a game clones, parents and pivots as
/// one thing. `Ref::none()` when nothing above it is a Model.
fn holder_of(doc: &Document, r: Ref) -> Ref {
    let mut cur = doc.dom.get_by_ref(r).map(|i| i.parent());
    while let Some(p) = cur.filter(|p| p.is_some()) {
        if doc.class_of(p).is_some_and(|k| doc::is_a(&k, "Model")) {
            return p;
        }
        cur = doc.dom.get_by_ref(p).map(|i| i.parent());
    }
    Ref::none()
}

fn is_local_player_character(doc: &Document, model: Ref) -> bool {
    let root = doc.dom.root_ref();
    let players = doc.find_child(root, "Players");
    match players.and_then(|ps| match doc.prop(ps, "LocalPlayer") {
        Some(Variant::Ref(lp)) if doc.exists(lp) => Some(lp),
        _ => None,
    }) {
        Some(lp) => matches!(doc.prop(lp, "Character"), Some(Variant::Ref(c)) if c == model),
        None => players.is_some_and(|ps| {
            doc.dom.get_by_ref(ps).is_some_and(|pinst| {
                pinst.children().iter().any(|&pl| {
                    doc.class_of(pl).is_some_and(|c| c == "Player")
                        && matches!(doc.prop(pl, "Character"), Some(Variant::Ref(c)) if c == model)
                })
            })
        }),
    }
}

fn part_in_tool(doc: &Document, model: Ref, r: Ref) -> bool {
    let mut cur = doc.dom.get_by_ref(r).map(|i| i.parent());
    while let Some(p) = cur.filter(|p| *p != model && p.is_some()) {
        if doc.class_of(p).is_some_and(|k| doc::is_a(&k, "BackpackItem")) {
            return true;
        }
        cur = doc.dom.get_by_ref(p).map(|i| i.parent());
    }
    false
}

impl Rig {
    /// Reads the Motor6Ds of a character, ordered from the root outward,
    /// and attaches accessories by matching attachment names.
    pub fn read(doc: &Document, model: Ref) -> Rig {
        Self::read_with(doc, model, &[])
    }

    /// `read`, plus the rigid joints filed outside the model that a live reader
    /// has met (see `refresh_attached_with`): a game's saw Motor6D'd to the hand
    /// from the Workspace is not under the character model, so the scan below
    /// would never see the joint that carries the rest of it.
    pub fn read_with(doc: &Document, model: Ref, outside: &[Ref]) -> Rig {
        let root = doc.character_root(model).unwrap_or_else(Ref::none);
        // On the local player's character, `tool_pose` reads `RightGrip`'s
        // live `Part0`/`C0`/`C1` every frame. Including `RightGrip` here would
        // snapshot stale `C0`/`C1` into `Rig::joints` and double-write `Handle`
        // each frame (while custom `Motor6D` weapon joints are still kept so
        // `Animator` transforms animate them).
        let skip_local_right_grip = is_local_player_character(doc, model);
        let mut motors: Vec<Joint> = doc
            .dom
            .descendants_of(model)
            .filter(|i| {
                matches!(
                    i.class.as_str(),
                    "Motor6D" | "Motor" | "Weld" | "ManualWeld" | "AnimationConstraint"
                )
            })
            .filter_map(|i| {
                let r = i.referent();
                if !rustudio_core::body::joint_enabled(doc, r) {
                    return None;
                }
                let (part0, part1, c0, c1) = joint_frames(doc, r)?;
                if skip_local_right_grip
                    && i.name == "RightGrip"
                    && doc::is_a(i.class.as_str(), "Weld")
                    && part_in_tool(doc, model, part1)
                {
                    return None;
                }
                Some(Joint { motor: r, name: i.name.clone(), part0, part1, c0, c1, flipped: false })
            })
            .collect();
        // Order outward from `root`. Support custom rigs where a Motor6D/Weld
        // was wired with `Part1` closer to the root than `Part0` by flipping
        // `(part0, part1)` and `(c0, c1)` and marking `flipped = true` so
        // `Rig::solve` inverts `Transform`.
        let mut placed = vec![root];
        let mut ordered = Vec::new();
        while !motors.is_empty() {
            let before = motors.len();
            let mut i = 0;
            while i < motors.len() {
                let p0_placed = placed.contains(&motors[i].part0);
                let p1_placed = placed.contains(&motors[i].part1);
                if p0_placed && !p1_placed {
                    let j = motors.swap_remove(i);
                    placed.push(j.part1);
                    ordered.push(j);
                } else if p1_placed && !p0_placed {
                    let mut j = motors.swap_remove(i);
                    std::mem::swap(&mut j.part0, &mut j.part1);
                    std::mem::swap(&mut j.c0, &mut j.c1);
                    j.flipped = true;
                    placed.push(j.part1);
                    ordered.push(j);
                } else if p0_placed && p1_placed {
                    // Redundant cycle edge between two already-placed parts:
                    // drop so it cannot overwrite the root or an earlier limb.
                    motors.swap_remove(i);
                } else {
                    i += 1;
                }
            }
            if motors.len() == before {
                break;
            }
        }
        let mut rig = Rig {
            root,
            joints: ordered,
            attached: Vec::new(),
        };
        rig.refresh_attached_with(doc, model, outside);
        rig
    }

    /// Works the accessory attachments out again (accessories put on or
    /// taken off since the rig was read).
    pub fn refresh_accessories(&mut self, doc: &Document, model: Ref) {
        self.attached.clear();
        self.attach_accessories(doc, model);
    }

    /// Accessories, then every other part a game welded to the body
    /// (WeldConstraint, Snap, Glue, RigidConstraint …: Roblox moves them as
    /// one assembly with it), carried from the body part they hang from
    /// at the offset their welds hold (a WeldConstraint's CFrame0, C0 · C1⁻¹,
    /// Attachment0 · Attachment1⁻¹; where they are now only for a weld with
    /// no offset yet). The assembly is not limited to the character model:
    /// a kernel joint binds two primitives in one world root, so a model the
    /// game cloned beside the character and jointed to it is carried too.
    /// Returns those parts, which the simulation must leave alone (round 19:
    /// Place C welds its ship to the HumanoidRootPart; it fell away and was
    /// destroyed). A game's hunters weld their gowns, masks
    /// and syringes to the limbs: an NPC posed only its Motor6D parts, so
    /// those stayed where the rig was spawned, below the standing body.
    pub fn refresh_attached(&mut self, doc: &Document, model: Ref) -> Vec<Ref> {
        self.refresh_attached_with(doc, model, &[])
    }

    /// `refresh_attached`, plus the rigid joints a live reader has met that
    /// touch this rig but are filed outside the model (`Rig::read_with`).
    pub fn refresh_attached_with(&mut self, doc: &Document, model: Ref, outside: &[Ref]) -> Vec<Ref> {
        self.refresh_accessories(doc, model);
        // On the local player's character, an equipped Tool's parts follow its
        // grip (`play_game::tool_pose`). Remote players and NPCs have no
        // `tool_pose`, so their equipped Tools must ride their replicated
        // `RightGrip` weld and internal rigid joints through this rig.
        let skip_tools = is_local_player_character(doc, model);
        let in_tool = |r: Ref| skip_tools && part_in_tool(doc, model, r);
        // A Motor6D or AnimationConstraint between a body part and a part filed
        // outside the model is that part's own drive: a game clones its saw into
        // the Workspace and Motor6Ds it to the hand, and the rest of the saw is
        // held together by its own WeldConstraints. The joint is not under the
        // model, so the scan below never sees it and the saw's welds have no
        // base to hang from.
        //
        // The far part is a *chain* joint of this rig, not a loose part: in the
        // client both primitives are in one world root, so the Motor6D is a
        // solver joint of the same assembly as the limbs (`createKernelJoint`),
        // and the saw follows the hand through the pose the animation writes —
        // rotation *and* animation. Left loose it was placed from its own
        // document CFrame, which follows a local player's own rotation but not
        // the animation the hand receives: "one part follows my rotation but
        // not the animation". The exceptions stay loose: an equipped Tool's
        // handle (its grip poses it), a part no world root simulates, and a
        // different character (that rig's own limbs).
        // An adopted joint whose Motor6D or far part went away (the saw was
        // unequipped) goes with it, or the rig keeps posing a part nothing
        // drives. The model's own motors are the read's, not this loop's.
        self.joints.retain(|x| {
            doc.is_ancestor(model, x.motor) || (doc.exists(x.motor) && doc.exists(x.part1))
        });
        for j in outside {
            if !doc.exists(*j) {
                continue;
            }
            let Some(i) = doc.dom.get_by_ref(*j) else { continue };
            if !matches!(i.class.as_str(), "Motor6D" | "AnimationConstraint")
                || self.joints.iter().any(|x| x.motor == *j)
                || !rustudio_core::body::joint_enabled(doc, *j)
            {
                continue;
            }
            let Some((mut p0, mut p1, mut c0, mut c1)) = joint_frames(doc, *j) else { continue };
            let in_model = |r: Ref| doc.is_ancestor(model, r);
            let far = if in_model(p0) {
                p1
            } else if in_model(p1) {
                p0
            } else {
                continue;
            };
            // The chain runs from the body outward, so the body is Part0.
            let flipped = !in_model(p0);
            if flipped {
                std::mem::swap(&mut p0, &mut p1);
                std::mem::swap(&mut c0, &mut c1);
            }
            let live = doc.workspace().is_some_and(|ws| doc.is_ancestor(ws, far));
            let holder = holder_of(doc, far);
            let other_rig =
                holder.is_some() && holder != model && doc.find_named(holder, "Humanoid").is_some();
            if live && !other_rig && !in_tool(far) {
                // A streamed joint can be discovered while its far part is
                // outside Workspace (or temporarily belongs to another rig),
                // leaving a loose placeholder. Once the part becomes eligible
                // for the Motor6D solver, promote it: retaining that placeholder
                // would make `placed` treat the part as already handled and
                // leave the now-valid Motor6D out of the animation pose.
                self.attached.retain(|x| !(x.handle == far && x.loose && x.via == 4));
                if self.joints.iter().any(|x| x.part1 == far)
                    || self.attached.iter().any(|x| x.handle == far)
                {
                    continue;
                }
                self.joints.push(Joint { motor: *j, name: i.name.clone(), part0: p0, part1: p1, c0, c1, flipped });
                continue;
            }
            if self.joints.iter().any(|x| x.part1 == far)
                || self.attached.iter().any(|x| x.handle == far)
            {
                continue;
            }
            self.attached.push(Attached {
                handle: far,
                part: far,
                offset: Xform { pos: Vec3::ZERO, rot: Mat3::IDENTITY },
                via: 4,
                loose: true,
            });
        }
        let mut placed: std::collections::HashSet<Ref> = self
            .joints
            .iter()
            .flat_map(|j| [j.part0, j.part1])
            .chain([self.root])
            .chain(self.attached.iter().map(|a| a.handle))
            .collect();
        let motors: std::collections::HashSet<Ref> =
            self.joints.iter().map(|j| j.motor).collect();
        // (Part0, Part1, Part0⁻¹ · Part1 as the joint holds it, if it says)
        let mut edges: Vec<(Ref, Ref, Option<Xform>)> = Vec::new();
        let mut seen_joints: std::collections::HashSet<Ref> = std::collections::HashSet::new();
        // The external joint itself may live under an unrelated Model rather
        // than either endpoint part, so the descendant walk below cannot find
        // it. Feed the joints collected from this rig's streamed journal into
        // the same connected-edge solver explicitly.
        for &j in outside {
            if !doc.exists(j) || motors.contains(&j) || !seen_joints.insert(j) {
                continue;
            }
            if matches!(doc.class_of(j).as_deref(), Some("Motor6D" | "AnimationConstraint")) {
                continue;
            }
            if let Some(edge) = rigid_edge(doc, j) {
                edges.push(edge);
            }
        }
        rigid_edges_under(doc, model, &motors, &mut seen_joints, &mut edges);
        let in_model = |r: Ref| {
            doc.is_ancestor(model, r)
                && doc.class_of(r).is_some_and(|k| doc::is_a(&k, "BasePart"))
                && !in_tool(r)
        };
        // **A rigid joint's scope is the world root, not the model.** The
        // studio client's `createKernelJoint` (`physics/WeldConstraint.c`)
        // takes `Part0` and `Part1` whenever both primitives are in the
        // constraint's own world root and then inserts the joint into that
        // world, so anything jointed to the body moves with it no matter
        // which model it is filed under. Carrying only the model's own parts
        // left a game's saw — cloned into the Workspace and Motor6D'd to the
        // hand, its parts held together by its own welds — following the hand
        // with the rest of itself left behind: *it followed, but it was off*.
        let ws = doc.workspace();
        for p in placed.clone() {
            if !p.is_some() || in_model(p) {
                continue;
            }
            rigid_edges_under(doc, p, &motors, &mut seen_joints, &mut edges);
            // A joint is usually a child of one of its parts, but a game may
            // parent it to a Folder or the enclosing Model (e.g. a holstered
            // weapon or prop Model with parts nested in sub-folders). Never
            // scan Workspace itself.
            if let Some(m) = doc
                .dom
                .get_by_ref(p)
                .map(|i| i.parent())
                .filter(|m| {
                    m.is_some()
                        && Some(*m) != ws
                        && !doc.class_of(*m).is_some_and(|k| doc::is_a(&k, "BasePart"))
                })
            {
                rigid_edges_under(doc, m, &motors, &mut seen_joints, &mut edges);
            }
            let h = holder_of(doc, p);
            if h.is_some() && h != model && Some(h) != ws {
                rigid_edges_under(doc, h, &motors, &mut seen_joints, &mut edges);
            }
        }
        // Whether a part reached through a joint joins this rig: another
        // character's limbs are that rig's to place, an equipped Tool's are
        // its grip's, and nothing outside the Workspace is simulated at all.
        let other_rigs: std::cell::RefCell<HashMap<Ref, bool>> = std::cell::RefCell::new(HashMap::new());
        let carried = |held: Ref, free: Ref| -> bool {
            if !held.is_some()
                || in_tool(free)
                || !doc.class_of(free).is_some_and(|k| doc::is_a(&k, "BasePart"))
            {
                return false;
            }
            if in_model(free) {
                return true;
            }
            if !doc.workspace().is_some_and(|ws| doc.is_ancestor(ws, free)) {
                return false;
            }
            // (one subtree search per holder: a carried model can have
            // hundreds of parts welded to it)
            let holder = holder_of(doc, free);
            if !holder.is_some() || holder == model {
                return true;
            }
            !*other_rigs
                .borrow_mut()
                .entry(holder)
                .or_insert_with(|| doc.find_named(holder, "Humanoid").is_some())
        };
        // Which body part each carried part hangs from (through welds), and at what offset.
        let mut from: HashMap<Ref, (Ref, Xform)> = HashMap::new();
        let mut added = Vec::new();
        let ident = Xform { pos: Vec3::ZERO, rot: Mat3::IDENTITY };
        // Index-based: a part carried in brings its own joints with it (a
        // saw's welds are children of the saw's parts), and those edges are
        // appended while this walk is running.
        //
        // Every pass starts from the first edge again. The edges come in the
        // document's walk order, which says nothing about which one reaches the
        // body first: a game that parents `Root → Hand` and `Root → Bar` ahead
        // of `Right Arm → Root` has them read while `Root` is not carried yet.
        // A cursor that only moves forward never came back to them, so `Root`
        // followed the arm and `Hand` and `Bar` stayed where the server left
        // them ("some don't even follow me if I walk"). An edge whose far end
        // is already placed does nothing on a later pass, so the re-reads cost
        // one more scan, not more work.
        let mut next;
        loop {
            let mut grew = false;
            next = 0;
            while next < edges.len() {
                let (a, b, rel) = edges[next];
                next += 1;
                // (rel is Part0⁻¹ · Part1: from Part1's side it is inverted)
                for (held, free, step) in [(a, b, rel), (b, a, rel.map(|x| cf_inv(&x)))] {
                    if placed.contains(&held) && !placed.contains(&free) && carried(held, free) {
                        let (body, to_held) = from.get(&held).copied().unwrap_or((held, ident));
                        // Prefer the stored activation-time relative. Falling back to
                        // live document CFrames is only safe *before* animation has
                        // moved the parent; after that it locks in a relative that
                        // is relative to the already-animated pose and the child
                        // ends up in a random place. WeldConstraints that have
                        // already been activated by `activate_weld_offsets` always
                        // take the Some path.
                        let offset = match step {
                            Some(step) => cf_mul(&to_held, &step),
                            None => {
                                // Only use live CFrames when the weld has no stored
                                // offset yet (template / just-arrived). Once CFrame0
                                // exists this branch is not taken.
                                cf_mul(
                                    &cf_inv(&cf_prop(doc, body, "CFrame")),
                                    &cf_prop(doc, free, "CFrame"),
                                )
                            }
                        };
                        self.attached.push(Attached {
                            handle: free,
                            part: body,
                            offset,
                            via: 0,
                            loose: false,
                        });
                        from.insert(free, (body, offset));
                        placed.insert(free);
                        added.push(free);
                        rigid_edges_under(doc, free, &motors, &mut seen_joints, &mut edges);
                        if let Some(m) = doc
                            .dom
                            .get_by_ref(free)
                            .map(|i| i.parent())
                            .filter(|m| {
                                m.is_some()
                                    && Some(*m) != ws
                                    && !doc.class_of(*m).is_some_and(|k| doc::is_a(&k, "BasePart"))
                            })
                        {
                            rigid_edges_under(doc, m, &motors, &mut seen_joints, &mut edges);
                        }
                        let h = holder_of(doc, free);
                        if h.is_some() && h != model && Some(h) != ws {
                            rigid_edges_under(doc, h, &motors, &mut seen_joints, &mut edges);
                        }
                        grew = true;
                    }
                }
            }
            if !grew {
                break;
            }
        }
        added
    }

    /// Accessory handles go where their attachment matches a body
    /// attachment of the same name (as Humanoid:AddAccessory does).
    fn attach_accessories(&mut self, doc: &Document, model: Ref) {
        // `Accoutrement::findFirstMatchingAttachment` (v8datamodel/
        // Accoutrement.cpp, 0x13e4f60) walks *every* child of the character,
        // recursing, and the first Attachment of that name decides — not only
        // the parts that happen to be direct children of the model. Built from
        // direct children, a body with one Model between it and the character,
        // or a match on a part that is itself carried, matched nothing, and
        // every such accessory fell back to the legacy head weld: "the face
        // accessories are still not welded right".
        let in_acc = |p: Ref| {
            let mut cur = doc.dom.get_by_ref(p).map(|i| i.parent());
            while let Some(x) = cur.filter(|x| *x != model && x.is_some()) {
                if doc.class_of(x).is_some_and(|k| doc::is_a(&k, "Accoutrement")) {
                    return true;
                }
                cur = doc.dom.get_by_ref(x).map(|i| i.parent());
            }
            false
        };
        let mut body_atts: HashMap<String, (Ref, Xform)> = HashMap::new();
        let mut acc_atts: HashMap<String, (Ref, Xform)> = HashMap::new();
        for i in doc.dom.descendants_of(model) {
            if i.class != "Attachment" {
                continue;
            }
            let att = i.referent();
            let Some(part) = rustudio_core::body::attachment_part(doc, att) else { continue };
            let sink = if in_acc(part) { &mut acc_atts } else { &mut body_atts };
            // (the first in walk order wins, as the client's recursion does)
            sink.entry(i.name.clone()).or_insert((part, cf_prop(doc, att, "CFrame")));
        }
        let accessories: Vec<Ref> = doc
            .dom
            .get_by_ref(model)
            .map(|m| {
                m.children()
                    .iter()
                    .copied()
                    .filter(|c| {
                        doc.class_of(*c)
                            .is_some_and(|k| doc::is_a(&k, "Accoutrement"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        for acc in accessories {
            let Some(handle) = doc.find_named(acc, "Handle") else {
                continue;
            };
            // **The joint the accessory already carries decides where it
            // goes.** In a live session that joint is the server's own
            // AccessoryWeld, and the studio client reads it first:
            // `Humanoid::scaleAccessory` takes the accessory's joint and asks
            // which of its ends is not the Handle, and only when there is no
            // joint does it fall back to the Handle's first Attachment matched
            // against the character (`Accoutrement::
            // rebuildWeldOrRigidConstraint` keeps exactly one joint per
            // accessory, and `rebuildAllAccoutrementWelds` re-derives it).
            // Matching names first put a face accessory on top of the head
            // whenever its attachment name matched nothing, while the weld
            // that arrived with it said where it belongs — and the entry
            // written here is applied *after* the joint chain in `solve`, so
            // the guess overrode the authoritative placement. That is the
            // "my face looked offset" report.
            let jointed = doc.dom.descendants_of(acc).find_map(|i| {
                let j = i.referent();
                if j == handle
                    || !rustudio_core::body::is_rigid_joint(&i.class)
                    || !rustudio_core::body::joint_enabled(doc, j)
                {
                    return None;
                }
                let (p0, p1, c0, c1) = joint_frames(doc, j)?;
                let body = if p0 == handle { p1 } else if p1 == handle { p0 } else { return None };
                // The far end has to be a part of this character, not another
                // part of the accessory itself.
                if doc.is_ancestor(acc, body) || !doc.is_ancestor(model, body) {
                    return None;
                }
                // C0 · C1⁻¹ is Part0⁻¹ · Part1. Identity means the joint
                // states no offset at all (a wire create that carried no
                // C0/C1): nothing to take, so the name match below decides as
                // it always did.
                let rel = cf_mul(&c0, &cf_inv(&c1));
                if rel.pos.length() < 1e-6 && rel.rot.abs_diff_eq(Mat3::IDENTITY, 1e-6) {
                    return None;
                }
                // Part1 = Part0 · rel: from the body's side the offset is rel
                // when the Handle is Part1 and its inverse when it is Part0.
                Some((body, if p1 == handle { rel } else { cf_inv(&rel) }, 1u8))
            });
            let atts: Vec<Ref> = doc
                .dom
                .get_by_ref(handle)
                .map(|h| {
                    h.children()
                        .iter()
                        .copied()
                        .filter(|c| doc.class_of(*c).is_some_and(|k| k == "Attachment"))
                        .collect()
                })
                .unwrap_or_default();
            let found = jointed.or_else(|| {
                atts.iter().find_map(|a| {
                    let name = doc.dom.get_by_ref(*a)?.name.clone();
                    // A body match first; failing that, a match on another
                    // accessory's part — but never the accessory's own
                    // Handle, which would weld it to itself.
                    let (part, body_cf) = match body_atts.get(&name) {
                        Some(hit) => *hit,
                        None => {
                            let (part, cf) = *acc_atts
                                .get(&name)
                                .filter(|(part, _)| !doc.is_ancestor(acc, *part))?;
                            (part, cf)
                        }
                    };
                    Some((part, cf_mul(&body_cf, &cf_inv(&cf_prop(doc, *a, "CFrame"))), 2u8))
                })
            });
            // Hats with no joint and no matching attachment sit on the head
            // (legacy behaviour), shifted by the accessory's own
            // `AttachmentPoint` — the frame the studio client keeps for this
            // (`AccoutrementProp::setAttachmentPoint`) and the one
            // `avatar::weld_accessory` already reads, so both paths place a
            // legacy hat the same way.
            let found = found.or_else(|| {
                // (`getHeadSlow`: the part named Head, wherever it is filed)
                let head = doc
                    .find_named(model, "Head")
                    .filter(|p| doc.class_of(*p).is_some_and(|k| doc::is_a(&k, "BasePart")))?;
                let (c0, c1) = legacy_accessory_frames(&doc.dom, head, acc);
                Some((head, cf_mul(&c1, &cf_inv(&c0)), 3u8))
            });
            if let Some((part, offset, via)) = found {
                self.attached.push(Attached {
                    handle,
                    part,
                    offset,
                    via,
                    loose: false,
                });
            }
        }
    }

    /// World CFrames of every part for a root placement and each joint's
    /// Motor6D.Transform, keyed by the motor (Part1 = Part0 · C0 · Transform · C1⁻¹).
    pub fn solve<S: std::hash::BuildHasher>(&self, root: Xform, transforms: &HashMap<Ref, Xform, S>) -> Vec<(Ref, Xform)> {
        let mut world = rustc_hash::FxHashMap::with_capacity_and_hasher(self.joints.len() + 1, Default::default());
        world.insert(self.root, root);
        let mut out = Vec::with_capacity(self.joints.len() + self.attached.len() + 1);
        out.push((self.root, root));
        for j in &self.joints {
            let Some(p0) = world.get(&j.part0).copied() else {
                continue;
            };
            let t = transforms.get(&j.motor).copied().unwrap_or(Xform {
                pos: Vec3::ZERO,
                rot: Mat3::IDENTITY,
            });
            let t = if j.flipped { cf_inv(&t) } else { t };
            let xf = cf_mul(&cf_mul(&cf_mul(&p0, &j.c0), &t), &cf_inv(&j.c1));
            world.insert(j.part1, xf);
            out.push((j.part1, xf));
        }
        // A welded part hangs from a body part, and a welded part can be what
        // another accessory's weld hangs from (a face mask welded to a hat the
        // hat weld carried). Placing every `attached` entry in one pass left
        // anything past the first link where it arrived, while the Motor6D
        // joints followed — the shape of "all the other welds are broken".
        //
        // CRITICAL: the offset stored in `Attached` must be the *activation-time*
        // relative (WeldConstraint.CFrame0 or the equivalent), never re-derived
        // from the live document CFrames after the animation has already written
        // a new pose to the parent. Here we apply `solved_parent * stored_offset`
        // using the parent pose that was just computed from the Motor6D chain.
        // Re-capturing the offset after the animation move is what puts the
        // child parts (saw, Bar, Hand, etc.) at random positions.
        // Place what the pose already has and repeat while that adds anything.
        let mut placed = vec![false; self.attached.len()];
        loop {
            let mut grew = false;
            for (i, a) in self.attached.iter().enumerate() {
                if placed[i] || a.loose {
                    continue;
                }
                let Some(p) = world.get(&a.part).copied() else { continue };
                let xf = cf_mul(&p, &a.offset);
                world.insert(a.handle, xf);
                out.push((a.handle, xf));
                placed[i] = true;
                grew = true;
            }
            if !grew {
                break;
            }
        }
        out
    }

    /// The `attached` entries no solve can place: the part they hang from is
    /// neither the root nor a part of the joint chain, so nothing in the rig
    /// says where they go and they keep the CFrame they arrived with. A live
    /// session's status line counts them (`attached=3 frozen=0`), which tells a
    /// welded part that never follows from one placed in the wrong spot.
    pub fn frozen_attached(&self) -> usize {
        if self.attached.is_empty() {
            return 0;
        }
        let mut seen: std::collections::HashSet<Ref> =
            std::collections::HashSet::with_capacity(self.joints.len() + self.attached.len() + 1);
        seen.insert(self.root);
        for j in &self.joints {
            seen.insert(j.part1);
        }
        // (A `loose` base is placed from its own current CFrame, so what hangs
        // off it is not frozen.)
        for a in &self.attached {
            if a.loose {
                seen.insert(a.handle);
            }
        }
        let mut placed = vec![false; self.attached.len()];
        loop {
            let mut grew = false;
            for (i, a) in self.attached.iter().enumerate() {
                if placed[i] || a.loose {
                    continue;
                }
                if !seen.contains(&a.part) {
                    continue;
                }
                seen.insert(a.handle);
                placed[i] = true;
                grew = true;
            }
            if !grew {
                break;
            }
        }
        self.attached
            .iter()
            .zip(placed.iter())
            .filter(|(a, p)| !a.loose && !**p)
            .count()
    }

    /// The parts this rig poses as chain joints that are filed outside the
    /// model — a saw the game cloned into the Workspace and Motor6D'd to the
    /// hand. `solve` places them from the body, so nothing else may write
    /// them: they are in neither the model's parts nor the carried welds.
    pub fn joints_outside(&self, doc: &Document, model: Ref) -> Vec<Ref> {
        self.joints
            .iter()
            .map(|j| j.part1)
            .filter(|p| p.is_some() && !doc.is_ancestor(model, *p))
            .collect()
    }

    /// Places the attached parts `solve` leaves alone: a base the simulation or
    /// a script carries (`loose` — an equipped Tool's handle, another
    /// character's part) and everything welded to it. Their frame is the base's
    /// *current* CFrame in the document times the weld's offset, because the
    /// rig has no rest pose for a part it does not pose.
    pub fn place_loose(&self, doc: &Document, pose: &mut Vec<(Ref, Xform)>) {
        if self.attached.is_empty() {
            return;
        }
        loop {
            let mut grew = false;
            for a in &self.attached {
                if pose.iter().any(|(r, _)| *r == a.handle) {
                    continue;
                }
                let base = pose
                    .iter()
                    .find(|(r, _)| *r == a.part)
                    .map(|(_, xf)| *xf)
                    .or_else(|| rustudio_render::scene::xform_of(doc, a.part));
                let Some(base) = base else { continue };
                pose.push((a.handle, cf_mul(&base, &a.offset)));
                grew = true;
            }
            if !grew {
                break;
            }
        }
    }
}

/// Shared by native keyframe evaluation, NPC pose solving and its queries.
/// Small groups stay on the caller to avoid waking workers for one avatar.
pub fn character_pool(rigs: usize) -> Option<&'static rapier3d::rayon::ThreadPool> {
    if rigs < 32 {
        return None;
    }
    static POOL: std::sync::OnceLock<Option<rapier3d::rayon::ThreadPool>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
        if threads == 1 {
            return None;
        }
        rapier3d::rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("rustudio-character-{i}"))
            .build()
            .ok()
    }).as_ref()
}

/// Writes solved part CFrames into a document in one batched journal pass,
/// skipping parts whose CFrame is already equal within solver tolerance.
pub fn write_pose(doc: &mut Document, pose: &[(Ref, Xform)], map: Option<&rustudio_core::RefMap>) {
    match map {
        None => {
            doc.batch_set_cframes(pose);
        }
        Some(m) => {
            let mapped: Vec<(Ref, Xform)> = pose
                .iter()
                .filter_map(|(r, xf)| m.get(r).copied().map(|t| (t, *xf)))
                .collect();
            doc.batch_set_cframes(&mapped);
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use rustudio_render::scene::xform_of;

    fn spawn(rig: RigType) -> (Document, Ref) {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let m = d.dom.insert(
            ws,
            build_default(
                "P",
                rig,
                &BodyColors::default(),
                &Scales::default(),
                InstanceBuilder::new("Humanoid").with_name("Humanoid"),
            ),
        );
        (d, m)
    }

    /// A live update can remove the root part while a Motor6D still names it.
    /// The next read has no root and must not walk into a dead referent:
    /// `descendants_of` panics on one, and that panic took the whole frame
    /// down (`Live character rig regression`).
    #[test]
    fn a_destroyed_root_part_leaves_a_rig_with_no_root_and_no_walk_into_it() {
        use rbx_dom_weak::InstanceBuilder;
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let m = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("M"));
        let root = d
            .dom
            .insert(m, InstanceBuilder::new("Part").with_name("HumanoidRootPart"));
        let limb = d.dom.insert(m, InstanceBuilder::new("Part").with_name("UpperTorso"));
        d.dom.insert(
            m,
            InstanceBuilder::new("Motor6D")
                .with_name("Joint")
                .with_property("Part0", root)
                .with_property("Part1", limb),
        );
        let rig = Rig::read(&d, m);
        assert_eq!(rig.root, root);
        assert_eq!(rig.joints.len(), 1);
        d.dom.destroy(root);
        let mut rig = Rig::read(&d, m);
        assert!(rig.root.is_none(), "the root part is gone");
        assert!(rig.joints.is_empty(), "a joint whose Part0 is gone is not placed");
        let carried = rig.refresh_attached(&d, m);
        assert!(carried.is_empty(), "{carried:?}");
    }

    #[test]
    fn r15_rig_solves_to_built_pose() {
        let (d, m) = spawn(RigType::R15);
        let rig = Rig::read(&d, m);
        assert_eq!(rig.joints.len(), 15);
        assert_eq!(
            d.dom
                .descendants_of(m)
                .filter(|i| i.class == "Motor6D")
                .count(),
            15
        );
        let pose = rig.solve(
            Xform {
                pos: Vec3::ZERO,
                rot: Mat3::IDENTITY,
            },
            &HashMap::new(),
        );
        // With no transforms the solved pose equals the built layout.
        for (r, xf) in pose {
            let built = xform_of(&d, r).unwrap();
            assert!(
                (built.pos - xf.pos).length() < 1e-4,
                "{:?}",
                d.dom.get_by_ref(r).map(|i| &i.name)
            );
        }
        assert!((root_height(&d, m) - 3.0).abs() < 1e-4);
    }

    /// Studio's joint upgrade keeps the rig solving the same: 15
    /// AnimationConstraints read from their attachments, 14 ball sockets
    /// (none on Root), no rig Motor6Ds left, and a Transform still turns
    /// its limb.
    #[test]
    fn upgraded_r15_rig_solves_the_same() {
        let (mut d, m) = spawn(RigType::R15);
        let ident = Xform { pos: Vec3::ZERO, rot: Mat3::IDENTITY };
        let before = Rig::read(&d, m).solve(ident, &HashMap::new());
        assert_eq!(upgrade_rig(&mut d.dom, m), 15);
        let count = |d: &Document, c: &str| d.dom.descendants_of(m).filter(|i| i.class == c).count();
        assert_eq!(count(&d, "Motor6D"), 0);
        assert_eq!(count(&d, "AnimationConstraint"), 15);
        assert_eq!(count(&d, "BallSocketConstraint"), 14);
        assert_eq!(
            d.dom.descendants_of(m).filter(|i| i.name == "JointRotation").count(),
            4
        );
        let rig = Rig::read(&d, m);
        assert_eq!(rig.joints.len(), 15);
        let after = rig.solve(ident, &HashMap::new());
        for (r, xf) in &after {
            let b = before.iter().find(|(x, _)| x == r).unwrap().1;
            assert!((b.pos - xf.pos).length() < 1e-4);
        }
        let knee = rig.joints.iter().find(|j| j.name == "LeftKnee").unwrap();
        let mut t = HashMap::new();
        t.insert(knee.motor, Xform { pos: Vec3::ZERO, rot: Mat3::from_rotation_x(1.0) });
        let bent = rig.solve(ident, &t);
        let foot = d.find_named(m, "LeftFoot").unwrap();
        let at = |p: &Vec<(Ref, Xform)>| p.iter().find(|(x, _)| *x == foot).unwrap().1.pos;
        assert!((at(&bent) - at(&after)).length() > 0.3);
    }

    #[test]
    fn r6_rig_and_motor_transform() {
        let (d, m) = spawn(RigType::R6);
        let rig = Rig::read(&d, m);
        assert_eq!(rig.joints.len(), 6);
        // A Transform on the Left Hip (what an AnimationTrack writes) swings the leg.
        let hip = rig
            .joints
            .iter()
            .find(|j| j.name == "Left Hip")
            .unwrap()
            .motor;
        let t = HashMap::from([(
            hip,
            Xform {
                pos: Vec3::ZERO,
                rot: Mat3::from_rotation_x(0.5),
            },
        )]);
        let pose = rig.solve(
            Xform {
                pos: Vec3::ZERO,
                rot: Mat3::IDENTITY,
            },
            &t,
        );
        let leg = d.find_named(m, "Left Leg").unwrap();
        let moved = pose.iter().find(|(r, _)| *r == leg).unwrap().1;
        assert!(
            (moved.pos - Vec3::new(-0.5, -2.0, 0.0)).length() > 0.05,
            "leg follows its Motor6D.Transform"
        );
        assert!((root_height(&d, m) - 3.0).abs() < 1e-4);
    }

    /// Parts a game welds to a limb (a game's character: gown stains on
    /// the Torso by WeldConstraint, a syringe on the Right Arm) go with the
    /// limb at the weld's own offset, wherever the parts were left: an NPC
    /// posed only its Motor6D parts, and the stains stayed where it spawned.
    #[test]
    fn welded_parts_follow_their_limb_at_the_weld_offset() {
        let (mut d, m) = spawn(RigType::R6);
        let torso = d.find_named(m, "Torso").unwrap();
        let arm = d.find_named(m, "Right Arm").unwrap();
        let at = |x: f32, y: f32, z: f32| Variant::CFrame(CFrame::new(Vector3::new(x, y, z), rbx_dom_weak::types::Matrix3::identity()));
        // Left 2 studs below where the welds hold them.
        let stain = d.dom.insert(m, InstanceBuilder::new("Part").with_name("Stain1").with_property("CFrame", at(-0.45, -2.0, -0.6)));
        let barrel = d.dom.insert(m, InstanceBuilder::new("Part").with_name("Barrel").with_property("CFrame", at(1.5, -3.0, -1.3)));
        let tip = d.dom.insert(m, InstanceBuilder::new("Part").with_name("Needle").with_property("CFrame", at(9.0, 9.0, 9.0)));
        // Torso → Stain1 by a WeldConstraint that has been active (State 3, CFrame0 kept).
        d.dom.insert(stain, InstanceBuilder::new("WeldConstraint")
            .with_property("Part0", Variant::Ref(torso))
            .with_property("Part1", Variant::Ref(stain))
            .with_property("State", 3i32)
            .with_property("CFrame0", at(-0.45, 0.2, -0.6)));
        // Barrel → Right Arm (written the other way round), then Barrel → Needle.
        d.dom.insert(barrel, InstanceBuilder::new("WeldConstraint")
            .with_property("Part0", Variant::Ref(barrel))
            .with_property("Part1", Variant::Ref(arm))
            .with_property("State", 3i32)
            .with_property("CFrame0", at(0.0, 1.15, 1.3)));
        d.dom.insert(tip, InstanceBuilder::new("WeldConstraint")
            .with_property("Part0", Variant::Ref(barrel))
            .with_property("Part1", Variant::Ref(tip))
            .with_property("State", 3i32)
            .with_property("CFrame0", at(0.0, -0.9, 0.0)));
        let rig = Rig::read(&d, m);
        let root = Xform { pos: Vec3::new(10.0, 20.0, 30.0), rot: Mat3::from_rotation_y(0.7) };
        let shoulder = rig.joints.iter().find(|j| j.name == "Right Shoulder").unwrap().motor;
        let swing = HashMap::from([(shoulder, Xform { pos: Vec3::ZERO, rot: Mat3::from_rotation_x(0.6) })]);
        let pose: HashMap<Ref, Xform> = rig.solve(root, &swing).into_iter().collect();
        let near = |a: Vec3, b: Vec3| (a - b).length() < 1e-4;
        let local = |part: Ref, p: Ref| cf_inv(&pose[&part]).apply(pose[&p].pos);
        assert!(near(local(torso, stain), Vec3::new(-0.45, 0.2, -0.6)), "stain on the torso: {:?}", local(torso, stain));
        // Part1 = Part0 · CFrame0: the arm is 1.15 up and 1.3 back from the barrel.
        assert!(near(local(arm, barrel), Vec3::new(0.0, -1.15, -1.3)), "barrel in the swung hand: {:?}", local(arm, barrel));
        assert!(near(local(arm, tip), Vec3::new(0.0, -2.05, -1.3)), "needle through the barrel: {:?}", local(arm, tip));
    }

    /// The welds are read in the order the document lists them, and that order
    /// can put a weld ahead of the one that carries its base: `Root → Hand` and
    /// `Root → Bar` listed before `Right Arm → Root`. `Root` followed the arm
    /// while `Hand` and `Bar` were never carried, so they stayed where the server
    /// left them whether the character walked or the arm swung.
    #[test]
    fn welds_listed_before_the_weld_that_carries_their_base_still_follow_the_limb() {
        let (mut d, m) = spawn(RigType::R6);
        let arm = d.find_named(m, "Right Arm").unwrap();
        let at = |x: f32, y: f32, z: f32| Variant::CFrame(CFrame::new(Vector3::new(x, y, z), rbx_dom_weak::types::Matrix3::identity()));
        let root_part = d.dom.insert(m, InstanceBuilder::new("Part").with_name("Root").with_property("CFrame", at(5.0, 5.0, 5.0)));
        let hand = d.dom.insert(m, InstanceBuilder::new("Part").with_name("Hand").with_property("CFrame", at(8.0, 8.0, 8.0)));
        let bar = d.dom.insert(m, InstanceBuilder::new("Part").with_name("Bar").with_property("CFrame", at(-8.0, 8.0, 8.0)));
        // Listed first: Root → Hand (under Hand), Root → Bar (under Bar).
        d.dom.insert(hand, InstanceBuilder::new("WeldConstraint")
            .with_property("Part0", Variant::Ref(root_part))
            .with_property("Part1", Variant::Ref(hand))
            .with_property("State", 3i32)
            .with_property("CFrame0", at(0.0, -0.5, 0.0)));
        d.dom.insert(bar, InstanceBuilder::new("WeldConstraint")
            .with_property("Part0", Variant::Ref(root_part))
            .with_property("Part1", Variant::Ref(bar))
            .with_property("State", 3i32)
            .with_property("CFrame0", at(0.0, 0.0, 1.0)));
        // Listed last: the weld that puts Root on the arm.
        d.dom.insert(m, InstanceBuilder::new("WeldConstraint")
            .with_property("Part0", Variant::Ref(arm))
            .with_property("Part1", Variant::Ref(root_part))
            .with_property("State", 3i32)
            .with_property("CFrame0", at(0.0, -1.0, 0.0)));
        let rig = Rig::read(&d, m);
        for (name, part) in [("Root", root_part), ("Hand", hand), ("Bar", bar)] {
            assert!(rig.attached.iter().any(|a| a.handle == part), "{name} was never carried: {:?}", rig.attached);
        }
        let root = Xform { pos: Vec3::new(10.0, 20.0, 30.0), rot: Mat3::from_rotation_y(0.7) };
        let shoulder = rig.joints.iter().find(|j| j.name == "Right Shoulder").unwrap().motor;
        let swing = HashMap::from([(shoulder, Xform { pos: Vec3::ZERO, rot: Mat3::from_rotation_x(0.6) })]);
        let pose: HashMap<Ref, Xform> = rig.solve(root, &swing).into_iter().collect();
        let near = |a: Vec3, b: Vec3| (a - b).length() < 1e-4;
        let local = |part: Ref, p: Ref| cf_inv(&pose[&part]).apply(pose[&p].pos);
        // Part1 = Part0 · CFrame0, so through the arm: Root 1 down, Hand 0.5 further, Bar 1 back.
        assert!(near(local(arm, root_part), Vec3::new(0.0, -1.0, 0.0)), "root on the arm: {:?}", local(arm, root_part));
        assert!(near(local(arm, hand), Vec3::new(0.0, -1.5, 0.0)), "hand through the root: {:?}", local(arm, hand));
        assert!(near(local(arm, bar), Vec3::new(0.0, -1.0, 1.0)), "bar through the root: {:?}", local(arm, bar));
    }

    /// A model the game cloned beside the character and jointed to it — a saw
    /// on a Motor6D to the hand, the saw's own parts held by its own welds —
    /// is one assembly with the body in the studio client: a kernel joint's
    /// scope is the world root (`createKernelJoint` asks only that both
    /// primitives be in the constraint's own world), not the character model.
    /// Carrying the model's own parts only followed the hand with the saw's
    /// root and left the rest of the saw where the server made it.
    #[test]
    fn a_model_jointed_onto_the_body_beside_it_is_carried_whole() {
        let (mut d, m) = spawn(RigType::R6);
        let arm = d.find_named(m, "Right Arm").unwrap();
        let ws = d.workspace().unwrap();
        let at = |x: f32, y: f32, z: f32| {
            Variant::CFrame(CFrame::new(
                Vector3::new(x, y, z),
                rbx_dom_weak::types::Matrix3::identity(),
            ))
        };
        // The saw: its own model in the Workspace, held together by its own
        // welds (one under the Handle, one under the model, as a game that
        // hangs joints off the model writes them).
        let saw = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("Saw"));
        let handle = d.dom.insert(
            saw,
            InstanceBuilder::new("Part")
                .with_name("Handle")
                .with_property("CFrame", at(0.0, 0.0, 0.0)),
        );
        let blade = d.dom.insert(
            saw,
            InstanceBuilder::new("Part")
                .with_name("Blade")
                .with_property("CFrame", at(0.0, -1.5, 0.0)),
        );
        let teeth = d.dom.insert(
            saw,
            InstanceBuilder::new("Part")
                .with_name("Teeth")
                .with_property("CFrame", at(0.0, -3.0, 0.0)),
        );
        d.dom.insert(
            handle,
            InstanceBuilder::new("WeldConstraint")
                .with_property("Part0", Variant::Ref(handle))
                .with_property("Part1", Variant::Ref(blade))
                .with_property("State", 3i32)
                .with_property("CFrame0", at(0.0, -1.5, 0.0)),
        );
        d.dom.insert(
            saw,
            InstanceBuilder::new("WeldConstraint")
                .with_property("Part0", Variant::Ref(blade))
                .with_property("Part1", Variant::Ref(teeth))
                .with_property("State", 3i32)
                .with_property("CFrame0", at(0.0, -1.5, 0.0)),
        );
        // The server's Motor6D into the character (inside the character, as
        // live replication leaves it): Hand → saw Handle.
        let grip = d.dom.insert(
            arm,
            InstanceBuilder::new("Motor6D")
                .with_name("Handle")
                .with_property("Part0", Variant::Ref(arm))
                .with_property("Part1", Variant::Ref(handle))
                .with_property("C0", at(0.0, -0.9, 0.0))
                .with_property("C1", at(0.0, 0.0, 0.0)),
        );
        let mut rig = Rig::read(&d, m);
        assert!(
            rig.joints.iter().any(|j| j.motor == grip),
            "the server's Motor6D is the joint into the hand"
        );
        let added = rig.refresh_attached(&d, m);
        assert!(
            added.contains(&blade) && added.contains(&teeth),
            "the saw's own parts are carried: {added:?}"
        );
        let root = Xform {
            pos: Vec3::new(5.0, 4.0, 3.0),
            rot: Mat3::from_rotation_y(0.3),
        };
        let shoulder = rig
            .joints
            .iter()
            .find(|j| j.name == "Right Shoulder")
            .unwrap()
            .motor;
        let swing = HashMap::from([(
            shoulder,
            Xform {
                pos: Vec3::ZERO,
                rot: Mat3::from_rotation_x(0.4),
            },
        )]);
        let pose: HashMap<Ref, Xform> = rig.solve(root, &swing).into_iter().collect();
        let near = |a: Vec3, b: Vec3| (a - b).length() < 1e-4;
        let local = |part: Ref, p: Ref| cf_inv(&pose[&part]).apply(pose[&p].pos);
        // Wherever the hand is, the saw keeps the saw's own layout.
        assert!(
            near(local(handle, blade), Vec3::new(0.0, -1.5, 0.0)),
            "blade under the handle: {:?}",
            local(handle, blade)
        );
        assert!(
            near(local(handle, teeth), Vec3::new(0.0, -3.0, 0.0)),
            "teeth under the blade: {:?}",
            local(handle, teeth)
        );
        // Another character is another rig's to place: a limb of it welded to
        // the saw is not carried by this one.
        let other = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("Other"));
        d.dom.insert(other, InstanceBuilder::new("Humanoid"));
        let limb = d.dom.insert(
            other,
            InstanceBuilder::new("Part")
                .with_name("OtherArm")
                .with_property("CFrame", at(40.0, 0.0, 0.0)),
        );
        d.dom.insert(
            limb,
            InstanceBuilder::new("WeldConstraint")
                .with_property("Part0", Variant::Ref(blade))
                .with_property("Part1", Variant::Ref(limb))
                .with_property("State", 3i32)
                .with_property("CFrame0", at(0.0, 0.0, 0.0)),
        );
        let mut rig2 = Rig::read(&d, m);
        let added2 = rig2.refresh_attached(&d, m);
        assert!(
            !added2.contains(&limb),
            "another character's part stays its own: {added2:?}"
        );
    }

    /// A server-built accessory as a live character gets one: the Handle
    /// carries no CFrame of its own (the weld is the placement), an
    /// AccessoryWeld holds it to the Head by C0/C1, and the attachments
    /// match by name. Both rig paths must resolve it — the weld into the
    /// joint chain and the attachment match into `attached` — or the
    /// handle never enters the solved pose and the accessories sit away
    /// from the body from the first frame (the R6 report).
    #[test]
    fn server_built_accessory_resolves_onto_the_head_without_a_handle_cframe() {
        let (mut d, m) = spawn(RigType::R6);
        let head = d.find_named(m, "Head").unwrap();
        let at = |x: f32, y: f32, z: f32| Variant::CFrame(CFrame::new(Vector3::new(x, y, z), rbx_dom_weak::types::Matrix3::identity()));
        let acc = d.dom.insert(m, InstanceBuilder::new("Accessory").with_name("Hair"));
        // No CFrame on the Handle: a server that lets the weld place it
        // replicates no non-default value here.
        let handle = d.dom.insert(acc, InstanceBuilder::new("Handle"));
        d.dom.insert(handle, InstanceBuilder::new("Attachment").with_name("HatAttachment"));
        let weld = d.dom.insert(handle, InstanceBuilder::new("Weld").with_name("AccessoryWeld")
            .with_property("Part0", Variant::Ref(head))
            .with_property("Part1", Variant::Ref(handle))
            .with_property("C0", at(0.0, 0.6, 0.0))
            .with_property("C1", at(0.0, 0.0, 0.0)));
        let rig = Rig::read(&d, m);
        assert_eq!(d.dom.get_by_ref(weld).map(|i| i.class.as_str()), Some("Weld"));
        assert!(rig.joints.iter().any(|j| j.motor == weld && j.part1 == handle),
            "the AccessoryWeld never entered the joint chain: {:?}", rig.joints);
        assert!(rig.attached.iter().any(|a| a.handle == handle),
            "the attachment match never carried the handle: {:?}", rig.attached);
        let pose: HashMap<Ref, Xform> = rig.solve(Xform { pos: Vec3::ZERO, rot: Mat3::IDENTITY }, &HashMap::new()).into_iter().collect();
        let local = |part: Ref, p: Ref| cf_inv(&pose[&part]).apply(pose[&p].pos);
        let on_head = local(head, handle);
        assert!((on_head - Vec3::new(0.0, 0.6, 0.0)).length() < 1e-4,
            "handle solved off the head: {on_head:?}");
    }

    /// A face accessory whose Handle attachment matches nothing on the body
    /// used to be placed as a hat, on top of the head (+0.6 y), while the
    /// AccessoryWeld that arrived with it said it hangs 0.7 studs in front of
    /// the head's centre — the "my face looked offset" report. The studio
    /// client reads the accessory's joint first (`Humanoid::scaleAccessory`:
    /// the accessory's joint, and only then the Handle's first attachment
    /// matched against the character); the rig must place it from the same
    /// joint, and with the same offset the joint chain solves, since `solve`
    /// writes `attached` *after* the chain.
    #[test]
    fn accessory_joint_places_it_where_the_weld_says_when_no_attachment_matches() {
        let (mut d, m) = spawn(RigType::R6);
        let head = d.find_named(m, "Head").unwrap();
        let at = |x: f32, y: f32, z: f32| Variant::CFrame(CFrame::new(Vector3::new(x, y, z), rbx_dom_weak::types::Matrix3::identity()));
        let acc = d.dom.insert(m, InstanceBuilder::new("Accessory").with_name("Face"));
        let handle = d.dom.insert(acc, InstanceBuilder::new("Handle"));
        // A name the body does not have: no attachment match is possible.
        d.dom.insert(handle, InstanceBuilder::new("Attachment").with_name("NoseAttachment"));
        d.dom.insert(handle, InstanceBuilder::new("Weld").with_name("AccessoryWeld")
            .with_property("Part0", Variant::Ref(head))
            .with_property("Part1", Variant::Ref(handle))
            .with_property("C0", at(0.0, 0.1, -0.7))
            .with_property("C1", at(0.0, 0.0, 0.0)));
        let rig = Rig::read(&d, m);
        let attached = rig.attached.iter().find(|a| a.handle == handle)
            .unwrap_or_else(|| panic!("the joint never attached the handle: {:?}", rig.attached));
        assert!((attached.offset.pos - Vec3::new(0.0, 0.1, -0.7)).length() < 1e-4,
            "the handle was attached at the hat position, not at the weld's: {:?}", attached.offset.pos);
        let pose: HashMap<Ref, Xform> = rig.solve(Xform { pos: Vec3::ZERO, rot: Mat3::IDENTITY }, &HashMap::new()).into_iter().collect();
        let on_head = cf_inv(&pose[&head]).apply(pose[&handle].pos);
        assert!((on_head - Vec3::new(0.0, 0.1, -0.7)).length() < 1e-4,
            "the solved pose put the face at {on_head:?}");
    }

    /// A face accessory welded to a part that is itself only welded to the
    /// body: the rig says the face hangs from the hat, and the hat is carried
    /// by the head. Accessories are read before the carry walk, so the face's
    /// base is not a joint part and one pass over `attached` left the face
    /// where it arrived while the head it sits on moved — the "Motor6D is
    /// fine, the Welds and WeldConstraints are broken" report.
    #[test]
    fn an_accessory_welded_to_a_carried_part_follows_the_body_as_well() {
        let (mut d, m) = spawn(RigType::R6);
        let head = d.find_named(m, "Head").unwrap();
        let at = |x: f32, y: f32, z: f32| Variant::CFrame(CFrame::new(Vector3::new(x, y, z), rbx_dom_weak::types::Matrix3::identity()));
        // A hat with no motor and no attachment: the carry walk has it, one
        // stud above the head (a `Weld` would be read as a motor of the rig and
        // become a joint, which is the case this test is not about).
        let hat = d.dom.insert(m, InstanceBuilder::new("Part").with_name("HatPart"));
        d.dom.insert(head, InstanceBuilder::new("WeldConstraint").with_name("HatWeld")
            .with_property("Part0", Variant::Ref(head))
            .with_property("Part1", Variant::Ref(hat))
            .with_property("CFrame0", at(0.0, 1.0, 0.0))
            .with_property("State", Variant::Int32(3)));
        // A face whose weld names the hat, on the hat's front.
        let acc = d.dom.insert(m, InstanceBuilder::new("Accessory").with_name("Face"));
        let handle = d.dom.insert(acc, InstanceBuilder::new("Handle"));
        d.dom.insert(handle, InstanceBuilder::new("Attachment").with_name("NoseAttachment"));
        d.dom.insert(handle, InstanceBuilder::new("Weld").with_name("AccessoryWeld")
            .with_property("Part0", Variant::Ref(hat))
            .with_property("Part1", Variant::Ref(handle))
            .with_property("C0", at(0.0, 0.4, -0.6))
            .with_property("C1", at(0.0, 0.0, 0.0)));
        let rig = Rig::read(&d, m);
        assert_eq!(rig.attached.len(), 2, "the face and the hat ride the rig: {:?}", rig.attached);
        assert_eq!(rig.frozen_attached(), 0, "both have a base the rig can reach: {:?}", rig.attached);
        let root = Xform { pos: Vec3::new(10.0, 0.0, 0.0), rot: Mat3::IDENTITY };
        let pose: HashMap<Ref, Xform> = rig.solve(root, &HashMap::new()).into_iter().collect();
        let Some(on_head) = pose.get(&handle).map(|h| cf_inv(&pose[&head]).apply(h.pos)) else {
            panic!("the face never reached the pose: {:?}", rig.attached);
        };
        assert!((on_head - Vec3::new(0.0, 1.4, -0.6)).length() < 1e-3,
            "the face did not stay 0.4 above and 0.6 in front of the hat on the head: {on_head:?}");
    }

    /// `Accoutrement::findFirstMatchingAttachment` *recurses* over the
    /// character: its attachments are not only on the model's direct children.
    /// Matched against the direct children alone, an accessory whose name
    /// lives on a part filed one Model deeper matched nothing and fell back to
    /// the legacy head weld, sitting in the wrong place — "the face
    /// accessories are still not welded right".
    #[test]
    fn an_accessory_matches_an_attachment_nested_in_the_character() {
        let (mut d, m) = spawn(RigType::R6);
        let at = |x: f32, y: f32, z: f32| Variant::CFrame(CFrame::new(Vector3::new(x, y, z), rbx_dom_weak::types::Matrix3::identity()));
        // A part of this body, one Model deep, carrying the attachment the
        // accessory's handle names.
        let armor = d.dom.insert(m, InstanceBuilder::new("Model").with_name("Armor"));
        let visor = d.dom.insert(armor, InstanceBuilder::new("Part").with_name("Visor"));
        d.dom.insert(visor, InstanceBuilder::new("Attachment").with_name("FaceAttachment")
            .with_property("CFrame", at(0.0, 0.3, -0.5)));
        // An accessory whose handle attachment has the same name, at its origin.
        let acc = d.dom.insert(m, InstanceBuilder::new("Accessory").with_name("Face"));
        let handle = d.dom.insert(acc, InstanceBuilder::new("Handle"));
        d.dom.insert(handle, InstanceBuilder::new("Attachment").with_name("FaceAttachment"));
        let rig = Rig::read(&d, m);
        let Some(found) = rig.attached.iter().find(|a| a.handle == handle) else {
            panic!("the face never joined the rig: {:?}", rig.attached);
        };
        assert_eq!(found.part, visor,
            "the face did not take the nested part's attachment: {:?}", found);
        assert_eq!(found.via, 2, "the name match did not decide: {:?}", found);
        assert!((found.offset.pos - Vec3::new(0.0, 0.3, -0.5)).length() < 1e-3,
            "the face did not take the attachment frame: {:?}", found.offset.pos);
    }

    #[test]
    fn streamed_outside_motor_promotes_a_stale_loose_part_to_the_rig_pose() {
        let (mut d, m) = spawn(RigType::R6);
        let arm = d.find_named(m, "Right Arm").unwrap();
        let ws = d.workspace().unwrap();
        let saw = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("Saw"));
        let blade = d.dom.insert(saw, InstanceBuilder::new("Part").with_name("Blade"));
        let motor = d.dom.insert(saw, InstanceBuilder::new("Motor6D").with_name("HandToSaw")
            .with_property("Part0", Variant::Ref(arm))
            .with_property("Part1", Variant::Ref(blade)));

        // The far endpoint was previously encountered while streamed outside
        // Workspace and recorded as a loose base. It is now in Workspace and
        // this refresh sees the completed external Motor6D.
        let mut rig = Rig::read(&d, m);
        rig.attached.push(Attached {
            handle: blade,
            part: blade,
            offset: Xform { pos: Vec3::ZERO, rot: Mat3::IDENTITY },
            via: 4,
            loose: true,
        });
        rig.refresh_attached_with(&d, m, &[motor]);
        assert!(rig.joints.iter().any(|j| j.motor == motor && j.part1 == blade),
            "the completed Motor6D was not adopted: {:?}", rig.joints.iter().map(|j| j.name.as_str()).collect::<Vec<_>>());
        assert!(!rig.attached.iter().any(|a| a.handle == blade && a.loose),
            "the stale loose placeholder still suppresses animated placement: {:?}", rig.attached);

        let shoulder = rig.joints.iter().find(|j| j.name == "Right Shoulder").unwrap().motor;
        let swing = HashMap::from([(shoulder, Xform { pos: Vec3::ZERO, rot: Mat3::from_rotation_x(0.5) })]);
        let pose: HashMap<Ref, Xform> = rig.solve(Xform { pos: Vec3::ZERO, rot: Mat3::IDENTITY }, &swing).into_iter().collect();
        assert!(pose.contains_key(&blade), "the saw blade is absent from the solved pose");
    }

    /// A game clones its saw into the Workspace and Motor6Ds it to the hand.
    /// The joint that carries the saw is filed under the saw, not under the
    /// character, so the rig's own scan never sees it; its parts are held
    /// together by WeldConstraints. In the client that Motor6D is a solver
    /// joint of the same world root as the limbs (`createKernelJoint`), so the
    /// blade is a *chain* joint of this rig: it follows the hand through the
    /// pose the animation writes, and everything its WeldConstraints hold
    /// follows the blade. Read as a loose part instead, the blade only
    /// followed the document's own CFrame writes — "one part follows my
    /// rotation but not the animation".
    #[test]
    fn a_saw_motor6d_d_to_the_hand_follows_the_hand_and_carries_its_welds() {
        let (mut d, m) = spawn(RigType::R6);
        let arm = d.find_named(m, "Right Arm").unwrap();
        let cf = |x: f32, y: f32, z: f32| Variant::CFrame(CFrame::new(Vector3::new(x, y, z), rbx_dom_weak::types::Matrix3::identity()));
        let ws = d.workspace().unwrap();
        let saw = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("Saw"));
        let blade = d.dom.insert(saw, InstanceBuilder::new("Part").with_name("Blade"));
        let handle = d.dom.insert(saw, InstanceBuilder::new("Part").with_name("Handle"));
        let connector = d.dom.insert(saw, InstanceBuilder::new("Part").with_name("HandleConnector"));
        let external_mount = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("ExternalMount"));
        let tag = d.dom.insert(external_mount, InstanceBuilder::new("Part").with_name("Tag"));
        d.dom.insert(external_mount, InstanceBuilder::new("WeldConstraint").with_name("ArmTag")
            .with_property("Part0", Variant::Ref(arm))
            .with_property("Part1", Variant::Ref(tag))
            .with_property("State", 3i32)
            .with_property("CFrame0", cf(0.0, 0.0, -3.0)));
        d.dom.get_by_ref_mut(handle).unwrap().properties.insert(ustr("CFrame"), cf(0.0, 0.0, -1.0));
        d.dom.get_by_ref_mut(connector).unwrap().properties.insert(ustr("CFrame"), cf(0.0, 0.0, -2.0));
        // The joint that carries the saw lives in the saw, not in the character.
        let motor = d.dom.insert(saw, InstanceBuilder::new("Motor6D").with_name("HandToSaw")
            .with_property("Part0", Variant::Ref(arm))
            .with_property("Part1", Variant::Ref(blade)));
        let mount_weld = d.find_named(external_mount, "ArmTag").unwrap();
        d.dom.insert(saw, InstanceBuilder::new("WeldConstraint").with_name("BladeToHandle")
            .with_property("Part0", Variant::Ref(blade))
            .with_property("Part1", Variant::Ref(handle))
            .with_property("State", 3i32)
            .with_property("CFrame0", cf(0.0, 0.0, -1.0)));
        d.dom.insert(saw, InstanceBuilder::new("WeldConstraint").with_name("HandleToConnector")
            .with_property("Part0", Variant::Ref(handle))
            .with_property("Part1", Variant::Ref(connector))
            .with_property("State", 3i32)
            .with_property("CFrame0", cf(0.0, 0.0, -1.0)));
        // Without the joint from the reader's marks the rig knows nothing of it.
        assert!(Rig::read(&d, m).attached.iter().all(|a| a.handle != handle),
            "the saw joined a rig that never met its joint");
        let rig = Rig::read_with(&d, m, &[motor, mount_weld]);
        assert!(rig.joints.iter().any(|j| j.motor == motor && j.part1 == blade),
            "the saw's Motor6D is not a chain joint of the rig: {:?}",
            rig.joints.iter().map(|j| j.name.clone()).collect::<Vec<_>>());
        let entry = |r: Ref| rig.attached.iter().find(|a| a.handle == r);
        assert!(entry(blade).is_none(),
            "the rig poses the blade through the Motor6D; it must not also carry it: {:?}", rig.attached);
        assert!(entry(handle).is_some_and(|a| !a.loose && a.part == blade),
            "the handle never joined the saw: {:?}", rig.attached);
        assert!(entry(connector).is_some_and(|a| !a.loose),
            "the connector never joined the saw: {:?}", rig.attached);
        assert!(entry(tag).is_some_and(|a| !a.loose && a.part == arm),
            "an external WeldConstraint nested under another Model was missed: {:?}", rig.attached);
        assert_eq!(rig.frozen_attached(), 0, "nothing about the saw is frozen: {:?}", rig.attached);
        // The hand poses the blade (identity C0/C1: it sits on the arm) and
        // the blade's own welds carry the rest — at the rest pose and under a
        // rotated root alike, which is what "follows the rotation but not the
        // animation" failed at.
        for ang in [0.0f32, 1.2] {
            let root = Xform { pos: Vec3::new(0.0, 3.0, 0.0), rot: Mat3::from_rotation_y(ang) };
            let shoulder = rig.joints.iter().find(|j| j.name == "Right Shoulder").unwrap().motor;
            let transforms = HashMap::from([(shoulder, Xform {
                pos: Vec3::ZERO,
                rot: Mat3::from_rotation_x(0.65),
            })]);
            let pose = rig.solve(root, &transforms);
            let at = |r: Ref| pose.iter().find(|(x, _)| *x == r).map(|(_, xf)| *xf);
            let arm_at = at(arm).expect("the arm was never placed");
            let blade_at = at(blade).expect("the blade did not follow the hand");
            assert!((blade_at.pos - arm_at.pos).length() < 1e-3,
                "the blade left the hand at {ang} rad: {:?} vs {:?}", blade_at.pos, arm_at.pos);
            let on_blade = cf_inv(&blade_at).apply(at(handle).expect("the handle never reached the pose").pos);
            assert!((on_blade - Vec3::new(0.0, 0.0, -1.0)).length() < 1e-3,
                "the handle did not stay on the blade at {ang} rad: {on_blade:?}");
            let on_handle = cf_inv(&at(handle).unwrap()).apply(at(connector).unwrap().pos);
            assert!((on_handle - Vec3::new(0.0, 0.0, -1.0)).length() < 1e-3,
                "the connector did not stay on the handle at {ang} rad: {on_handle:?}");
            let on_arm = cf_inv(&arm_at).apply(at(tag).expect("the external WeldConstraint was not posed").pos);
            assert!((on_arm - Vec3::new(0.0, 0.0, -3.0)).length() < 1e-3,
                "the nested WeldConstraint did not follow the animated arm at {ang} rad: {on_arm:?}");
        }
    }
}

#[cfg(test)]
mod hip_tests {
    use super::*;

    /// Studio's R15 body file: hip height 2.0 as it stands; with Studio's
    /// default Play sizes, Studio's own Play character measures 2.1924.
    /// A default HumanoidDescription (BodyTypeScale 0.3, ProportionScale 1)
    /// gives Studio's own Play character's part sizes; BodyTypeScale 0 (the
    /// user's avatar in checks/avatar-parity) keeps the body file's sizes,
    /// as Studio's Play character for that avatar measures.
    #[test]
    fn body_type_sizes_match_studio() {
        let Some(path) = studio_character_file(RigType::R15) else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let size = |s: &Scales| {
            let mut file = Document::decode(&bytes).unwrap();
            let root = file.root_ref();
            let m = dom_class_child(&file, root, "Model").unwrap();
            apply_r15_scales(&mut file, m, s);
            let mut out = HashMap::new();
            for p in file.get_by_ref(m).unwrap().children().to_vec() {
                let i = file.get_by_ref(p).unwrap();
                if let Some(Variant::Vector3(v)) = i.properties.get(&ustr("Size")) {
                    out.insert(i.name.clone(), Vec3::new(v.x, v.y, v.z));
                }
            }
            out
        };
        let def = size(&Scales::default());
        for (name, want) in mech::R15_DEFAULT_PART_SIZES {
            if *name == "Head" {
                continue; // the file's head is replaced by the dynamic head
            }
            let got = def[*name];
            assert!((got - Vec3::from(*want)).abs().max_element() < 0.0011, "{name}: {got} vs {want:?}");
        }
        let classic = size(&Scales { body_type: 0.0, proportion: 0.0, ..Scales::default() });
        assert!((classic["LeftUpperArm"] - Vec3::new(1.0, 1.1687, 1.0)).abs().max_element() < 1e-3);
        assert!((classic["LeftHand"] - Vec3::new(1.0, 0.3001, 1.0)).abs().max_element() < 1e-3);
        assert!((classic["UpperTorso"] - Vec3::new(2.0, 1.6, 1.0)).abs().max_element() < 1e-3);
    }

    #[test]
    fn hip_height_from_the_legs() {
        let Some(path) = studio_character_file(RigType::R15) else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let mut file = Document::decode(&bytes).unwrap();
        let root = file.root_ref();
        let m = dom_class_child(&file, root, "Model").unwrap();
        let hip = |f: &rbx_dom_weak::WeakDom| r15_hip_height(f, m).unwrap();
        assert!((hip(&file) - 2.0).abs() < 1e-3, "file hip {}", hip(&file));
        apply_r15_scales(&mut file, m, &Scales::default());
        let scaled = hip(&file);
        assert!(
            (scaled - mech::R15_PLAY_HIP_HEIGHT).abs() < 0.005,
            "scaled hip {scaled}"
        );
    }

    /// A package body (Studio 0.747, the same avatar: HipHeight 1.9670, root
    /// attachment y -0.9541, root 2.9668 over the floor, soles at 0) came out
    /// 1.363 with the root attachment left at the body file's -0.35: the
    /// character stood 0.6 low. Re-seating sets both from the legs.
    fn vec3_of_dom(f: &rbx_dom_weak::WeakDom, r: Ref, k: &str) -> Vec3 {
        match f.get_by_ref(r).unwrap().properties.get(&ustr(k)) {
            Some(Variant::Vector3(v)) => Vec3::new(v.x, v.y, v.z),
            _ => panic!("{k}"),
        }
    }

    #[test]
    fn package_legs_reseat_root_attachment_and_hip_height() {
        let Some(path) = studio_character_file(RigType::R15) else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let mut file = Document::decode(&bytes).unwrap();
        let m = dom_class_child(&file, file.root_ref(), "Model").unwrap();
        apply_r15_scales(&mut file, m, &Scales::default());
        let att = |f: &rbx_dom_weak::WeakDom, part: &str, name: &str| {
            let a = dom_child(f, dom_child(f, m, part).unwrap(), name).unwrap();
            match f.get_by_ref(a).unwrap().properties.get(&ustr("CFrame")) {
                Some(Variant::CFrame(c)) => (a, c.clone()),
                _ => panic!("{part}.{name}"),
            }
        };
        // Studio's default body: -1.0.
        let (_, root_cf) = att(&file, "HumanoidRootPart", "RootRigAttachment");
        assert!((root_cf.position.y + 1.0).abs() < 1e-3, "default root attachment {}", root_cf.position.y);
        // A package: shorter upper legs, the root attachment stale.
        let (ra, rc) = att(&file, "HumanoidRootPart", "RootRigAttachment");
        set(&mut file, ra, "CFrame", rbx_dom_weak::types::CFrame::new(rbx_dom_weak::types::Vector3::new(0.0, -0.35, 0.0), rc.orientation));
        for side in ["Left", "Right"] {
            let (k, kc) = att(&file, &format!("{side}UpperLeg"), &format!("{side}KneeRigAttachment"));
            let mut p = kc.position;
            p.y += 0.2;
            set(&mut file, k, "CFrame", rbx_dom_weak::types::CFrame::new(p, kc.orientation));
        }
        reseat_r15_joints(&mut file, m);
        let y = |part: &str, name: &str| att(&file, part, name).1.position.y;
        let leg = y("LeftUpperLeg", "LeftHipRigAttachment") - y("LeftUpperLeg", "LeftKneeRigAttachment")
            + y("LeftLowerLeg", "LeftKneeRigAttachment") - y("LeftLowerLeg", "LeftAnkleRigAttachment")
            + y("LeftFoot", "LeftAnkleRigAttachment")
            + vec3_of_dom(&file, dom_child(&file, m, "LeftFoot").unwrap(), "Size").y * 0.5;
        let hip = r15_hip_height(&file, m).unwrap();
        assert!((hip - leg).abs() < 1e-5 && (hip - (mech::R15_PLAY_HIP_HEIGHT - 0.2)).abs() < 0.01, "hip {hip} leg {leg}");
        let half = vec3_of_dom(&file, dom_child(&file, m, "HumanoidRootPart").unwrap(), "Size").y * 0.5;
        let root_y = y("HumanoidRootPart", "RootRigAttachment");
        assert!((root_y - (y("LowerTorso", "RootRigAttachment") - y("LowerTorso", "LeftHipRigAttachment") - half)).abs() < 1e-5);
        // Standing (root at HipHeight + half its height), the soles touch y 0.
        let sole = (hip + half) + root_y - y("LowerTorso", "RootRigAttachment") + y("LowerTorso", "LeftHipRigAttachment") - leg;
        assert!(sole.abs() < 1e-4, "soles at {sole}");
        let h = dom_class_child(&file, m, "Humanoid").unwrap();
        assert!(matches!(file.get_by_ref(h).unwrap().properties.get(&ustr("HipHeight")), Some(Variant::Float32(v)) if (v - hip).abs() < 1e-6));
    }

    #[test]
    fn custom_rig_primary_part_flipped_joint_and_hip_height() {
        use rbx_dom_weak::InstanceBuilder;
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let m = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("Spider"));
        let body = d.dom.insert(
            m,
            InstanceBuilder::new("Part")
                .with_name("Body")
                .with_property("Size", Vector3::new(3.0, 2.0, 4.0)),
        );
        let limb = d.dom.insert(
            m,
            InstanceBuilder::new("Part")
                .with_name("Leg1")
                .with_property("Size", Vector3::new(1.0, 1.0, 1.0)),
        );
        if let Some(model_inst) = d.dom.get_by_ref_mut(m) {
            model_inst.properties.insert(ustr("PrimaryPart"), Variant::Ref(body));
        }
        d.dom.insert(
            m,
            InstanceBuilder::new("Humanoid")
                .with_property("RigType", Enum::from_u32(0))
                .with_property("HipHeight", 1.5f32),
        );
        // Reversed polarity joint: Part1 is the root (`body`), Part0 is `limb`.
        let c0 = CFrame::new(Vector3::new(0.0, 1.0, 0.0), rbx_dom_weak::types::Matrix3::identity());
        let c1 = CFrame::new(Vector3::new(2.0, 0.0, 0.0), rbx_dom_weak::types::Matrix3::identity());
        let motor = d.dom.insert(
            m,
            InstanceBuilder::new("Motor6D")
                .with_name("FlippedHip")
                .with_property("Part0", limb)
                .with_property("Part1", body)
                .with_property("C0", c0)
                .with_property("C1", c1),
        );
        let rig = Rig::read(&d, m);
        assert_eq!(rig.root, body, "Model.PrimaryPart resolves custom rig root");
        assert_eq!(rig.joints.len(), 1, "flipped Part1->root joint must be included");
        assert!(rig.joints[0].flipped, "joint must be marked flipped");
        assert_eq!(rig.joints[0].part0, body);
        assert_eq!(rig.joints[0].part1, limb);

        // Solve with a non-identity Transform and verify the exact Motor6D
        // invariant: `Part1_world * C1 == Part0_world * C0 * Transform`.
        let root_xf = Xform { pos: Vec3::new(10.0, 5.0, -3.0), rot: Mat3::from_rotation_y(0.7) };
        let transform = Xform { pos: Vec3::new(0.5, -0.25, 1.0), rot: Mat3::from_rotation_x(0.4) };
        let mut transforms = HashMap::new();
        transforms.insert(motor, transform);
        let posed: HashMap<Ref, Xform> = rig.solve(root_xf, &transforms).into_iter().collect();
        let limb_xf = posed[&limb];
        let lhs = cf_mul(&root_xf, &Xform::from_cframe(&c1));
        let rhs = cf_mul(&cf_mul(&limb_xf, &Xform::from_cframe(&c0)), &transform);
        assert!((lhs.pos - rhs.pos).length() < 1e-4, "pos mismatch: {:?} vs {:?}", lhs.pos, rhs.pos);
        assert!((lhs.rot.x_axis - rhs.rot.x_axis).length() < 1e-4);
        assert!((lhs.rot.y_axis - rhs.rot.y_axis).length() < 1e-4);

        // Custom R6 rig with explicit HipHeight=1.5 and no Torso/Left Leg must
        // NOT add the +2.0 phantom R6 leg height: root_height = half(1.0) + hip(1.5) = 2.5.
        let rh = root_height(&d, m);
        assert!((rh - 2.5).abs() < 1e-4, "expected 2.5 without phantom legs, got {rh}");
    }
}

/// Humanoid.Touched(otherPart, limb): fired with a touch that starts
/// between a character's body part (a direct child of the Humanoid's
/// model) and anything else, for each side that is one.
/// `find_child(model, "Humanoid")`, remembered per model until the next tree
/// change in the document (`tree_revision`). A touch reaches here for both
/// parts of every touching pair, and a map's parts sit in Models with
/// thousands of children: scanning them was ~6% of a large test place's Play step.
/// (The child count guards against an edit that skipped the journal.)
fn humanoid_child(d: &Document, model: Ref) -> Option<Ref> {
    #[derive(Default)]
    struct Memo {
        doc: u64,
        tree_revision: u64,
        journal_pos: u64,
        map: rustc_hash::FxHashMap<Ref, (Option<Ref>, usize)>,
    }
    thread_local! {
        static MEMO: std::cell::RefCell<Memo> = Default::default();
    }
    let children = d.dom.get_by_ref(model)?.children().len();
    MEMO.with(|m| {
        let mut m = m.borrow_mut();
        if m.doc != d.id || m.map.len() > 4096 {
            m.doc = d.id;
            m.map.clear();
        } else if m.tree_revision != d.tree_revision {
            // A tree change can only change the answer for the parent it
            // lands under (a child added there, or the remembered Humanoid
            // moved / removed: the parent check below). Without the marks
            // (dropped already), start over.
            match d.marks_since(m.journal_pos) {
                Some(marks) => {
                    for mark in marks {
                        if let doc::Mark::Tree(t) = *mark {
                            if let Some(i) = d.dom.get_by_ref(t) {
                                // A child that isn't a Humanoid can't become the
                                // first Humanoid child: only the count moves.
                                let parent = i.parent();
                                if i.class == "Humanoid" {
                                    m.map.remove(&parent);
                                } else if let Some(e) = m.map.get_mut(&parent) {
                                    e.1 = d.dom.get_by_ref(parent).map_or(0, |p| p.children().len());
                                }
                            }
                        }
                    }
                }
                None => m.map.clear(),
            }
        }
        m.tree_revision = d.tree_revision;
        m.journal_pos = d.journal_end();
        if let Some(&(h, n)) = m.map.get(&model) {
            let still = match h {
                Some(h) => d.dom.get_by_ref(h).is_some_and(|i| i.parent() == model && i.class == "Humanoid"),
                None => true,
            };
            if n == children && still {
                return h;
            }
        }
        let h = d.find_child(model, "Humanoid");
        m.map.insert(model, (h, children));
        h
    })
}

pub fn fire_humanoid_touched(rt: &crate::runtime::Runtime, a: Ref, b: Ref) {
    for (limb, other) in [(a, b), (b, a)] {
        let h = rt.world_mut().and_then(|w| {
            let d = w.d();
            let model = d.dom.get_by_ref(limb)?.parent();
            if model.is_none() || d.dom.get_by_ref(model)?.class != "Model" {
                return None;
            }
            humanoid_child(d, model)
        });
        if let Some(h) = h {
            rt.fire(h, "Touched", vec![rt.inst(other), rt.inst(limb)]);
        }
    }
}

// ----------------------------------------------------- avatar joint upgrade

/// StarterPlayer.AvatarJointUpgrade (RolloutState, saved as
/// `AvatarJointUpgrade_SerializedRollout`): Disabled 1 keeps Motor6D rigs,
/// Enabled 2 and Default 0 (or no saved value) upgrade them, Studio 0.746
/// and live Roblox both having FFlagAvatarJointUpgradeDefaultOn = true
/// (clientsettingscdn PCStudioApp / PCDesktopClient, 2026-11-08).
pub fn joint_upgrade(doc: &Document) -> bool {
    let Some(sp) = doc.find_child(doc.dom.root_ref(), "StarterPlayer") else {
        return true;
    };
    for key in ["AvatarJointUpgrade", "AvatarJointUpgrade_SerializedRollout"] {
        if let Some(Variant::Enum(e)) = doc.prop(sp, key) {
            return e.to_u32() != 1;
        }
    }
    true
}

/// One upgraded joint as Studio 0.746 builds it (measured on a spawned
/// R15 character): the BallSocketConstraint's UpperAngle, TwistLowerAngle,
/// TwistUpperAngle, MaxFrictionTorque, and for the shoulders the rotation
/// of the `JointRotation` attachments (Part0 side, Part1 side) it uses
/// instead of the rig attachments. MaxFrictionTorque is Studio's value for
/// its default body (it depends on the body's masses; it only acts when a
/// ball socket is simulated, and rustudio's joints are kinematic while
/// alive and disabled on death, as Studio's are).
pub struct UpgradeSpec {
    pub upper: f32,
    pub twist: (f32, f32),
    pub friction: f32,
    pub rotation: Option<([f32; 9], [f32; 9])>,
}

pub fn upgrade_spec(joint: &str) -> Option<UpgradeSpec> {
    let s = |upper, lo, hi, friction| UpgradeSpec { upper, twist: (lo, hi), friction, rotation: None };
    Some(match joint {
        "LeftWrist" | "RightWrist" => s(30.0, -10.0, 10.0, 16.179_634),
        "LeftElbow" | "RightElbow" => s(20.0, 5.0, 120.0, 55.882_8),
        "LeftShoulder" => UpgradeSpec {
            rotation: Some((
                [-1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, -1.0],
                [0.0, -1.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, -1.0],
            )),
            ..s(110.0, -85.0, 85.0, 47.937_03)
        },
        "RightShoulder" => UpgradeSpec {
            rotation: Some((
                [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
                [0.0, 1.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0],
            )),
            ..s(110.0, -85.0, 85.0, 47.937_03)
        },
        "LeftAnkle" | "RightAnkle" => s(10.0, -10.0, 10.0, 25.253_056),
        "LeftKnee" | "RightKnee" => s(5.0, -120.0, -5.0, 67.240_42),
        "Waist" => s(20.0, -40.0, 20.0, 40.519_5),
        "LeftHip" | "RightHip" => s(40.0, -5.0, 80.0, 24.025_192),
        "Neck" => s(45.0, -40.0, 40.0, 37.704_8),
        _ => return None,
    })
}

fn rig_attachment(dom: &rbx_dom_weak::WeakDom, part: Ref, name: &str) -> Option<Ref> {
    dom.get_by_ref(part)?.children().iter().copied().find(|c| {
        dom.get_by_ref(*c)
            .is_some_and(|i| i.class == "Attachment" && i.name == name)
    })
}

fn att_cf(dom: &rbx_dom_weak::WeakDom, a: Ref) -> CFrame {
    match dom.get_by_ref(a).and_then(|i| i.properties.get(&ustr("CFrame"))) {
        Some(Variant::CFrame(c)) => *c,
        _ => CFrame::identity(),
    }
}

/// Builds Studio's upgraded joint `name` between `p0` (attachment `a0`)
/// and `p1` (`a1`): an AnimationConstraint (kinematic, MaxTorque 3000)
/// and, except for Root, a BallSocketConstraint, both parented to `p1`.
/// Returns the AnimationConstraint.
pub fn build_upgraded_joint(
    dom: &mut rbx_dom_weak::WeakDom,
    name: &str,
    p0: Ref,
    a0: Ref,
    p1: Ref,
    a1: Ref,
) -> Ref {
    let ac = dom.insert(
        p1,
        InstanceBuilder::new("AnimationConstraint")
            .with_name(name)
            .with_property("Attachment0", Variant::Ref(a0))
            .with_property("Attachment1", Variant::Ref(a1))
            .with_property("Part0", Variant::Ref(p0))
            .with_property("Part1", Variant::Ref(p1))
            .with_property("C0", Variant::CFrame(att_cf(dom, a0)))
            .with_property("C1", Variant::CFrame(att_cf(dom, a1)))
            .with_property("Transform", Variant::CFrame(CFrame::identity()))
            .with_property("IsKinematic", true)
            .with_property("MaxForce", 0.0f32)
            .with_property("MaxTorque", 3000.0f32)
            .with_property("Enabled", true)
            .with_property("Visible", false),
    );
    if let Some(spec) = upgrade_spec(name) {
        let (b0, b1) = match spec.rotation {
            Some((r0, r1)) => {
                let jr = |dom: &mut rbx_dom_weak::WeakDom, a: Ref, r: [f32; 9]| {
                    let cf = CFrame::new(
                        Vector3::new(0.0, 0.0, 0.0),
                        rbx_dom_weak::types::Matrix3::new(
                            Vector3::new(r[0], r[1], r[2]),
                            Vector3::new(r[3], r[4], r[5]),
                            Vector3::new(r[6], r[7], r[8]),
                        ),
                    );
                    dom.insert(
                        a,
                        InstanceBuilder::new("Attachment")
                            .with_name("JointRotation")
                            .with_property("CFrame", Variant::CFrame(cf))
                            .with_property("Visible", false),
                    )
                };
                (jr(dom, a0, r0), jr(dom, a1, r1))
            }
            None => (a0, a1),
        };
        dom.insert(
            p1,
            InstanceBuilder::new("BallSocketConstraint")
                .with_name(format!("{name}BallSocket"))
                .with_property("Attachment0", Variant::Ref(b0))
                .with_property("Attachment1", Variant::Ref(b1))
                .with_property("LimitsEnabled", true)
                .with_property("UpperAngle", spec.upper)
                .with_property("TwistLimitsEnabled", true)
                .with_property("TwistLowerAngle", spec.twist.0)
                .with_property("TwistUpperAngle", spec.twist.1)
                .with_property("MaxFrictionTorque", spec.friction)
                .with_property("Restitution", 0.0f32)
                .with_property("Radius", 0.15f32)
                .with_property("Enabled", true)
                .with_property("Visible", false),
        );
    }
    ac
}

/// Studio's joint upgrade of an R15 character: each Motor6D that joins two
/// body parts on same-named `<Joint>RigAttachment`s becomes an
/// AnimationConstraint + BallSocketConstraint (other Motor6Ds stay:
/// DFFlagAvatarJointUpgradeOnlyDestroyRigMotor6Ds). R6 rigs are left as
/// they are (measured: an R6 character keeps its Motor6Ds).
pub fn upgrade_rig(dom: &mut rbx_dom_weak::WeakDom, model: Ref) -> usize {
    let motors: Vec<(Ref, String, Ref, Ref)> = dom
        .descendants_of(model)
        .filter(|i| i.class == "Motor6D")
        .filter_map(|i| {
            let part = |k: &str| match i.properties.get(&ustr(k)) {
                Some(Variant::Ref(r)) if r.is_some() => Some(*r),
                _ => None,
            };
            Some((i.referent(), i.name.clone(), part("Part0")?, part("Part1")?))
        })
        .collect();
    let mut n = 0;
    for (m, name, p0, p1) in motors {
        let att = format!("{name}RigAttachment");
        let (Some(a0), Some(a1)) = (rig_attachment(dom, p0, &att), rig_attachment(dom, p1, &att)) else {
            continue;
        };
        let transform = dom
            .get_by_ref(m)
            .and_then(|i| i.properties.get(&ustr("Transform")).cloned());
        let ac = build_upgraded_joint(dom, &name, p0, a0, p1, a1);
        if let (Some(t), Some(i)) = (transform, dom.get_by_ref_mut(ac)) {
            i.properties.insert(ustr("Transform"), t);
        }
        dom.destroy(m);
        n += 1;
    }
    if n > 0 {
        add_r15_no_collisions(dom, model);
    }
    n
}

/// The NoCollisionConstraints Studio's R15 avatar build puts beside the upgraded joints
/// (read from Studio-11-13, CreateHumanoidModelFromDescription(default, R15)):
/// `Part0/<Part1>NoCollision`, Part0 = its parent, all Enabled. They decide which body
/// parts of a dead character push each other apart (solver/CHAR-NOTES, T14): the root
/// part never collides with the UpperTorso or the Head it overlaps.
pub const R15_NO_COLLISIONS: [(&str, &str); 19] = [
    ("LeftUpperArm", "LeftHand"),
    ("RightUpperArm", "RightHand"),
    ("UpperTorso", "HumanoidRootPart"),
    ("UpperTorso", "RightUpperLeg"),
    ("UpperTorso", "LeftUpperLeg"),
    ("UpperTorso", "LeftLowerLeg"),
    ("UpperTorso", "RightLowerLeg"),
    ("UpperTorso", "LeftLowerArm"),
    ("UpperTorso", "RightLowerArm"),
    ("LeftUpperLeg", "RightUpperLeg"),
    ("LeftUpperLeg", "LeftFoot"),
    ("LowerTorso", "LeftUpperArm"),
    ("LowerTorso", "RightUpperArm"),
    ("LowerTorso", "LeftLowerLeg"),
    ("LowerTorso", "RightLowerLeg"),
    ("RightUpperLeg", "RightFoot"),
    ("Head", "HumanoidRootPart"),
    ("Head", "LeftUpperArm"),
    ("Head", "RightUpperArm"),
];

fn add_r15_no_collisions(dom: &mut rbx_dom_weak::WeakDom, model: Ref) {
    for (a, b) in R15_NO_COLLISIONS {
        let (Some(p0), Some(p1)) = (dom_child(dom, model, a), dom_child(dom, model, b)) else { continue };
        let name = format!("{b}NoCollision");
        if dom_child(dom, p0, &name).is_some() {
            continue;
        }
        dom.insert(
            p0,
            InstanceBuilder::new("NoCollisionConstraint")
                .with_name(name)
                .with_property("Part0", Variant::Ref(p0))
                .with_property("Part1", Variant::Ref(p1))
                .with_property("Enabled", true),
        );
    }
}


/// Joint classes posed by an Animator through Transform.
pub fn is_animated_joint(class: &str) -> bool {
    class == "Motor6D" || class == "AnimationConstraint"
}

/// The BallSocketConstraints of an upgraded rig.
pub fn ball_sockets(doc: &Document, model: Ref) -> Vec<Ref> {
    doc.dom
        .descendants_of(model)
        .filter(|i| i.class == "BallSocketConstraint")
        .map(|i| i.referent())
        .collect()
}

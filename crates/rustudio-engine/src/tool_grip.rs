//! A Tool going into a character's hand creates its `RightGrip` Weld and turns
//! its Handle's CanCollide off, as Studio's grip builder does (see
//! `gripped_tools`). Removing the Tool from the character destroys `RightGrip`.
//! The writes happen in runtime.rs's parent change, after the hierarchy signals.

use glam::{Mat3, Vec3};
use rbx_dom_weak::types::{CFrame, Ref, Variant};
use rbx_dom_weak::{ustr, InstanceBuilder};
use rustudio_core::doc::{self, Document};
use rustudio_core::math::Xform;

/// One Tool entering a character's hand in the Workspace.
pub struct GrippedTool {
    pub tool: Ref,
    pub hand: Ref,
    pub handle: Ref,
    pub c0: CFrame,
    pub c1: CFrame,
    pub turn_off_collide: bool,
}

fn is_r15_character(d: &Document, model: Ref, hum: Ref) -> bool {
    // `Document::prop` supplies Humanoid.RigType's class default (R6) even
    // when the wire omitted the property. For live rigs, absence means infer
    // the rig from its limbs instead; only honor the enum when it was explicit.
    let rig_type = d
        .dom
        .get_by_ref(hum)
        .and_then(|i| i.properties.get(&ustr("RigType")).cloned());
    match rustudio_render::scene::enum_u32(rig_type) {
        Some(v) => v != 0,
        None => {
            d.find_named(model, "RightHand").is_some()
                && d.find_named(model, "Right Arm").is_none()
        }
    }
}

fn character_right_hand(d: &Document, model: Ref, r15: bool) -> Option<Ref> {
    let find = |name: &str| {
        d.dom.get_by_ref(model)?.children().iter().copied().find(|c| {
            d.dom
                .get_by_ref(*c)
                .is_some_and(|i| i.name == name && doc::is_a(&i.class, "BasePart"))
        })
    };
    let (primary, fallback) = if r15 {
        ("RightHand", "Right Arm")
    } else {
        ("Right Arm", "RightHand")
    };
    find(primary).or_else(|| find(fallback))
}

/// The RightGrip `C0` frame for `model` matching Roblox's
/// `Humanoid::getRightArmGrip` (R15 searches for `RightGripAttachment` and
/// uses its frame unchanged with a `Y = -0.2` fallback; R6 always uses the
/// legacy `Y = -1` frame rotated `-90°` around X).
pub fn grip_c0_for(d: &Document, model: Ref) -> CFrame {
    let r15 = d
        .dom
        .get_by_ref(model)
        .and_then(|m| {
            m.children()
                .iter()
                .copied()
                .find(|c| d.class_of(*c).is_some_and(|k| doc::is_a(&k, "Humanoid")))
        })
        .map(|hum| is_r15_character(d, model, hum))
        .unwrap_or_else(|| {
            d.find_named(model, "RightHand").is_some()
                && d.find_named(model, "Right Arm").is_none()
        });
    grip_c0(d, model, r15)
}

/// The RightGrip `C1` frame for `tool` (`Tool.Grip`, defaulting to identity).
pub fn grip_c1_for(d: &Document, tool: Ref) -> CFrame {
    grip_c1(d, tool)
}

fn grip_c0(d: &Document, model: Ref, r15: bool) -> CFrame {
    // The native R15 path looks for an Attachment by name throughout the
    // character, checking direct children before recursing into each subtree.
    // R6 always uses the legacy frame, even if an attachment happens to exist.
    if r15 {
        let mut stack = vec![model];
        while let Some(parent) = stack.pop() {
            let Some(inst) = d.dom.get_by_ref(parent) else { continue };
            for &child in inst.children() {
                if d.dom.get_by_ref(child).is_some_and(|i| {
                    i.name == "RightGripAttachment" && doc::is_a(&i.class, "Attachment")
                }) {
                    if let Some(Variant::CFrame(cf)) = d.prop(child, "CFrame") { return cf; }
                }
            }
            stack.extend(inst.children().iter().rev().copied());
        }
    }
    Xform {
        pos: Vec3::new(0.0, if r15 { -0.2 } else { -1.0 }, 0.0),
        rot: Mat3::from_rotation_x(-std::f32::consts::FRAC_PI_2),
    }.to_cframe()
}

fn grip_c1(d: &Document, tool: Ref) -> CFrame {
    match d.prop(tool, "Grip") {
        Some(Variant::CFrame(cf)) => cf,
        _ => Xform {
            pos: Vec3::ZERO,
            rot: Mat3::IDENTITY,
        }
        .to_cframe(),
    }
}

/// The Tools a parent change puts in a character's grip. A Tool must be
/// under a Model with a Humanoid and a right hand (RightHand for R15 or
/// Right Arm for R6). Studio welds the BasePart named Handle with RightGrip
/// and disables collision on the Handle. Unequipping leaves CanCollide off.
/// This runs when equipping or when a model carrying a held Tool enters
/// Workspace, including rigs with dead Humanoids. It does not run for
/// handles added after equipping.
pub fn gripped_tools(d: &Document, r: Ref, enters_ws: bool) -> Vec<GrippedTool> {
    let Some(ws) = d.workspace() else { return Vec::new() };
    let mut tools: Vec<Ref> = Vec::new();
    if d.class_of(r).is_some_and(|c| doc::is_a(&c, "Tool")) {
        tools.push(r);
    }
    if enters_ws {
        // descendants_of includes r itself. It was already added above when r
        // is a Tool; adding it again repeats grip property writes on equip.
        tools.extend(d.dom.descendants_of(r).skip(1).filter(|i| doc::is_a(&i.class, "Tool")).map(|i| i.referent()));
    }
    let child = |p: Ref, name: &str| {
        d.dom.get_by_ref(p)?.children().iter().copied().find(|c| d.dom.get_by_ref(*c).is_some_and(|i| i.name == name && doc::is_a(&i.class, "BasePart")))
    };
    tools
        .into_iter()
        .filter_map(|t| {
            let model = d.dom.get_by_ref(t)?.parent();
            if !d.is_ancestor(ws, t) || !d.class_of(model).is_some_and(|c| doc::is_a(&c, "Model")) {
                return None;
            }
            if matches!(d.prop(t, "RequiresHandle"), Some(Variant::Bool(false))) {
                // Tools with RequiresHandle = false still create a grip when a Handle exists.
            }
            let hum = d.dom.get_by_ref(model)?.children().iter().copied().find(|c| d.class_of(*c).is_some_and(|k| doc::is_a(&k, "Humanoid")))?;
            let r15 = is_r15_character(d, model, hum);
            let hand = character_right_hand(d, model, r15)?;
            let handle = child(t, "Handle")?;
            let turn_off_collide = matches!(d.prop(handle, "CanCollide"), Some(Variant::Bool(true)) | None);
            Some(GrippedTool {
                tool: t,
                hand,
                handle,
                c0: grip_c0(d, model, r15),
                c1: grip_c1(d, t),
                turn_off_collide,
            })
        })
        .collect()
}

/// Any `RightGrip` Weld on `old_parent`'s right hand that held Tool `r`'s
/// Handle, to be removed when `r` leaves the character.
pub fn ungripped_welds(d: &Document, r: Ref, old_parent: Ref) -> Vec<Ref> {
    if old_parent.is_none() || !d.class_of(r).is_some_and(|c| doc::is_a(&c, "Tool")) {
        return Vec::new();
    }
    if !d.class_of(old_parent).is_some_and(|c| doc::is_a(&c, "Model")) {
        return Vec::new();
    }
    let Some(old_inst) = d.dom.get_by_ref(old_parent) else {
        return Vec::new();
    };
    let Some(hum) = old_inst.children().iter().copied().find(|c| d.class_of(*c).is_some_and(|k| doc::is_a(&k, "Humanoid"))) else {
        return Vec::new();
    };
    let r15 = is_r15_character(d, old_parent, hum);
    let Some(hand) = character_right_hand(d, old_parent, r15) else {
        return Vec::new();
    };
    let handle = d.dom.get_by_ref(r).and_then(|t| {
        t.children().iter().copied().find(|c| {
            d.dom.get_by_ref(*c).is_some_and(|i| i.name == "Handle" && doc::is_a(&i.class, "BasePart"))
        })
    });
    let Some(hand_inst) = d.dom.get_by_ref(hand) else {
        return Vec::new();
    };
    hand_inst
        .children()
        .iter()
        .copied()
        .filter(|c| {
            let Some(i) = d.dom.get_by_ref(*c) else { return false };
            if i.name != "RightGrip" || !doc::is_a(&i.class, "Weld") {
                return false;
            }
            match d.prop(*c, "Part1") {
                Some(Variant::Ref(p1)) => handle.is_some_and(|h| p1 == h),
                _ => false,
            }
        })
        .collect()
}

/// Find the RightGrip weld that holds this tool's Handle in its character.
pub fn right_grip_of(d: &Document, tool: Ref) -> Option<Ref> {
    let model = d.dom.get_by_ref(tool)?.parent();
    if !d.class_of(model).is_some_and(|c| doc::is_a(&c, "Model")) { return None; }
    // `find_child` matches a class name, not an instance name. A Handle is
    // normally a Part or MeshPart named "Handle", never a class "Handle".
    let handle = d.find_child_named_where(tool, "Handle", |r| {
        d.class_of(r).is_some_and(|c| doc::is_a(&c, "BasePart"))
    })?;
    let character = d.dom.get_by_ref(model)?;
    let is_grip = |r: Ref| {
        d.dom.get_by_ref(r).is_some_and(|i| i.name == "RightGrip" && doc::is_a(&i.class, "Weld"))
            && matches!(d.prop(r, "Part1"), Some(Variant::Ref(p)) if p == handle)
    };
    if let Some(hum) = character.children().iter().copied().find(|r| d.class_of(*r).is_some_and(|c| doc::is_a(&c, "Humanoid"))) {
        let r15 = is_r15_character(d, model, hum);
        if let Some(hand) = character_right_hand(d, model, r15) {
            if let Some(found) = d.dom.get_by_ref(hand).and_then(|h| h.children().iter().copied().find(|&r| is_grip(r))) {
                return Some(found);
            }
        }
    }
    character.children().iter().copied().find_map(|limb| {
        d.dom.get_by_ref(limb).and_then(|i| {
            if doc::is_a(&i.class, "BasePart") {
                i.children().iter().copied().find(|&r| is_grip(r))
            } else {
                None
            }
        })
    })
}

/// Play / Run start: loading the session's DataModel parents every Tool, so each Tool the
/// place saved in a character-like Model in the Workspace (an NPC's sword) is gripped and
/// its Handle's CanCollide is false before any script runs (the same
/// ancestry path). Returns the Handles turned off.
pub fn grip_at_load(d: &mut Document) -> Vec<Ref> {
    let Some(ws) = d.workspace() else { return Vec::new() };
    let tools: Vec<Ref> = d.dom.descendants_of(ws).filter(|i| doc::is_a(&i.class, "Tool")).map(|i| i.referent()).collect();
    let gripped: Vec<GrippedTool> = tools.into_iter().flat_map(|t| gripped_tools(d, t, false)).collect();
    let mut handles = Vec::new();
    for g in gripped {
        if g.turn_off_collide {
            if let Some(i) = d.dom.get_by_ref_mut(g.handle) {
                i.properties.insert(ustr("CanCollide"), Variant::Bool(false));
            }
            handles.push(g.handle);
        }
        let has_grip = d.dom.get_by_ref(g.hand).is_some_and(|h| {
            h.children().iter().any(|c| {
                d.dom.get_by_ref(*c).is_some_and(|i| {
                    i.name == "RightGrip"
                        && doc::is_a(&i.class, "Weld")
                        && matches!(d.prop(*c, "Part1"), Some(Variant::Ref(p1)) if p1 == g.handle)
                })
            })
        });
        if !has_grip {
            d.dom.insert(
                g.hand,
                InstanceBuilder::new("Weld")
                    .with_name("RightGrip")
                    .with_property("Part0", Variant::Ref(g.hand))
                    .with_property("Part1", Variant::Ref(g.handle))
                    .with_property("C0", Variant::CFrame(g.c0))
                    .with_property("C1", Variant::CFrame(g.c1)),
            );
        }
    }
    handles
}

#[cfg(test)]
mod tests {
    use crate::runtime::{RunMode, Runtime, World};
    use rbx_dom_weak::InstanceBuilder;
    use rustudio_core::doc::Document;

    /// The measured Studio Play cases, run as a server Script.
    fn run(source: &str, mode: RunMode) -> Vec<String> {
        let mut d = Document::new_place();
        let parent = d.find_child(d.dom.root_ref(), "ServerScriptService").unwrap();
        let s = d.dom.insert(parent, InstanceBuilder::new("Script").with_name("ToolGrip").with_property("Source", source.to_string()));
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, mode));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        for _ in 0..3 {
            rt.step(1.0 / 60.0);
        }
        rt.leave().output.into_iter().map(|(_, s)| s).collect()
    }

    const RIG: &str = r#"
local function rig(r15, parent)
  local m = Instance.new("Model")
  local h = Instance.new("Humanoid"); h.RigType = r15 and Enum.HumanoidRigType.R15 or Enum.HumanoidRigType.R6; h.Parent = m
  local arm = Instance.new("Part"); arm.Name = r15 and "RightHand" or "Right Arm"; arm.Anchored = true; arm.Parent = m
  m.Parent = parent
  return m
end
local function sword()
  local t = Instance.new("Tool")
  local h = Instance.new("Part"); h.Name = "Handle"; h.Size = Vector3.new(1, 0.8, 4); h.Parent = t
  local b = Instance.new("Part"); b.Name = "Blade"; b.Parent = t
  return t, h, b
end
"#;

    #[test]
    fn equip_turns_only_the_handle_off() {
        let out = run(
            &format!(
                "{RIG}{}",
                r#"
local m = rig(true, workspace)
local t, h, b = sword(); t.Parent = game.ServerStorage
local seen
t.AncestryChanged:Connect(function() if t.Parent == m then seen = h.CanCollide end end)
local changed = 0
h:GetPropertyChangedSignal("CanCollide"):Connect(function() changed += 1 end)
t.Parent = m
print("R15", h.CanCollide, b.CanCollide, seen, changed)
t.Parent = game.ServerStorage
print("unequipped", h.CanCollide)
h.CanCollide = true; t.Parent = m; h.CanCollide = true
print("script set true while held", h.CanCollide)
local m6 = rig(false, workspace); local t6, h6 = sword(); t6.Parent = m6
print("R6", h6.CanCollide)
"#
            ),
            RunMode::Play,
        );
        let o = out.join("
");
        assert!(o.contains("R15 false true true 1"), "{o}");
        assert!(o.contains("unequipped false"), "{o}");
        assert!(o.contains("script set true while held true"), "{o}");
        assert!(o.contains("R6 false"), "{o}");
    }

    #[test]
    fn entering_workspace_processes_the_tool_once_and_still_finds_nested_tools() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let character = d.dom.insert(ws, InstanceBuilder::new("Model"));
        d.dom.insert(character, InstanceBuilder::new("Humanoid"));
        d.dom.insert(character, InstanceBuilder::new("Part").with_name("Right Arm"));
        let tool = d.dom.insert(character, InstanceBuilder::new("Tool"));
        d.dom.insert(tool, InstanceBuilder::new("Part").with_name("Handle"));
        assert_eq!(super::gripped_tools(&d, tool, true).len(), 1);
        assert_eq!(super::gripped_tools(&d, character, true).len(), 1);
    }

    #[test]
    fn saved_npc_tools_are_gripped_at_load() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let npc = d.dom.insert(ws, InstanceBuilder::new("Model").with_name("Bandit"));
        d.dom.insert(npc, InstanceBuilder::new("Humanoid"));
        d.dom.insert(npc, InstanceBuilder::new("Part").with_name("Right Arm"));
        let tool = d.dom.insert(npc, InstanceBuilder::new("Tool").with_name("Steel Sword"));
        let handle = d.dom.insert(tool, InstanceBuilder::new("Part").with_name("Handle").with_property("CanCollide", true));
        let blade = d.dom.insert(tool, InstanceBuilder::new("Part").with_name("Blade").with_property("CanCollide", true));
        let ss = d.find_child(d.dom.root_ref(), "ServerStorage").unwrap();
        let stored = d.dom.insert(ss, InstanceBuilder::new("Tool"));
        let stored_h = d.dom.insert(stored, InstanceBuilder::new("Part").with_name("Handle").with_property("CanCollide", true));
        assert_eq!(super::grip_at_load(&mut d), vec![handle]);
        assert_eq!(d.prop(handle, "CanCollide"), Some(rbx_dom_weak::types::Variant::Bool(false)));
        assert_eq!(d.prop(blade, "CanCollide"), Some(rbx_dom_weak::types::Variant::Bool(true)));
        assert_eq!(d.prop(stored_h, "CanCollide"), Some(rbx_dom_weak::types::Variant::Bool(true)));
    }

    #[test]
    fn only_a_handed_humanoid_model_in_the_workspace() {
        let out = run(
            &format!(
                "{RIG}{}",
                r#"
local rs = game:GetService("ReplicatedStorage")
local m = rig(true, rs); local t, h = sword(); t.Parent = m
print("outside workspace", h.CanCollide)
m.Parent = workspace
print("model enters workspace", h.CanCollide)
local plain = Instance.new("Model"); plain.Parent = workspace
local t2, h2 = sword(); t2.Parent = plain
print("no humanoid", h2.CanCollide)
local f = Instance.new("Folder"); Instance.new("Humanoid", f); local a = Instance.new("Part"); a.Name = "Right Arm"; a.Parent = f; f.Parent = workspace
local t3, h3 = sword(); t3.Parent = f
print("folder", h3.CanCollide)
local noarm = Instance.new("Model"); Instance.new("Humanoid", noarm); noarm.Parent = workspace
local t4, h4 = sword(); t4.Parent = noarm
print("no arm", h4.CanCollide)
local acc = Instance.new("Accessory"); local ah = Instance.new("Part"); ah.Name = "Handle"; ah.Parent = acc
acc.Parent = rig(true, workspace)
print("accessory", ah.CanCollide)
"#
            ),
            RunMode::Play,
        );
        let o = out.join("
");
        for want in ["outside workspace true", "model enters workspace false", "no humanoid true", "folder true", "no arm true", "accessory true"] {
            assert!(o.contains(want), "{want}: {o}");
        }
    }

    #[test]
    fn equip_creates_and_unequip_removes_right_grip() {
        let out = run(
            &format!(
                "{RIG}{}",
                r#"
local m = rig(true, workspace)
local att = Instance.new("Attachment")
att.Name = "RightGripAttachment"
att.Position = Vector3.new(0, -0.15, 0)
att.Parent = m.RightHand
local t, h = sword()
t.Grip = CFrame.new(0.1, 0.2, 0.3)
t.Parent = game.ServerStorage
t.Parent = m
local rg = m.RightHand:FindFirstChild("RightGrip")
assert(rg and rg:IsA("Weld"), "missing RightGrip on equip")
assert(rg.Part0 == m.RightHand and rg.Part1 == h, "wrong RightGrip parts")
assert((rg.C0.Position - Vector3.new(0, -0.15, 0)).Magnitude < 1e-4, tostring(rg.C0))
assert(rg.C0.LookVector:FuzzyEq(Vector3.new(0, 0, -1), 1e-3), tostring(rg.C0.LookVector))
assert((rg.C1.Position - Vector3.new(0.1, 0.2, 0.3)).Magnitude < 1e-4, tostring(rg.C1))
t.Parent = game.ServerStorage
assert(m.RightHand:FindFirstChild("RightGrip") == nil, "RightGrip not removed on unequip")
print("GRIP_OK")
"#
            ),
            RunMode::Play,
        );
        let o = out.join("\n");
        assert!(o.contains("GRIP_OK"), "{o}");
    }
    #[test]
    fn right_grip_lookup_finds_named_basepart_not_class_named_handle() {
        use rbx_dom_weak::types::Variant;
        for class in ["Part", "MeshPart", "UnionOperation"] {
            let mut d = Document::new_place();
            let ws = d.workspace().unwrap();
            let model = d.dom.insert(ws, InstanceBuilder::new("Model"));
            d.dom.insert(model, InstanceBuilder::new("Humanoid"));
            let hand = d.dom.insert(model, InstanceBuilder::new("Part").with_name("Right Arm"));
            let tool = d.dom.insert(model, InstanceBuilder::new("Tool"));
            d.dom.insert(tool, InstanceBuilder::new("Folder").with_name("Handle"));
            let handle = d.dom.insert(tool, InstanceBuilder::new(class).with_name("Handle"));
            let other = d.dom.insert(tool, InstanceBuilder::new("Part").with_name("Other"));
            d.dom.insert(hand, InstanceBuilder::new("Weld").with_name("RightGrip").with_property("Part1", Variant::Ref(other)));
            let correct = d.dom.insert(hand, InstanceBuilder::new("Weld").with_name("RightGrip").with_property("Part1", Variant::Ref(handle)));
            assert_eq!(super::right_grip_of(&d, tool), Some(correct), "{class}");
        }
    }

    #[test]
    fn native_grip_frame_respects_rig_and_attachment() {
        use glam::{Mat3, Vec3};
        use rbx_dom_weak::types::Variant;
        use rustudio_core::math::Xform;
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let model = d.dom.insert(ws, InstanceBuilder::new("Model"));
        let hand = d.dom.insert(model, InstanceBuilder::new("Part").with_name("RightHand"));
        let fallback = Xform::from_cframe(&super::grip_c0(&d, model, true));
        assert!(fallback.pos.abs_diff_eq(Vec3::new(0.0, -0.2, 0.0), 1e-5));
        let classic = Xform::from_cframe(&super::grip_c0(&d, model, false));
        assert!(classic.pos.abs_diff_eq(Vec3::new(0.0, -1.0, 0.0), 1e-5));
        d.dom.insert(hand, InstanceBuilder::new("Folder").with_name("RightGripAttachment"));
        let expected = Xform { pos: Vec3::new(0.1, -0.15, 0.3), rot: Mat3::IDENTITY };
        let attachment = d.dom.insert(hand, InstanceBuilder::new("Attachment").with_name("RightGripAttachment")
            .with_property("CFrame", Variant::CFrame(expected.to_cframe())));
        let actual = Xform::from_cframe(&super::grip_c0(&d, model, true));
        assert!(actual.pos.abs_diff_eq(expected.pos, 1e-5));
        assert!(actual.rot.abs_diff_eq(expected.rot, 1e-5));
        let rotated = Xform { pos: expected.pos, rot: Mat3::from_rotation_y(0.7) };
        d.dom.get_by_ref_mut(attachment).unwrap().properties.insert(rbx_dom_weak::ustr("CFrame"), Variant::CFrame(rotated.to_cframe()));
        let actual = Xform::from_cframe(&super::grip_c0(&d, model, true));
        assert!(actual.rot.abs_diff_eq(rotated.rot, 1e-5));
        let classic = Xform::from_cframe(&super::grip_c0(&d, model, false));
        assert!(classic.pos.abs_diff_eq(Vec3::new(0.0, -1.0, 0.0), 1e-5));
    }

    #[test]
    fn unequip_only_removes_weld_for_matching_handle() {
        use rbx_dom_weak::types::{Ref, Variant};
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let model = d.dom.insert(ws, InstanceBuilder::new("Model"));
        d.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let hand = d.dom.insert(model, InstanceBuilder::new("Part").with_name("Right Arm"));
        let first = d.dom.insert(model, InstanceBuilder::new("Tool"));
        let first_handle = d.dom.insert(first, InstanceBuilder::new("Part").with_name("Handle"));
        let second = d.dom.insert(model, InstanceBuilder::new("Tool"));
        let second_handle = d.dom.insert(second, InstanceBuilder::new("Part").with_name("Handle"));
        let grip = |part| InstanceBuilder::new("Weld").with_name("RightGrip").with_property("Part1", Variant::Ref(part));
        let first_grip = d.dom.insert(hand, grip(first_handle));
        let second_grip = d.dom.insert(hand, grip(second_handle));
        let unresolved = d.dom.insert(hand, grip(Ref::none()));
        assert_eq!(super::ungripped_welds(&d, first, model), vec![first_grip]);
        assert_eq!(super::ungripped_welds(&d, second, model), vec![second_grip]);
        assert!(d.dom.get_by_ref(unresolved).is_some());
    }

    #[test]
    fn grip_work_does_not_attach_tool_moved_by_immediate_listener() {
        let out = run(
            &format!("{RIG}{}", r#"
local m = rig(false, workspace)
local t, h = sword()
t.Parent = game.ServerStorage
t.AncestryChanged:Connect(function(_, parent)
  if parent == m then t.Parent = game.ServerStorage end
end)
t.Parent = m
assert(t.Parent == game.ServerStorage, "listener did not move tool")
assert(m["Right Arm"]:FindFirstChild("RightGrip") == nil, "stale grip attached")
assert(h.CanCollide, "stale grip disabled handle collision")
print("REENTRANT_GRIP_OK")
"#),
            RunMode::Play,
        );
        assert!(out.join("\n").contains("REENTRANT_GRIP_OK"), "{out:?}");
    }

    #[test]
    fn classic_tool_grip_updates_right_grip_c1() {
        let out = run(
            &format!("{RIG}{}", r#"
local m = rig(false, workspace)
local t = sword()
t.Parent = m
local weld = m["Right Arm"]:FindFirstChild("RightGrip")
assert(weld, "missing RightGrip")
t.Grip = CFrame.new(1, 2, 3)
assert((weld.C1.Position - Vector3.new(1, 2, 3)).Magnitude < 1e-4, "Grip did not update C1")
t.GripPos = Vector3.new(4, 5, 6)
assert((weld.C1.Position - Vector3.new(4, 5, 6)).Magnitude < 1e-4, "GripPos did not update C1")
weld.C1 = CFrame.new(7, 8, 9)
assert((weld.C1.Position - Vector3.new(7, 8, 9)).Magnitude < 1e-4, "direct C1 edit lost")
print("CLASSIC_GRIP_OK")
"#),
            RunMode::Play,
        );
        let o = out.join("\n");
        assert!(o.contains("CLASSIC_GRIP_OK"), "{o}");
    }

    #[test]
    fn r15_omitted_rig_type_infers_right_hand_and_grip_c0() {
        use glam::{Mat3, Vec3};
        use rbx_dom_weak::types::Variant;
        use rustudio_core::math::Xform;

        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let model = d.dom.insert(ws, InstanceBuilder::new("Model"));
        // Deliberately omit Humanoid.RigType (live servers omit defaults).
        d.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let hand = d.dom.insert(model, InstanceBuilder::new("MeshPart").with_name("RightHand"));
        let att_xf = Xform { pos: Vec3::new(0.0, -0.18, 0.0), rot: Mat3::IDENTITY };
        d.dom.insert(
            hand,
            InstanceBuilder::new("Attachment")
                .with_name("RightGripAttachment")
                .with_property("CFrame", Variant::CFrame(att_xf.to_cframe())),
        );
        let tool = d.dom.insert(model, InstanceBuilder::new("Tool"));
        let handle = d.dom.insert(tool, InstanceBuilder::new("Part").with_name("Handle"));

        let grips = super::gripped_tools(&d, tool, false);
        assert_eq!(grips.len(), 1);
        assert_eq!(grips[0].hand, hand);
        assert_eq!(grips[0].handle, handle);
        let c0 = Xform::from_cframe(&grips[0].c0);
        assert!((c0.pos - Vec3::new(0.0, -0.18, 0.0)).length() < 1e-4);
        assert!(c0.rot.abs_diff_eq(Mat3::IDENTITY, 1e-4), "R15 RightGripAttachment keeps identity rotation");

        let weld = d.dom.insert(
            hand,
            InstanceBuilder::new("Weld")
                .with_name("RightGrip")
                .with_property("Part0", Variant::Ref(hand))
                .with_property("Part1", Variant::Ref(handle)),
        );
        assert_eq!(super::right_grip_of(&d, tool), Some(weld));
        assert_eq!(super::ungripped_welds(&d, tool, model), vec![weld]);
    }
}

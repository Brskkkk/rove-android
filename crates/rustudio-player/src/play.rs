//! Play (F5), Run (F8) and Stop (Shift+F5).
//!
//! Play runs two DataModels like a Roblox test session: the **server** (a
//! deep copy of the edit DataModel, running Scripts and physics) and one
//! **client** (a replicated copy without ServerStorage / ServerScriptService
//! contents, running LocalScripts). Server changes stream to the client
//! every frame; client changes stay local, except the character, which the
//! client owns (its movement is written to both sides). Remotes carry calls
//! across. Run (F8) is the server alone. Stop restores the edit DataModel.
//!
//! While a session runs, the editor shows one side (`showing`); the other
//! waits in `other_doc`. Each tick puts the server in front, works, and puts
//! the chosen side back.

use std::collections::{HashMap, HashSet};

use glam::{Mat3, Vec3};
use mlua::Value;
use rbx_dom_weak::types::{Ref, Variant};
use rbx_dom_weak::{ustr, InstanceBuilder};

use crate::game::{Game, GameHost};
use rustudio_render::camera::{Camera, CameraMode};
use rustudio_core::doc::{self, Document};
use rustudio_core::log::Level;
use rustudio_engine::gui::{GuiArg, GuiEvent};
use rustudio_engine::ltypes::LEnumItem;
use rustudio_core::math::Xform;
use rustudio_core::mech;
use rustudio_physics::physics::{CharBody, Physics, PhysicsFrame, PhysicsJob, StepResult};
use rustudio_engine::replicate::{self, RepMap};
use rustudio_core::body::State;
use rustudio_engine::rig::{self, Rig, RigType};
use rustudio_engine::runtime::signal_timing::SignalMode;
use rustudio_engine::runtime::{RemoteKind, RepOp, RunMode, Runtime, Side, World};
use rustudio_render::scene::f32_of;

#[path = "play_game.rs"]
pub mod game;
#[path = "play_drag.rs"]
mod drag_input;
#[path = "play_humanoid.rs"]
mod hum_glue;
#[path = "play_live_templates.rs"]
mod live_templates;
#[path = "play_npc.rs"]
mod npc;

/// A locally created root belongs to this client; a replicated one needs an
/// explicit grant recognised by the existing ownership policy. In particular,
/// an absent owner is not permission to simulate or send a physics frame.
fn live_root_is_owned(doc: &Document, part: Ref, root: Ref) -> bool {
    doc.exists(part) && doc.exists(root)
        && doc.owner().is_none_or(|owner| owner.owns(doc, part, root))
}

/// Find a server-replicated `TouchTransmitter` child on `part`, if any.
fn replicated_touch_transmitter(doc: &Document, part: Ref) -> Option<Ref> {
    doc.dom.get_by_ref(part)?.children().iter().copied().find(|&child| {
        doc.class_of(child).as_deref() == Some("TouchTransmitter")
            && doc.replicated_peer.contains_key(&child)
    })
}

/// Keep only actual contacts whose two parts and listener were received from
/// the server. The caller also requires ownership of the local character.
/// Either touched part may carry the server's `TouchTransmitter` (e.g. a world
/// hazard on `other`, or an equipped weapon `Handle` / character limb on `part`).
fn observed_received_contacts(doc: &Document, contacts: &[(Ref, Ref, bool)]) -> Vec<(Ref, Ref, Ref, bool)> {
    contacts.iter().filter_map(|&(part, other, began)| {
        if !doc.replicated_peer.contains_key(&part) || !doc.replicated_peer.contains_key(&other) { return None; }
        let listener = replicated_touch_transmitter(doc, other)
            .or_else(|| replicated_touch_transmitter(doc, part))?;
        Some((part, other, listener, began))
    }).collect()
}

/// A joined client uses the replicated document's own refs, unlike Play Solo
/// where these refs must be translated into the separate client document.
fn client_phase_ref(live: bool, map: &rustudio_core::RefMap, r: Ref) -> Option<Ref> {
    if live { Some(r) } else { map.get(&r).copied() }
}

/// The pre-created local Terrain is not evidence of the server's owner. Only
/// report a Terrain that the replication stream actually bound or created.
fn live_terrain_owner(doc: &Document) -> Option<Variant> {
    let workspace = doc.workspace()?;
    let terrain = doc.dom.get_by_ref(workspace)?.children().iter().copied().find(|r| {
        doc.replicated_peer.contains_key(r) && doc.class_of(*r).is_some_and(|class| class == "Terrain")
    })?;
    doc.prop(terrain, "NetworkOwnerV3")
}

/// A received root pose, rather than the reflection database's default at the
/// origin. A character can arrive before its parts or their CFrames.
fn live_character_root_pose(doc: &Document, model: Ref) -> Option<Xform> {
    let root = doc.character_root(model)?;
    let instance = doc.dom.get_by_ref(root)?;
    if !doc::is_a(&instance.class, "BasePart") { return None; }
    let Variant::CFrame(frame) = instance.properties.get(&ustr("CFrame"))? else { return None };
    let xf = Xform::from_cframe(frame);
    (xf.pos.is_finite() && xf.rot.x_axis.is_finite() && xf.rot.y_axis.is_finite()
        && xf.rot.z_axis.is_finite()).then_some(xf)
}

/// Only a camera hint: a name alone is not proof of Player.Character or of
/// network ownership. Require one replicated, living rig at Workspace's top
/// level; never choose between duplicate names or use another Player's rig.
fn live_named_camera_candidate(doc: &Document, player: Ref) -> Option<(Ref, Ref, Xform)> {
    let local = doc.dom.get_by_ref(player)?;
    if local.class != "Player" || local.name.is_empty() { return None; }
    let ws = doc.workspace()?;
    let mut candidates = doc.dom.get_by_ref(ws)?.children().iter().copied().filter(|r| {
        doc.dom.get_by_ref(*r).is_some_and(|i| i.class == "Model" && i.name == local.name)
    });
    let model = candidates.next()?;
    if candidates.next().is_some() || !doc.replicated_peer.contains_key(&model) { return None; }
    let players = doc.find_child(doc.dom.root_ref(), "Players")?;
    if doc.dom.get_by_ref(players)?.children().iter().copied().any(|p| {
        p != player && doc.prop(p, "Character") == Some(Variant::Ref(model))
    }) { return None; }
    let humanoid = doc.find_child(model, "Humanoid")?;
    if matches!(doc.prop(humanoid, "Health"), Some(Variant::Float32(h)) if h <= 0.0) { return None; }
    Some((model, humanoid, live_character_root_pose(doc, model)?))
}

/// Give a newly created live camera a useful first frame. Only initialise a
/// missing CFrame: an existing camera (including one intentionally at the
/// origin) belongs to the place's camera scripts, not this fallback.
fn seed_live_camera(doc: &mut Document, cam: Ref, character_pos: Vec3) -> bool {
    let Some(camera) = doc.dom.get_by_ref(cam) else { return false };
    if camera.properties.contains_key(&ustr("CFrame")) {
        return false;
    }
    let target = character_pos + Vec3::Y * 2.0;
    let pos = character_pos + Vec3::new(0.0, 5.0, 12.0);
    let back = (pos - target).normalize();
    let right = Vec3::Y.cross(back).normalize();
    let up = back.cross(right);
    let xf = Xform { pos, rot: Mat3::from_cols(right, up, back) };
    if let Some(camera) = doc.dom.get_by_ref_mut(cam) {
        camera.properties.insert(ustr("CFrame"), Variant::CFrame(xf.to_cframe()));
    }
    doc.mark_prop(cam, ustr("CFrame"));
    true
}

/// A camera we created and seeded locally, until a game camera takes over.
/// This is a translational fallback, not a replacement for PlayerModule.
struct LiveCameraFollow {
    camera: Ref,
    /// May be a name-matched camera-only candidate, not an ownership grant.
    model: Ref,
    /// Name-only matches are visual hints and must never confer authority.
    provisional: bool,
    humanoid: Ref,
    character_pos: Vec3,
    camera_frame: rbx_dom_weak::types::CFrame,
}

/// Follow a moved character only while the camera is still exactly the frame
/// this fallback last wrote. A place script, different camera subject, or
/// Scriptable camera immediately takes precedence.
fn follow_seeded_live_camera(doc: &mut Document, follow: &mut LiveCameraFollow, pos: Vec3) -> bool {
    if !pos.is_finite() || !doc.exists(follow.camera)
        || doc.workspace().and_then(|ws| doc.prop(ws, "CurrentCamera")) != Some(Variant::Ref(follow.camera))
    {
        return false;
    }
    if rustudio_render::scene::enum_u32(doc.prop(follow.camera, "CameraType")) != Some(mech::CAMERA_TYPE_CUSTOM)
        || doc.prop(follow.camera, "CameraSubject") != Some(Variant::Ref(follow.humanoid))
    {
        return false;
    }
    let Some(Variant::CFrame(frame)) = doc.prop(follow.camera, "CFrame") else { return false };
    if frame != follow.camera_frame {
        return false;
    }
    let delta = pos - follow.character_pos;
    follow.character_pos = pos;
    if delta != Vec3::ZERO {
        let mut next = Xform::from_cframe(&frame);
        next.pos += delta;
        let next = next.to_cframe();
        doc.set_prop_live(follow.camera, ustr("CFrame"), Variant::CFrame(next.clone()));
        follow.camera_frame = next;
    }
    true
}

/// Return the current camera or create the client's default when absent.
fn ensure_live_camera(doc: &mut Document) -> Option<Ref> {
    doc.workspace().and_then(|ws| {
        let existing = match doc.prop(ws, "CurrentCamera") {
            Some(Variant::Ref(c)) if doc.exists(c) => Some(c),
            _ => None,
        };
        existing.or_else(|| {
            let c = doc.dom.insert(
                ws,
                InstanceBuilder::new("Camera")
                    .with_name("Camera")
                    .with_property("FieldOfView", mech::FOV_DEG)
                    .with_property("CameraType", Variant::Enum(rbx_dom_weak::types::Enum::from_u32(mech::CAMERA_TYPE_CUSTOM))),
            );
            if let Some(i) = doc.dom.get_by_ref_mut(ws) {
                i.properties.insert(ustr("CurrentCamera"), Variant::Ref(c));
            }
            doc.mark_prop(ws, ustr("CurrentCamera"));
            Some(c)
        })
    })
}

/// Set up a camera fallback without overwriting a camera controlled by a game.
fn prepare_live_camera(
    doc: &mut Document, model: Ref, humanoid: Ref, start: Vec3,
    provisional: bool, previous_follow: Option<LiveCameraFollow>,
) -> (Option<Ref>, Option<LiveCameraFollow>) {
    let cam = ensure_live_camera(doc);
    let mut follow = None;
    if let Some(cam) = cam {
        let custom = rustudio_render::scene::enum_u32(doc.prop(cam, "CameraType"))
            == Some(mech::CAMERA_TYPE_CUSTOM);
        let old_fallback = previous_follow.as_ref().filter(|f| {
            custom && f.camera == cam
                && doc.prop(cam, "CFrame") == Some(Variant::CFrame(f.camera_frame.clone()))
                && doc.prop(cam, "CameraSubject") == Some(Variant::Ref(f.humanoid))
        });
        let subject = doc.prop(cam, "CameraSubject");
        let subject_missing = subject.is_none() || matches!(subject, Some(Variant::Ref(r)) if r.is_none());
        let frame_missing = doc.dom.get_by_ref(cam)
            .is_some_and(|i| !i.properties.contains_key(&ustr("CFrame")));
        // An explicit frame can be a script's camera even without a subject.
        // Only assign a missing subject on an unseeded camera, or transfer one
        // whose subject and frame still match our own previous fallback.
        if custom && ((subject_missing && frame_missing) || old_fallback.is_some()) {
            doc.set_prop_live(cam, ustr("CameraSubject"), Variant::Ref(humanoid));
        }
        if custom && doc.prop(cam, "CameraSubject") == Some(Variant::Ref(humanoid)) {
            let seeded = seed_live_camera(doc, cam, start);
            if seeded || old_fallback.is_some() {
                if let Some(Variant::CFrame(frame)) = doc.prop(cam, "CFrame") {
                    let initial_pos = old_fallback.map_or(start, |f| f.character_pos);
                    let mut next = LiveCameraFollow { camera: cam, model, provisional, humanoid, character_pos: initial_pos, camera_frame: frame };
                    if follow_seeded_live_camera(doc, &mut next, start) {
                        follow = Some(next);
                    }
                }
            }
        }
    }
    (cam, follow)
}

#[cfg(test)]
mod live_ownership_tests {
    use super::*;
    use rbx_dom_weak::InstanceBuilder;

    #[test]
    fn live_streamed_claim_watch_handles_structure_changes_and_late_owner() {
        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let ws = game.doc.workspace().unwrap();
        let root = game.doc.dom.root_ref();
        let part = game.doc.dom.insert(ws, InstanceBuilder::new("Part").with_property("Anchored", true));
        game.doc.mark_tree(part);
        game.claim_streamed_parts();
        assert!(game.play.as_ref().unwrap().live_claimed_tree.is_none(), "no replicated owner yet");
        game.doc.replicated_peer.insert(ws, 1);
        game.claim_streamed_parts();
        assert!(game.play.as_ref().unwrap().live_claimed.contains(&part));
        let (wall_before, calls_before) = rustudio_core::bench::section_total("p1_streamed_scan");
        game.claim_streamed_parts();
        game.doc.set_prop_live(part, ustr("CanCollide"), Variant::Bool(false));
        game.claim_streamed_parts();
        let (wall_after, calls_after) = rustudio_core::bench::section_total("p1_streamed_scan");
        assert_eq!((wall_before, calls_before), (wall_after, calls_after), "no tree walk when membership is unchanged");
        // A fresh subtree only needs its own parts, not another scan of all
        // of Workspace. Multiple overlapping marks must not claim twice.
        let arrivals = game.doc.dom.insert(ws, InstanceBuilder::new("Folder"));
        let arrival = game.doc.dom.insert(arrivals, InstanceBuilder::new("Part").with_property("Anchored", true));
        let total = game.play.as_ref().unwrap().live_claimed_parts;
        game.doc.mark_tree(arrivals);
        game.doc.mark_tree(arrival);
        game.claim_streamed_parts();
        assert!(game.play.as_ref().unwrap().live_claimed.contains(&arrival));
        assert_eq!(game.play.as_ref().unwrap().live_claimed_parts, total + 1);
        assert_eq!(rustudio_core::bench::section_total("p1_streamed_scan").1, calls_after,
            "new streamed subtrees should not rescan all of Workspace");
        // PlayerGui/CoreGui churn and name changes must not walk all of
        // Workspace, even when the GUI is already destroyed by the time read.
        let gui = game.doc.dom.insert(root, InstanceBuilder::new("ScreenGui"));
        game.doc.mark_tree(gui);
        game.claim_streamed_parts();
        game.doc.dom.destroy(gui);
        game.doc.mark_tree(gui);
        game.claim_streamed_parts();
        game.doc.mark_prop(part, ustr("Name"));
        game.claim_streamed_parts();
        assert_eq!(rustudio_core::bench::section_total("p1_streamed_scan").1, calls_after,
            "unrelated GUI churn and renames must not scan Workspace");
        game.doc.mark_all();
        game.claim_streamed_parts();
        assert_eq!(rustudio_core::bench::section_total("p1_streamed_scan").1, calls_after + 1,
            "a lost/reset journal must fall back to a full scan");
        let group = game.doc.dom.insert(root, InstanceBuilder::new("Folder"));
        let nested = game.doc.dom.insert(group, InstanceBuilder::new("Part").with_property("Anchored", true));
        game.doc.mark_tree(group);
        game.claim_streamed_parts();
        assert!(!game.play.as_ref().unwrap().live_claimed.contains(&nested));
        game.doc.dom.transfer_within(group, ws);
        game.doc.mark_tree(group);
        game.claim_streamed_parts();
        assert!(game.play.as_ref().unwrap().live_claimed.contains(&nested));
        let count = game.play.as_ref().unwrap().live_claimed_parts;
        game.doc.dom.transfer_within(group, root);
        game.doc.mark_tree(group);
        game.claim_streamed_parts();
        assert!(!game.play.as_ref().unwrap().live_claimed.contains(&nested));
        game.doc.dom.transfer_within(group, ws);
        game.doc.mark_tree(group);
        game.claim_streamed_parts();
        assert!(game.play.as_ref().unwrap().live_claimed.contains(&nested));
        assert_eq!(game.play.as_ref().unwrap().live_claimed_parts, count + 1);
        game.doc.dom.destroy(group);
        game.doc.mark_tree(group);
        game.claim_streamed_parts();
        assert!(!game.play.as_ref().unwrap().live_claimed.contains(&nested),
            "a destroyed ancestor must invalidate its previously claimed descendants");
        game.doc.dom.destroy(part);
        game.doc.mark_tree(part);
        game.claim_streamed_parts();
        assert!(!game.play.as_ref().unwrap().live_claimed.contains(&part));
    }

    #[test]
    fn streamed_claim_scan_synthetic_benchmark() {
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        for _ in 0..10_000 {
            doc.dom.insert(ws, InstanceBuilder::new("Part"));
        }
        let mut claimed = HashSet::new();
        let start = std::time::Instant::now();
        for _ in 0..30 {
            let mut present = Vec::new();
            for i in doc.dom.descendants_of(ws) {
                if doc::is_a(&i.class, "BasePart") && i.class != "Terrain" {
                    present.push(i.referent());
                    std::hint::black_box(claimed.contains(&i.referent()));
                }
            }
            claimed.clear();
            claimed.extend(present);
        }
        let baseline = start.elapsed().as_secs_f64() * 1000.0;
        let stamp = (doc.id, ws, doc.tree_revision);
        let start = std::time::Instant::now();
        for _ in 0..30 {
            std::hint::black_box((doc.id, ws, doc.tree_revision) == stamp);
        }
        let cached = start.elapsed().as_secs_f64() * 1000.0;
        println!("streamed scan synthetic (10k parts, 30 stable frames): baseline={baseline:.3}ms revision-check={cached:.3}ms");
    }

    #[test]
    fn replicated_root_requires_a_known_matching_owner() {
        let mut doc = Document::new_place();
        let workspace = doc.workspace().unwrap();
        let root = doc.dom.insert(workspace, InstanceBuilder::new("Part"));
        doc.replicated_peer.insert(root, 1);
        doc.self_peer = Some(42);
        assert!(!live_root_is_owned(&doc, root, root), "missing owner is not a grant");
        doc.set_prop_live(root, ustr("NetworkOwnerV3"), Variant::Int64(-1));
        assert!(!live_root_is_owned(&doc, root, root), "nil owner is not a grant");
        doc.set_prop_live(root, ustr("NetworkOwnerV3"), Variant::Int64(1));
        assert!(!live_root_is_owned(&doc, root, root), "server owner is not the client");
        doc.set_prop_live(root, ustr("NetworkOwnerV3"), Variant::Int64(99));
        assert!(!live_root_is_owned(&doc, root, root), "another owner is not this client");
        doc.set_prop_live(root, ustr("NetworkOwnerV3"), Variant::Int64(42));
        assert!(live_root_is_owned(&doc, root, root));
        doc.self_peer = None;
        assert!(!live_root_is_owned(&doc, root, root), "unknown client id is not a grant");
        let local_assembly_root = doc.dom.insert(workspace, InstanceBuilder::new("Part"));
        assert!(!live_root_is_owned(&doc, root, local_assembly_root),
            "a local assembly root does not make a replicated character local");
    }

    #[test]
    fn terrain_owner_infers_only_the_authoritative_local_character() {
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let terrain = doc.find_child(ws, "Terrain").unwrap();
        doc.replicated_peer.insert(terrain, 1);
        doc.set_prop_live(terrain, ustr("NetworkOwnerV3"), Variant::Int64(2));
        doc.self_peer = Some(1914);
        let players = doc.find_child(doc.dom.root_ref(), "Players").unwrap();
        let player = doc.dom.insert(players, InstanceBuilder::new("Player"));
        let model = doc.dom.insert(ws, InstanceBuilder::new("Model"));
        let part = doc.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart"));
        let other = doc.dom.insert(ws, InstanceBuilder::new("Part"));
        for r in [part, other] {
            doc.replicated_peer.insert(r, 1);
            doc.set_prop_live(r, ustr("NetworkOwnerV3"), Variant::Int64(1));
        }
        doc.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        assert!(!live_root_is_owned(&doc, part, part), "no Character ref, no inference");
        doc.set_prop_live(player, ustr("Character"), Variant::Ref(model));
        assert!(live_root_is_owned(&doc, part, part), "local character owner differs from Terrain");
        assert!(!live_root_is_owned(&doc, other, other), "same non-server owner does not claim arbitrary parts");
        doc.set_prop_live(part, ustr("NetworkOwnerV3"), Variant::Int64(2));
        assert!(!live_root_is_owned(&doc, part, part), "server owns the character");
        doc.set_prop_live(part, ustr("NetworkOwnerV3"), Variant::Int64(-1));
        assert!(!live_root_is_owned(&doc, part, part), "unknown owner is not a grant");
        doc.set_prop_live(part, ustr("NetworkOwnerV3"), Variant::Int64(1));
        doc.replicated_peer.remove(&terrain);
        assert!(!live_root_is_owned(&doc, part, part), "unreplicated Terrain is not evidence");
    }

    #[test]
    fn live_shift_lock_presents_owned_turn_immediately_but_not_server_owned_turn() {
        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let ws = game.doc.workspace().unwrap();
        let model = game.doc.dom.insert(ws, InstanceBuilder::new("Model"));
        let root = game.doc.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart")
            .with_property("CFrame", Xform { pos: Vec3::new(0.0, 5.0, 0.0), rot: Mat3::IDENTITY }.to_cframe())
            .with_property("NetworkOwnerV3", Variant::Int64(42)));
        let hum = game.doc.dom.insert(model, InstanceBuilder::new("Humanoid").with_property("RootPart", root));
        game.doc.self_peer = Some(42);
        game.doc.replicated_peer.insert(root, 1);
        let camera = game.doc.ensure_current_camera().unwrap();
        let frame = |pos| Xform { pos, rot: Mat3::IDENTITY }.to_cframe();
        game.doc.set_prop_live(camera, ustr("CFrame"), Variant::CFrame(frame(Vec3::ZERO)));
        game.doc.set_prop_live(camera, ustr("Focus"), Variant::CFrame(frame(Vec3::new(-10.0, 0.0, 0.0))));
        game.cam.yaw = std::f32::consts::FRAC_PI_2;
        game.cam.pitch = 0.0;
        game.cam.basis = None;
        let character = game.character_at(model, RigType::R6, hum, Vec3::new(0.0, 5.0, 0.0), 0.0);
        let start = Xform { pos: Vec3::new(0.0, 5.0, 0.0), rot: Mat3::IDENTITY };
        {
            let session = game.play.as_mut().unwrap();
            session.character = Some(character);
            session.camera_relative = true;
            session.physics.add_humanoid(&game.doc, model, root, &[(root, start)]);
        }
        assert!(game.live_character_owned());
        game.hum_face_camera();
        let turned = rustudio_render::scene::xform_of(&game.doc, root).unwrap();
        assert!((-turned.rot.z_axis - Vec3::NEG_X).length() < 1e-4, "turn must be visible in the same frame");
        game.doc.set_prop_live(root, ustr("NetworkOwnerV3"), Variant::Int64(7));
        game.cam.yaw = 0.0;
        game.doc.set_prop_live(camera, ustr("Focus"), Variant::CFrame(frame(Vec3::NEG_Z * 10.0)));
        assert!(!game.live_character_owned());
        game.hum_face_camera();
        assert_eq!(rustudio_render::scene::xform_of(&game.doc, root).unwrap(), turned, "server-owned pose must remain untouched");
    }

    #[test]
    fn terrain_owner_diagnostic_uses_only_a_replicated_terrain() {
        let mut doc = Document::new_place();
        let workspace = doc.workspace().unwrap();
        let terrain = doc.find_child(workspace, "Terrain").unwrap();
        doc.set_prop_live(terrain, ustr("NetworkOwnerV3"), Variant::Int64(1));
        assert_eq!(live_terrain_owner(&doc), None);
        doc.replicated_peer.insert(terrain, 1);
        assert_eq!(live_terrain_owner(&doc), Some(Variant::Int64(1)));
    }

    #[test]
    fn locally_created_root_does_not_need_a_server_grant() {
        let mut doc = Document::new_place();
        let workspace = doc.workspace().unwrap();
        let root = doc.dom.insert(workspace, InstanceBuilder::new("Part"));
        assert!(live_root_is_owned(&doc, root, root));
        assert!(!live_root_is_owned(&doc, Ref::none(), Ref::none()));
    }
}

#[cfg(test)]
mod live_camera_seed_tests {
    use super::*;

    #[test]
    fn seeds_missing_cframe_without_overwriting_a_camera_script() {
        let mut doc = Document::empty();
        let root = doc.dom.root_ref();
        let cam = doc.dom.insert(root, InstanceBuilder::new("Camera"));
        let spawn = Vec3::new(-68.0, 53.0, 153.0);
        assert!(seed_live_camera(&mut doc, cam, spawn));
        let Some(Variant::CFrame(cf)) = doc.prop(cam, "CFrame") else { panic!("missing camera CFrame") };
        let xf = Xform::from_cframe(&cf);
        assert!((xf.pos - (spawn + Vec3::new(0.0, 5.0, 12.0))).length() < 1e-4);
        let to_subject = (spawn + Vec3::Y * 2.0 - xf.pos).normalize();
        assert!((-xf.rot.z_axis - to_subject).length() < 1e-4);
        assert!(!seed_live_camera(&mut doc, cam, Vec3::ZERO));
        assert_eq!(doc.prop(cam, "CFrame"), Some(Variant::CFrame(cf)));
    }

    #[test]
    fn seeded_camera_follows_motion_and_yields_to_game_camera() {
        let mut doc = Document::empty();
        let root = doc.dom.root_ref();
        let ws = doc.dom.insert(root, InstanceBuilder::new("Workspace"));
        let humanoid = doc.dom.insert(root, InstanceBuilder::new("Humanoid"));
        let cam = doc.dom.insert(ws, InstanceBuilder::new("Camera")
            .with_property("CameraType", Variant::Enum(rbx_dom_weak::types::Enum::from_u32(mech::CAMERA_TYPE_CUSTOM)))
            .with_property("CameraSubject", Variant::Ref(humanoid)));
        doc.set_prop_live(ws, ustr("CurrentCamera"), Variant::Ref(cam));
        let start = Vec3::new(10.0, 20.0, 30.0);
        assert!(seed_live_camera(&mut doc, cam, start));
        let Some(Variant::CFrame(frame)) = doc.prop(cam, "CFrame") else { panic!("missing frame") };
        let mut follow = LiveCameraFollow { camera: cam, model: Ref::none(), provisional: false, humanoid, character_pos: start, camera_frame: frame };
        assert!(follow_seeded_live_camera(&mut doc, &mut follow, start + Vec3::new(3.0, -1.0, 7.0)));
        let Some(Variant::CFrame(moved)) = doc.prop(cam, "CFrame") else { panic!("missing frame") };
        assert!((Xform::from_cframe(&moved).pos - (start + Vec3::new(3.0, 4.0, 19.0))).length() < 1e-4);
        let game_frame = Xform { pos: Vec3::new(100.0, 50.0, 4.0), rot: Mat3::IDENTITY }.to_cframe();
        doc.set_prop_live(cam, ustr("CFrame"), Variant::CFrame(game_frame.clone()));
        assert!(!follow_seeded_live_camera(&mut doc, &mut follow, start + Vec3::X * 9.0));
        assert_eq!(doc.prop(cam, "CFrame"), Some(Variant::CFrame(game_frame)));
    }

    #[test]
    fn seeded_camera_yields_to_changed_subject_type_or_current_camera() {
        let mut doc = Document::empty();
        let root = doc.dom.root_ref();
        let ws = doc.dom.insert(root, InstanceBuilder::new("Workspace"));
        let humanoid = doc.dom.insert(root, InstanceBuilder::new("Humanoid"));
        let cam = doc.dom.insert(ws, InstanceBuilder::new("Camera")
            .with_property("CameraType", Variant::Enum(rbx_dom_weak::types::Enum::from_u32(mech::CAMERA_TYPE_CUSTOM)))
            .with_property("CameraSubject", Variant::Ref(humanoid)));
        doc.set_prop_live(ws, ustr("CurrentCamera"), Variant::Ref(cam));
        assert!(seed_live_camera(&mut doc, cam, Vec3::ZERO));
        let Some(Variant::CFrame(frame)) = doc.prop(cam, "CFrame") else { panic!("missing frame") };
        let mut follow = LiveCameraFollow { camera: cam, model: Ref::none(), provisional: false, humanoid, character_pos: Vec3::ZERO, camera_frame: frame.clone() };
        doc.set_prop_live(cam, ustr("CameraSubject"), Variant::Ref(Ref::none()));
        assert!(!follow_seeded_live_camera(&mut doc, &mut follow, Vec3::X));
        doc.set_prop_live(cam, ustr("CameraSubject"), Variant::Ref(humanoid));
        doc.set_prop_live(cam, ustr("CameraType"), Variant::Enum(rbx_dom_weak::types::Enum::from_u32(6)));
        assert!(!follow_seeded_live_camera(&mut doc, &mut follow, Vec3::X));
        doc.set_prop_live(cam, ustr("CameraType"), Variant::Enum(rbx_dom_weak::types::Enum::from_u32(mech::CAMERA_TYPE_CUSTOM)));
        let other = doc.dom.insert(ws, InstanceBuilder::new("Camera"));
        doc.set_prop_live(ws, ustr("CurrentCamera"), Variant::Ref(other));
        assert!(!follow_seeded_live_camera(&mut doc, &mut follow, Vec3::X));
        assert_eq!(doc.prop(cam, "CFrame"), Some(Variant::CFrame(frame)));
    }

    #[test]
    fn name_match_is_a_camera_hint_and_waits_for_a_real_root_pose() {
        let mut doc = Document::empty();
        let root = doc.dom.root_ref();
        let ws = doc.dom.insert(root, InstanceBuilder::new("Workspace"));
        let players = doc.dom.insert(root, InstanceBuilder::new("Players"));
        let player = doc.dom.insert(players, InstanceBuilder::new("Player").with_name("Alice"));
        let model = doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("Alice"));
        let humanoid = doc.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let part = doc.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart"));
        doc.replicated_peer.insert(model, 1);
        assert!(live_named_camera_candidate(&doc, player).is_none(), "default CFrame is not a received pose");
        let pose = Xform { pos: Vec3::new(30.0, 15.0, -7.0), rot: Mat3::IDENTITY };
        doc.set_prop_live(part, ustr("CFrame"), Variant::CFrame(pose.to_cframe()));
        let (found, h, found_pose) = live_named_camera_candidate(&doc, player).unwrap();
        assert_eq!((found, h, found_pose), (model, humanoid, pose));
        let character_before = doc.prop(player, "Character");
        let (camera, follow) = prepare_live_camera(&mut doc, model, humanoid, pose.pos, true, None);
        let mut follow = follow.expect("camera follows the candidate");
        assert!(follow.provisional);
        assert_eq!(doc.prop(player, "Character"), character_before, "camera hint must not write Player.Character");
        let moved = pose.pos + Vec3::X * 5.0;
        assert!(follow_seeded_live_camera(&mut doc, &mut follow, moved));
        let Variant::CFrame(cf) = doc.prop(camera.unwrap(), "CFrame").unwrap() else { panic!() };
        assert!((Xform::from_cframe(&cf).pos - (moved + Vec3::new(0.0, 5.0, 12.0))).length() < 1e-4);
        // A subsequent authoritative binding adopts the same camera without
        // a second seed or a fabricated Character property.
        let (_, confirmed) = prepare_live_camera(&mut doc, model, humanoid, moved, false, Some(follow));
        assert!(!confirmed.unwrap().provisional);
    }

    #[test]
    fn camera_hint_does_not_take_over_a_script_controlled_camera() {
        let mut doc = Document::empty();
        let root = doc.dom.root_ref();
        let ws = doc.dom.insert(root, InstanceBuilder::new("Workspace"));
        let subject = doc.dom.insert(root, InstanceBuilder::new("Humanoid"));
        let candidate = doc.dom.insert(root, InstanceBuilder::new("Humanoid"));
        let frame = Xform { pos: Vec3::new(4.0, 5.0, 6.0), rot: Mat3::IDENTITY }.to_cframe();
        let cam = doc.dom.insert(ws, InstanceBuilder::new("Camera")
            .with_property("CameraType", Variant::Enum(rbx_dom_weak::types::Enum::from_u32(mech::CAMERA_TYPE_CUSTOM)))
            .with_property("CameraSubject", Variant::Ref(subject))
            .with_property("CFrame", frame.clone()));
        doc.set_prop_live(ws, ustr("CurrentCamera"), Variant::Ref(cam));
        let (_, follow) = prepare_live_camera(&mut doc, root, candidate, Vec3::ZERO, true, None);
        assert!(follow.is_none());
        assert_eq!(doc.prop(cam, "CFrame"), Some(Variant::CFrame(frame)));
        assert_eq!(doc.prop(cam, "CameraSubject"), Some(Variant::Ref(subject)));
        doc.set_prop_live(cam, ustr("CameraSubject"), Variant::Ref(Ref::none()));
        let (_, follow) = prepare_live_camera(&mut doc, root, candidate, Vec3::ZERO, true, None);
        assert!(follow.is_none());
        assert_eq!(doc.prop(cam, "CameraSubject"), Some(Variant::Ref(Ref::none())));
    }

    #[test]
    fn ambiguous_or_other_players_models_are_not_used_as_camera_hints() {
        let mut doc = Document::empty();
        let root = doc.dom.root_ref();
        let ws = doc.dom.insert(root, InstanceBuilder::new("Workspace"));
        let players = doc.dom.insert(root, InstanceBuilder::new("Players"));
        let player = doc.dom.insert(players, InstanceBuilder::new("Player").with_name("Alice"));
        let model = doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("Alice"));
        doc.replicated_peer.insert(model, 1);
        doc.dom.insert(model, InstanceBuilder::new("Humanoid"));
        doc.dom.insert(model, InstanceBuilder::new("Part").with_name("Torso")
            .with_property("CFrame", Xform { pos: Vec3::ZERO, rot: Mat3::IDENTITY }.to_cframe()));
        assert!(live_named_camera_candidate(&doc, player).is_some());
        let duplicate = doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("Alice"));
        assert!(live_named_camera_candidate(&doc, player).is_none());
        doc.dom.destroy(duplicate);
        let other = doc.dom.insert(players, InstanceBuilder::new("Player").with_name("Bob")
            .with_property("Character", Variant::Ref(model)));
        assert!(live_named_camera_candidate(&doc, player).is_none());
        doc.dom.destroy(other);
        doc.replicated_peer.remove(&model);
        assert!(live_named_camera_candidate(&doc, player).is_none());
    }

    #[test]
    fn preserves_explicit_origin() {
        let mut doc = Document::empty();
        let root = doc.dom.root_ref();
        let cf = Xform { pos: Vec3::ZERO, rot: Mat3::IDENTITY }.to_cframe();
        let cam = doc.dom.insert(root, InstanceBuilder::new("Camera").with_property("CFrame", cf.clone()));
        assert!(!seed_live_camera(&mut doc, cam, Vec3::new(100.0, 20.0, 50.0)));
        assert_eq!(doc.prop(cam, "CFrame"), Some(Variant::CFrame(cf)));
    }
}

/// The player's character (refs are server-side).
pub struct Character {
    pub model: Ref,
    /// Accessories the rig's attachments were last worked out for (unused:
    /// the Npcs journal reader redoes them, play_npc.rs `npc_journal`).
    pub accessories_seen: usize,
    /// Humanoid.FloorMaterial as last written (Enum.Material value).
    pub floor_material: u32,
    pub humanoid: Ref,
    pub rig: Rig,
    /// Membership at the last live rig read, including removed/reparented
    /// descendants that can no longer be found by walking the current tree.
    live_rig_members: HashSet<Ref>,
    live_rig_diagnostic: Option<(Ref, bool, bool, usize, usize, usize)>,
    pub rig_type: RigType,
    pub body: CharBody,
    /// HumanoidRootPart centre above the capsule centre.
    root_lift: f32,
    pub yaw: f32,
    /// Velocity last frame (studs/s): what AssemblyLinearVelocity reports.
    pub velocity: Vec3,
    pub dead: bool,
    touching: HashSet<Ref>,
    touch_pairs: rustc_hash::FxHashSet<(Ref, Ref)>,
    /// What it touched when the seats last looked (a Seat sits whoever
    /// starts touching it, not whoever stands on it).
    seat_seen: HashSet<Ref>,
    pub state: State,
    landed_for: f32,
    last_speed: f32,
    /// Where the controller last put the HumanoidRootPart (a script moving
    /// it elsewhere teleports the character).
    pub(crate) last_root: Option<Xform>,
    /// The Seat / VehicleSeat it sits in (server ref).
    pub seat: Option<Ref>,
    /// The client copy's Humanoid.Sit last frame (the client owns its
    /// character: a LocalScript setting Sit = false gets up).
    client_sit: bool,
    /// What Studio's Humanoid controller knows of the body (round 22).
    pub shape: rustudio_physics::physics::HumShape,
    /// The last frame was a floating mode (swim, climb, mover, seat).
    hum_mode_left: bool,
    /// A wall the body was pushed into last frame (its outward normal):
    /// AutoRotate turns the body flush against it, as Studio's does.
    wall: Option<Vec3>,
    /// The root's forward tilt (radians, negative = looking down): a
    /// swimming Humanoid lies flat (Studio's root looks down while it swims).
    pitch: f32,
    /// Seconds before it may sit again after leaving a seat.
    seat_cooldown: f32,
    /// FallingDown / GettingUp / Ragdoll / Physics asked for by ChangeState.
    forced: Option<State>,
    /// Time in the forced state.
    forced_for: f32,
    /// Climbing / Swimming speed last reported (their events fire on change).
    last_move_speed: f32,
    /// The ladder sensor's last result (hit normal) and the updates left
    /// before FindLadder runs again (see `ladder_interval`).
    ladder: Option<Vec3>,
    ladder_wait: u8,
    /// Studio's Humanoid controller state (the dynamic body, play_humanoid.rs).
    dynamic: hum_glue::HumDyn,
    /// Parts welded onto the body after it spawned (play_npc.rs `npc_journal`):
    /// taken out of the loose simulation while they hang from it.
    pub(crate) carried: HashSet<Ref>,
    /// Rigid joints a live reader met in its marks that touch this rig but are
    /// filed outside the model: a game clones its saw into the Workspace and
    /// Motor6Ds it to the hand, so the joint that carries the rest of it is
    /// never under the character model, and `Rig::read` would not see it. The
    /// marks are the only place such a joint shows up; they are kept here and
    /// handed to the next read.
    live_outside_joints: Vec<Ref>,
}

/// FindLadder's period in a state, vtable : Running (and Landed,
/// Jumping) Studio → 2, Climbing and Freefall Studio → 0.
pub fn ladder_interval(state: State) -> u8 {
    if matches!(state, State::Climbing | State::Freefall) { 0 } else { 2 }
}

/// A change of seat this frame: Humanoid.Seated(active, seat).
struct SeatChange {
    active: bool,
    seat: Option<Ref>,
}

/// Which input decided the Play character's rig.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RigSource {
    /// The R15 / R6 picker in the test bar (an explicit choice wins).
    Picker,
    /// StarterPlayer.GameSettingsAvatar.
    Place,
    /// The signed-in person's avatar (playerAvatarType).
    Avatar,
    /// Nothing chose: rustudio's default.
    Default,
}

impl RigSource {
    pub fn label(self) -> &'static str {
        match self {
            RigSource::Picker => "picker",
            RigSource::Place => "place setting",
            RigSource::Avatar => "avatar",
            RigSource::Default => "default",
        }
    }
}

/// One side's runtime and (while not entered) its World.
pub struct SideState {
    pub runtime: Runtime,
    world: Option<World>,
}

impl SideState {
    /// `f` on this side's World, entered or not.
    fn with_world<R>(&self, f: impl FnOnce(&World) -> R) -> Option<R> {
        match &self.world {
            Some(w) => Some(f(w)),
            None => self.runtime.world_mut().map(|w| f(&w)),
        }
    }
}

/// Physics is present during the simulation phases. While a worker owns it,
/// the editor and player viewport use the last published documents instead.
pub struct PlayPhysics(Option<Box<Physics>>);

impl std::ops::Deref for PlayPhysics {
    type Target = Physics;
    fn deref(&self) -> &Physics {
        self.0.as_deref().expect("physics is in flight")
    }
}

impl std::ops::DerefMut for PlayPhysics {
    fn deref_mut(&mut self) -> &mut Physics {
        self.0.as_deref_mut().expect("physics is in flight")
    }
}

impl PlaySession {
    /// The same frame, without the ownership question: the solver's own answer
    /// about the character this session holds, or `None` when it has none.
    ///
    /// Split from [`Game::play_owned_root`] because ownership is a *document*
    /// question (it reads `NetworkOwnerV3` from the replicated world, which this
    /// struct does not hold) and the pose is a *solver* question.
    pub(super) fn owned_root_pose(&self) -> Option<OwnedRoot> {
        let Some(physics) = self.physics.0.as_deref() else {
            return self
                .pending_frame
                .as_ref()
                .and_then(|pending| pending.owned_root)
                .or_else(|| self.presentation.as_ref().and_then(|view| view.owned_root));
        };
        let ch = self.character.as_ref().filter(|c| !c.dead)?;
        let (root_xf, velocity, _) = physics.humanoid_root(ch.model)?;
        Some(OwnedRoot {
            root: ch.rig.root,
            model: ch.model,
            position: [root_xf.pos.x, root_xf.pos.y, root_xf.pos.z],
            // Row-major, the order `physics_rotation` takes and the order
            // `rbx_dom_weak` stores a `CFrame`'s orientation in: no transposition
            // here. (glam's matrix is column-major axes, one layer further out.)
            rotation: [
                root_xf.rot.x_axis.x as f64,
                root_xf.rot.y_axis.x as f64,
                root_xf.rot.z_axis.x as f64,
                root_xf.rot.x_axis.y as f64,
                root_xf.rot.y_axis.y as f64,
                root_xf.rot.z_axis.y as f64,
                root_xf.rot.x_axis.z as f64,
                root_xf.rot.y_axis.z as f64,
                root_xf.rot.z_axis.z as f64,
            ],
            velocity: [velocity.x as f64, velocity.y as f64, velocity.z as f64],
            grounded: ch.body.grounded,
            humanoid_state: ch.state.wire_value(),
            produced_at: self.last_physics_pose_at.unwrap_or_else(std::time::Instant::now),
        })
    }

    /// Character/tool exclusions used by the mouse query during presentation.
    pub(super) fn physics_skip(&self) -> &rustc_hash::FxHashSet<Ref> {
        match &self.pending_frame {
            Some(pending) => &pending.skip,
            None => self.presentation.as_ref().map_or_else(|| &self.physics.skip, |view| &view.skip),
        }
    }
}

struct PlayFrameInput {
    mode: RunMode,
    dt: f32,
    realtime: bool,
    humanoid: Option<hum_glue::HumFrameOut>,
    local_input_edge: bool,
}

struct PlayKeys {
    focused: bool,
    keys: HashSet<String>,
    began: Vec<(String, bool)>,
    ended: Vec<(String, bool)>,
    perf_stats_toggle: bool,
}

pub(crate) struct PlayKeyboard {
    focused: bool,
    blocked: bool,
    textbox: bool,
    modifiers: egui::Modifiers,
    shift_tapped: bool,
    perf_stats_toggle: bool,
    no_ui: bool,
    shift: bool,
}

impl PlayKeyboard {
    pub(crate) fn read(ctx: &egui::Context, textbox: bool, no_ui: bool, shift: bool) -> Self {
        let (focused, modifiers, shift_tapped, perf_stats_toggle) = ctx.input(|i| {
            let taps = rustudio_engine::mouse_lock::shift_taps(false, &i.raw.events, i.modifiers.shift);
            let perf = i.raw.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Key {
                        key: egui::Key::F7,
                        pressed: true,
                        repeat: false,
                        modifiers,
                        ..
                    } if modifiers.ctrl && modifiers.shift
                )
            });
            (i.focused, i.modifiers, taps > 0, perf)
        });
        Self {
            focused,
            blocked: ctx.egui_wants_keyboard_input(),
            textbox,
            modifiers,
            shift_tapped,
            perf_stats_toggle,
            no_ui,
            shift,
        }
    }
}

struct PendingPlayFrame {
    input: PlayFrameInput,
    job: Option<PhysicsJob>,
    ready: Option<PhysicsFrame>,
    deferred_dt: f32,
    skip: rustc_hash::FxHashSet<Ref>,
    owned_root: Option<OwnedRoot>,
}

/// What the server half of a finished Play tick hands its client half
/// (play.rs `finish_server_phase` / `finish_client_phase`).
pub(crate) struct ServerPhase {
    mode: RunMode,
    dt: f32,
    realtime: bool,
    part_touches: Vec<(Ref, Ref, bool)>,
    character_touch_start: usize,
    client_only: HashSet<Ref>,
    velocities: rustc_hash::FxHashMap<Ref, Vec3>,
    state_names: HashMap<Ref, &'static str>,
    npc_events: Vec<npc::NpcEvent>,
    state_change: Option<(State, State)>,
    seat_change: Option<SeatChange>,
    move_event: Option<(&'static str, f32)>,
    running_speed: Option<f32>,
    humanoid_server: Option<Ref>,
    seat_server: Option<Ref>,
    /// Humanoids that died, Players that asked for a new character
    /// (LoadCharacter), Player.Character writes (player, model).
    server_out: (Vec<Ref>, Vec<Ref>, Vec<(Ref, Ref)>),
}

impl ServerPhase {
    fn fire_npcs(&self, rt: &Runtime, map: Option<&rustudio_core::RefMap>) {
        let m = |r: Ref| match map {
            Some(m) => m.get(&r).copied(),
            None => Some(r),
        };
        for e in &self.npc_events {
            match e {
                npc::NpcEvent::State(h, old, new) => {
                    let Some(h) = m(*h) else { continue };
                    let item = |s: State| {
                        LEnumItem::from_name("HumanoidStateType", s.enum_name())
                            .and_then(|e| rustudio_engine::ltypes::enum_value(&rt.lua, e).ok())
                            .unwrap_or(Value::Nil)
                    };
                    rt.fire(h, "StateChanged", vec![item(*old), item(*new)]);
                    match new {
                        State::Jumping => rt.fire(h, "Jumping", vec![Value::Boolean(true)]),
                        State::Freefall => rt.fire(h, "FreeFalling", vec![Value::Boolean(true)]),
                        _ => {}
                    }
                    if *old == State::Freefall {
                        rt.fire(h, "FreeFalling", vec![Value::Boolean(false)]);
                    }
                    for (s, on) in [(*old, false), (*new, true)] {
                        if matches!(s, State::FallingDown | State::GettingUp | State::Ragdoll) {
                            rt.fire(h, s.enum_name(), vec![Value::Boolean(on)]);
                        }
                    }
                }
                npc::NpcEvent::Running(h, sp) => {
                    if let Some(h) = m(*h) {
                        rt.fire(h, "Running", vec![Value::Number(*sp as f64)]);
                    }
                }
                npc::NpcEvent::Move(h, ev, sp) => {
                    if let Some(h) = m(*h) {
                        rt.fire(h, ev, vec![Value::Number(*sp as f64)]);
                    }
                }
            }
        }
    }

    fn fire_touches(&self, rt: &Runtime, map: Option<&rustudio_core::RefMap>) {
        let m = |r: Ref| match map {
            Some(m) => m.get(&r).copied().or_else(|| self.client_only.contains(&r).then_some(r)),
            None => (!self.client_only.contains(&r)).then_some(r),
        };
        for (index, (a, b, started)) in self.part_touches.iter().enumerate() {
            let ev = if *started { "Touched" } else { "TouchEnded" };
            let character_touch = index >= self.character_touch_start;
            if let (Some(a), Some(b)) = (m(*a), m(*b)) {
                rt.fire(a, ev, vec![rt.inst(b)]);
                rt.fire(b, ev, vec![rt.inst(a)]);
                if *started {
                    rustudio_engine::rig::fire_humanoid_touched(rt, a, b);
                    if character_touch == map.is_some() {
                        rt.fire(a, "LocalSimulationTouched", vec![rt.inst(b)]);
                    }
                    if map.is_none() {
                        rt.fire(b, "LocalSimulationTouched", vec![rt.inst(a)]);
                    }
                } else {
                    rt.fire(a, "StoppedTouching", vec![rt.inst(b)]);
                    rt.fire(b, "StoppedTouching", vec![rt.inst(a)]);
                }
            }
        }
    }

    fn fire_humanoid(&self, rt: &Runtime, h: Option<Ref>, seat: Option<Ref>, client: bool) {
        let Some(h) = h else { return };
        if let Some((old, new)) = self.state_change {
            let item = |s: State| {
                LEnumItem::from_name("HumanoidStateType", s.enum_name())
                    .and_then(|i| rustudio_engine::ltypes::enum_value(&rt.lua, i).ok())
                    .unwrap_or(Value::Nil)
            };
            rt.fire(h, "StateChanged", vec![item(old), item(new)]);
            match new {
                State::Jumping => rt.fire(h, "Jumping", vec![Value::Boolean(true)]),
                State::Freefall => rt.fire(h, "FreeFalling", vec![Value::Boolean(true)]),
                _ => {}
            }
            if old == State::Freefall {
                rt.fire(h, "FreeFalling", vec![Value::Boolean(false)]);
            }
            // The (active) events of held states: true on entering,
            // false on leaving (Humanoid.FallingDown / GettingUp / Ragdoll).
            for (s, on) in [(old, false), (new, true)] {
                if matches!(s, State::FallingDown | State::GettingUp | State::Ragdoll) {
                    rt.fire(h, s.enum_name(), vec![Value::Boolean(on)]);
                }
                // PlatformStanding reaches the client (its Animate) from
                // the state; the side whose script set PlatformStand got it
                // then (runtime_ext). A test place sets it on the server.
                if client && s == State::PlatformStanding {
                    rt.fire(h, "PlatformStanding", vec![Value::Boolean(on)]);
                }
            }
        }
        if let Some(c) = &self.seat_change {
            let part = if c.active {
                seat.map(|s| rt.inst(s)).unwrap_or(Value::Nil)
            } else {
                Value::Nil
            };
            rt.fire(h, "Seated", vec![Value::Boolean(c.active), part]);
        }
        if let Some((ev, sp)) = self.move_event {
            rt.fire(h, ev, vec![Value::Number(sp as f64)]);
        }
        if let Some(sp) = self.running_speed {
            rt.fire(h, "Running", vec![Value::Number(sp as f64)]);
        }
    }
}

/// The Enum.CloseReason a Studio Stop gives BindToClose callbacks.
const CLOSE_REASON: &str = "DeveloperShutdown";

/// One frame of the local character's root, as the solver stepped it.
///
/// What the physics uplink carries, in the units the wire wants: studs and
/// studs per second, a row-major 3×3, and the `Humanoid`'s floor state. It is
/// `Copy` and small deliberately — it is produced every frame and read once per
/// 20 ms tick, and either side may drop it without either side noticing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OwnedRoot {
    /// The character's root part in the document.
    pub root: rbx_dom_weak::types::Ref,
    /// The character model, for the caller that needs to say whose it is.
    pub model: rbx_dom_weak::types::Ref,
    /// The solver's own precision: glam is `f32`, which is what the wire's
    /// compact position codec quantizes to anyway (10/16/21 bits).
    pub position: [f32; 3],
    pub rotation: [f64; 9],
    pub velocity: [f64; 3],
    pub grounded: bool,
    /// Numeric `Enum.HumanoidStateType` value produced by the solver.
    pub humanoid_state: u8,
    /// Monotonic instant when this pose was produced by a completed physics step,
    /// used to timestamp uplink frames accurately and avoid re-sending reused poses.
    pub produced_at: std::time::Instant,
}

pub struct PlaySession {
    pub mode: RunMode,
    /// Stop has begun closing the session the way Studio does: the client
    /// left, the server runs its BindToClose callbacks (since this instant).
    pub(crate) closing: Option<std::time::Instant>,
    /// The close finished (every BindToClose returned, or the shutdown
    /// deadline passed): the session can be torn down.
    pub(crate) close_done: bool,
    /// Place content loads only Roblox content while this session lives
    /// (assets::place_content_allowed).
    _scripts_running: Option<rustudio_core::assets::ScriptsRunning>,
    saved_doc: Option<Document>,
    saved_cam: Camera,
    saved_sel: Vec<Ref>,
    server: Option<SideState>,
    client: Option<SideState>,
    pub(super) presentation: Option<crate::play_worker::PlayView>,
    /// The DataModel not shown in the editor right now.
    other_doc: Option<Document>,
    /// A live client's CoreScripts, waiting for `Players.LocalPlayer`.
    ///
    /// The join starts Play before the server's `Player` has arrived (the phone
    /// log: `start_play` at 62 instances, our `Player` some packets later), so
    /// the one moment `setup_live_client_player` used to run had no LocalPlayer
    /// to bind to — it said so and **dropped the CoreScripts it had been given**,
    /// and nothing ever ran them. They are kept here and started by the first
    /// frame that finds the Player.
    live_core: Option<Result<(rustudio_core::core_scripts::Installed, String), String>>,
    /// `Players.LocalPlayer` was named and its client half started (`live_bound`).
    live_bound: bool,
    /// The local provisional `Player` this client created while waiting for the
    /// server's replicated `Player`. Only this ref is destroyed on handoff.
    live_provisional: Option<Ref>,
    /// The "LocalPlayer has no character to bind" line was printed once.
    live_character_wait_logged: bool,
    /// Character whose local lifecycle was delivered, independently of when
    /// its Humanoid and root finish streaming.
    live_notified_character: Option<Ref>,
    /// Transitional follow while the locally seeded camera has no controller.
    live_camera_follow: Option<LiveCameraFollow>,
    /// The authoritative character is bound, but its camera awaits a root pose.
    live_camera_pending: Option<Ref>,
    /// The first character bound in this session took the default camera
    /// (`bind_live_camera_subject`): a pre-spawn Scriptable/spectator
    /// camera does not strand the client with no body in view. Later
    /// respawns keep the game's camera choices.
    live_camera_first_bound: bool,
    /// Last bound local Humanoid, kept over the nil gap to distinguish its
    /// stale camera subject from an intentional spectator subject.
    live_previous_humanoid: Option<Ref>,
    /// Client-created copies of streamed StarterPlayerScripts.
    live_templates: Option<live_templates::Templates>,
    /// The "our Player is not in the world yet" line was printed once.
    live_wait_logged: bool,
    /// Seconds since `Players.LocalPlayer` bound, so the ownership line (and
    /// its counts) can be printed again once the character has arrived: the
    /// answer at bind time is the answer before the server granted anything.
    live_ownership_at: Option<f64>,
    /// The line printed that many seconds in (once, then never again).
    live_ownership_logged: bool,
    /// `Workspace`'s parts this frame has already handed to physics.
    ///
    /// A streamed place adds parts for as long as the player is in it, and the
    /// one `claim_owned` at Play saw the 62 instances the join had *then*. The
    /// set is what keeps the walk incremental: only parts that were not here on
    /// the previous frame are claimed, so nothing is rebuilt twice.
    live_claimed: HashSet<Ref>,
    /// Document, Workspace and structural revision of the last completed
    /// streamed-part walk. Property-only changes do not alter its membership.
    live_claimed_tree: Option<(u64, Ref, u64)>,
    /// Ancestors of the last known Workspace parts, so a moved or destroyed
    /// subtree can be recognized even after it has left the DOM.
    live_claimed_ancestors: HashSet<Ref>,
    live_claimed_journal: u64,
    /// Parts handed over since Play started (the report's number).
    live_claimed_parts: u64,
    /// Parts claimed since the last "claimed for physics" line, and when that
    /// line last went out (the claim log is once a second, not once a step).
    live_claim_said_at: u64,
    live_claim_log_at: Option<f64>,
    /// Which DataModel the editor shows (Explorer, Properties, viewport).
    pub showing: Side,
    pub map: RepMap,
    pub physics: PlayPhysics,
    pending_frame: Option<PendingPlayFrame>,
    /// Instant the last physics step finished updating the character root pose.
    last_physics_pose_at: Option<std::time::Instant>,
    /// A tick whose server half the gameplay worker already ran while it
    /// waited for the display boundary (`play_worker_idle`), with the
    /// elapsed time its step deferred.
    server_phase: Option<(ServerPhase, f32)>,
    /// (server, client) `World::touch_rev` the physics' touch interest was built from.
    touch_seen: Option<(u64, u64)>,
    pub character: Option<Character>,
    /// The Player instance (server ref).
    pub player: Ref,
    initial_spawn_frames: Option<u8>,
    respawn_at: Option<f64>,
    /// A model a server script made the character (`adopt_character`) whose
    /// client half (the property, CharacterAdded, the camera) waits for it
    /// to replicate.
    character_client_pending: Option<Ref>,
    /// The dead character's parts the server took over (lane DEATH): server part → the
    /// client copy's interpolation buffer (physics::hum_body::Handover).
    handover: HashMap<Ref, rustudio_physics::physics::hum_body::Handover>,
    pub time: f64,
    keys_prev: HashSet<String>,
    /// Keys whose InputBegan was game-processed (pressed into a TextBox):
    /// their InputEnded is too.
    keys_processed: HashSet<String>,
    /// The OS window had focus last frame (UserInputService.WindowFocused).
    window_focused: bool,
    /// Joystick devices seen (sorted names; slot i = Enum.UserInputType.Gamepad(i+1))
    /// and when they were last scanned.
    gamepads: crate::gamepad::Gamepads,
    /// When the instance collector last ran (`collect_garbage`), and parts the
    /// engine itself took out of the tree (fallen) for it to free.
    gc_at: f64,
    engine_orphans: Vec<Ref>,
    /// RUSTUDIO_MEMSTATS: when the last line was printed, and frames since.
    memstats_at: f64,
    memstats_frames: u32,
    memstats_worst: f32,
    /// Places the parts of assemblies only the client has.
    client_joints: rustudio_physics::client_joints::ClientJoints,
    /// Places the parts of server-side AnimationController / anchored Humanoid rigs.
    server_joints: rustudio_physics::client_joints::ClientJoints,
    /// The client DataModel's own simulation (crates/rustudio-physics/src/physics_client.rs).
    client_sim: rustudio_physics::physics::client::ClientSim,
    /// Touch changes between the client world's parts (client refs), fired on
    /// the client in its next script phase: Studio fires Touched where the
    /// part is simulated, so a LocalScript's clones (a pot lid and
    /// ingredients) touch on their client.
    client_touches: Vec<(Ref, Ref, bool)>,
    /// Humanoid state transitions so far (shown in Output, read by the self-test).
    pub state_log: Vec<String>,
    /// Clicks, chat, tools, sounds and other in-game interaction.
    pub game: game::GameState,
    /// Mouse motion (pixels) and wheel notches over the game view since last frame.
    pub mouse_delta: glam::Vec2,
    /// Characters spawned so far (the first one keeps the joining Backpack).
    pub spawns: u32,
    pub mouse_moved: bool,
    pub mouse_move_processed: bool,
    pub wheel: f32,
    pub wheel_processed: bool,
    /// The client's UserInputService.MouseBehavior (0 Default, 1 LockCenter,
    /// 2 LockCurrentPosition) and MouseIconEnabled, read after its scripts ran.
    pub mouse_behavior: u32,
    pub mouse_icon: bool,
    /// The game's cursor image: UserInputService.MouseIcon, else the
    /// PlayerMouse's Icon (None = the system arrow).
    pub cursor_image: Option<String>,
    /// UserGameSettings.RotationType is CameraRelative (shift-lock, first person).
    pub camera_relative: bool,
    /// The other Humanoids in Workspace (NPCs), driven like the player's
    /// with the dynamic Humanoid (play_npc.rs).
    pub(crate) npcs: npc::Npcs,
    /// The client refs of the physics skip set (play_game.rs `own_parts`),
    /// with the fingerprint of the set and map sizes it was mapped from.
    pub(crate) own_client: std::cell::RefCell<Option<((u64, usize, u64), rustc_hash::FxHashSet<Ref>)>>,
}

impl PlaySession {
    /// Collects Luau garbage on inline runtimes under OS memory pressure.
    /// Background `play_worker` runtimes receive the same signal via
    /// `rustudio_core::heap::memory_pressure_epoch()`.
    pub fn trim_memory(&self) {
        if let Some(side) = self.server.as_ref() {
            side.runtime.gc_pressure_collect();
        }
        if let Some(side) = self.client.as_ref() {
            side.runtime.gc_pressure_collect();
        }
    }

    pub(super) fn new(mode: RunMode, saved_doc: Document, saved_cam: Camera, saved_sel: Vec<Ref>) -> Self {
        Self {
            npcs: Default::default(),
            own_client: Default::default(),
            mode,
            _scripts_running: None,
            saved_doc: Some(saved_doc),
            saved_cam,
            saved_sel,
            server: None,
            client: None,
            presentation: None,
            other_doc: None,
            live_core: None,
            live_bound: false,
            live_provisional: None,
            live_character_wait_logged: false,
            live_notified_character: None,
            live_camera_follow: None,
            live_camera_pending: None,
            live_camera_first_bound: false,
            live_previous_humanoid: None,
            live_templates: None,
            live_wait_logged: false,
            live_ownership_at: None,
            live_ownership_logged: false,
            live_claimed: HashSet::new(),
            live_claimed_tree: None,
            live_claimed_ancestors: HashSet::new(),
            live_claimed_journal: 0,
            live_claimed_parts: 0,
            live_claim_said_at: 0,
            live_claim_log_at: None,
            // **A live client is the client side, always.** `showing` is which
            // of the two documents `self.doc` is; `RunMode::Client` has one
            // document and it is the replicated place, so it is the client's.
            // Left at `Server`, as Play Solo's default, every reader of this
            // field answered "the server" for a joined game: `finish_view_gui`
            // dropped all of `gui.events` / `gui.layout` (`game_view.rs`), a
            // `GuiButton.Modal` never released the cursor, `R.playing()` said
            // false to the client's own Luau, and the status line said "viewing
            // server". The join drew a world and acted as though it were the
            // side that made it.
            showing: if mode == RunMode::Client { Side::Client } else { Side::Server },
            map: Default::default(),
            physics: PlayPhysics(None),
            pending_frame: None,
            last_physics_pose_at: None,
            closing: None,
            close_done: false,
            server_phase: None,
            touch_seen: None,
            character: None,
            player: Ref::none(),
            initial_spawn_frames: None,
            respawn_at: None,
            character_client_pending: None,
            handover: HashMap::default(),
            time: 0.0,
            keys_prev: HashSet::new(),
            keys_processed: HashSet::new(),
            window_focused: true,
            gamepads: Default::default(),
            gc_at: 0.0,
            engine_orphans: Vec::new(),
            memstats_at: 0.0,
            memstats_frames: 0,
            memstats_worst: 0.0,
            client_joints: Default::default(),
            server_joints: Default::default(),
            client_sim: Default::default(),
            client_touches: Vec::new(),
            state_log: Vec::new(),
            game: Default::default(),
            mouse_delta: glam::Vec2::ZERO,
            spawns: 0,
            mouse_moved: false,
            mouse_move_processed: false,
            wheel: 0.0,
            wheel_processed: false,
            mouse_behavior: 0,
            mouse_icon: true,
            cursor_image: None,
            camera_relative: false,
        }
    }

    /// The server side's collector counts while its runtime isn't entered:
    /// (unparented instances watched, instances freed so far, instances with
    /// a Lua slot). The self-test's `gc` step reads these.
    pub fn gc_counts(&self) -> (usize, u64, usize) {
        let Some(server) = self.server.as_ref() else { return (0, 0, 0) };
        let (orphans, freed) = server
            .world
            .as_ref()
            .map(|w| (w.orphans.len(), w.freed))
            .unwrap_or_default();
        (orphans, freed, server.runtime.lua_slots())
    }

    /// The id of the DataModel not shown (the server's while the client is).
    pub fn other_doc_id(&self) -> Option<u64> {
        self.other_doc.as_ref().map(|d| d.id)
    }

    /// How many instances the DataModel not shown has (the memory log).
    pub fn other_doc_instances(&self) -> Option<usize> {
        self.other_doc.as_ref().map(|d| d.dom.descendants().count())
    }
}

/// KeyCode names for the keys the play session reports to scripts. `all`
/// (no-UI runs, where the editor reserves no key) adds the keys the editor
/// keeps for itself or never reported: F5–F15, Slash.
fn key_name(k: egui::Key, all: bool) -> Option<&'static str> {
    use egui::Key::*;
    if all {
        match k {
            F5 => return Some("F5"),
            F6 => return Some("F6"),
            F7 => return Some("F7"),
            F8 => return Some("F8"),
            F9 => return Some("F9"),
            F10 => return Some("F10"),
            F11 => return Some("F11"),
            F12 => return Some("F12"),
            F13 => return Some("F13"),
            F14 => return Some("F14"),
            F15 => return Some("F15"),
            Slash => return Some("Slash"),
            _ => {}
        }
    }
    Some(match k {
        A => "A",
        B => "B",
        C => "C",
        D => "D",
        E => "E",
        F => "F",
        G => "G",
        H => "H",
        I => "I",
        J => "J",
        K => "K",
        L => "L",
        M => "M",
        N => "N",
        O => "O",
        P => "P",
        Q => "Q",
        R => "R",
        S => "S",
        T => "T",
        U => "U",
        V => "V",
        W => "W",
        X => "X",
        Y => "Y",
        Z => "Z",
        Space => "Space",
        ArrowUp => "Up",
        ArrowDown => "Down",
        ArrowLeft => "Left",
        ArrowRight => "Right",
        Num0 => "Zero",
        Num1 => "One",
        Num2 => "Two",
        Num3 => "Three",
        Num4 => "Four",
        Num5 => "Five",
        Num6 => "Six",
        Num7 => "Seven",
        Num8 => "Eight",
        Num9 => "Nine",
        Enter => "Return",
        Tab => "Tab",
        Escape => "Escape",
        Backspace => "Backspace",
        Delete => "Delete",
        F1 => "F1",
        F2 => "F2",
        F3 => "F3",
        F4 => "F4",
        Comma => "Comma",
        Period => "Period",
        Slash => "Slash",
        Minus => "Minus",
        Equals => "Equals",
        Semicolon => "Semicolon",
        Quote => "Quote",
        OpenBracket => "LeftBracket",
        CloseBracket => "RightBracket",
        Backslash => "BackSlash",
        Backtick => "Backquote",
        PageUp => "PageUp",
        PageDown => "PageDown",
        Home => "Home",
        End => "End",
        Insert => "Insert",
        _ => return None,
    })
}

fn new_side(mode: RunMode, side: Side, peer: bool, signal_mode: SignalMode) -> Result<SideState, String> {
    let runtime = Runtime::new()?;
    runtime
        .install_side()
        .map_err(|e| rustudio_engine::runtime::describe_error(&e))?;
    rustudio_core::load_trace::mark("runtime: side installed");
    // --fixed-dt: this side's math.random / Random.new seeds, not the
    // VM's address and the time (crates/rustudio-core/src/sim_clock.rs).
    rustudio_engine::lua_bridge::seed_vm(&runtime.lua, if side == Side::Server { 1 } else { 2 });
    let mut world = World::new(Document::empty(), mode);
    world.doc = None;
    world.side = side;
    world.has_peer = peer;
    world.signal_mode = signal_mode;
    Ok(SideState {
        runtime,
        world: Some(world),
    })
}

impl Game {
    pub fn is_playing(&self) -> bool {
        self.play.is_some()
    }

    /// The edit document Play keeps while it runs (the plugin host's).
    /// The edit document Play keeps aside while it runs.
    pub fn play_saved_doc(&self) -> Option<&Document> {
        self.play.as_ref()?.saved_doc.as_ref()
    }

    pub fn play_saved_doc_mut(&mut self) -> Option<&mut Document> {
        self.play.as_mut()?.saved_doc.as_mut()
    }

    /// True while the editor shows the client of a Play session: mouse and
    /// keys go to the game's scripts.
    pub fn play_game_input(&self) -> bool {
        self.play.as_ref().is_some_and(|p| {
            // A live client is *always* the client side: `showing` is
            // meaningless there (there is no other document), so requiring
            // `Side::Client` made this false for every joined game and the
            // thumbstick, jump and taps went to the editor instead.
            match p.mode {
                RunMode::Client => true,
                _ => p.mode == RunMode::Play && p.showing == Side::Client,
            }
        })
    }

    /// **This client's own character root, while a live session owns it.**
    ///
    /// The physics uplink (`(4, 6)`, wire id 8) needs four things about the root
    /// and this is the one place that has all of them: the root's `Ref` (the
    /// wire names an instance by `scope:index`, so the editor needs the ref to
    /// ask its own half of the world what the server calls it), the stepped pose
    /// and velocity from the solver, and whether the body is on the floor.
    ///
    /// `None` for everything that must not send one: a session that is not a
    /// joined client (Play Solo's character is replicated by this machine, so a
    /// root frame about it would be a claim about somebody else's world), a
    /// client with no character yet, and — the case that matters — a character
    /// the server did **not** hand this client. A root frame for a character the
    /// server simulates is a client telling the server where its own character
    /// is; at best it is ignored, and at worst it fights the server's motion.
    ///
    /// The pose is the solver's, not the last replicated one: `humanoid_root`
    /// answers with the frame's shown root, which is the body this client
    /// stepped. It is the same frame `hum_post` reads, so the number sent is the
    /// number on screen.
    pub fn play_owned_root(&self) -> Option<OwnedRoot> {
        let s = self.play.as_ref()?;
        if s.mode != RunMode::Client {
            return None;
        }
        if let Some(view) = s.presentation.as_ref() {
            return view.owned_root;
        }
        let ch = s.character.as_ref()?;
        if ch.dead || !self.live_character_owned() {
            return None;
        }
        s.owned_root_pose()
    }

    /// True while a Play session drives a character.
    pub fn play_has_character(&self) -> bool {
        self.play.as_ref().is_some_and(|p| {
            // `RunMode::Client` too: a live client's character is the server's,
            // replicated into this document, and the camera and controls bind to
            // it exactly as a Play Solo client's do. Without this the joined
            // world had a `Player.Character` in it and nothing following it —
            // every avatar stood still because nothing was looking at one.
            matches!(p.mode, RunMode::Play | RunMode::Client)
                && p.presentation.as_ref().map_or_else(
                    || p.character.as_ref().is_some_and(|c| !c.dead),
                    |p| p.has_character,
                )
        })
    }

    /// Puts the server DataModel in `self.doc` (the client one in `other_doc`).
    pub(super) fn server_front(&mut self) {
        if let Some(s) = self.play.as_mut() {
            if s.showing == Side::Client {
                if let Some(other) = s.other_doc.as_mut() {
                    std::mem::swap(&mut self.doc, other);
                }
            }
        }
    }

    /// Undoes `server_front`.
    pub(super) fn shown_front(&mut self) {
        self.server_front();
    }

    /// Switches the editor between the server's and the client's DataModel.
    pub fn show_play_side(&mut self, side: Side, host: &mut dyn GameHost) {
        if self.play_thread.is_some() {
            self.show_worker_side(side, host);
            return;
        }
        let Some(s) = self.play.as_mut() else { return };
        if s.showing == side || s.other_doc.is_none() {
            return;
        }
        if let Some(other) = s.other_doc.as_mut() {
            std::mem::swap(&mut self.doc, other);
        }
        s.showing = side;
        self.doc.selection.clear();
        self.scene = rustudio_render::scene::Scene::default();
        host.document_changed(&self.doc);
    }

    /// Copy a newly streamed template child under its tracked client copy.
    pub fn sync_live_template_child(&mut self, source: Ref) -> Option<(Ref, Ref, Vec<Ref>)> {
        let session = self.play.as_mut()?;
        if session.mode != RunMode::Client {
            return None;
        }
        let (copy, parent) = session.live_templates.as_mut()?.sync_child(&mut self.doc, source)?;
        let subtree = self.doc.dom.descendants_of(copy).map(|i| i.referent()).collect();
        Some((copy, parent, subtree))
    }

    /// Mirror a streamed template's late code into the exact unchanged copy
    /// made at player bind. Never touches a server/place-provided PlayerScripts.
    pub fn sync_live_template_code(&mut self, script: Ref) -> Option<Ref> {
        let session = self.play.as_mut()?;
        if session.mode != RunMode::Client {
            return None;
        }
        session.live_templates.as_mut()?.sync_code(&mut self.doc, script)
    }

    /// Runs `f` with the client's runtime entered, in a live session.
    ///
    /// A **client-side only** entry: nothing here may run on the server (a live
    /// session has none), and the caller is the join window's bridge
    /// (`src/live_bridge.rs`). `f` gets the runtime with the replicated document
    /// in front, which is what every signal the bridge fires reads.
    pub fn with_live_client<R>(&mut self, f: impl FnOnce(&Runtime) -> R) -> Option<R> {
        let live = self
            .play
            .as_ref()
            .is_some_and(|s| s.mode == RunMode::Client);
        if !live {
            return None;
        }
        self.with_side(Side::Client, |rt, _, _| f(rt))
    }

    /// Runs `f` with one side's runtime entered (its DataModel lent to Lua).
    /// `peer` is the other side's DataModel. Must be called with the server
    /// in front. Output is tagged with the side.
    pub(crate) fn with_side<R>(
        &mut self,
        side: Side,
        f: impl FnOnce(&Runtime, Option<&Document>, &mut RepMap) -> R,
    ) -> Option<R> {
        let s = self.play.as_mut()?;
        let (result, output) = match side {
            Side::Server => {
                let server = s.server.as_mut()?;
                let mut w = server.world.take()?;
                w.doc = Some(std::mem::replace(&mut self.doc, Document::placeholder()));
                server.runtime.enter(w);
                let r = f(&server.runtime, s.other_doc.as_ref(), &mut s.map);
                let mut w = server.runtime.leave();
                self.doc = w.doc.take().expect("server document returned");
                let out = std::mem::take(&mut w.output);
                server.world = Some(w);
                (r, out)
            }
            Side::Client => {
                // **A live client has one DataModel, and the client runtime owns
                // it.** Play Solo keeps the server in `self.doc` and the client
                // in `other_doc`; `RunMode::Client` has no local server, so the
                // replicated place is the document the client's Luau reads, and
                // there is no second document to lend or to hand back. Until
                // this, every `with_side(Side::Client, ..)` on a join returned
                // `None` on `other_doc.take()?` — no CoreScripts, no
                // PlayerModule, no LocalScripts, no RenderStepped: the join drew
                // a world and ran nothing. That is the logcat: `CoreGui 2239`,
                // `Players 546`, and never once a `LocalPlayer =`.
                let live = s.mode == RunMode::Client;
                let c = s.client.as_mut()?;
                let mut w = c.world.take()?;
                if live {
                    // (Lent out exactly as the server side lends the edit
                    // document, and given straight back below.)
                    w.doc = Some(std::mem::replace(&mut self.doc, Document::placeholder()));
                } else {
                    w.doc = Some(s.other_doc.take()?);
                }
                c.runtime.enter(w);
                let r = if live {
                    // Nothing else: a live client's "other side" is a machine
                    // somewhere else, not a document in this process.
                    f(&c.runtime, None, &mut s.map)
                } else {
                    f(&c.runtime, Some(&self.doc), &mut s.map)
                };
                let mut w = c.runtime.leave();
                if live {
                    self.doc = w.doc.take().expect("the live client's document returned");
                } else {
                    s.other_doc = w.doc.take();
                }
                let out = std::mem::take(&mut w.output);
                c.world = Some(w);
                (r, out)
            }
        };
        let tag = side.label();
        // Run has only a server, and Studio still marks its lines Server
        // (the green bar).
        let in_session = self.play.is_some();
        for (level, text) in output {
            if in_session {
                self.push_log(level, format!("[{tag}] {text}"));
            } else {
                self.push_log(level, text);
            }
        }
        Some(result)
    }

    fn server_world(&mut self) -> Option<&mut World> {
        self.play.as_mut()?.server.as_mut()?.world.as_mut()
    }

    fn client_world(&mut self) -> Option<&mut World> {
        self.play.as_mut()?.client.as_mut()?.world.as_mut()
    }

    fn record(&mut self, op: RepOp) {
        if let Some(w) = self.server_world() {
            w.record(op);
        }
    }

    pub fn start_play(&mut self, mode: RunMode, host: &mut dyn GameHost, clear_output: bool, live_ids: Option<(u64, u64)>) {
        if self.play.is_some() {
            return;
        }
        self.weld_pending.clear();
        self.edit_audio.stop_playback();
        {
            let mut sh = rustudio_engine::gui::share();
            sh.core_menu_open = false;
            sh.selection_visible = false;
            sh.ui_nav_toggle_disabled = false;
            sh.fullscreen_req = None;
            sh.microprofiler_req = None;
            sh.saved_quality = None;
            // A menu request from the last session's TopBar is not this one's
            // (players_chat_ui.luau `request_menu`).
            sh.menu_req = false;
        }
        rustudio_core::load_trace::mark("play: start asked");
        // A play-testing teleport plays its destination instead of the edit
        // document, and its player arrives with the teleport's data.
        let teleport = self.teleport_to.take();
        rustudio_engine::play_teleport::clear_request();
        rustudio_engine::play_teleport::set_in_flight(false);
        // A teleport's destination plays with its own ids (not a Team Create
        // session's); the first Play records where the session began.
        let live_ids = match &teleport {
            Some(t) => Some((t.universe_id, t.place_id)),
            None => {
                self.play_origin = live_ids;
                live_ids
            }
        };
        // rustudio's per-session physics options (solver, spin guard, client
        // link): RUSTUDIO_* env, else the saved option, read once per Play.
        let solver = rustudio_core::rustudio_settings::latch_for_play();
        // Studio Settings > Output > Clear Output On Start, for runs a person
        // drives (harness logs and --log keep everything).
        if clear_output {
            self.log.clear();
            self.log_cleared = true;
            self.log_drained = 0;
        }
        // The local player is the signed-in account (identity and avatar),
        // as in Studio: a session check still running at Play is waited for.
        if mode == RunMode::Play {
            // Wait for the signed-in user's avatar before scripts start, even
            // when CharacterAutoLoads is false: scripts commonly call
            // Players:GetHumanoidDescriptionFromUserId in PlayerAdded for lobby
            // or class-preview rigs.
            for (level, text) in self.account.settle_for_play(std::time::Duration::from_secs(20), true) {
                self.push_log(level, text);
            }
        }
        // Play Solo is the only mode with *two* sides. A live client has one,
        // and it is the client: the server is a machine somewhere else.
        let two = mode == RunMode::Play;
        let network_client = mode == RunMode::Client;
        // From before any script runs until the session ends: no local files
        // as place content (assets::place_content_allowed).
        let scripts_running = rustudio_core::assets::ScriptsRunning::new();
        // A published place's Play uses its real cloud data, as Studio's
        // does, unless Data in Play says otherwise (domains::data::local_mode_for).
        let universe = live_ids
            .map(|(u, _)| u)
            .or_else(|| self.doc.cloud.as_ref().map(|o| o.universe_id))
            .unwrap_or(0);
        rustudio_engine::runtime::domains::data::PLAY_UNIVERSE
            .store(universe, std::sync::atomic::Ordering::Relaxed);
        if universe != 0 {
            if rustudio_engine::runtime::domains::data::local_mode_for(universe) {
                self.push_log(
                    rustudio_core::log::Level::Warn,
                    "DataStores, MemoryStores and Messaging stay in memory for this Play (Studio Settings > rustudio > Data in Play is \"In memory only\")".to_string(),
                );
            } else {
                self.info(format!(
                    "DataStores, MemoryStores and Messaging use universe {universe}'s real data, as in Studio (writes need the game's \"Enable Studio Access to API Services\")"
                ));
            }
        }
        let play_doc = teleport.as_ref().map_or(&self.doc, |destination| &destination.doc);
        let signal_mode = SignalMode::of(play_doc);
        // The player's arrival (Player:GetJoinData) rides in each side's own
        // World: a process-wide one would be reset by any other session
        // starting meanwhile (the tests run Play sessions side by side).
        let arrival = teleport.as_ref().map(|t| t.arrival.clone());
        // A network client starts no server at all: no server DataModel, no
        // server `Script`s, no locally spawned character. `server` is `None`
        // and every `with_side(Side::Server, ..)` is a no-op, which is exactly
        // what "there is no server here" has to mean.
        let mut server = if network_client {
            None
        } else {
            match new_side(mode, Side::Server, two, signal_mode) {
                Ok(s) => Some(s),
                Err(e) => {
                    self.error(format!("Could not start the Luau runtime: {e}"));
                    return;
                }
            }
        };
        if let Some(w) = server.as_mut().and_then(|v| v.world.as_mut()) {
            w.teleport_arrival = arrival.clone();
        }
        let client = if two || network_client {
            match new_side(mode, Side::Client, true, signal_mode) {
                Ok(mut c) => {
                    if let Some(w) = c.world.as_mut() {
                        w.teleport_arrival = arrival.clone();
                    }
                    Some(c)
                }
                Err(e) => {
                    self.error(format!("Could not start the client runtime: {e}"));
                    return;
                }
            }
        } else {
            None
        };
        rustudio_core::load_trace::mark("play: runtimes made");
        // (the destination stands in for the edit document until the
        // session's copy is made; the edit document is what Stop brings back)
        let mut edit_doc = teleport.map(|t| std::mem::replace(&mut self.doc, t.doc));
        let label = match mode {
            RunMode::Play => "Play",
            RunMode::Client => "Live",
            _ => "Run",
        };
        let title = self.doc.title.clone();
        // A play worker's document is a copy made for this session already
        // (start_play_threaded): it becomes the server DataModel as it is.
        // Copying it again held a fourth copy of the place for the whole
        // session and took as long as the first (a million-instance place:
        // ~1 GB and ~6 s more, and the session's start ran out of memory).
        // A live client's DataModel *is* the replicated place: the document the
        // join's deltas have been building since the first packet. It is not a
        // copy of a local server, because there is no local server — the
        // instance that owns this place is somewhere else, and the only thing
        // this side knows about it is what arrived on the wire. Cloning the edit
        // DataModel here is how a live session ended up running a local copy of
        // a world that does not exist.
        //
        // **A live client's world stays in `self.doc`.** It used to be *moved*
        // into `server_doc` here (the same take a Play Solo session makes), and
        // then — because a live session has no second document to swap back —
        // dropped when the function returned: `self.doc` was left as
        // `Document::placeholder()`, CoreGui was installed into that empty
        // document, and the 9,200 replicated instances were gone. The phone's
        // logcat is exactly that: `join: the world is here (9200 instances)` →
        // `DataModel 53359 instances; 0 meshes, 0 draw calls`, forever. The live
        // world is edited **in place** — one document, on the thread the join
        // writes to (see `start_play_threaded`'s note) — so `server_doc` is
        // `None` here and every block below that touches the "server" copy is
        // skipped by its own `network_client` guard.
        let take = !network_client
            && (std::mem::take(&mut self.doc_is_play_copy) && edit_doc.is_none());
        let mut server_doc = if network_client {
            None
        } else if take {
            let mut d = std::mem::replace(&mut self.doc, Document::placeholder());
            d.title = format!("{title} ({label}: Server)");
            Some(d)
        } else {
            Some(self.doc.clone_for_play(format!("{title} ({label}: Server)")))
        };
        // Roblox's default PlayerModule, PlayerScriptsLoader and
        // RbxCharacterSounds join StarterPlayerScripts, as Studio does.
        // Every Roblox DataModel has these services, even when the file
        // doesn't list them (a place saved with only a Workspace).
        // Workspace (with Terrain and a CurrentCamera) and the other services
        // exist before any script runs, as in every Roblox DataModel.
        //
        // A live client's services are its own document's (the replicated one):
        // `ensure_services` is a no-op on it — the server sent every service the
        // place has — so it is not asked. The `server_doc` blocks below all run
        // only when there is a server copy to run them on.
        if let Some(doc) = server_doc.as_mut() {
            doc.ensure_services();
        }
        // Players starts empty, as in Studio's Play: a live Team Create
        // DataModel holds the collaborators' Player objects (a live Place A session:
        // Players.testuser1), and copied along they were a phantom first
        // player that Place A's match spawned and placed instead of the real one.
        //
        // **A live client keeps them.** This is Play's rule for a place opened
        // from a file: the collaborators' Player objects in a Team Create place
        // are not players of *this* session. But a joined game's `Players` holds
        // the real ones, the server's, including ours — destroying them left a
        // client with no LocalPlayer to name and no `Player.Character` to bind.
        if let Some(doc) = server_doc.as_mut() {
            if let Some(players) = doc.find_child(doc.dom.root_ref(), "Players") {
                let stale: Vec<_> = doc
                    .dom
                    .get_by_ref(players)
                    .map(|i| i.children().to_vec())
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|c| doc.dom.get_by_ref(*c).is_some_and(|i| i.class == "Player"))
                    .collect();
                for c in stale {
                    doc.dom.destroy(c);
                }
            }
        }
        // A place opened from Roblox plays with its real ids, as in Studio
        // (an unpublished one keeps 0: runtime_ext's DataModel defaults).
        let server_cloud = server_doc.as_ref().and_then(|d| d.cloud.clone());
        if let (Some(o), Some(doc)) = (server_cloud, server_doc.as_mut()) {
            let root = doc.dom.root_ref();
            if let Some(i) = doc.dom.get_by_ref_mut(root) {
                use rbx_dom_weak::{types::Enum, ustr};
                i.properties.insert(ustr("PlaceId"), Variant::Int64(o.place_id as i64));
                i.properties.insert(ustr("GameId"), Variant::Int64(o.universe_id as i64));
                i.properties.insert(ustr("CreatorId"), Variant::Int64(o.creator_id as i64));
                i.properties.insert(
                    ustr("CreatorType"),
                    Variant::Enum(Enum::from_u32(o.creator_type.enum_value())),
                );
                i.properties.insert(ustr("PlaceVersion"), Variant::Int32(o.version as i32));
            }
        }
        // Direct live joins have no REST CloudOrigin. Their session still
        // supplies the published identity required by game initialization.
        if let Some((universe, place)) = live_ids {
            // The session's DataModel: the server copy in Play Solo (it becomes
            // `self.doc` a few lines down), and the replicated document itself
            // in a live session, where there is only one.
            let doc = if let Some(doc) = server_doc.as_mut() {
                doc
            } else {
                &mut self.doc
            };
            let root = doc.dom.root_ref();
            if let Some(i) = doc.dom.get_by_ref_mut(root) {
                i.properties.insert(ustr("PlaceId"), Variant::Int64(place as i64));
                i.properties.insert(ustr("GameId"), Variant::Int64(universe as i64));
            }
        }
        rustudio_core::load_trace::mark("play: server DataModel copied");
        let defaults = if two {
            let doc = server_doc.as_mut().expect("Play Solo has a server DataModel");
            match rustudio_core::default_scripts::insert_player_scripts(doc) {
                Ok(added) => added,
                Err(error) => {
                    self.error(format!("Could not load Studio PlayerModule for Play: {error}"));
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        // Tools saved in an NPC's hand: gripped as the session's DataModel loads (Handle
        // CanCollide false, tool_grip.rs), before the client's copy is made from it.
        if let Some(doc) = server_doc.as_mut() {
            rustudio_engine::tool_grip::grip_at_load(doc);
        }
        // Ensure RobloxReplicatedStorage + version RemoteFunctions exist before
        // initial_client so SettingsHub's GetServerVersionBlocking() maps 1:1.
        // A **live client** needs them too, and it has no `client_doc` to put
        // them in: SettingsHub asks this DataModel for the server's version
        // when CoreGui starts, and with no `RobloxReplicatedStorage` the
        // Settings module fails to load and the Esc menu never appears.
        // The document they go into is the one CoreGui binds to: the client copy
        // in Play Solo, and in a live session the replicated document itself
        // (`self.doc`) — there is no server copy there to speak of.
        if (two || network_client) && rustudio_core::rustudio_settings::core_scripts() {
            let doc = if let Some(doc) = server_doc.as_mut() {
                doc
            } else {
                &mut self.doc
            };
            let root = doc.dom.root_ref();
            let rrs = doc
                .find_child(root, "RobloxReplicatedStorage")
                .unwrap_or_else(|| {
                    doc.dom
                        .insert(root, InstanceBuilder::new("RobloxReplicatedStorage").with_name("RobloxReplicatedStorage"))
                });
            for rf_name in ["GetServerVersion", "GetServerChannel"] {
                if doc.find_child(rrs, rf_name).is_none() {
                    doc.dom
                        .insert(rrs, InstanceBuilder::new("RemoteFunction").with_name(rf_name));
                }
            }
        }
        // A live client's DataModel is the one it already has (`self.doc`,
        // moved into `server_doc` above): there is no local server to replicate
        // *from*, so there is no second document and no `RepMap` — the server's
        // own `Ref`s mean what the wire says they mean.
        let (mut client_doc, map) = if two {
            let server_doc = server_doc.as_ref().expect("Play Solo has a server DataModel");
            let (c, m) = replicate::initial_client(
                server_doc,
                format!("{title} ({label}: Client)"),
            );
            (Some(c), m)
        } else {
            (None, RepMap::default())
        };
        rustudio_core::load_trace::mark("play: client DataModel replicated");
        // Live sessions use the verified Player InExperience patch; Play Solo
        // continues using Studio's DataModelPatch. The live join prepares the
        // Player patch on a worker before reaching this point.
        let live_client = network_client && !two;
        let mut core_scripts = if live_client {
            if rustudio_core::rustudio_settings::core_scripts() {
                let lines = install_client_core(&mut self.doc, true);
                match &lines {
                    Ok((got, line)) => self.info(format!(
                        "Live: CoreGui installed into the replicated place ({} CoreScript(s), {} module(s)): {}",
                        got.scripts.len(), got.modules.len(), line
                    )),
                    Err(why) => self.warn(format!("Live: CoreScripts could not be installed: {why}")),
                }
                Some(lines)
            } else {
                self.info("Live: CoreScripts disabled by settings; using native fallback UI");
                None
            }
        } else if client_doc.is_some() {
            let cdoc = client_doc.as_mut().expect("just asked");
            if rustudio_core::rustudio_settings::core_scripts()
                && (rustudio_core::core_scripts::patch_path().is_some()
                    || rustudio_core::rustudio_settings::core_scripts_forced())
            {
                Some(install_client_core(cdoc, false))
            } else {
                None
            }
        } else {
            None
        };
        let saved_sel = if network_client {
            // A live client's `self.doc` *is* `server_doc` (the replicated
            // place, moved out of it above), so there is no edit place to
            // restore: Stop ends the session instead of returning to one.
            Vec::new()
        } else {
            std::mem::take(&mut edit_doc.as_mut().unwrap_or(&mut self.doc).selection)
        };
        let saved_doc = if let Some(server_doc) = server_doc {
            let previous = std::mem::replace(&mut self.doc, server_doc);
            edit_doc.take().unwrap_or(previous)
        } else {
            // **The replicated world stays exactly where it is.** It was never
            // taken out of `self.doc` (see the top of this function), CoreGui was
            // installed into it in place, and a live session hands the editor
            // nothing back on Stop — it is not an edit document, it is somebody
            // else's place. The old code moved `server_doc` back here; with the
            // world left in `self.doc` that would now be moving a placeholder
            // over the world, which is the same void by another route.
            Document::empty()
        };
        let mut physics = Physics::new(&mut self.doc);
        rustudio_core::load_trace::mark("play: physics built");
        self.info(format!("Physics solver: {}", solver.name()));
        // One collision-group table for the session: the server's scripts
        // set it, the client's queries and the physics read it.
        let mut client = client;
        let groups = rustudio_core::collision_groups::shared();
        if let Ok(mut g) = groups.lock() {
            g.sync_from_document(&self.doc);
        }
        for w in [
            server.as_mut().and_then(|s| s.world.as_mut()),
            client.as_mut().and_then(|c| c.world.as_mut()),
        ]
            .into_iter()
            .flatten()
        {
            w.groups = groups.clone();
            w.avatar = self.account.avatar().cloned();
            // The session's first replication phase runs before
            // finish_client_phase can set this: a client World that thinks
            // it is fixed-step drains the whole join/streaming backlog
            // unbudgeted in one frame (a multi-second Play freeze).
            w.realtime = self.fixed_dt.is_none();
        }
        physics.groups = groups;
        physics.sync_collision_groups(&self.doc);
        if network_client {
            // **A live client runs the physics it owns, and only that.** Never
            // "nothing" and never "everything": Roblox's network ownership says
            // the server simulates the place and replicates poses, the client
            // simulates what the server handed it — its character, an assembly
            // granted with `SetNetworkOwner(player)` — plus any part its own
            // scripts made, which no one else has. Everything else (a
            // server-owned root, or one owned by another player) arrives as
            // replication and is only drawn. Skipping *all* of it froze the
            // client's own parts; simulating all of it made the server's map
            // fall out from under itself and `unparent_fallen_parts` delete it.
            physics.drive_by_ownership(&mut self.doc);
        }
        self.play = Some(PlaySession {
            _scripts_running: Some(scripts_running),
            server,
            client,
            // Play Solo's client document is the second side's; a live client
            // has one document and it is `self.doc`.
            other_doc: client_doc,
            live_core: None,
            live_bound: false,
            map,
            physics: PlayPhysics(Some(Box::new(physics))),
            gamepads: if two { crate::gamepad::Gamepads::new() } else { Default::default() },
            ..PlaySession::new(mode, saved_doc, self.cam.clone(), saved_sel)
        });
        self.add_chat_stub();
        // The menu's settings from earlier playtests (volume, camera
        // sensitivity, inverted): onto the mixer now, and onto the client's
        // UserGameSettings on its first tick.
        rustudio_engine::runtime::domains::services::set_keep_game_settings(self.keep_game_settings);
        if self.keep_game_settings {
            let saved = rustudio_core::game_settings::load();
            if let Some(v) = saved.volume {
                rustudio_engine::audio::set_master_global(v);
            }
            if let Some(s) = self.play.as_mut() {
                s.game.menu.lua.extend(saved.client_lua());
            }
        }
        if !defaults.is_empty() {
            self.info(format!(
                "Default player scripts from Studio: {}",
                defaults.join(", ")
            ));
        }
        self.scene = rustudio_render::scene::Scene::default();
        host.document_changed(&self.doc);
        self.info(match mode {
            RunMode::Play => "▶ Play: a server and a client are running; WASD + Space to move, Shift+F5 to stop",
            RunMode::Run => "▶ Run: server scripts and physics running (no client, no character), Shift+F5 to stop",
            RunMode::Client => "▶ Live: the server's world, its character; WASD + Space to move, Shift+F5 to leave",
            RunMode::Edit => "",
        });

        let bind = |rt: &Runtime, _: Option<&Document>, _: &mut RepMap| {
            if let Err(e) = rt.bind_globals() {
                if let Some(mut w) = rt.world_mut() {
                    w.output
                        .push((Level::Error, rustudio_engine::runtime::describe_error(&e)));
                }
            }
        };
        self.with_side(Side::Server, bind);
        if two || network_client {
            self.with_side(Side::Client, bind);
        }
        // **A live client is not loaded yet.** `DataModel:IsLoaded()` and
        // `DataModel.Loaded` were a constant `true`, so a join's own loading
        // screen (CoreScripts' `LoadingScript`, or a place's own) dismissed
        // itself on the first frame and `game.Loaded:Wait()` returned over a
        // world that was still arriving. Play Solo and the edit DataModel are
        // complete the moment they exist, and stay loaded.
        if network_client {
            // The World is stored on the side between calls, not in Lua app
            // data. Enter it before setting the loading state, just as when
            // finishing loading and firing Loaded.
            self.with_live_client(|rt| rt.begin_loading());
        }
        rustudio_core::load_trace::mark("play: globals bound");
        // Studio plugins belong to Play Solo's DataModels, not to a live
        // Roblox client. Loading editor plugins in a joined game runs unrelated
        // plugin code and can introduce its UI into the player's CoreGui.
        if !network_client {
            self.with_side(Side::Server, |rt, _, _| host.load_plugins(rt));
            if two {
                self.with_side(Side::Client, |rt, _, _| host.load_plugins(rt));
            }
        }
        self.with_side(Side::Server, |rt, _, _| rt.warm_queries());
        rustudio_core::load_trace::mark("play: server queries warmed");
        // Server scripts start first, as on a real server; the player joins
        // after (so Players:GetPlayers() is empty when they start).
        let server_scripts = self.server_scripts(None);
        self.with_side(Side::Server, |rt, _, _| {
            for r in server_scripts {
                rt.start_collected(r);
            }
            rt.dispatch();
        });
        rustudio_core::load_trace::mark("play: server scripts started");
        if two {
            // A client only ever joins a server that has been running: for
            // seconds on a live server, for the frames a Studio Play join
            // takes. The server's first frames' resumptions — a module's
            // `spawn(function() ... end)` at require time, a `task.wait()`
            // before the setup, a Heartbeat:Wait() — have run before the
            // join snapshot is taken, so what they build is in it.
            // (Forsaken's ServerStarter makes workspace.Players / Map / Misc
            // and moves the Lobby into Map inside a spawn(); joined at once,
            // the client's StarterPlayerScripts indexed workspace.Map.Lobby
            // before it existed — "Map is not a valid member of Workspace".)
            self.server_head_start();
            self.create_player();
            if self.play.as_ref().is_some_and(|s| s.map.streaming()) {
                let (position, _) = self.character_spawn_point();
                if let Some(s) = &mut self.play {
                    s.map.set_streaming_spawn(position);
                }
            }
            let player = self
                .play
                .as_ref()
                .map(|p| p.player)
                .unwrap_or_else(Ref::none);
            // Tool scripts run from the player's Backpack, and legacy
            // Scripts from its PlayerGui too (Place B Newer's StarterGui
            // "version" label: Studio shows "server version: 0").
            let backpack: Vec<Ref> = ["Backpack", "PlayerGui"]
                .iter()
                .filter_map(|c| self.doc.find_child(player, c))
                .flat_map(|f| self.server_scripts(Some(f)))
                .collect();
            // Establish the client's Player and its containers in the join
            // snapshot. Server PlayerAdded writes arrive through the next
            // replication phase, after the client starts PlayerScripts.
            self.replicate_now();
            let players = self.doc.find_child(self.doc.dom.root_ref(), "Players");
            let joined = self.doc.dom.descendants_of(player).map(|i| i.referent()).collect();
            self.with_side(Side::Server, |rt, _, _| {
                if let Some(p) = players {
                    rt.fire(p, "PlayerAdded", vec![rt.inst(player)]);
                    rt.notify_parent(player, Ref::none(), p, joined);
                }
                for r in backpack {
                    rt.start_collected(r);
                }
                rt.dispatch();
            });
            rustudio_core::load_trace::mark("play: player added");
            self.with_side(Side::Client, |rt, _, _| rt.warm_queries());
            rustudio_core::load_trace::mark("play: client queries warmed");
            self.setup_client_player(core_scripts.take());
            // Client CoreScripts startup ran synchronously after server scripts
            // started (still at s.time == 0, before frame 1). Re-anchor server
            // timer wall clocks so server waits do not burst-fire on frame 1.
            self.with_side(Side::Server, |rt, _, _| rt.reset_timer_walls());
            rustudio_core::load_trace::mark("play: client player set up");
            // Players.CharacterAutoLoads false: no character until a script
            // calls Player:LoadCharacter (the client's camera is the scripts').
            if self.character_auto_loads() {
                // Local Studio Play measured six to seven server Heartbeats
                // between PlayerAdded and the first CharacterAdded. Give the
                // bootstrap scripts and the join replica those frames before
                // cloning the character and firing the first PlayerGui scripts.
                if let Some(s) = self.play.as_mut() {
                    s.initial_spawn_frames = Some(6);
                }
            } else {
                self.info("No character: Players.CharacterAutoLoads is false (a script's Player:LoadCharacter spawns one)");
            }
            // Studio shows the client's view while playing.
            if self.play_shows_client {
                self.show_play_side(Side::Client, host);
            }
        }
        if network_client {
            // A live client's DataModel is `self.doc`, so the client half of a
            // Play session — the Player and its PlayerScripts — is set up here
            // rather than in the Play Solo block above, and no server half runs
            // at all. There is no `create_player`, no head start and no local
            // character: the character is the server's, and it arrives through
            // the deltas like everything else.
            self.with_side(Side::Client, |rt, _, _| rt.warm_queries());
            // Kept on the session whether or not the Player has arrived: the
            // join's own Player is later than Play (the log: `start_play` at 62
            // instances, `Players 546` twenty seconds on), and CoreScripts
            // handed to a `setup_live_client_player` that could not bind were
            // dropped on the floor — the reason a joined game never started
            // Roblox's own PlayerModule. `live_client_tick` starts them on the
            // first frame that has a LocalPlayer.
            if let Some(s) = self.play.as_mut() {
                s.live_core = core_scripts.take();
            }
            self.setup_live_client_player(core_scripts.take());
            // Animators can arrive in the initial snapshot before a client
            // runtime exists; replay those slots once after player binding.
            self.with_live_client(|rt| rustudio_engine::anim_replicate::sync_live_initial(&rt.lua));
            rustudio_core::load_trace::mark("play: live client player set up");
            if self.play_shows_client {
                self.show_play_side(Side::Client, host);
            }
            self.info(
                "Live: the server's world and its character; no local server is running",
            );
        }
        self.start_autoplay_sounds();
        rustudio_core::load_trace::mark("play: DataModels running");
    }

    /// The server frames that run before the player joins (`start_play`):
    /// their Heartbeat and the resumptions due at each (legacy spawn /
    /// wait, task.wait, a Heartbeat:Wait()), no physics — the time a join
    /// takes, in server frames.
    fn server_head_start(&mut self) {
        const FRAMES: u32 = 6;
        let dt = 1.0 / 60.0;
        let root = self.doc.dom.root_ref();
        let run_service = self.doc.find_child(root, "RunService");
        self.with_side(Side::Server, |rt, _, _| {
            for _ in 0..FRAMES {
                if let Some(rs) = run_service {
                    rt.fire(rs, "PostSimulation", vec![Value::Number(dt)]);
                    rt.fire(rs, "Heartbeat", vec![Value::Number(dt)]);
                }
                rt.step(dt);
            }
        });
        rustudio_core::load_trace::mark("play: server head start");
    }

    /// Player.CharacterRemoving (on both sides) just before the old character
    /// goes, as Roblox does on respawn and LoadCharacter.
    fn fire_character_removing(&mut self, model: Ref) {
        self.fire_character_removing_on(model, true, true);
    }

    /// `fire_character_removing` on the sides asked for (a script's
    /// Player.Character write fired the server's itself).
    fn fire_character_removing_on(&mut self, model: Ref, server: bool, client: bool) {
        let Some((player, cplayer, cmodel)) = self.play.as_ref().map(|s| {
            (
                s.player,
                s.map.s2c.get(&s.player).copied(),
                s.map.s2c.get(&model).copied(),
            )
        }) else {
            return;
        };
        let cplayer = cplayer.filter(|_| client);
        if player.is_some() && server {
            self.with_side(Side::Server, |rt, _, _| {
                rt.fire(player, "CharacterRemoving", vec![rt.inst(model)]);
                rt.dispatch();
            });
        }
        if let (Some(cp), Some(cm)) = (cplayer, cmodel) {
            self.with_side(Side::Client, |rt, _, _| {
                rt.fire(cp, "CharacterRemoving", vec![rt.inst(cm)]);
                rt.dispatch();
            });
        }
    }

    /// The local player leaves the server, as in Roblox: CharacterRemoving
    /// and the character goes, PlayerRemoving(player, reason), then the
    /// Player leaves Players. (A kick; Stop, where Studio closes the client.)
    pub(crate) fn player_leaves(&mut self, reason: &str) {
        let Some(player) = self.play.as_ref().map(|s| s.player).filter(|p| p.is_some()) else {
            return;
        };
        let model = self.play.as_ref().and_then(|s| s.character.as_ref()).map(|c| c.model);
        if let Some(m) = model {
            self.fire_character_removing(m);
        }
        let players = self.doc.find_child(self.doc.dom.root_ref(), "Players");
        self.with_side(Side::Server, |rt, _, _| {
            if let Some(ps) = players {
                let reason = rt
                    .lua
                    .load(format!("return Enum.PlayerExitReason.{reason}"))
                    .eval::<Value>()
                    .unwrap_or(Value::Nil);
                rt.fire(ps, "PlayerRemoving", vec![rt.inst(player), reason]);
                rt.dispatch();
            }
            let leave = rt
                .lua
                .load("return function(p) local c = p.Character if c then p.Character = nil c:Destroy() end p.Parent = nil end")
                .set_name("=rustudio.player_leaves")
                .eval::<mlua::Function>();
            if let Ok(f) = leave {
                let left = rustudio_engine::runtime::security::with_main_identity(
                    &rt.lua,
                    rustudio_engine::runtime::security::CORE,
                    || f.call::<()>(rt.inst(player)),
                );
                if let Err(e) = left {
                    rt.report_error(&e);
                }
                rt.dispatch();
            }
        });
        // The session stops driving the character it no longer has.
        if let Some(s) = self.play.as_mut() {
            s.character = None;
        }
    }

    /// Players.PlayerRemoving when Play stops (the player leaves the server),
    /// with one dispatch so handlers run before the session goes.
    fn fire_player_removing(&mut self) {
        let Some((players, player, cplayers, cplayer)) = self.play.as_ref().map(|s| {
            let root = self.doc.dom.root_ref();
            let players = self.doc.find_child(root, "Players");
            (
                players,
                s.player,
                players.and_then(|p| s.map.s2c.get(&p).copied()),
                s.map.s2c.get(&s.player).copied(),
            )
        }) else {
            return;
        };
        if let Some(ps) = players.filter(|_| player.is_some()) {
            self.with_side(Side::Server, |rt, _, _| {
                rt.fire(ps, "PlayerRemoving", vec![rt.inst(player)]);
                rt.dispatch();
            });
        }
        if let (Some(ps), Some(p)) = (cplayers, cplayer) {
            self.with_side(Side::Client, |rt, _, _| {
                rt.fire(ps, "PlayerRemoving", vec![rt.inst(p)]);
                rt.dispatch();
            });
        }
    }

/// Roblox's shutdown deadline: BindToClose callbacks get this long before
    /// the server stops anyway (OnCloseTimeoutInSeconds' default).
    pub const CLOSE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

    /// Whether Stop has begun closing the session (and is waiting on it).
    pub fn is_closing(&self) -> bool {
        self.play.as_ref().is_some_and(|s| s.closing.is_some())
    }

    /// Whether a begun close has finished and the session can end.
    pub fn close_finished(&self) -> bool {
        self.play.as_ref().is_some_and(|s| s.closing.is_some() && s.close_done)
    }

    /// Begins Studio's Stop: the client leaves (PlayerRemoving, the client's
    /// scripts stop), then the server's game:BindToClose callbacks run while
    /// the session keeps stepping. `close_finished` says when it's over;
    /// `stop_play_now` then ends the session. Runs where the runtimes are
    /// (the gameplay worker in threaded Play).
    pub fn begin_close(&mut self, host: &mut dyn GameHost) {
        let _ = host;
        if self.play.as_ref().is_none_or(|s| s.closing.is_some()) {
            return;
        }
        if self.play.is_some() {
            self.wait_for_play_physics();
        }
        // (with_side wants the server's DataModel in front; the session
        // keeps stepping after this, so put the shown one back.)
        self.server_front();
        // Studio closes the client first: the player leaves the server.
        self.player_leaves("Unknown");
        self.with_side(Side::Server, |rt, _, _| {
            if let Err(e) = rustudio_engine::runtime::begin_close(&rt.lua, CLOSE_REASON) {
                rt.report_error(&e);
            }
            rt.dispatch();
        });
        self.shown_front();
        if let Some(s) = self.play.as_mut() {
            s.closing = Some(std::time::Instant::now());
        }
        self.update_close_state();
        if !self.close_finished() {
            self.info("Stopping: the server is running its BindToClose callbacks (Stop again to end now)");
        }
    }

    /// After a step while closing: done once no BindToClose callback is
    /// still running, or at the shutdown deadline.
    pub(crate) fn update_close_state(&mut self) {
        let Some(since) = self.play.as_ref().filter(|s| !s.close_done).and_then(|s| s.closing) else {
            return;
        };
        let pending = self
            .with_play_side(Side::Server, |rt, _, _| rustudio_engine::runtime::close_pending(&rt.lua))
            .unwrap_or(false);
        let late = since.elapsed() >= Self::CLOSE_DEADLINE;
        if pending && late {
            self.warn("Cancelling remaining scheduled operations due to shutdown deadline being reached");
        }
        if !pending || late {
            if let Some(s) = self.play.as_mut() {
                s.close_done = true;
            }
        }
    }

    pub fn stop_play(&mut self, host: &mut dyn GameHost) {
        self.stop_play_now(host)
    }

    /// Stop as Studio's Stop button: begins the close (see begin_close); a
    /// Stop while closing ends the session now.
    pub fn request_stop(&mut self, host: &mut dyn GameHost) {
        if !self.is_playing() {
            return;
        }
        if self.is_closing() || self.teleport_to.is_some() || self.fixed_dt.is_some() {
            return self.stop_play_now(host);
        }
        if self.play_thread.is_some() {
            self.begin_close_worker();
            if let Some(s) = self.play.as_mut() {
                s.closing = Some(std::time::Instant::now());
            }
        } else {
            self.begin_close(host);
        }
    }

    /// Ends the session at once (a forced Stop, a finished close, teleports,
    /// self-tests): scripts' threads end with it.
    pub fn stop_play_now(&mut self, host: &mut dyn GameHost) {
        // (a teleport ends this session to start the destination's)
        let teleporting = self.teleport_to.is_some() || std::mem::take(&mut self.quiet_stop);
        if teleporting {
            self.quiet_stop = true;
        }
        self.stop_play_worker();
        self.quiet_stop = false;
        // A TextBox focused in Play (the chat bar) doesn't keep the
        // editor's keyboard after the session ends.
        self.gui.drop_focus();
        // A game's orthographic camera ends with the session.
        self.cam.ortho = None;
        self.cam.stretch = 1.0;
        if self.play.is_some() {
            self.wait_for_play_physics();
            if let Some(s) = self.play.as_mut() {
                s.pending_frame = None;
                s.server_phase = None;
            }
            self.server_front();
            // (A close already told the server the player left.)
            if self.play.as_ref().is_some_and(|s| s.closing.is_none()) {
                self.fire_player_removing();
            }
            // The Play DataModels' plugin copies unload with them, the
            // client's first (measured in Studio: PlayClient, then PlayServer).
            self.with_side(Side::Client, |rt, _, _| host.unload_plugins(rt));
            self.with_side(Side::Server, |rt, _, _| host.unload_plugins(rt));
        }
        rustudio_core::telemetry::flush();
        self.stop_all_sounds();
        {
            let mut sh = rustudio_engine::gui::share();
            sh.core_menu_open = false;
            sh.selection_visible = false;
            sh.ui_nav_toggle_disabled = false;
            sh.fullscreen_req = None;
            sh.microprofiler_req = None;
            sh.saved_quality = None;
            // A menu request from the last session's TopBar is not this one's
            // (players_chat_ui.luau `request_menu`).
            sh.menu_req = false;
        }
        self.cam.basis = None;
        let Some(mut s) = self.play.take() else {
            return;
        };
        // A live client has no edit place to go back to: its document *is* the
        // joined world, and the placeholder the worker path kept is an empty
        // DataModel that would wipe the editor. Leaving it is the honest
        // outcome — the session ends, the world stays on screen, nothing is
        // restored that was never saved.
        if let Some(d) = s.saved_doc.take() {
            if !(s.mode == RunMode::Client && d.dom.len() <= 1) {
                self.doc = d;
            }
        }
        self.edit_audio.stop_playback();
        self.doc.discard_marks_for(doc::Reader::EditAudio);
        if self.client_mode.is_live_client() {
            // Phase A: the live player has no edit DataModel/camera to
            // restore; that state belongs to StudioLocal only.
            self.doc.selection = Vec::new();
        } else {
            self.doc.selection = s.saved_sel.clone();
            self.cam = s.saved_cam.clone();
        }
        self.scene = rustudio_render::scene::Scene::default();
        host.document_changed(&self.doc);
        if !teleporting {
            rustudio_engine::play_teleport::clear_request();
            rustudio_engine::play_teleport::set_in_flight(false);
        }
        if s.presentation.is_none() && !teleporting && !self.client_mode.is_live_client() {
            self.info(format!(
                "■ Stopped after {:.1} s; the edit DataModel is back as it was",
                s.time
            ));
        }
    }

    /// Server Scripts to start: under Workspace and ServerScriptService
    /// (Legacy / Server RunContext), or within `under` only.
    fn server_scripts(&self, under: Option<Ref>) -> Vec<Ref> {
        let d = &self.doc;
        let root = d.dom.root_ref();
        let roots: Vec<Ref> = match under {
            Some(u) => vec![u],
            None => ["Workspace", "ServerScriptService"]
                .iter()
                .filter_map(|s| d.find_child(root, s))
                .collect(),
        };
        let mut out = Vec::new();
        for s in &roots {
            // A live document is written by another thread every frame: an
            // instance this walk started from can be gone by the time it is
            // walked, and `descendants_of` panics on a ref that is not in the
            // DOM rather than returning nothing. (A phone log, 21:10:21, from a
            // streaming place whose region was rebuilt under the walk.)
            if d.dom.get_by_ref(*s).is_none() {
                continue;
            }
            for i in d.dom.descendants_of(*s) {
                let client = rustudio_render::scene::enum_u32(d.prop(i.referent(), "RunContext")) == Some(2);
                if i.class == "Script" && !client && script_enabled(d, i.referent()) {
                    out.push(i.referent());
                }
            }
        }
        // RunContext Server Scripts run wherever they are (Studio's own
        // StarterPlayer.PlayerModule.InputSetup; a game's in ReplicatedStorage),
        // but not as templates in a container that copies them to players.
        if under.is_none() {
            for name in ["ReplicatedStorage", "ReplicatedFirst", "StarterPlayer", "Lighting", "SoundService", "Teams", "Chat", "TextChatService", "Players"] {
                let Some(svc) = d.find_child(root, name) else { continue };
                if d.dom.get_by_ref(svc).is_none() {
                    continue;
                }
                for i in d.dom.descendants_of(svc) {
                    let r = i.referent();
                    if i.class != "Script" || rustudio_render::scene::enum_u32(d.prop(r, "RunContext")) != Some(1) || !script_enabled(d, r) {
                        continue;
                    }
                    let mut p = i.parent();
                    let mut template = false;
                    while let Some(a) = d.dom.get_by_ref(p) {
                        if matches!(a.class.as_str(), "StarterPlayerScripts" | "StarterCharacterScripts") {
                            template = true;
                            break;
                        }
                        p = a.parent();
                    }
                    if !template {
                        out.push(r);
                    }
                }
            }
        }
        out
    }

    /// The local player's name: the signed-in account's, as in Studio; offline
    /// Studio's "Player" when signed out.
    pub fn player_name(&self) -> String {
        self.account.names().map_or_else(|| mech::PLAYER_NAME.to_string(), |n| n.0)
    }

    fn player_display_name(&self) -> String {
        self.account.names().map_or_else(|| mech::PLAYER_NAME.to_string(), |n| n.1)
    }

    /// Creates Players.Player1 on the server with Backpack and PlayerGui
    /// filled from StarterPack / StarterGui (both replicate to the client).
    fn create_player(&mut self) {
        let root = self.doc.dom.root_ref();
        let players = match self.doc.find_child(root, "Players") {
            Some(p) => p,
            None => self
                .doc
                .dom
                .insert(root, InstanceBuilder::new("Players").with_name("Players")),
        };
        let player = self.doc.dom.insert(
            players,
            InstanceBuilder::new("Player")
                .with_name(self.player_name())
                .with_property("DisplayName", self.player_display_name())
                .with_property("UserId", self.account.user_id().unwrap_or(1) as i64),
        );
        // Signed in: the account's AccountAge, verified badge and membership,
        // as a signed-in Studio's Play gives its local player (players_chat).
        if let Some(uid) = self.account.user_id() {
            let id = rustudio_engine::runtime::domains::players_chat::account_identity(uid as i64, std::time::Duration::from_secs(5));
            if let (Some(id), Some(inst)) = (id, self.doc.dom.get_by_ref_mut(player)) {
                inst.properties.insert(ustr("AccountAge"), Variant::Int32(id.account_age));
                inst.properties.insert(ustr("HasVerifiedBadge"), Variant::Bool(id.verified));
                // Enum.MembershipType: None 0, Premium 4.
                inst.properties.insert(
                    ustr("MembershipType"),
                    Variant::Enum(rbx_dom_weak::types::Enum::from_u32(if id.premium { 4 } else { 0 })),
                );
                inst.properties.insert(ustr("CharacterAppearanceId"), Variant::Int64(uid as i64));
            }
        }
        // The Player takes StarterPlayer's camera and control settings (Roblox docs, StarterPlayer).
        if let Some(sp) = self.doc.find_child(root, "StarterPlayer") {
            for (from, to) in mech::STARTER_PLAYER_TO_PLAYER {
                if let Some(v) = self.doc.prop(sp, from) {
                    if let Some(inst) = self.doc.dom.get_by_ref_mut(player) {
                        inst.properties.insert(ustr(to), v);
                    }
                }
            }
        }
        let backpack = self.doc.dom.insert(
            player,
            InstanceBuilder::new("Backpack").with_name("Backpack"),
        );
        let gui = self.doc.dom.insert(
            player,
            InstanceBuilder::new("PlayerGui").with_name("PlayerGui"),
        );
        self.doc.dom.insert(player, InstanceBuilder::new("StarterGear"));
        // PlayerGui starts empty: StarterGui is copied in when a character
        // spawns (reset_player_gui), as on Roblox.
        let _ = gui;
        for (from, to) in [(self.doc.find_child(root, "StarterPack"), backpack)] {
            let Some(from) = from else { continue };
            for k in self
                .doc
                .dom
                .get_by_ref(from)
                .map(|i| i.children().to_vec())
                .unwrap_or_default()
            {
                let c = self.doc.dom.clone_within(k);
                self.doc.dom.transfer_within(c, to);
            }
        }
        // Teams: join the auto-assignable team with the fewest players.
        let team = self.doc.find_child(root, "Teams").and_then(|t| {
            let d = &self.doc;
            d.dom.get_by_ref(t).and_then(|i| {
                i.children().iter().copied().find(|c| {
                    d.class_of(*c).is_some_and(|k| k == "Team")
                        && !matches!(d.prop(*c, "AutoAssignable"), Some(Variant::Bool(false)))
                })
            })
        });
        if let Some(team) = team {
            let color = self.doc.prop(team, "TeamColor");
            if let Some(inst) = self.doc.dom.get_by_ref_mut(player) {
                inst.properties.insert(ustr("Team"), Variant::Ref(team));
                inst.properties
                    .insert(ustr("Neutral"), Variant::Bool(false));
                if let Some(c) = color {
                    inst.properties.insert(ustr("TeamColor"), c);
                }
            }
        }
        self.doc.mark_tree(player);
        if let Some(p) = self.play.as_mut() {
            p.player = player;
        }
        self.record(RepOp::Parent(player));
    }

    /// Bind a newly received local Humanoid even when its root CFrame is
    /// still streaming. This is a one-time lifecycle action, not a per-frame
    /// override: Scriptable and an unrelated spectator subject keep control
    /// -- except on this session's first character, which takes the default
    /// camera the way Studio Play's first spawn does. A joined place's
    /// loading script can leave the camera Scriptable, or pointed at a
    /// lobby part, before the server spawns us; without the handover the
    /// client stays in that pre-spawn view with the character bound but
    /// never seen (the phone report: world loaded, no body, spectator-like
    /// look-around).
    fn bind_live_camera_subject(&mut self, humanoid: Ref) {
        let Some(camera) = ensure_live_camera(&mut self.doc) else { return };
        let custom = rustudio_render::scene::enum_u32(self.doc.prop(camera, "CameraType"))
            == Some(mech::CAMERA_TYPE_CUSTOM);
        let first = self
            .play
            .as_ref()
            .is_some_and(|s| !s.live_camera_first_bound);
        if !first && !custom {
            return;
        }
        let previous = self.play.as_ref().and_then(|s| s.live_previous_humanoid);
        let subject = self.doc.prop(camera, "CameraSubject");
        let replace = first || match &subject {
            None => true,
            Some(Variant::Ref(r)) => r.is_none() || Some(*r) == previous,
            _ => false,
        };
        if subject == Some(Variant::Ref(humanoid)) && custom {
            // Already the default camera on this humanoid. On the first
            // bind, still spend the first-bind so a later respawn's
            // spectator camera is respected.
            if first {
                if let Some(s) = self.play.as_mut() {
                    s.live_camera_first_bound = true;
                }
            }
            return;
        }
        if !replace { return; }
        // Retain our seeded fallback only when both the old frame and subject
        // still match it. A game camera that took over must never be retargeted.
        let keep_fallback = self.play.as_ref().and_then(|s| s.live_camera_follow.as_ref())
            .is_some_and(|f| f.camera == camera
                && subject == Some(Variant::Ref(f.humanoid))
                && self.doc.prop(camera, "CFrame") == Some(Variant::CFrame(f.camera_frame.clone())));
        let applied = self.with_live_client(|rt| {
            if first && !custom {
                rt.apply_prop(
                    camera,
                    "CameraType",
                    Variant::Enum(rbx_dom_weak::types::Enum::from_u32(mech::CAMERA_TYPE_CUSTOM)),
                );
            }
            if subject != Some(Variant::Ref(humanoid)) {
                rt.set(camera, "CameraSubject", rt.inst(humanoid));
            }
            rt.dispatch();
        }).is_some();
        if applied {
            if let Some(s) = self.play.as_mut() {
                if first {
                    s.live_camera_first_bound = true;
                }
                if keep_fallback {
                    if let Some(follow) = s.live_camera_follow.as_mut() {
                        follow.humanoid = humanoid;
                    }
                }
            }
            log::info!("Live: character camera subject assigned (root pose not required, first_bind={first})");
        }
    }

    /// Client side of joining: LocalPlayer, PlayerScripts (client-only,
    /// filled from StarterPlayerScripts), then LocalScripts start.
    /// Pick up the server's character once it has been replicated, and rebind
    /// when it is replaced on respawn.
    ///
    /// A live client makes no character: the server does, and it arrives as a
    /// `Player.Character` ref through the delta stream. This is the other half of
    /// `setup_live_client_player` — that names `LocalPlayer`, this finds the
    /// model that belongs to it.
    ///
    /// The **rig type is read, never assumed**: an R6 model has no `UpperTorso`
    /// and a rig forced to R15 against an R6 body has no parts to write a pose
    /// to. `RigType` is decided from the parts actually present.
    ///
    /// Cheap when there is nothing to do (one property read), so it runs every
    /// frame; it acts once per character.
    /// The local `Player` in a live client's replicated world (`Players.LocalPlayer`).
    ///
    /// Read from the document, never from a client-side binding: in a join the
    /// Player and its Character are the server's, and `s.character` is only the
    /// camera/controls handle the bound-character path makes.
    fn local_player_ref(&self) -> Option<Ref> {
        let players = self.doc.find_child(self.doc.dom.root_ref(), "Players")?;
        match self.doc.prop(players, "LocalPlayer") {
            Some(Variant::Ref(p)) if self.doc.exists(p) => Some(p),
            _ => None,
        }
    }

    /// The local Player's `Character`, if the server has replicated one.
    fn live_player_character(&self, player: Option<Ref>) -> Option<Ref> {
        match self.doc.prop(player?, "Character") {
            Some(Variant::Ref(c)) if self.doc.exists(c) => Some(c),
            _ => None,
        }
    }

    fn bind_live_character(&mut self) {
        // Both facts taken in one statement so no borrow of `self.play` lives
        // on into the work below.
        if !self
            .play
            .as_ref()
            .is_some_and(|s| s.mode == RunMode::Client && s.server.is_none())
        {
            return;
        }
        // Already bound and the model is still there: nothing to do.
        let bound = self
            .play
            .as_ref()
            .and_then(|s| s.character.as_ref())
            .map(|c| c.model);
        let root = self.doc.dom.root_ref();
        let Some(players) = self.doc.find_child(root, "Players") else {
            return;
        };
        let Some(local) = (match self.doc.prop(players, "LocalPlayer") {
            Some(Variant::Ref(p)) if self.doc.exists(p) => Some(p),
            _ => None,
        }) else {
            return;
        };
        let current = match self.doc.prop(local, "Character") {
            Some(Variant::Ref(c)) if self.doc.exists(c) => Some(c),
            _ => None,
        };
        let notified = self.play.as_ref().and_then(|s| s.live_notified_character);
        if current != notified {
            // Stop driving the old rig immediately, including while the new
            // rig's Humanoid streams in. A later model with the same Ref after
            // a nil transition is a new lifecycle, not an already-bound rig.
            if let Some(s) = self.play.as_mut() {
                if let Some(old) = s.character.take() {
                    s.live_previous_humanoid = Some(old.humanoid);
                    s.physics.remove_humanoid(old.model);
                    let released: Vec<Ref> = old.carried.into_iter().filter(|r| s.physics.skip.remove(r)).collect();
                    s.physics.refresh(released);
                }
                // A destination belongs to the old Humanoid, not a replacement.
                s.game.move_target = None;
                s.live_notified_character = current;
                s.live_camera_pending = None;
                s.live_character_wait_logged = false;
            }
            self.with_live_client(|rt| {
                if let Some(old) = notified {
                    rt.fire(local, "CharacterRemoving", vec![rt.inst(old)]);
                }
                if let Some(character) = current {
                    rt.fire(local, "CharacterAdded", vec![rt.inst(character)]);
                    rt.spawn_global("__rs_character_appearance_loaded", vec![rt.inst(local), rt.inst(character)]);
                    rt.start_scripts_in(character);
                }
                rt.dispatch();
            });
            log::info!("Live: LocalPlayer character transition: old={notified:?} new={current:?}");
        }
        let Some(character) = current else {
            // A same-name Workspace rig is only a camera hint. Do not set
            // Player.Character, fire CharacterAdded, simulate or send its pose:
            // a game can have NPCs/corpses with player names. The replicated
            // Character reference always wins as soon as it arrives.
            if let Some((model, humanoid, pose)) = live_named_camera_candidate(&self.doc, local) {
                let already_following = self.play.as_ref().and_then(|s| s.live_camera_follow.as_ref())
                    .is_some_and(|f| f.provisional && f.model == model);
                if !already_following {
                    let previous = self.play.as_mut().and_then(|s| s.live_camera_follow.take());
                    let (_, follow) = prepare_live_camera(&mut self.doc, model, humanoid, pose.pos, true, previous);
                    if follow.is_some() {
                        log::info!("Live: camera-only name match for LocalPlayer: model={model:?}; waiting for Player.Character");
                    }
                    if let Some(s) = self.play.as_mut() { s.live_camera_follow = follow; }
                }
            } else if let Some(s) = self.play.as_mut() {
                if s.live_camera_follow.as_ref().is_some_and(|f| f.provisional) {
                    s.live_camera_follow = None;
                }
            }
            // Said once, and said with *why*: `Character` absent is the server
            // not having spawned us, `Character` present but not in the world is
            // a `$ref` held for a model that has not streamed, and neither is
            // visible from the editor. This is the line a phone's report is read
            // for when a join has a world and no body.
            if !self
                .play
                .as_ref()
                .is_some_and(|s| s.live_character_wait_logged)
            {
                if let Some(s) = self.play.as_mut() {
                    s.live_character_wait_logged = true;
                }
                let raw = match self.doc.prop(local, "Character") {
                    Some(Variant::Ref(c)) if c.is_none() => "nil (the server has not spawned us)",
                    Some(Variant::Ref(_)) => "a ref to a model that has not arrived yet",
                    Some(_) => "a value that is not a ref",
                    None => "not replicated yet",
                };
                log::info!(
                    "Live: LocalPlayer has no character to bind: Player.Character is {raw}; \
                     character_auto_loads={:?}",
                    self.doc.prop(local, "CharacterAutoLoads"),
                );
            }
            return;
        };
        if bound == Some(character) {
            self.refresh_live_character_rig();
            let pending = self.play.as_ref().is_some_and(|s| s.live_camera_pending == Some(character));
            if pending {
                if let (Some(pose), Some(humanoid)) = (
                    live_character_root_pose(&self.doc, character),
                    self.doc.dom.descendants_of(character).find(|i| i.class == "Humanoid").map(|i| i.referent()),
                ) {
                    let previous = self.play.as_mut().and_then(|s| s.live_camera_follow.take());
                    let (_, follow) = prepare_live_camera(&mut self.doc, character, humanoid, pose.pos, false, previous);
                    log::info!("Live: delayed character camera setup: model={character:?} fallback_follow={}", follow.is_some());
                    if let Some(s) = self.play.as_mut() {
                        s.live_camera_pending = None;
                        s.live_camera_follow = follow;
                    }
                }
            }
            return;
        }
        // A model this process already drives, or a new one?
        let Some(humanoid) = self
            .doc
            .dom
            .descendants_of(character)
            .find(|i| i.class == "Humanoid")
            .map(|i| i.referent())
        else {
            // The ref is here but the subtree is still streaming in. Try again
            // next frame; nothing is broken.
            return;
        };
        // CameraModule can follow the Humanoid as soon as it arrives; unlike
        // fallback frame seeding this does not require a received root pose.
        self.bind_live_camera_subject(humanoid);
        // CameraSubject listeners can replace the character synchronously.
        if !self.doc.exists(humanoid) || self.doc.prop(local, "Character") != Some(Variant::Ref(character)) {
            return;
        }
        // **The rig the server made**, not the one the setting asks for.
        let rig_type = if self.doc.character_is_r15(character) {
            RigType::R15
        } else {
            RigType::R6
        };
        // Bind the authoritative character and fire its signals even for a
        // partial or nonstandard rig. Never seed its camera from a guessed pose:
        // if the root arrives later, the bound-character path retries the camera.
        let pose = live_character_root_pose(&self.doc, character);
        let (start, yaw) = pose.map(|p| (p.pos, p.orientation_deg().y.to_radians()))
            .unwrap_or_else(|| self.character_spawn_point());
        let ch = self.character_at(character, rig_type, humanoid, start, yaw);
        let rig_label = match rig_type {
            RigType::R15 => "R15",
            RigType::R6 => "R6",
        };
        if let Some(p) = self.play.as_mut() {
            // The model is the server's: its motion arrives as replication, so
            // this side reads the pose rather than integrating it. `s.character`
            // is still what the camera and the controls bind to.
            p.character = Some(ch);
            p.initial_spawn_frames = None;
        }
        // **Workspace.CurrentCamera, if absent.** The
        // camera the frame is drawn through is read from
        // `Workspace.CurrentCamera` (step 7 of the tick), and a joined place's
        // replicated `Workspace` often has none — Roblox's own client makes one
        // when the character arrives. Without this the view stayed on whatever
        // the editor's camera was, which over a streamed place is a camera
        // floating far from the spawn: the report of "lighting and a few moving
        // parts, no map" is exactly a view standing where the character is not.
        let (camera, fallback_active) = if pose.is_some() {
            let previous_follow = self.play.as_mut().and_then(|s| s.live_camera_follow.take());
            let (camera, follow) = prepare_live_camera(
                &mut self.doc, character, humanoid, start, false, previous_follow,
            );
            let fallback_active = follow.is_some();
            if let Some(s) = self.play.as_mut() {
                s.live_camera_pending = None;
                s.live_camera_follow = follow;
            }
            (camera, fallback_active)
        } else {
            if let Some(s) = self.play.as_mut() { s.live_camera_pending = Some(character); }
            log::info!("Live: character camera deferred: model={character:?}, root CFrame not received");
            (None, false)
        };
        // Lifecycle events were delivered as soon as the model arrived, above;
        // they do not wait for this Humanoid/physics binding to become ready.
        let owner_root = self.doc.character_root(character);
        let assembly_root = owner_root.map(|r| self.doc.character_assembly_root(character, r));
        log::info!(
            "Live: character ownership: peer={:?} root={owner_root:?} root_owner={:?} assembly={assembly_root:?} assembly_owner={:?} locally_owned={}",
            self.doc.self_peer,
            owner_root.and_then(|r| self.doc.prop(r, "NetworkOwnerV3")),
            assembly_root.and_then(|r| self.doc.prop(r, "NetworkOwnerV3")),
            self.live_character_owned(),
        );
        log::info!(
            "Live: character bound: model={character:?} rig={rig_label} humanoid={humanoid:?} \
             at=({:.1}, {:.1}, {:.1}) camera={} fallback_follow={fallback_active}",
            start.x,
            start.y,
            start.z,
            if camera.is_some() { "present" } else { "none" },
        );
        self.info(format!("Live: bound to the server's character ({rig_label})"));
    }

    /// `Workspace` as it stands: parts, how many have a `CFrame`, and what the
    /// character is (if anything has arrived for it).
    ///
    /// One walk, for the logcat line that is read instead of the editor: the
    /// question a phone's report asks is "did the map stream" and the answer is
    /// three numbers — how many `BasePart`s are in `Workspace`, how many of them
    /// have the `CFrame` a part is drawn at, and whether a `Character` is bound
    /// yet. `(None, 0, 0)` before `Workspace` arrives.
    fn live_world_facts(&self) -> (Option<Ref>, usize, usize) {
        // A ref is not a count: the line says *which* model was bound (the
        // handler formats it), and the numbers here are the map's.
        let character = self
            .play
            .as_ref()
            .and_then(|s| s.character.as_ref())
            .map(|c| c.model);
        let Some(ws) = self.doc.workspace() else {
            return (character, 0, 0);
        };
        let mut parts = 0usize;
        let mut framed = 0usize;
        for i in self.doc.dom.descendants_of(ws) {
            if !doc::is_a(&i.class, "BasePart") || i.class == "Terrain" {
                continue;
            }
            parts += 1;
            if i.properties.contains_key(&ustr("CFrame")) {
                framed += 1;
            }
        }
        (character, parts, framed)
    }

    /// **The parts that arrived since the last check, given to physics.**
    ///
    /// `claim_owned` used to be called once, at `start_play`, on the `Workspace`
    /// the join had at that instant — 62 instances, none of them the map, which
    /// streams in afterwards. Every part after that was replicated, drawn, and
    /// never given to the solver: a character that walks through the floor of a
    /// streamed place.
    ///
    /// This keeps the set it has already handed over (`live_claimed`) and passes
    /// only the new refs, because `claim_owned` rebuilds an assembly it is given
    /// and re-giving the same part every frame would rebuild the world sixty
    /// times a second. A part that is destroyed is dropped from the set on the
    /// next walk, so a freed ref is never handed over twice.
    fn claim_streamed_parts(&mut self) {
        let Some(ws) = self.doc.workspace() else {
            return;
        };
        let tree = (self.doc.id, ws, self.doc.tree_revision);
        if self.play.as_ref().is_none_or(|s| s.live_claimed_tree == Some(tree)) {
            return;
        }
        // Do not mark this revision complete until an owner exists and the
        // scan succeeds: received ownership may arrive without a tree change.
        let Some(owner) = self.doc.owner() else {
            return;
        };
        let journal_end = self.doc.journal_end();
        // Tree revisions also change for GUI creation/destruction and Name
        // writes. Only rescan Workspace if a journaled subtree was previously
        // an ancestor of a claimed part, or is now in Workspace. On overflow,
        // document replacement, or a changed Workspace, rebuild as before.
        let irrelevant = self.play.as_ref().is_some_and(|s| {
            s.live_claimed_tree.is_some_and(|(id, old_ws, _)| id == self.doc.id && old_ws == ws)
                && self.doc.marks_since(s.live_claimed_journal).is_some_and(|marks| {
                    marks.iter().all(|mark| match *mark {
                        doc::Mark::Prop(..) => true,
                        doc::Mark::Tree(r) => {
                            if s.live_claimed_ancestors.contains(&r) { return false; }
                            let mut at = r;
                            while at.is_some() {
                                if at == ws { return false; }
                                at = self.doc.dom.get_by_ref(at).map(|i| i.parent()).unwrap_or(Ref::none());
                            }
                            true
                        }
                    })
                })
        });
        if irrelevant {
            if let Some(s) = self.play.as_mut() {
                s.live_claimed_tree = Some(tree);
                s.live_claimed_journal = journal_end;
            }
            return;
        }
        // A newly streamed subtree need not force a traversal of every part
        // already in Workspace. Fall back to the full scan for a removal or
        // reparent of any known ancestor, a changed document, or lost marks.
        if self.claim_streamed_additions(ws, owner, tree, journal_end) {
            return;
        }
        // The set is taken rather than cloned; it goes back below on both
        // the new-parts and unchanged-membership paths.
        let mut claimed = match self.play.as_mut() {
            Some(s) => std::mem::take(&mut s.live_claimed),
            None => return,
        };
        let mut fresh: Vec<Ref> = Vec::new();
        let mut present: Vec<Ref> = Vec::new();
        let mut ancestors = HashSet::new();
        let scan_scope = rustudio_core::bench::scope("p1_streamed_scan");
        for i in self.doc.dom.descendants_of(ws) {
            if !doc::is_a(&i.class, "BasePart") || i.class == "Terrain" {
                continue;
            }
            let r = i.referent();
            present.push(r);
            let mut ancestor = r;
            while ancestor.is_some() && ancestors.insert(ancestor) {
                ancestor = self.doc.dom.get_by_ref(ancestor).map(|node| node.parent()).unwrap_or(Ref::none());
            }
            if !claimed.contains(&r) {
                fresh.push(r);
            }
        }
        // What is here *now*: a part that went away frees its ref, and the DOM
        // may hand that ref to a later instance.
        claimed.clear();
        claimed.extend(present);
        drop(scan_scope);
        let count = fresh.len();
        if let Some(s) = self.play.as_mut() {
            if count > 0 {
                let _scope = rustudio_core::bench::scope("p1_streamed_claim");
                s.physics.claim_owned(&mut self.doc, owner, &fresh);
                s.live_claimed_parts += count as u64;
            }
            s.live_claimed = claimed;
            s.live_claimed_ancestors = ancestors;
            // Keep the pre-scan stamps: if claiming itself changed the tree,
            // the next frame must check it again.
            s.live_claimed_tree = Some(tree);
            s.live_claimed_journal = journal_end;
        }
        if count == 0 {
            return;
        }
        // Once per arrival, not once per part: a streaming server sends parts in
        // batches, and the line is there to date the moment the map became
        // physical.
        log::info!(
            "Live: {count} streamed part(s) claimed for physics ({} total so far)",
            self.play.as_ref().map_or(0, |s| s.live_claimed_parts)
        );
    }

    /// Process only subtrees newly entering Workspace and prune vanished refs
    /// incrementally instead of triggering a full Workspace traversal whenever
    /// any child under Workspace or an existing container is added or removed.
    fn claim_streamed_additions(
        &mut self,
        ws: Ref,
        owner: doc::Owner,
        tree: (u64, Ref, u64),
        journal_end: u64,
    ) -> bool {
        // Scoped so this borrow of `self.play` ends with the root collection:
        // the dedupe below walks the document and the walk after it needs
        // `self.play` mutable, and holding both is what made the borrow checker
        // want a clone of a 4,887-entry set every frame.
        let (mut roots, need_prune) = {
            let Some(s) = self.play.as_ref() else { return false };
            if !s.live_claimed_tree.is_some_and(|(id, old_ws, _)| id == self.doc.id && old_ws == ws) {
                return false;
            }
            let Some(marks) = self.doc.marks_since(s.live_claimed_journal) else { return false };
            let mut roots = Vec::new();
            let mut need_prune = false;
            for mark in marks {
                let doc::Mark::Tree(r) = *mark else { continue };
                if r == ws {
                    // Adding/removing a direct child of Workspace marks each
                    // child individually; never force a full Workspace rescan
                    // just because Workspace itself was touched.
                    continue;
                }
                if !self.doc.exists(r) {
                    if s.live_claimed.contains(&r) || s.live_claimed_ancestors.contains(&r) {
                        need_prune = true;
                    }
                    continue;
                }
                let mut in_ws = false;
                let mut at = r;
                while let Some(i) = self.doc.dom.get_by_ref(at) {
                    if at == ws {
                        in_ws = true;
                        break;
                    }
                    at = i.parent();
                }
                if !in_ws {
                    if s.live_claimed.contains(&r) || s.live_claimed_ancestors.contains(&r) {
                        need_prune = true;
                    }
                    continue;
                }
                // An already-claimed BasePart (e.g. renamed or reparented within
                // Workspace) does not need a fresh subtree claim walk unless it
                // has unclaimed children; containers that already held claimed
                // parts have their new children marked individually.
                if s.live_claimed_ancestors.contains(&r) {
                    continue;
                }
                roots.push(r);
            }
            (roots, need_prune)
        };
        if need_prune {
            if let Some(s) = self.play.as_mut() {
                let doc = &self.doc;
                s.live_claimed.retain(|r| doc.exists(*r) && doc.is_ancestor(ws, *r));
                s.live_claimed_ancestors
                    .retain(|r| doc.exists(*r) && (*r == ws || doc.is_ancestor(ws, *r)));
            }
        }
        if roots.is_empty() {
            if let Some(s) = self.play.as_mut() {
                s.live_claimed_tree = Some(tree);
                s.live_claimed_journal = journal_end;
            }
            return true;
        }
        rustudio_core::bench::add("p1_streamed_roots", roots.len() as f64, roots.len() as u64);
        let scan = rustudio_core::bench::scope("p1_streamed_incremental");
        if roots.len() > 1 {
            let depth = |r: Ref| {
                let mut n = 0u32;
                let mut at = r;
                while let Some(i) = self.doc.dom.get_by_ref(at) {
                    if at == ws { break; }
                    n += 1;
                    at = i.parent();
                }
                n
            };
            let mut by_depth: Vec<(u32, Ref)> = roots.iter().map(|r| (depth(*r), *r)).collect();
            by_depth.sort_unstable_by_key(|(d, _)| *d);
            let mut kept: Vec<Ref> = Vec::with_capacity(by_depth.len());
            'keep: for (_, r) in by_depth {
                let mut at = r;
                while let Some(i) = self.doc.dom.get_by_ref(at) {
                    if at == ws { break; }
                    if kept.contains(&at) { continue 'keep; }
                    at = i.parent();
                }
                kept.push(r);
            }
            roots = kept;
        }
        let mut seen = HashSet::new();
        let mut fresh = Vec::new();
        let mut ancestors = HashSet::new();
        for root in roots {
            if !self.doc.exists(root) {
                continue;
            }
            for i in self.doc.dom.descendants_of(root) {
                if !doc::is_a(&i.class, "BasePart") || i.class == "Terrain" {
                    continue;
                }
                let r = i.referent();
                if !seen.insert(r) { continue; }
                fresh.push(r);
                let mut at = r;
                while at.is_some() && ancestors.insert(at) {
                    at = self.doc.dom.get_by_ref(at).map(|node| node.parent()).unwrap_or(Ref::none());
                }
            }
        }
        drop(scan);
        let s = self.play.as_mut().expect("live session checked above");
        // Filtered here, after the borrow: `seen` is every part under this
        // step's trees and `live_claimed` is what was already physical, so
        // this is the same set the walk used to build against the live table —
        // without holding that table's borrow while walking the document.
        fresh.retain(|r| !s.live_claimed.contains(r));
        let count = fresh.len();
        s.live_claimed.extend(seen);
        s.live_claimed_ancestors.extend(ancestors);
        if count > 0 {
            let _scope = rustudio_core::bench::scope("p1_streamed_claim");
            s.physics.claim_owned(&mut self.doc, owner, &fresh);
            s.live_claimed_parts += count as u64;
        }
        s.live_claimed_tree = Some(tree);
        s.live_claimed_journal = journal_end;
        // Said once a second, not once a streaming step: a client moving
        // through a map claims five parts every few hundred ms, and each line
        // was an INFO format plus a logcat write on the frame thread (5,000+
        // of them in one capture) for a number nobody reads at that rate. The
        // total is what matters and it only ever grows.
        if count > 0 {
            s.live_claim_said_at += count as u64;
            let due = s.live_claim_log_at.is_none_or(|at| s.time - at >= 1.0);
            if due {
                s.live_claim_log_at = Some(s.time);
                log::info!(
                    "Live: {} part(s) claimed for physics since the last line ({} total so far; incremental)",
                    s.live_claim_said_at,
                    s.live_claimed_parts
                );
                s.live_claim_said_at = 0;
            }
        }
        true
    }

    /// How many of the place's parts this client simulates and how many are the
    /// server's to move, by [`rustudio_core::doc::Owner::owns`].
    ///
    /// One walk of Workspace's parts, asked for twice a session: when
    /// `Players.LocalPlayer` binds (the log line the join is read by) and once
    /// more a second later, after the server has handed over the character.
    fn ownership_counts(&self) -> (usize, usize) {
        let mut ours = 0usize;
        let mut theirs = 0usize;
        let Some(owner) = self.doc.owner() else {
            return (ours, theirs);
        };
        let Some(ws) = self.doc.workspace() else {
            return (ours, theirs);
        };
        for i in self.doc.dom.descendants_of(ws) {
            if !doc::is_a(&i.class, "BasePart") || i.class == "Terrain" {
                continue;
            }
            let r = i.referent();
            let root = match self.doc.prop(r, "AssemblyRootPart") {
                Some(Variant::Ref(root)) if !root.is_none() && self.doc.exists(root) => root,
                _ => r,
            };
            if owner.owns(&self.doc, r, root) {
                ours += 1;
            } else {
                theirs += 1;
            }
        }
        (ours, theirs)
    }

    /// Re-read the live rig when streamed structure or joint endpoints change.
    /// A Humanoid may bind before its root or motors; refreshing attachments
    /// alone cannot recover an empty root or the ordered motor chain. Journal
    /// membership also catches removals whose old parent is no longer visible.
    fn refresh_live_character_rig(&mut self) {
        let marks = self.doc.marks_for(doc::Reader::LiveCharacterRig);
        let Some(ch) = self.play.as_ref().and_then(|s| s.character.as_ref()) else { return };
        let model = ch.model;
        // Joints that name one of this rig's parts but are filed outside the
        // model. A Tree mark can name the *container* that streamed in, not
        // each Motor6D/WeldConstraint underneath it; inspect that marked
        // subtree so the first arriving joint is not missed until some later
        // property write. On a reader rebuild, scan Workspace once to recover
        // external joints after journal overflow too.
        let mut marked_joints: HashSet<Ref> = HashSet::new();
        match &marks {
            doc::Marks::All => {
                if let Some(ws) = self.doc.workspace() {
                    for i in self.doc.dom.descendants_of(ws) {
                        if rustudio_core::body::is_rigid_joint(i.class.as_str()) {
                            marked_joints.insert(i.referent());
                        }
                    }
                }
            }
            doc::Marks::Some(list) => for mark in list {
                match mark {
                    doc::Mark::Tree(r) if self.doc.exists(*r) => {
                        if self.doc.class_of(*r).is_some_and(|k| rustudio_core::body::is_rigid_joint(&k)) {
                            marked_joints.insert(*r);
                        }
                        for i in self.doc.dom.descendants_of(*r) {
                            if rustudio_core::body::is_rigid_joint(i.class.as_str()) {
                                marked_joints.insert(i.referent());
                            }
                        }
                    }
                    doc::Mark::Prop(r, name) if matches!(name.as_str(),
                        "Name" | "Part0" | "Part1" | "Part0Internal" | "Part1Internal"
                        | "Attachment0" | "Attachment1" | "Enabled" | "State"
                        | "C0" | "C1" | "CFrame0" | "CFrame1") => {
                            if self.doc.class_of(*r).is_some_and(|k| rustudio_core::body::is_rigid_joint(&k)) {
                                marked_joints.insert(*r);
                            }
                        },
                    _ => {}
                }
            }
        }
        let touch = |r: Ref| -> bool {
            if !self.doc.class_of(r).is_some_and(|c| rustudio_core::body::is_rigid_joint(&c)) {
                return false;
            }
            // A changed endpoint can stop naming the rig; retain its previously
            // adopted identity as evidence that this property mark is relevant.
            ch.live_outside_joints.contains(&r)
                || rustudio_core::body::joint_parts(&self.doc, r).is_some_and(|(a, b)| {
                    [a, b].iter().any(|p| ch.live_rig_members.contains(p) || ch.carried.contains(p))
                })
        };
        // A streamed model can contain a chain of outside constraints: only
        // its first edge touches a current rig part, but every downstream edge
        // is needed to carry the rest of the object. Keep the connected closure
        // of the joints in the changed subtree, not just that first edge.
        let mut reachable = ch.live_rig_members.clone();
        reachable.extend(ch.carried.iter().copied());
        let mut outside_new = Vec::new();
        loop {
            let mut grew = false;
            for &r in &marked_joints {
                if !r.is_some() || ch.live_outside_joints.contains(&r) || outside_new.contains(&r)
                    || self.doc.is_ancestor(model, r)
                {
                    continue;
                }
                let Some((a, b)) = rustudio_core::body::joint_parts(&self.doc, r) else { continue };
                if reachable.contains(&a) || reachable.contains(&b) {
                    outside_new.push(r);
                    reachable.insert(a);
                    reachable.insert(b);
                    grew = true;
                }
            }
            if !grew { break; }
        }
        let marked_joint_touch = marked_joints.iter().copied().any(touch);
        let lost_outside_joint = ch.live_outside_joints.iter().any(|r| !self.doc.exists(*r));
        let dirty = match marks {
            doc::Marks::All => true,
            doc::Marks::Some(list) => {
                // A joint outside the body that touches a part this rig
                // carries (a saw's own welds, a gear's) changes the rig too:
                // `live_rig_members` holds the character's own subtree only.
                list.into_iter().any(|mark| match mark {
                    doc::Mark::Tree(r) => {
                        ch.live_rig_members.contains(&r)
                            || self.doc.is_ancestor(model, r)
                            || ch.carried.contains(&r)
                    }
                    doc::Mark::Prop(r, name) => {
                        let key = name.as_str();
                        let character_member = ch.live_rig_members.contains(&r) || self.doc.is_ancestor(model, r);
                        (matches!(key, "Name" | "Part0" | "Part1" | "Part0Internal" | "Part1Internal"
                            | "Attachment0" | "Attachment1" | "Enabled" | "State" | "C0" | "C1" | "CFrame0" | "CFrame1" | "CFrame")
                            && (key == "Name" || self.doc.class_of(r).is_some_and(|class| {
                                (rustudio_core::body::is_rigid_joint(&class) || class == "AnimationConstraint")
                                    && key != "CFrame"
                                || class == "Attachment" && key == "CFrame"
                            }))
                            && character_member)
                            || (matches!(
                                key,
                                "RigType" | "HipHeight" | "RootPart" | "PrimaryPart" | "Size" | "RootPriority" | "Massless"
                            ) && (r == model || character_member))
                            || (matches!(key, "Part0" | "Part1" | "Part0Internal" | "Part1Internal"
                                | "Enabled" | "State" | "C0" | "C1" | "CFrame0" | "CFrame1")
                                && touch(r))
                    }
                }) || marked_joint_touch || !outside_new.is_empty() || lost_outside_joint
            }
        };
        // Asked before the mutable borrow below: whether the body is this
        // client's to simulate decides whether a newly welded part is carried.
        let locally_owned = self.live_character_owned();
        if !outside_new.is_empty() {
            if let Some(c) = self.play.as_mut().and_then(|s| s.character.as_mut()) {
                c.live_outside_joints.retain(|r| self.doc.exists(*r));
                for r in outside_new {
                    if c.live_outside_joints.len() < 256 && !c.live_outside_joints.contains(&r) {
                        c.live_outside_joints.push(r);
                    }
                }
            }
        }
        // When network ownership transitions `false -> true`, re-sync the rig
        // and `physics.skip`/`ch.carried` so accessories or external welded
        // models that streamed in while unowned are immediately carried instead
        // of remaining loose in Rapier.
        let ownership_gained = locally_owned
            && self
                .play
                .as_ref()
                .and_then(|s| s.character.as_ref())
                .is_some_and(|ch| ch.live_rig_diagnostic.is_none_or(|d| !d.2));
        if (dirty || ownership_gained) && self.doc.exists(model) {
            let outside: Vec<Ref> = self
                .play
                .as_ref()
                .and_then(|s| s.character.as_ref())
                .map(|c| c.live_outside_joints.clone())
                .unwrap_or_default();
            let rig = Rig::read_with(&self.doc, model, &outside);
            let members = self.doc.dom.descendants_of(model).map(|i| i.referent()).chain([model]).collect();
            let lift = rig::root_height(&self.doc, model)
                - (mech::CHARACTER_HALF_HEIGHT + mech::CHARACTER_RADIUS + mech::CHARACTER_HOVER);
            let shape = hum_shape(&self.doc, model, lift);
            if let Some(s) = self.play.as_mut() {
                if let Some(ch) = s.character.as_mut() {
                    ch.live_outside_joints.retain(|r| self.doc.exists(*r));
                    if ch.rig.root != rig.root {
                        // A body made for the old root cannot be reused for a
                        // replacement. Its next owned step builds from the new pose.
                        s.physics.remove_humanoid(model);
                        ch.last_root = None;
                    }
                    ch.rig = rig;
                    ch.dynamic.rest_pose = None;
                    ch.live_rig_members = members;
                    ch.root_lift = lift;
                    ch.shape = shape;
                    ch.rig_type = if self.doc.character_is_r15(model) {
                        RigType::R15
                    } else {
                        RigType::R6
                    };
                    // A part welded to the body since the last read — a gear
                    // handle, a gown, a tool the server equipped — rides the
                    // character at its weld offset: out of the loose
                    // simulation, as every part was at spawn. Left loose it
                    // was simulated on its own and fell away from the body,
                    // which is what "the welds are broken" looks like.
                    // (play_npc.rs does the same for its own rigs; a body the
                    // server owns is not simulated here at all.)
                    if !ch.dead && locally_owned {
                        // (A `loose` base — an equipped Tool's handle, another
                        // character's part — is that grip's and that rig's to
                        // carry: taking it out of the loose simulation here
                        // would freeze the very part its welds follow.)
                        //
                        // The parts the rig poses as chain joints from outside
                        // the model ride it too: a saw Motor6D'd to the hand
                        // from the Workspace is placed by the pose now, so the
                        // solver must not also write it (it would fight the
                        // hand and drag the saw's welds with it).
                        let posed_outside = ch.rig.joints_outside(&self.doc, model);
                        let now: HashSet<Ref> = ch
                            .rig
                            .attached
                            .iter()
                            .filter(|a| !a.loose)
                            .map(|a| a.handle)
                            .chain(posed_outside)
                            .collect();
                        let mut changed = Vec::new();
                        for r in &now {
                            if !s.physics.skip.contains(r) {
                                s.physics.skip.insert(*r);
                                ch.carried.insert(*r);
                                changed.push(*r);
                            }
                        }
                        // A part that left the character (an unequipped tool's
                        // handle, a removed accessory) goes back to the loose
                        // simulation. The body's own parts stay in its body.
                        let gone: Vec<Ref> = ch.carried.iter().copied()
                            .filter(|r| !now.contains(r) && !self.doc.is_ancestor(model, *r))
                            .collect();
                        for r in gone {
                            ch.carried.remove(&r);
                            s.physics.skip.remove(&r);
                            if self.doc.exists(r) {
                                changed.push(r);
                            }
                        }
                        if !changed.is_empty() {
                            s.physics.refresh(changed);
                        }
                    }
                }
            }
        }
        // Log only changes: distinguish a missing cached root, missing pose and
        // missing grant without exposing payloads or manufacturing ownership.
        let owned = locally_owned;
        let root = self.play.as_ref().and_then(|s| s.character.as_ref()).map(|c| c.rig.root).unwrap_or_else(Ref::none);
        let pose = live_character_root_pose(&self.doc, model).is_some();
        // Fast structural check: only walk descendants, solve the rig, and emit
        // the diagnostic log when the rig's structure or ownership changes (not
        // on steady-state walking frames where `off_pose` fluctuates).
        let fast_diagnostic = self
            .play
            .as_ref()
            .and_then(|s| s.character.as_ref())
            .map(|c| {
                (
                    root,
                    pose,
                    owned,
                    c.rig.joints.len(),
                    c.rig.attached.len(),
                    c.rig.frozen_attached(),
                )
            });
        if let Some(fast_key) = fast_diagnostic {
            if self
                .play
                .as_ref()
                .and_then(|s| s.character.as_ref())
                .is_some_and(|ch| ch.live_rig_diagnostic == Some(fast_key))
            {
                return;
            }
        }
        // The welds the server built for this character: how many reached
        // the document, how many still name a part that has not, how many
        // accessories ride along, and what the rig made of them. The
        // "welds are broken / accessories off" report is answered with
        // counts, not guesses.
        let (mut welds, mut weld_open, mut acc) = (0usize, 0usize, 0usize);
        for i in self.doc.dom.descendants_of(model) {
            if doc::is_a(&i.class, "Accoutrement") {
                acc += 1;
            }
            if matches!(i.class.as_str(), "Weld" | "WeldConstraint" | "ManualWeld" | "Motor6D") {
                welds += 1;
                let open = ["Part0", "Part1"].iter().any(|p| match self.doc.prop(i.referent(), p) {
                    Some(Variant::Ref(r)) => !self.doc.exists(r),
                    _ => true,
                });
                if open {
                    weld_open += 1;
                }
            }
        }
        // What the rig makes of those parts, and whether the pose write reached
        // them: `frozen` counts attached parts no solve can place (their base is
        // not in the joint chain), `off_pose` counts attached parts whose
        // document CFrame is not where the rig puts them. Zero `off_pose` with
        // `attached` non-zero means the pose is written and something downstream
        // draws it wrong; non-zero means the write is being overridden.
        let (joints_n, attached_n, frozen_n, off_pose) = self
            .play
            .as_ref()
            .and_then(|s| s.character.as_ref())
            .map(|c| {
                let solved = live_character_root_pose(&self.doc, model)
                    .map(|xf| c.rig.solve(xf, &c.dynamic.transforms))
                    .unwrap_or_default();
                let handles: std::collections::HashSet<Ref> =
                    c.rig.attached.iter().map(|a| a.handle).collect();
                let off = solved
                    .iter()
                    .filter(|(r, xf)| {
                        handles.contains(r)
                            && rustudio_render::scene::xform_of(&self.doc, *r)
                                .is_some_and(|now| (now.pos - xf.pos).length() > 1e-3)
                    })
                    .count();
                (c.rig.joints.len(), c.rig.attached.len(), c.rig.frozen_attached(), off)
            })
            .unwrap_or((0, 0, 0, 0));
        let diagnostic = (root, pose, owned, joints_n, attached_n, frozen_n);
        if let Some(ch) = self.play.as_mut().and_then(|s| s.character.as_mut()) {
            if ch.live_rig_diagnostic != Some(diagnostic) {
                log::info!("Live: character rig status: root={root:?} received_pose={pose} locally_owned={owned} joints={joints_n} welds={welds} open={weld_open} acc={acc} attached={attached_n} frozen={frozen_n} off_pose={off_pose}");
                // What the rig holds, by name. A welded part that does not
                // follow is one of three things, and the numbers above cannot
                // tell them apart: a joint whose far end the rig never read
                // (`none`), a joint the rig read but could not carry
                // (`open`/`off`), or a part it carried at the wrong offset
                // (`via`). Printed when the counts change, not per frame.
                let doc = &self.doc;
                let name = |r: Ref| {
                    doc.dom
                        .get_by_ref(r)
                        .map(|i| i.name.chars().take(24).collect::<String>())
                        .unwrap_or_else(|| "-".to_string())
                };
                let mut lines = 0;
                for i in doc.dom.descendants_of(model) {
                    if lines >= 24 {
                        break;
                    }
                    if !matches!(
                        i.class.as_str(),
                        "Weld"
                            | "WeldConstraint"
                            | "ManualWeld"
                            | "Snap"
                            | "Glue"
                            | "ManualGlue"
                            | "Motor6D"
                            | "AnimationConstraint"
                            | "RigidConstraint"
                    ) {
                        continue;
                    }
                    let j = i.referent();
                    let (a, b) = rustudio_core::body::joint_parts(doc, j).unwrap_or((Ref::none(), Ref::none()));
                    let on = match doc.prop(j, "Enabled") {
                        Some(Variant::Bool(false)) => "off",
                        _ => "on",
                    };
                    let open = [a, b].iter().filter(|r| !r.is_some() || !doc.exists(**r)).count();
                    let held = if ch.rig.joints.iter().any(|x| x.motor == j) {
                        "joint"
                    } else if ch.rig.attached.iter().any(|x| x.handle == b) {
                        "carried"
                    } else if ch.rig.attached.iter().any(|x| x.handle == a) {
                        "carried0"
                    } else {
                        "none"
                    };
                    lines += 1;
                    log::info!(
                        "Live: rig joint {} {}: {} -> {} {on} open={open} {held}",
                        i.class,
                        name(j),
                        name(a),
                        name(b)
                    );
                }
                for a in ch.rig.attached.iter().take(12) {
                    lines += 1;
                    log::info!(
                        "Live: rig carried {} on {} via={} offset=({:.2},{:.2},{:.2}) loose={}",
                        name(a.handle),
                        name(a.part),
                        a.via,
                        a.offset.pos.x,
                        a.offset.pos.y,
                        a.offset.pos.z,
                        a.loose
                    );
                }
                ch.live_rig_diagnostic = Some(diagnostic);
            }
        }
    }

    /// Whether this joined client's character is its to simulate, by network
    /// ownership (`Document::owner`, rule 3): `Humanoid.RootPart` — or the rig's
    /// `HumanoidRootPart` / `Torso` when the Humanoid has not replicated its
    /// `RootPart` property yet — has a received owner known to be local, or
    /// differs from the replicated Terrain owner for this character only.
    ///
    /// Play Solo's character is local by construction. In a joined client,
    /// missing ownership is not a grant: integrating it could fight a server
    /// pose, and sending that result would claim authority we have not seen.
    pub(crate) fn live_character_owned(&self) -> bool {
        let Some(s) = self.play.as_ref() else { return true };
        if s.mode != RunMode::Client {
            return true;
        }
        let Some(ch) = s.character.as_ref() else { return false };
        let root = self
            .doc
            .character_root(ch.model)
            .unwrap_or(ch.rig.root);
        // The rig solver and uplink must use the very root whose authority we
        // checked, not an absent/stale or different cached root.
        if root.is_none() || root != ch.rig.root || !self.doc.exists(root) {
            return false;
        }
        // Ownership belongs to the assembly root, which can differ from the
        // humanoid root (and is also what the physics solver checks).
        let assembly_root = self.doc.character_assembly_root(ch.model, root);
        live_root_is_owned(&self.doc, root, assembly_root)
    }

    /// The client half of a **live** session, on the replicated document.
    ///
    /// `setup_client_player` cannot do this job: it is written for Play Solo,
    /// where this process made the server and therefore holds the `s2c` map from
    /// the server's Player to the client's. A live client made no server, so
    /// `s.map.s2c.get(&s.player)` is `None`, that function returns on its second
    /// line, and none of the following ever happened on a joined place:
    /// `Players.LocalPlayer` was never set, no `PlayerScripts` existed, and no
    /// LocalScript ran. That is why every character stood still and the view
    /// never became a game.
    ///
    /// What a live client needs is narrower and is all here: find *its* Player
    /// among the replicated ones, name it `LocalPlayer`, give it `PlayerScripts`
    /// copied from `StarterPlayerScripts`, make sure Workspace has a
    /// `CurrentCamera` set to Custom, and collect the LocalScripts to start.
    /// The character is not made here — the server replicates it, and
    /// `bind_live_character` picks it up when it arrives.
    ///
    /// **Called every frame** (`live_client_tick`) until it succeeds, not once
    /// at Play: a join's own `Player` is a packet that arrives *after* the
    /// join's world, and the single call at `start_play` found `Players` with
    /// no Player in it, said "our Player is not in the world yet", and returned
    /// — leaving the session with no `LocalPlayer`, no `PlayerScripts`, no
    /// CoreScripts and no LocalScripts for the rest of its life. The phone's
    /// log had `Players 546` in it and never one `Players.LocalPlayer = …`.
    fn setup_live_client_player(&mut self, core: Option<Result<(rustudio_core::core_scripts::Installed, String), String>>) {
        // (the CoreScripts come from the session unless this call brought them)
        let mut core = core;
        // Said once per session, not once a frame: this runs every frame until
        // the server's Player arrives, so the flag is read and set on entry.
        let live_wait_logged = self.play.as_ref().is_some_and(|s| s.live_wait_logged);
        if let Some(s) = self.play.as_mut() {
            s.live_wait_logged = true;
        }
        // Asked and answered in one statement, so no borrow of `self` survives
        // into the work below (which needs `&mut self` throughout). Only a live
        // session (no server) does this, and only until it has succeeded.
        // Re-run once bound only while the bound Player is still the local
        // provisional one: when the server's replicated Player for us arrives,
        // it takes over LocalPlayer (and inherits our local PlayerGui).
        if !self.play.as_ref().is_some_and(|s| {
            if s.server.is_some() {
                return false;
            }
            if s.live_bound && self.doc.replicated_peer.contains_key(&s.player) {
                return false;
            }
            let already_current = self
                .doc
                .find_child(self.doc.dom.root_ref(), "Players")
                .and_then(|p| self.doc.prop(p, "LocalPlayer"))
                == Some(Variant::Ref(s.player));
            !(s.live_bound && already_current && self.doc.exists(s.player))
        }) {
            return;
        }
        let mut provisional_created = None;
        // Everything that reads or writes the document happens in this block,
        // which returns only owned values: `self.info`, `self.with_side` and
        // `sync_view_size` all take `&mut self`, and a `&mut self.doc` held
        // across them is four borrow errors (which is how CI found this).
        let uid = self.account.user_id();
        let player_name = self.player_name();
        let player_display_name = self.player_display_name();
        let mut no_player_yet = false;
        let mut live_templates = None;
        let mut live_added: Vec<&'static str> = Vec::new();
        let mut live_insert_note: Option<String> = None;
        //
        // `'bind` is a *labelled block*, not the function: a bare `return` in
        // here returns from `setup_live_client_player`, which is E0308 (the
        // function returns `()`, the block's value is a tuple) — and even had it
        // compiled, it would have skipped the report at the bottom. `break 'bind`
        // leaves the block with that value and lets the function carry on.
        let (player_ref, name, local, has_scripts_now, matched_uid) = 'bind: {
        let doc = &mut self.doc;
        let root = doc.dom.root_ref();
        let players = doc.find_child(root, "Players");
        // Whose Player is this? `Player.UserId` is what the server replicated
        // for us, and it is what `account` says we are. A server that has not
        // sent `Players` yet is not an error: the caller runs this once the
        // world has arrived.
        let current_provisional = self.play.as_ref().and_then(|s| s.live_provisional);
        let me = players.and_then(|players| {
            // A server (or an already-bound client world) that named
            // `Players.LocalPlayer` has answered this for us; trust it even
            // when there is no signed-in account (offline tests / pre-login
            // joins) to match `UserId` against. Our own provisional Player
            // does not count: keep looking for the server's replicated one.
            if let Some(Variant::Ref(p)) = doc.prop(players, "LocalPlayer") {
                if doc.class_of(p).is_some_and(|k| k == "Player") && Some(p) != current_provisional {
                    return Some(p);
                }
            }
            let children = doc.dom.get_by_ref(players).map(|i| i.children().to_vec())?;
            children.into_iter().find(|c| {
                doc.dom.get_by_ref(*c).is_some_and(|i| {
                    if i.class != "Player" || !doc.replicated_peer.contains_key(c) {
                        return false;
                    }
                    // `UserId` arrives as whatever the reflection database says;
                    // rove's converter decides between the integer widths, so
                    // both are read rather than guessed at.
                    let id = match i.properties.get(&ustr("UserId")) {
                        Some(Variant::Int64(v)) => Some(*v as u64),
                        Some(Variant::Int32(v)) => Some(*v as u64),
                        _ => None,
                    };
                    uid.is_some_and(|uid| id == Some(uid))
                })
            })
        });
        let me = me.or_else(|| current_provisional.filter(|&p| doc.exists(p)));
        let me = match (players, me) {
            (Some(players), None) => {
                // Roblox has `Players.LocalPlayer` and its `PlayerGui` before
                // ReplicatedFirst / client scripts run, before the server's
                // Player arrives. Make a local provisional Player now; when
                // the replicated Player for us arrives we re-bind above and
                // carry the provisional containers onto it.
                let provisional = doc.dom.insert(
                    players,
                    InstanceBuilder::new("Player")
                        .with_name(player_name)
                        .with_property("DisplayName", player_display_name)
                        .with_property("UserId", uid.unwrap_or(1) as i64),
                );
                if let Some(i) = doc.dom.get_by_ref_mut(players) {
                    i.properties.insert(ustr("LocalPlayer"), Variant::Ref(provisional));
                }
                doc.mark_prop(players, ustr("LocalPlayer"));
                doc.mark_tree(provisional);
                provisional_created = Some(provisional);
                Some(provisional)
            }
            (_, me) => me,
        };
        let old_provisional = self.play.as_ref().and_then(|s| s.live_provisional);
        if let Some(s) = self.play.as_mut() {
            if provisional_created.is_some() {
                s.live_provisional = provisional_created;
            } else if me.is_some_and(|m| Some(m) != s.live_provisional) {
                s.live_provisional = None;
            }
        }
        let was_provisional = old_provisional.is_some_and(|p| me != Some(p));
        let prev_player = self.play.as_ref().map(|s| s.player);
        if let (Some(prev), Some(next)) = (prev_player.filter(|_| was_provisional), me) {
            if prev != next
                && doc.class_of(prev).is_some_and(|k| k == "Player")
                && !doc.replicated_peer.contains_key(&prev)
            {
                // Carry the provisional Player's local containers across so a
                // loading ScreenGui a ReplicatedFirst script already made is
                // not lost when the server's Player replaces the provisional
                // one (`Live::create` then binds the server's PlayerGui into
                // this same unmapped instance).
                for class in ["PlayerGui", "Backpack", "StarterGear", "PlayerScripts"] {
                    let has = doc.dom.get_by_ref(next).is_some_and(|i| {
                        i.children().iter().any(|&c| doc.class_of(c).as_deref() == Some(class))
                    });
                    if !has {
                        if let Some(k) = doc.dom.get_by_ref(prev).and_then(|i| {
                            i.children().iter().copied().find(|&c| doc.class_of(c).as_deref() == Some(class))
                        }) {
                            doc.dom.transfer_within(k, next);
                        }
                    }
                }
                doc.dom.destroy(prev);
            }
        }
        let Some(player) = me else {
            // Reported after the block, not inside it: `doc` borrows `self`
            // mutably for the whole block, and `self.info` needs `&mut self`.
            // (A `drop(doc)` here would be a no-op on a reborrow, which is what
            // the warning at this line said.)
            no_player_yet = true;
            break 'bind (None, String::new(), Vec::new(), false, None);
        };
        // (the Player ref itself is only used inside the block: outside it, the
        // `LocalPlayer` property is what names it)
        // The replicated Player is renamed here, as Roblox does: a client's own
        // Player is `Players.LocalPlayer` and its Name is its own.
        if let Some(players) = players {
            if let Some(i) = doc.dom.get_by_ref_mut(players) {
                i.properties.insert(ustr("LocalPlayer"), Variant::Ref(player));
            }
            doc.mark_prop(players, ustr("LocalPlayer"));
        }
        // PlayerScripts, from the replicated StarterPlayerScripts. A client
        // whose scripts arrive with the world must not copy them twice.
        let has_scripts = doc
            .find_child(player, "PlayerScripts")
            .is_some();
        if !has_scripts {
            let scripts = doc.dom.insert(
                player,
                InstanceBuilder::new("PlayerScripts").with_name("PlayerScripts"),
            );
            // Default player templates (PlayerModule/camera/controls) into
            // StarterPlayerScripts first, so the copy below clones them
            // into this PlayerScripts. Without Studio content this is the
            // embedded classic set; a place fork of the same name wins.
            match rustudio_core::default_scripts::insert_live_player_scripts(doc, scripts) {
                Ok(added) => {
                    if !added.is_empty() {
                        live_added = added;
                    }
                }
                Err(e) => live_insert_note = Some(e),
            }
            if let Some(sps) = doc
                .find_child(root, "StarterPlayer")
                .and_then(|sp| doc.find_child(sp, "StarterPlayerScripts"))
            {
                let mut copies = live_templates::Templates::new(sps, scripts);
                for k in doc
                    .dom
                    .get_by_ref(sps)
                    .map(|i| i.children().to_vec())
                    .unwrap_or_default()
                {
                    let c = doc.dom.clone_within(k);
                    doc.dom.transfer_within(c, scripts);
                    copies.track_clone(doc, k, c);
                }
                live_templates = Some(copies);
            }
            doc.mark_tree(scripts);
        }
        // Roblox creates the local PlayerGui before ReplicatedFirst / client
        // scripts run; the server's PlayerGui binds into this unmapped one
        // when it arrives (`Live::create`, matching Play Solo's `arrive`).
        // Without it, an early `LocalPlayer:WaitForChild("PlayerGui")` yielded
        // until the server sent its own container.
        if doc.find_child(player, "PlayerGui").is_none() {
            let gui = doc.dom.insert(
                player,
                InstanceBuilder::new("PlayerGui").with_name("PlayerGui"),
            );
            doc.mark_tree(gui);
        }
        // Workspace.CurrentCamera, Custom — the PlayerModule's cameras drive it.
        if let Some(ws) = doc.workspace() {
            let has = matches!(doc.prop(ws, "CurrentCamera"), Some(Variant::Ref(c)) if doc.exists(c));
            let cam = if has {
                match doc.prop(ws, "CurrentCamera") {
                    Some(Variant::Ref(c)) => Some(c),
                    _ => None,
                }
            } else {
                Some(doc.dom.insert(
                    ws,
                    InstanceBuilder::new("Camera")
                        .with_name("Camera")
                        .with_property("FieldOfView", mech::FOV_DEG)
                        .with_property("CameraType", Variant::Enum(rbx_dom_weak::types::Enum::from_u32(mech::CAMERA_TYPE_CUSTOM))),
                ))
            };
            if let Some(cam) = cam {
                if !has {
                    if let Some(i) = doc.dom.get_by_ref_mut(ws) {
                        i.properties
                            .insert(ustr("CurrentCamera"), Variant::Ref(cam));
                    }
                    doc.mark_prop(ws, ustr("CurrentCamera"));
                }
            }
        }
        // The scripts to start: LocalScripts and Client RunContext Scripts,
        // excluding the CoreScripts the patch installed.
        let mut local = client_scripts(doc, &[doc.find_child(root, "ReplicatedFirst"), Some(player)]);
        let services: Vec<Ref> = doc
            .dom
            .get_by_ref(root)
            .map(|r| {
                r.children()
                    .iter()
                    .copied()
                    .filter(|&c| {
                        doc.dom
                            .get_by_ref(c)
                            .is_some_and(|i| i.class != "CoreGui" && i.class != "CorePackages")
                    })
                    .collect()
            })
            .unwrap_or_default();
        for svc in services {
            if doc.dom.get_by_ref(svc).is_none() {
                continue;
            }
            for i in doc.dom.descendants_of(svc) {
                if i.class == "Script"
                    && rustudio_render::scene::enum_u32(doc.prop(i.referent(), "RunContext")) == Some(2)
                    && script_enabled(doc, i.referent())
                    && !local.contains(&i.referent())
                {
                    local.push(i.referent());
                }
            }
        }
        let name = doc
            .dom
            .get_by_ref(player)
            .map(|i| i.name.clone())
            .unwrap_or_else(|| "?".to_string());
        // Read after the insert above, so this says whether PlayerScripts is
        // *there now* — which is what the log line is about.
        let has_scripts_now = doc.find_child(player, "PlayerScripts").is_some();
        // The `UserId` the match was actually made on, read out of the world
        // rather than assumed: a bind that says `LocalPlayer = me` without
        // saying which number it matched is a bind that cannot be checked from
        // a phone log.
        let matched_uid = doc
            .dom
            .get_by_ref(player)
            .and_then(|i| match i.properties.get(&ustr("UserId")) {
                Some(Variant::Int64(v)) => Some(*v as u64),
                Some(Variant::Int32(v)) => Some(*v as u64),
                _ => None,
            });
        (Some(player), name, local, has_scripts_now, matched_uid)
        };
        if no_player_yet {
            // Said once, not once a frame, and with the count that says what is
            // missing: `Players` with no Player in it yet, or a Player whose
            // UserId is not ours.
            //
            // **Every `Players`, with its children**, not just the first. A
            // document can hold two — the one `ensure_services` made and one a
            // batch inserted beside it (the 9,200-instance report) — and the
            // bind above searched for the first, which was the empty one.
            // Reporting them all, with the name and UserId of each Player, is
            // what says which of the two the server filled, and with which uid.
            // (`live.rs` binds a service's create to the existing instance now,
            // so a document that reaches here with two of them is the evidence
            // that something else still can.)
            let (players, count, dump) = {
                let doc = &self.doc;
                let root = doc.dom.root_ref();
                let mut dump = Vec::new();
                let mut count = 0;
                let mut first = false;
                for (index, service) in doc
                    .dom
                    .get_by_ref(root)
                    .map(|i| i.children().to_vec())
                    .unwrap_or_default()
                    .into_iter()
                    .enumerate()
                    .filter(|(_, r)| doc.class_of(*r).is_some_and(|k| k == "Players"))
                {
                    first = true;
                    let mut uids = Vec::new();
                    for child in doc
                        .dom
                        .get_by_ref(service)
                        .map(|i| i.children().to_vec())
                        .unwrap_or_default()
                    {
                        // `class_of` is a `Ustr`, and `!= "Player"` does not
                        // compare a `Ustr` with a `&str` (E0308 at the `?`).
                        if !doc.class_of(child).is_some_and(|k| k == "Player") {
                            continue;
                        }
                        count += 1;
                        let uid = doc.dom.get_by_ref(child).and_then(|i| {
                            match i.properties.get(&ustr("UserId")) {
                                Some(Variant::Int64(v)) => Some(*v as u64),
                                Some(Variant::Int32(v)) => Some(*v as u64),
                                _ => None,
                            }
                        });
                        uids.push(format!("{:?}:{uid:?}", doc.dom.get_by_ref(child).map(|i| i.name.clone())));
                    }
                    dump.push(format!("[{index}] {} Player(s) {uids:?}", uids.len()));
                }
                (first, count, dump.join(" "))
            };
            if !live_wait_logged {
                log::info!(
                    "Live: no LocalPlayer yet: account_uid={uid:?} players_service={players} \
                     player_count={count} services: {dump}"
                );
                self.info(format!(
                    "Live: our Player (by UserId {:?}) is not in the world yet ({} Player(s) there{}); \
                     LocalPlayer binds when it arrives",
                    uid,
                    count,
                    if players { "" } else { ", no Players service" }
                ));
                // (`live_wait_logged` itself was set on entry: this function
                // runs every frame until the Player arrives, and the flag is
                // what keeps the line to once.)
            }
            return;
        }
        let player = player_ref.expect("successful bind has a Player");
        // If the replicated join snapshot already set `Player.Character` before
        // `PlayerScripts` start, scripts like `RbxCharacterSounds` immediately
        // bind `player.Character` on startup; firing `CharacterAdded` again on
        // the very next `bind_live_character()` call double-binds the same root
        // and hits `AtomicBinding:114: assertion failed!`. Record the already-
        // present character as notified and start its own scripts directly.
        let initial_char = match self.doc.prop(player, "Character") {
            Some(Variant::Ref(c)) if self.doc.exists(c) => Some(c),
            _ => None,
        };
        if let Some(s) = self.play.as_mut() {
            // In a real join this is the replicated client-side Player, not a
            // Play Solo server-side player. Character binding and the live
            // signal bridge both use this ref.
            s.player = player;
            if initial_char.is_some() {
                s.live_notified_character = initial_char;
            }
            if live_templates.is_some() || s.live_templates.is_none() {
                s.live_templates = live_templates;
            }
        }
        self.sync_view_size();
        if !live_added.is_empty() {
            self.info(format!(
                "Live: inserted default PlayerScripts templates: {}",
                live_added.join(", ")
            ));
        }
        if let Some(note) = &live_insert_note {
            self.warn(format!("Live: default PlayerScripts insert failed: {note}"));
        }
        // Start them on the client side. `start_collected` is idempotent per
        // ref, so a re-entry after a respawn starts nothing twice.
        let started = local.len();
        self.with_side(Side::Client, |rt, _, _| {
            for r in local {
                rt.start_collected(r);
            }
            if let Some(character) = initial_char {
                rt.spawn_global("__rs_character_appearance_loaded", vec![rt.inst(player), rt.inst(character)]);
                rt.start_scripts_in(character);
            }
            rt.dispatch();
        });
        // Whose simulation is whose, said out loud with the count that decides
        // it: everything the server owns is drawn from replication, and the
        // parts listed as ours are the ones this client actually moves.
        //
        // The answer changes over the next second — the server hands a player
        // its character's assembly, and characters stream in part by part — so
        // the same line is repeated once more after a second with a "now"
        // prefix. One line at bind time is what the last round logged, and it
        // said nothing about whether anything was ours.
        let (ours, theirs) = self.ownership_counts();
        self.info(format!(
            "Live: Players.LocalPlayer = {name} (UserId {}), {started} eligible client script(s) attempted{}; \
             physics by network ownership: {ours} part(s) simulated here, {theirs} the server's (replicated)",
            uid.unwrap_or(0),
            if has_scripts_now {
                ""
            } else {
                " (PlayerScripts was not in the world yet)"
            }
        ));
        // The same four facts to logcat, where a phone's report is actually
        // read: which `Player` was bound, the two numbers that had to match for
        // it to be *ours*, whether a `Character` is already in the world, and
        // how much of `Workspace` has streamed. The Output line above says the
        // join worked; this says why it did or did not, in one grep-able line.
        {
            let (character, parts, cframe) = self.live_world_facts();
            log::info!(
                "Live: LocalPlayer bind: player={player_ref:?} name={name} account_uid={uid:?} \
                 player_uid={matched_uid:?} uid_match={} character={character:?} \
                 workspace_parts={parts} parts_with_cframe={cframe}",
                // A server that replicated no `UserId` is not a mismatch: the
                // comparison is unavailable, and the account's number is the
                // only one in the line.
                matched_uid.map_or("unknown", |id| if Some(id) == uid {
                    "yes"
                } else {
                    "no"
                }),
            );
        }
        if let Some(s) = self.play.as_mut() {
            s.live_bound = true;
            // (the clock starts here: the ownership re-print is due a second
            // later, when the server has had time to hand the character over)
            s.live_ownership_at.get_or_insert(s.time);
        }
        // CoreScripts, if the patch gave any: a joined place needs the player
        // module, which is what binds the camera to the character. The
        // `OnServerInvoke` answers come first, because `SettingsHub` asks
        // `RobloxReplicatedStorage.GetServerVersion` while the CoreScripts
        // start and a `RemoteFunction` with no handler on either side raises
        // inside Roblox's own settings module (setup_client_player does the
        // same before its `start_core_scripts`; a live client has no server
        // script to answer, so the stub runs on the client's identity).
        let core = self
            .play
            .as_mut()
            .and_then(|s| s.live_core.take())
            .or(core.take().map(|c| c));
        if let Some(Ok((installed, note))) = core {
            self.info(note);
            let _ = self.run_luau_as(
                Side::Client,
                r#"
                    local rrs = game:GetService("RobloxReplicatedStorage")
                    local gv = rrs:FindFirstChild("GetServerVersion")
                    if gv then gv.OnServerInvoke = function() return "0.748.0.7481526" end end
                    local gc = rrs:FindFirstChild("GetServerChannel")
                    if gc then gc.OnServerInvoke = function() return "LIVE" end end
                "#,
                rustudio_engine::runtime::security::CORE,
            );
            let started = self
                .with_side(Side::Client, |rt, _, _| rt.start_core_scripts(installed));
            match started {
                Some(Ok(())) => {
                    if let Some(s) = self.play.as_mut() {
                        s.game.core_scripts_started = true;
                    }
                    self.info("Live: CoreScripts started on the client (fallback HUD stays until the real TopBar mounts)");
                }
                Some(Err(e)) => self.error(format!("Live: CoreScripts: {e}")),
                None => self.warn("Live: CoreScripts could not be started (no client runtime)"),
            }
        } else if let Some(Err(e)) = core {
            self.error(format!("Live: CoreScripts: {e}"));
        }
    }

    fn setup_client_player(
        &mut self,
        core: Option<Result<(rustudio_core::core_scripts::Installed, String), String>>,
    ) {
        let Some(s) = self.play.as_ref() else { return };
        let Some(cplayer) = s.map.s2c.get(&s.player).copied() else {
            return;
        };
        let mut local = Vec::new();
        if let Some(cdoc) = self.play.as_mut().and_then(|s| s.other_doc.as_mut()) {
            let root = cdoc.dom.root_ref();
            if let Some(players) = cdoc.find_child(root, "Players") {
                if let Some(i) = cdoc.dom.get_by_ref_mut(players) {
                    i.properties
                        .insert(ustr("LocalPlayer"), Variant::Ref(cplayer));
                }
                cdoc.mark_prop(players, ustr("LocalPlayer"));
            }
            // Every client has a Workspace.CurrentCamera (Roblox makes one if the place has none).
            if let Some(ws) = cdoc.workspace() {
                let has = matches!(cdoc.prop(ws, "CurrentCamera"), Some(Variant::Ref(c)) if cdoc.exists(c));
                if !has {
                    let cam = cdoc.find_child(ws, "Camera").unwrap_or_else(|| {
                        cdoc.dom.insert(
                            ws,
                            InstanceBuilder::new("Camera")
                                .with_name("Camera")
                                .with_property("FieldOfView", mech::FOV_DEG),
                        )
                    });
                    if let Some(i) = cdoc.dom.get_by_ref_mut(ws) {
                        i.properties
                            .insert(ustr("CurrentCamera"), Variant::Ref(cam));
                    }
                    cdoc.mark_tree(cam);
                }
                // A joining client's camera is Custom (the PlayerModule's
                // cameras drive it), whatever the edit camera was saved as.
                if let Some(Variant::Ref(cam)) = cdoc.prop(ws, "CurrentCamera") {
                    if let Some(i) = cdoc.dom.get_by_ref_mut(cam) {
                        i.properties.insert(
                            ustr("CameraType"),
                            Variant::Enum(rbx_dom_weak::types::Enum::from_u32(
                                mech::CAMERA_TYPE_CUSTOM,
                            )),
                        );
                    }
                    cdoc.mark_prop(cam, ustr("CameraType"));
                }
            }
            // The client makes its own PlayerGui as it joins, so it is there
            // when ReplicatedFirst's LocalScripts start [verified: Studio
            // 0.747 Preloaded::loadFromBuffer calls Player::createPlayerGui
            // (none made when one exists) on the local player; ReplicatedFirst
            // ::setAllInstancesHaveReplicated starts the scripts without
            // waiting for one]. The server's arrives as this one
            // (replicate::arrive).
            let has_gui = cdoc.dom.get_by_ref(cplayer).is_some_and(|i| {
                i.children().iter().any(|k| cdoc.dom.get_by_ref(*k).is_some_and(|c| c.class == "PlayerGui"))
            });
            if !has_gui {
                let gui = cdoc.dom.insert(cplayer, InstanceBuilder::new("PlayerGui").with_name("PlayerGui"));
                cdoc.mark_tree(gui);
            }
            let scripts = cdoc.dom.insert(
                cplayer,
                InstanceBuilder::new("PlayerScripts").with_name("PlayerScripts"),
            );
            if let Some(sps) = cdoc
                .find_child(root, "StarterPlayer")
                .and_then(|sp| cdoc.find_child(sp, "StarterPlayerScripts"))
            {
                for k in cdoc
                    .dom
                    .get_by_ref(sps)
                    .map(|i| i.children().to_vec())
                    .unwrap_or_default()
                {
                    let c = cdoc.dom.clone_within(k);
                    cdoc.dom.transfer_within(c, scripts);
                }
            }
            cdoc.mark_tree(scripts);
            // ReplicatedFirst's LocalScripts run before anything else on the
            // client (Roblox docs, ReplicatedFirst; Studio Play agrees), so a
            // loading cover they parent is already there when the
            // PlayerScripts / PlayerGui scripts look for it.
            local = client_scripts(
                cdoc,
                &[cdoc.find_child(root, "ReplicatedFirst"), Some(cplayer)],
            );
            // RunContext = Client Scripts run anywhere replicated (skip
            // client-only CoreGui / CorePackages installed from the patch).
            let services: Vec<Ref> = cdoc
                .dom
                .get_by_ref(root)
                .map(|r| {
                    r.children()
                        .iter()
                        .copied()
                        .filter(|&c| {
                            cdoc.dom
                                .get_by_ref(c)
                                .is_some_and(|i| i.class != "CoreGui" && i.class != "CorePackages")
                        })
                        .collect()
                })
                .unwrap_or_default();
            for svc in services {
                for i in cdoc.dom.descendants_of(svc) {
                    if i.class == "Script"
                        && rustudio_render::scene::enum_u32(cdoc.prop(i.referent(), "RunContext")) == Some(2)
                        && script_enabled(cdoc, i.referent())
                        && !local.contains(&i.referent())
                    {
                        local.push(i.referent());
                    }
                }
            }
        }
        self.sync_view_size();
        match core {
            Some(Ok((installed, note))) => {
                self.info(note);
                // Attach server handlers for RobloxReplicatedStorage version queries.
                let _ = self.run_luau_as(
                    Side::Server,
                    r#"
                    local rrs = game:GetService("RobloxReplicatedStorage")
                    local gv = rrs:FindFirstChild("GetServerVersion")
                    if gv then gv.OnServerInvoke = function() return "0.747.0.7470000" end end
                    local gc = rrs:FindFirstChild("GetServerChannel")
                    if gc then gc.OnServerInvoke = function() return "LIVE" end end
                    "#,
                    rustudio_engine::runtime::security::CORE,
                );
                let started = self.with_side(Side::Client, |rt, _, _| rt.start_core_scripts(installed));
                match started {
                    Some(Ok(())) => {
                        if let Some(s) = self.play.as_mut() {
                            s.game.core_scripts_started = true;
                        }
                    }
                    Some(Err(e)) => self.error(format!("CoreScripts: {e}")),
                    None => {}
                }
            }
            Some(Err(e)) => self.error(e),
            None => {}
        }
        self.with_side(Side::Client, |rt, _, _| {
            for r in local {
                rt.start_collected(r);
            }
            rt.dispatch();
        });
    }

    /// Frees what each side's scripts can no longer reach (Runtime::collect),
    /// twice a second, and drops the freed instances from the replication
    /// pairs. Roblox's Lua GC does the same; without it every tracer, hole
    /// and effect part a game ever made stayed in memory for the session.
    fn collect_garbage(&mut self, dt: f32, host: &dyn GameHost) {
        let Some(s) = self.play.as_mut() else { return };
        s.memstats_frames += 1;
        s.memstats_worst = s.memstats_worst.max(dt);
        let pass = s.time - s.gc_at >= rustudio_core::mech::GC_INTERVAL;
        {
            let _sc = rustudio_core::bench::scope("p9_gc_step");
            for side in [Side::Server, Side::Client] {
                self.with_side(side, |rt, _, _| rt.gc_step(dt as f64));
            }
        }
        let Some(s) = self.play.as_mut() else { return };
        if !pass {
            return;
        }
        s.gc_at = s.time;
        let fallen = std::mem::take(&mut s.engine_orphans);
        let player = s.player;
        let model = s.character.as_ref().map(|c| c.model).unwrap_or_else(Ref::none);
        let due = rustudio_engine::runtime::memstats_on() && s.time - s.memstats_at >= 5.0;
        let _sc = rustudio_core::bench::scope("p9_collect");
        let (server_freed, srv) = self
            .with_side(Side::Server, |rt, _, map| {
                for r in &fallen {
                    rt.note_orphan(*r);
                }
                // (Plugin roots and the objects plugins made stay: src/plugin_host.)
                let plugin_pins = host.plugin_pins(&rt.lua);
                let freed = rt.collect(
                    &|r| r == player || r == model || map.s2c.contains_key(&r) || plugin_pins.contains(&r),
                    rustudio_core::mech::GC_BUDGET,
                );
                (freed.len(), if due { rt.mem_stats() } else { String::new() })
            })
            .unwrap_or_default();
        let (client_freed, cli) = self
            .with_side(Side::Client, |rt, _, map| {
                let plugin_pins = host.plugin_pins(&rt.lua);
                let freed = rt.collect(&|r| map.c2s.contains_key(&r) || plugin_pins.contains(&r), rustudio_core::mech::GC_BUDGET);
                map.forget_collected_client(&freed);
                (freed.len(), if due { rt.mem_stats() } else { String::new() })
            })
            .unwrap_or_default();
        let Some(s) = self.play.as_mut() else { return };
        if !due {
            return;
        }
        let span = (s.time - s.memstats_at).max(1e-3);
        let fps = s.memstats_frames as f64 / span;
        let worst = s.memstats_worst * 1000.0;
        s.memstats_at = s.time;
        s.memstats_frames = 0;
        s.memstats_worst = 0.0;
        let rss = rustudio_core::platform::resident_bytes().map(|b| (b / 1024).to_string()).unwrap_or_default();
        let time = s.time;
        let (rs2c, rc2s) = (s.map.s2c.len(), s.map.c2s.len());
        eprintln!(
            "MEMSTATS t={time:.0} rss_kb={rss} fps={fps:.1} worst_ms={worst:.0} gc_freed={server_freed}/{client_freed} rep={rs2c}/{rc2s} | server {srv} | client {cli}"
        );
    }

    /// Streams queued server changes to the client, within the frame's
    /// replication budget (`replicate::apply_budgeted`).
    fn replicate(&mut self) {
        self.replicate_with(true);
    }

    /// Applies every waiting server change now: engine steps that read the
    /// client copy right after (player join, character spawn).
    fn replicate_now(&mut self) {
        self.replicate_with(false);
    }

    fn replicate_with(&mut self, budgeted: bool) {
        let (mut ops, requests) = match self.server_world() {
            Some(w) => (std::mem::take(&mut w.rep), std::mem::take(&mut w.stream_requests)),
            None => return,
        };
        let Some(play) = self.play.as_ref().filter(|p| p.client.is_some()) else { return };
        let streaming = play.map.streaming();
        if !streaming && ops.is_empty() && play.map.backlog() == 0 {
            return;
        }
        let player = play.player;
        self.with_side(Side::Client, |rt, server, map| {
            if let Some(server) = server {
                if streaming {
                    replicate::update_streaming(server, rt, map, player, &mut ops, requests);
                }
                if budgeted {
                    replicate::apply_budgeted(server, rt, map, ops);
                } else {
                    replicate::apply(server, rt, map, ops);
                }
                if streaming {
                    replicate::finish_streaming(server, rt, map);
                }
            }
            let _sc = rustudio_core::bench::scope("rep_dispatch");
            rt.dispatch();
        });
    }

    /// Legacy button input can reach server Scripts in the player's
    /// replicated PlayerGui during local Play.
    fn fire_server_gui_buttons(&mut self, buttons: Vec<GuiEvent>) {
        if buttons.is_empty() {
            return;
        }
        // A live client has no in-process server to receive this Play Solo
        // forwarding. Its LocalScripts receive the GUI events above and can
        // send RemoteEvents through the live transport. Replicated legacy
        // button signals also go through the schema-validated native path.
        if self.play.as_ref().is_some_and(|s| s.mode == RunMode::Client) {
            for event in buttons {
                let GuiEvent::Fire(button, name, args) = event else { continue };
                let replicated = self.doc.replicated_peer.contains_key(&button);
                let is_button = self.doc.class_of(button).is_some_and(|class| doc::is_a(&class, "GuiButton"));
                if name == "MouseButton1Click" {
                    // Counts only: do not record the button's identity, text, or coordinates.
                    static CLICKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                    if CLICKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                        log::info!("live: GUI primary click produced; gui_button={is_button}; replicated={replicated}");
                    }
                }
                if !replicated || !is_button { continue; }
                let mut numbers = Vec::new();
                let mut valid = true;
                for arg in args {
                    match arg {
                        GuiArg::Num(n) if n.is_finite() && n >= i32::MIN as f64 && n <= i32::MAX as f64 => numbers.push(n as i32),
                        _ => { valid = false; break; }
                    }
                }
                if valid {
                    if let Some(play) = self.play.as_mut() {
                        if play.game.live_interactions.len() < 256 {
                            play.game.live_interactions.push((button, name, numbers));
                        }
                    }
                }
            }
            return;
        }
        let Some(gui) = self.play.as_ref()
            .and_then(|s| self.doc.find_child(s.player, "PlayerGui"))
        else {
            return;
        };
        self.with_side(Side::Server, |rt, _, map| {
            for event in buttons {
                let GuiEvent::Fire(client, name @ ("MouseButton1Down" | "MouseButton1Click"), args) = event else {
                    continue;
                };
                let Some(server) = map.c2s.get(&client).copied() else {
                    continue;
                };
                let owned_button = rt.world_mut().is_some_and(|w| {
                    w.d().class_of(server).is_some_and(|class| doc::is_a(&class, "GuiButton"))
                        && w.d().is_ancestor(gui, server)
                });
                if owned_button {
                    let args = args.into_iter().filter_map(|arg| match arg {
                        GuiArg::Num(n) => Some(Value::Number(n)),
                        _ => None,
                    }).collect();
                    rt.fire(server, name, args);
                }
            }
            rt.dispatch();
        });
    }

    /// Carries remote calls across: client → server first (so replies can
    /// come back in the same frame), then server → client.
    fn deliver_remotes(&mut self) {
        // Live clients have no in-process server: draining here silently lost
        // every client call. Their network handover consumes the outbox.
        if self.play.as_ref().is_some_and(|s| s.mode == RunMode::Client) {
            return;
        }
        let Some(player) = self.play.as_ref().map(|p| p.player) else {
            return;
        };
        for _ in 0..2 {
            let to_server = self
                .client_world()
                .map(|w| std::mem::take(&mut w.outbox))
                .unwrap_or_default();
            rustudio_engine::runtime::domains::services::perf::remotes(false, &to_server);
            if std::env::var_os("RUSTUDIO_GUI_DEBUG").is_some() {
                for m in &to_server {
                    let name = self
                        .play_other_doc()
                        .and_then(|d| d.dom.get_by_ref(m.inst).map(|i| i.name.clone()))
                        .unwrap_or_default();
                    let mapped = self
                        .play
                        .as_ref()
                        .is_some_and(|s| s.map.c2s.contains_key(&m.inst));
                    self.info(format!(
                        "[remote] client → server {name} ({:?}) mapped={mapped} args={:?}",
                        m.kind, m.args
                    ));
                }
            }
            if !to_server.is_empty() {
                self.with_side(Side::Server, |rt, _, map| {
                    let m: &RepMap = map;
                    let c2s = |c: Ref| m.c2s.get(&c).copied();
                    for msg in to_server {
                        if let RemoteKind::Reply(id, ok) = msg.kind {
                            rt.finish_invoke(id, ok, &msg.args, &c2s);
                            continue;
                        }
                        let Some(remote) = m.c2s.get(&msg.inst).copied() else {
                            continue;
                        };
                        match msg.kind {
                            RemoteKind::Event if rustudio_engine::runtime::domains::web_social::is_engine_msg(&msg.args) => {
                                rustudio_engine::runtime::domains::web_social::engine_message(rt,remote,player,&msg.args,&c2s)
                            }
                            RemoteKind::Event if rustudio_engine::runtime::domains::gui_input::is_engine_msg(&msg.args) => {
                                rustudio_engine::runtime::domains::gui_input::engine_message(rt, remote, player, &msg.args, &c2s)
                            }
                            RemoteKind::Event => rt.deliver_event(
                                remote,
                                "OnServerEvent",
                                Some(player),
                                &msg.args,
                                &c2s,
                            ),
                            RemoteKind::Invoke(id) => {
                                rt.serve_invoke(remote, player, id, &msg.args, &c2s)
                            }
                            RemoteKind::Reply(..)
                            | RemoteKind::ClientReply(..)
                            | RemoteKind::ToolParent(..)
                            | RemoteKind::ServerEquipTool(..)
                            | RemoteKind::ToolSignal(..)
                            | RemoteKind::RightGripCreate { .. }
                            | RemoteKind::RightGripProp(..)
                            | RemoteKind::RightGripRemove => {}
                        }
                    }
                    rt.dispatch();
                });
            }
            self.replicate();
            let to_client = self
                .server_world()
                .map(|w| std::mem::take(&mut w.outbox))
                .unwrap_or_default();
            // Behind the replication sent before them (Roblox keeps one order).
            let to_client = match self.play.as_mut() {
                Some(s) => s.map.gate_remotes(to_client),
                None => to_client,
            };
            rustudio_engine::runtime::domains::services::perf::remotes(true, &to_client);
            if to_client.is_empty() {
                if self.client_world().is_none_or(|w| w.outbox.is_empty()) {
                    break;
                }
                continue;
            }
            self.with_side(Side::Client, |rt, _, map| {
                let m: &RepMap = map;
                let s2c = |s: Ref| m.s2c.get(&s).copied();
                for msg in to_client {
                    match msg.kind {
                        RemoteKind::Event if rustudio_engine::runtime::domains::web_social::is_engine_msg(&msg.args) => {
                            if let Some(remote)=m.s2c.get(&msg.inst).copied() {
                                rustudio_engine::runtime::domains::web_social::engine_message(rt,remote,Ref::none(),&msg.args,&s2c);
                            }
                        }
                        RemoteKind::Event => {
                            if let Some(remote) = m.s2c.get(&msg.inst).copied() {
                                rt.deliver_event(remote, "OnClientEvent", None, &msg.args, &s2c);
                            }
                        }
                        RemoteKind::Reply(id, ok) => rt.finish_invoke(id, ok, &msg.args, &s2c),
                        RemoteKind::ClientReply(..)
                        | RemoteKind::ToolParent(..)
                        | RemoteKind::ServerEquipTool(..)
                        | RemoteKind::ToolSignal(..)
                        | RemoteKind::RightGripCreate { .. }
                        | RemoteKind::RightGripProp(..)
                        | RemoteKind::RightGripRemove => {}
                        RemoteKind::Invoke(id) => {
                            if let Some(remote) = m.s2c.get(&msg.inst).copied() {
                                rt.serve_client_invoke(remote, id, &msg.args, &s2c);
                            }
                        }
                    }
                }
                rt.dispatch();
            });
        }
    }

    /// Where characters appear: the capsule centre above the first enabled
    /// SpawnLocation, and the yaw they face there: the spawn's own facing,
    /// as Roblox keeps the SpawnLocation's rotation (about Y) for the root.
    fn character_spawn_point(&self) -> (Vec3, f32) {
        // Test Here: where the camera was when the test started.
        if let Some(p) = self.play_here {
            return (p, 0.0);
        }
        let d = &self.doc;
        // A team player spawns on a Neutral spawn or one in the team's colour.
        let player = self.play.as_ref().map(|p| p.player).filter(|p| p.is_some());
        let team_color = player
            .filter(|p| !matches!(d.prop(*p, "Neutral"), Some(Variant::Bool(true))))
            .and_then(|p| d.prop(p, "TeamColor"));
        let fits = |s: Ref| match &team_color {
            None => true,
            Some(c) => {
                !matches!(d.prop(s, "Neutral"), Some(Variant::Bool(false)))
                    || d.prop(s, "TeamColor").as_ref() == Some(c)
            }
        };
        if let Some(ws) = d.workspace() {
            for i in d.dom.descendants_of(ws) {
                if i.class == "SpawnLocation"
                    && !matches!(d.prop(i.referent(), "Enabled"), Some(Variant::Bool(false)))
                    && fits(i.referent())
                {
                    if let Some(xf) = rustudio_render::scene::xform_of(d, i.referent()) {
                        let size = rustudio_render::scene::vec3_of(d.prop(i.referent(), "Size"))
                            .unwrap_or(Vec3::ONE);
                        let top = xf.pos + Vec3::Y * (size.y * 0.5);
                        // rot_y(yaw) * -Z = (-sin yaw, 0, -cos yaw).
                        let look = xf.rot * Vec3::NEG_Z;
                        let yaw = if look.x.abs() + look.z.abs() > 1e-4 {
                            (-look.x).atan2(-look.z)
                        } else {
                            0.0
                        };
                        return (
                            top + Vec3::Y
                                * (mech::CHARACTER_HALF_HEIGHT + mech::CHARACTER_RADIUS + 0.5),
                            yaw,
                        );
                    }
                }
            }
        }
        (Vec3::new(0.0, mech::NO_SPAWN_HEIGHT, 0.0), 0.0)
    }

    /// The Humanoid's settings come from StarterPlayer (Character* properties).
    fn humanoid_builder(&self) -> InstanceBuilder {
        let d = &self.doc;
        let sp = d.find_child(d.dom.root_ref(), "StarterPlayer");
        let f =
            |name: &str, default: f32| sp.and_then(|s| f32_of(d.prop(s, name))).unwrap_or(default);
        let use_power = sp
            .map(|s| {
                matches!(
                    d.prop(s, "CharacterUseJumpPower"),
                    Some(Variant::Bool(true))
                )
            })
            .unwrap_or(false);
        InstanceBuilder::new("Humanoid")
            .with_name("Humanoid")
            .with_property("Health", 100.0f32)
            .with_property("MaxHealth", 100.0f32)
            .with_property("WalkSpeed", f("CharacterWalkSpeed", mech::WALK_SPEED))
            .with_property("JumpHeight", f("CharacterJumpHeight", mech::JUMP_HEIGHT))
            .with_property("JumpPower", f("CharacterJumpPower", mech::JUMP_POWER))
            .with_property("UseJumpPower", use_power)
            .with_property(
                "MaxSlopeAngle",
                f("CharacterMaxSlopeAngle", mech::MAX_SLOPE_DEG),
            )
            // Spawned characters carry an Animator (Animate finds it with
            // FindFirstChildOfClass).
            .with_child(InstanceBuilder::new("Animator").with_name("Animator"))
    }

    fn spawn_character(&mut self) {
        // The remote server alone creates a joined player's character. A
        // local spawn would replace its replicated Character with a second,
        // client-only rig and steal the camera and controls.
        if self.play.as_ref().is_some_and(|s| s.mode == RunMode::Client) {
            return;
        }
        let Some(player) = self.play.as_ref().map(|p| p.player).filter(|p| p.is_some()) else {
            self.warn("No character: the play session has no Player (Run has none; Play makes one)");
            return;
        };
        let Some(ws) = self.doc.workspace() else {
            self.warn("No character: the place has no Workspace to spawn it in");
            return;
        };
        let (mut rig_type, colors, scales) = self.character_look();
        // StarterPlayer.StarterCharacter: a Model with a Humanoid is cloned
        // as every player's character, without their avatar (as on Roblox).
        let starter = self.starter_character();
        if let Some((_, r)) = starter {
            rig_type = r;
        }
        let (_, source) = self.rig_choice();
        let rig_name = |r: RigType| if r == RigType::R15 { "R15" } else { "R6" };
        let mut why = format!(
            "Character: {} (from the {})",
            rig_name(rig_type),
            source.label()
        );
        if let (RigSource::Picker, Some(p)) = (source, self.place_rig()) {
            if p != rig_type {
                why.push_str(&format!("; the place asks for {}", rig_name(p)));
            }
        }
        if starter.is_some() {
            why = format!("Character: StarterPlayer.StarterCharacter ({})", rig_name(rig_type));
        }
        self.info(why);
        let humanoid = self.humanoid_builder();
        let custom_starter = starter.is_some();
        let name = self.player_name();
        let m = match starter {
            Some((sc, _)) => {
                let m = self.doc.dom.clone_within(sc);
                self.doc.dom.transfer_within(m, ws);
                if let Some(i) = self.doc.dom.get_by_ref_mut(m) {
                    i.name = name.clone();
                }
                // Animate finds the Animator with FindFirstChildOfClass.
                if let Some(h) = self
                    .doc
                    .dom
                    .get_by_ref(m)
                    .and_then(|_| self.doc.dom.descendants_of(m).find(|i| i.class == "Humanoid"))
                    .map(|i| i.referent())
                {
                    let has = self.doc.dom.get_by_ref(h).is_some_and(|i| {
                        i.children().iter().any(|c| self.doc.dom.get_by_ref(*c).is_some_and(|c| c.class == "Animator"))
                    });
                    if !has {
                        self.doc.dom.insert(h, InstanceBuilder::new("Animator").with_name("Animator"));
                    }
                }
                m
            }
            None => {
                let m = rig::insert_character(
                    &mut self.doc.dom,
                    ws,
                    &name,
                    rig_type,
                    &colors,
                    &scales,
                    humanoid,
                );
                // What the body is made of, for a report of a character that
                // can't be seen (the Studio files' meshes or the stand-in blocks).
                let (parts, meshes) = self
                    .doc
                    .dom
                    .get_by_ref(m)
                    .map(|i| {
                        i.children().iter().filter_map(|c| self.doc.dom.get_by_ref(*c)).fold((0usize, 0usize), |(p, mm), ch| {
                            (p + usize::from(doc::is_a(&ch.class, "BasePart")), mm + usize::from(&*ch.class == "MeshPart"))
                        })
                    })
                    .unwrap_or((0, 0));
                self.info(format!("Character body: {parts} parts, {meshes} of them MeshParts"));
                // Everything a player expects of the character comes from
                // Studio's content: the body with its face, Animate, and the
                // PlayerModule whose CameraModule follows it and whose
                // ControlModule moves it. Without, the game looks broken in
                // three ways at once; say which one it is.
                if meshes == 0 && rustudio_core::default_scripts::studio_dir().is_none() {
                    self.warn(concat!(
                        "Studio's content isn't installed yet, so this character is rustudio's stand-in: ",
                        "no face, no animations, and no camera or movement scripts follow it. ",
                        "The download that starts with rustudio ends with a \"Studio content … installed\" line above ",
                        "(or says what failed); stop and press Play again after it.",
                    ));
                }
                self.dress_character(m);
                // The avatar's equipped emotes (Humanoid:PlayEmote, /e, the
                // emote wheel read them from here).
                if let Some(look) = self.account.avatar().filter(|l| !l.emotes.is_empty()).cloned() {
                    if let Some(h) = self
                        .doc
                        .dom
                        .get_by_ref(m)
                        .and_then(|_| self.doc.dom.descendants_of(m).find(|i| i.class == "Humanoid"))
                        .map(|i| i.referent())
                    {
                        self.doc.dom.insert(h, rustudio_engine::avatar::emote_description(&look));
                    }
                }
                m
            }
        };
        // Studio's avatar joint upgrade (StarterPlayer.AvatarJointUpgrade):
        // an R15 default body's rig Motor6Ds become AnimationConstraints + ball
        // sockets; custom StarterCharacter models keep their authored Motor6Ds.
        if !custom_starter && rig_type == RigType::R15 && rig::joint_upgrade(&self.doc) {
            rig::upgrade_rig(&mut self.doc.dom, m);
        }
        // StarterCharacterScripts go into the character.
        let root_ref = self.doc.dom.root_ref();
        if let Some(scs) = self
            .doc
            .find_child(root_ref, "StarterPlayer")
            .and_then(|sp| self.doc.find_child(sp, "StarterCharacterScripts"))
        {
            for k in self
                .doc
                .dom
                .get_by_ref(scs)
                .map(|i| i.children().to_vec())
                .unwrap_or_default()
            {
                let c = self.doc.dom.clone_within(k);
                self.doc.dom.transfer_within(c, m);
            }
        }
        // Roblox's Health and Animate, unless the place brought its own.
        rustudio_core::default_scripts::insert_character_scripts(&mut self.doc, m, rig_type);
        // Animations (R15 only, as on Roblox): the avatar's packages unless
        // the game picks Standard, then the game's per-slot overrides and
        // custom clips (game_avatar.rs).
        if rig_type == RigType::R15 && starter.is_none() {
            let rules = rustudio_engine::game_avatar::rules(&self.doc);
            let client = self.account.shared_client();
            let mut packs = if rules.player_packs {
                self.account.avatar().map(|l| l.animations.clone()).unwrap_or_default()
            } else {
                Vec::new()
            };
            for (kind, id) in &rules.overrides {
                packs.retain(|p| &p.0 != kind);
                if *id > 0 {
                    match rustudio_engine::game_avatar::package(client.as_ref(), *id) {
                        Some(b) => packs.push((kind.clone(), *id, b)),
                        None => self.warn(format!("Game animation override {kind} {id} could not be downloaded")),
                    }
                }
            }
            let slots = rustudio_engine::avatar::put_on_animation_packs(&mut self.doc, m, &packs);
            if !slots.is_empty() {
                let whose = if rules.overrides.is_empty() { "Avatar" } else { "Avatar / game" };
                self.info(format!("{whose} animations: {}", slots.join(", ")));
            }
            let clips = rustudio_engine::avatar::put_on_custom_clips(&mut self.doc, m, &rules.clips);
            if !clips.is_empty() {
                self.info(format!("Game animation clips: {}", clips.join(", ")));
            }
        }
        if let Some(inst) = self.doc.dom.get_by_ref_mut(player) {
            inst.properties.insert(ustr("Character"), Variant::Ref(m));
        }
        self.doc.mark_prop(player, ustr("Character"));
        self.doc.mark_tree(m);
        let humanoid = self
            .doc
            .dom
            .get_by_ref(m)
            .and_then(|i| {
                i.children()
                    .iter()
                    .copied()
                    .find(|c| self.doc.class_of(*c).is_some_and(|k| k == "Humanoid"))
            })
            .unwrap_or_else(Ref::none);
        // Which parts collide, as on Studio's spawned character (round 22,
        // movement_probe: R15 HumanoidRootPart, UpperTorso, LowerTorso, Head;
        // R6 Torso, Head; limbs and R6's root don't). rustudio's controller
        // moves the body itself; scripts read these.
        let body: Vec<(Ref, bool)> = self
            .doc
            .dom
            .get_by_ref(m)
            .map(|i| i.children().to_vec())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|c| {
                let i = self.doc.dom.get_by_ref(c)?;
                doc::is_a(&i.class, "BasePart").then(|| (c, rig::studio_collides(&i.name, rig_type)))
            })
            .collect();
        for (c, on) in body {
            if let Some(i) = self.doc.dom.get_by_ref_mut(c) {
                i.properties.insert(ustr("CanCollide"), Variant::Bool(on));
            }
        }
        let (start, start_yaw) = self.character_spawn_point();
        let mut ch = self.character_at(m, rig_type, humanoid, start, start_yaw);
        let pose = character_pose(&ch, &HashMap::new());
        // Where it stands now: a script moving it before the first frame
        // (PivotTo at spawn) is a teleport too.
        ch.last_root = pose.iter().find(|(r, _)| *r == ch.rig.root).map(|(_, x)| *x);
        rig::write_pose(&mut self.doc, &pose, None);
        let parts: Vec<Ref> = self
            .doc
            .dom
            .get_by_ref(m)
            .map(|_| {
                self.doc
                    .dom
                    .descendants_of(m)
                    .filter(|i| doc::is_a(&i.class, "BasePart"))
                    .map(|i| i.referent())
                    .collect()
            })
            .unwrap_or_default();
        if let Some(p) = self.play.as_mut() {
            p.physics.skip.extend(parts.iter().copied());
            p.physics.refresh(parts);
            p.character = Some(ch);
            p.respawn_at = None;
            p.character_client_pending = None;
        }

        // Apply the player's StarterGear on each spawn. The first spawn
        // keeps the StarterPack copies that were made at player join.
        let first = self.play.as_ref().is_some_and(|s| s.spawns == 0);
        if let Some(s) = self.play.as_mut() {
            s.initial_spawn_frames = None;
            s.spawns += 1;
        }
        let tools = self.refill_backpack(player, first);

        // Publish the rig and Character ref before spawn callbacks can add children
        // to the rig. Such children follow the rig into the client replica.
        self.record(RepOp::Parent(m));
        self.record(RepOp::Prop(player, "Character".into()));
        let server_scripts = self.server_scripts(Some(m));
        let spawned = self.doc.dom.descendants_of(m).map(|i| i.referent()).collect();
        self.with_side(Side::Server, |rt, _, _| {
            rt.fire(player, "CharacterAdded", vec![rt.inst(m)]);
            rt.notify_prop(player, "Character");
            rt.notify_parent(m, Ref::none(), ws, spawned);
            rt.spawn_global("__rs_character_appearance_loaded", vec![rt.inst(player), rt.inst(m)]);
            rt.dispatch();
        });
        self.with_side(Side::Server, |rt, _, _| {
            for r in server_scripts {
                rt.start_collected(r);
            }
            rt.dispatch();
        });
        // Replicate the new character, then the client's CharacterAdded and LocalScripts.
        // (Its LocalScripts wait for CharacterAdded and the GUI's: `held` below.)
        self.with_side(Side::Client, |rt, _, _| {
            if let Some(mut w) = rt.world_mut() {
                w.hold_character_scripts = true;
            }
        });
        self.replicate_now();
        let held = self
            .with_side(Side::Client, |rt, _, _| {
                rt.world_mut()
                    .map(|mut w| {
                        w.hold_character_scripts = false;
                        std::mem::take(&mut w.held)
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        let (cplayer, cmodel) = match self.play.as_ref() {
            Some(s) => (s.map.s2c.get(&player).copied(), s.map.s2c.get(&m).copied()),
            None => (None, None),
        };
        let mut character_scripts = Vec::new();
        if let (Some(cp), Some(cm)) = (cplayer, cmodel) {
            let local = self
                .play
                .as_ref()
                .and_then(|s| {
                    let cd = s.other_doc.as_ref()?;
                    let mut under = vec![Some(cm)];
                    under.extend(tools.iter().map(|t| s.map.s2c.get(t).copied()));
                    Some(client_scripts(cd, &under))
                })
                .unwrap_or_default();
            // The client's camera follows the new character's Humanoid.
            let chum = self
                .play
                .as_ref()
                .and_then(|s| s.map.s2c.get(&humanoid).copied());
            let ccam = self
                .play
                .as_ref()
                .and_then(|s| s.other_doc.as_ref())
                .and_then(
                    |cd| match cd.workspace().and_then(|ws| cd.prop(ws, "CurrentCamera")) {
                        Some(Variant::Ref(c)) if cd.exists(c) => Some(c),
                        _ => None,
                    },
                );
            self.with_side(Side::Client, |rt, _, _| {
                if let (Some(cam), Some(h)) = (ccam, chum) {
                    if first {
                        // In Studio Play, the client's first character load (when
                        // CameraSubject was nil, e.g. CharacterAutoLoads = false)
                        // resets CurrentCamera.CameraType back to Custom so the
                        // default camera controller follows the new character even
                        // if a pre-spawn loading script set Scriptable. Subsequent
                        // respawns preserve CameraType.
                        rt.apply_prop(
                            cam,
                            "CameraType",
                            Variant::Enum(rbx_dom_weak::types::Enum::from_u32(
                                mech::CAMERA_TYPE_CUSTOM,
                            )),
                        );
                    }
                    rt.set(cam, "CameraSubject", rt.inst(h));
                }
                rt.fire(cp, "CharacterAdded", vec![rt.inst(cm)]);
                rt.dispatch();
            });
            character_scripts = held.into_iter().chain(local).collect();
        }
        // StarterGui into PlayerGui after CharacterAdded on both sides (Studio:
        // StarterGui's LocalScripts start after the client's CharacterAdded
        // and the deferred work it queued).
        let gui_copies = self.reset_player_gui(player, first);
        self.replicate_now();
        if let Some(cp) = cplayer {
            self.start_client_gui(cp, &gui_copies, first);
        }
        // Then the new character's (and its tools') LocalScripts: Studio Play's
        // client runs Added → the new GUI LocalScript → the new character
        // LocalScript (measured in Play).
        if !character_scripts.is_empty() {
            self.with_side(Side::Client, |rt, _, _| {
                for r in character_scripts {
                    rt.start_collected(r);
                }
                rt.dispatch();
            });
        }
    }

    /// A character spawn's PlayerGui reset on the server (measured in Studio
    /// Play): on a respawn everything there goes but the LayerCollectors with
    /// ResetOnSpawn false (a Folder too, made by a script or copied); the
    /// first spawn keeps what scripts made before it. Then StarterGui's
    /// children are copied in (a ResetOnSpawn false gui only the first time).
    /// Server Scripts in the copies start now; returns the copies for the
    /// client, whose LocalScripts start after its CharacterAdded.
    fn reset_player_gui(&mut self, player: Ref, first: bool) -> Vec<Ref> {
        let root = self.doc.dom.root_ref();
        let (Some(pg), Some(sg)) = (
            self.doc.find_child(player, "PlayerGui"),
            self.doc.find_child(root, "StarterGui"),
        ) else {
            return Vec::new();
        };
        let old: Vec<Ref> = self
            .doc
            .dom
            .get_by_ref(pg)
            .map(|i| i.children().to_vec())
            .unwrap_or_default()
            .into_iter()
            .filter(|c| !first && !kept_on_spawn(&self.doc, *c))
            .collect();
        self.with_side(Side::Server, |rt, _, _| {
            for c in &old {
                rt.apply_destroy(*c);
            }
        });
        let mut copies = Vec::new();
        for k in self.doc.dom.get_by_ref(sg).map(|i| i.children().to_vec()).unwrap_or_default() {
            if kept_on_spawn(&self.doc, k) && !first {
                continue;
            }
            let c = self.doc.dom.clone_within(k);
            self.doc.dom.transfer_within(c, pg);
            self.doc.mark_tree(c);
            self.record(RepOp::Parent(c));
            copies.push(c);
        }
        let scripts: Vec<Ref> = copies.iter().flat_map(|c| self.server_scripts(Some(*c))).collect();
        self.with_side(Side::Server, |rt, _, _| {
            for r in scripts {
                rt.start_collected(r);
            }
            rt.dispatch();
        });
        copies
    }

    /// The client's side of a PlayerGui reset, after its CharacterAdded:
    /// what it made there goes too unless kept (the server's went by replication),
    /// then the replicated StarterGui copies' LocalScripts start.
    fn start_client_gui(&mut self, cplayer: Ref, copies: &[Ref], first: bool) {
        let Some((gone, local)) = self.play.as_ref().and_then(|s| {
            let cd = s.other_doc.as_ref()?;
            let pg = cd.find_child(cplayer, "PlayerGui")?;
            let ccopies: Vec<Ref> = copies.iter().filter_map(|c| s.map.s2c.get(c).copied()).collect();
            let gone: Vec<Ref> = cd
                .dom
                .get_by_ref(pg)
                .map(|i| i.children().to_vec())
                .unwrap_or_default()
                .into_iter()
                .filter(|c| !first && !ccopies.contains(c) && !kept_on_spawn(cd, *c))
                .collect();
            let under: Vec<Option<Ref>> = ccopies.into_iter().map(Some).collect();
            Some((gone, client_scripts(cd, &under)))
        }) else {
            return;
        };
        self.with_side(Side::Client, |rt, _, _| {
            for c in gone {
                rt.apply_destroy(c);
            }
            for r in local {
                rt.start_collected(r);
            }
            rt.dispatch();
        });
    }

    /// StarterPlayer.StarterCharacter (a Model holding a Humanoid) and its
    /// rig type (UpperTorso = R15).
    /// The controller's view of character model `m` standing at `start`
    /// (capsule centre) facing `yaw`: a fresh spawn's or an adopted rig's.
    fn character_at(&self, m: Ref, rig_type: RigType, humanoid: Ref, start: Vec3, yaw: f32) -> Character {
        let rig = Rig::read(&self.doc, m);
        let root_lift =
            rig::root_height(&self.doc, m)
                - (mech::CHARACTER_HALF_HEIGHT + mech::CHARACTER_RADIUS + mech::CHARACTER_HOVER);
        Character {
            model: m,
            accessories_seen: usize::MAX,
            floor_material: 0,
            humanoid,
            rig,
            live_rig_members: self.doc.dom.descendants_of(m).map(|i| i.referent()).chain([m]).collect(),
            live_rig_diagnostic: None,
            rig_type,
            body: CharBody {
                pos: start,
                vel_y: 0.0,
                grounded: false,
                // Not just off a ledge: no coyote jump mid-air at spawn.
                air_time: f32::MAX,
                ..Default::default()
            },
            root_lift,
            yaw,
            velocity: Vec3::ZERO,
            dead: false,
            touching: HashSet::new(),
            touch_pairs: Default::default(),
            seat_seen: HashSet::new(),
            state: State::Freefall,
            landed_for: 0.0,
            last_speed: -1.0,
            last_root: None,
            seat: None,
            client_sit: false,
            shape: hum_shape(&self.doc, m, root_lift),
            hum_mode_left: false,
            pitch: 0.0,
            wall: None,
            seat_cooldown: 0.0,
            forced: None,
            forced_for: 0.0,
            last_move_speed: -1.0,
            ladder: None,
            ladder_wait: 0,
            dynamic: Default::default(),
            carried: HashSet::new(),
            live_outside_joints: Vec::new(),
        }
    }

    /// A server script's `Player.Character = model` (or nil), which Roblox
    /// treats as a spawn: the setter (runtime.rs) stored it and fired the old
    /// character's CharacterRemoving; here the old one goes — out of
    /// Workspace now, destroyed once the new one's CharacterAdded fired, as
    /// on a respawn — and the new model is the player's character: the
    /// controller moves it from where it stands, CharacterAdded fires on the
    /// server, then on the client once the model has replicated, with the
    /// camera on its Humanoid and its LocalScripts started
    /// (`character_client_half`). Nothing is cloned into it (no
    /// StarterCharacterScripts, Animate or Health) and the Backpack and
    /// PlayerGui stay: that is LoadCharacter's work, not the property's, as
    /// on Roblox (a custom rig brings its own scripts). A games's rig swap
    /// (`player.Character = someRig`) was dead to input before: the
    /// controller still moved the old model the script had destroyed.
    fn adopt_character(&mut self, player: Ref, m: Ref) {
        if self.play.as_ref().is_none_or(|s| s.player != player || s.player.is_none()) {
            return;
        }
        let old = self.play.as_ref().and_then(|s| s.character.as_ref()).map(|c| c.model);
        if m.is_some() && old == Some(m) {
            return;
        }
        if let Some(old) = old {
            // The client's CharacterRemoving (the server's fired in the
            // setter); the tool it held goes with it; its body leaves the
            // controller; it leaves Workspace.
            self.fire_character_removing_on(old, false, true);
            self.drop_equipped();
            self.unequip_client_tool_dropped();
            let parts: Vec<Ref> = self
                .doc
                .dom
                .descendants_of(old)
                .filter(|i| doc::is_a(&i.class, "BasePart"))
                .map(|i| i.referent())
                .collect();
            if let Some(s) = self.play.as_mut() {
                s.character = None;
                s.physics.remove_humanoid(old);
                s.physics.skip.retain(|x| !parts.contains(x));
                s.physics.refresh(parts.iter().copied());
                s.game.move_target = None;
            }
            if self.doc.exists(old) {
                self.with_side(Side::Server, |rt, _, _| {
                    rt.apply_parent(old, Ref::none());
                    rt.dispatch();
                });
            }
        }
        if let Some(s) = self.play.as_mut() {
            s.respawn_at = None;
            s.character_client_pending = None;
        }
        let destroy_old = |this: &mut Self| {
            if let Some(old) = old.filter(|o| this.doc.exists(*o)) {
                this.with_side(Side::Server, |rt, _, _| {
                    rt.apply_destroy(old);
                    rt.dispatch();
                });
            }
        };
        if m.is_none() || !self.doc.exists(m) {
            // Character = nil (or a model gone since): no character; the
            // client learns it the same way.
            destroy_old(self);
            self.record(RepOp::Prop(player, "Character".into()));
            return;
        }
        // Out of the NPCs if it stood in Workspace as one.
        self.npc_remove(m);
        let humanoid = self
            .doc
            .dom
            .get_by_ref(m)
            .and_then(|i| {
                i.children()
                    .iter()
                    .copied()
                    .find(|c| self.doc.class_of(*c).is_some_and(|k| k == "Humanoid"))
            })
            .unwrap_or_else(Ref::none);
        let root = self.doc.character_root(m);
        let root_xf = root.and_then(|r| rustudio_render::scene::xform_of(&self.doc, r));
        let name = self.doc.dom.get_by_ref(m).map(|i| i.name.clone()).unwrap_or_default();
        match (humanoid.is_some(), root_xf) {
            (true, Some(root_xf)) => {
                // R15 by its Humanoid.RigType, else by its torso.
                let rig_type = if self.doc.character_is_r15(m) {
                    RigType::R15
                } else {
                    RigType::R6
                };
                // Studio's limb collisions for the parts of its rigs; a custom
                // rig's other parts keep what they were saved with.
                let body: Vec<(Ref, bool)> = self
                    .doc
                    .dom
                    .get_by_ref(m)
                    .map(|i| i.children().to_vec())
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|c| {
                        let i = self.doc.dom.get_by_ref(c)?;
                        (doc::is_a(&i.class, "BasePart") && rig::is_standard_part(&i.name))
                            .then(|| (c, rig::studio_collides(&i.name, rig_type)))
                    })
                    .collect();
                for (c, on) in body {
                    if self.doc.prop(c, "CanCollide") != Some(Variant::Bool(on)) {
                        if let Some(i) = self.doc.dom.get_by_ref_mut(c) {
                            i.properties.insert(ustr("CanCollide"), Variant::Bool(on));
                        }
                        self.doc.mark_prop(c, ustr("CanCollide"));
                        self.record(RepOp::Prop(c, "CanCollide".into()));
                    }
                }
                let mut ch = self.character_at(m, rig_type, humanoid, Vec3::ZERO, 0.0);
                // Where it stands, facing where it faces (a script's PivotTo
                // before the write is where it starts, as on Roblox).
                ch.body.pos = root_xf.pos - Vec3::Y * ch.root_lift;
                ch.yaw = rustudio_physics::humanoid::yaw_of_look(-root_xf.rot.z_axis);
                ch.last_root = Some(root_xf);
                let parts: Vec<Ref> = self
                    .doc
                    .dom
                    .descendants_of(m)
                    .filter(|i| doc::is_a(&i.class, "BasePart"))
                    .map(|i| i.referent())
                    .collect();
                self.info(format!(
                    "Character: {name} ({}, set by a script)",
                    if rig_type == RigType::R15 { "R15" } else { "R6" }
                ));
                if let Some(p) = self.play.as_mut() {
                    p.physics.skip.extend(parts.iter().copied());
                    p.physics.refresh(parts);
                    p.character = Some(ch);
                }
            }
            _ => self.warn(format!(
                "Character: {name} (set by a script) has no {}: nothing moves it",
                if humanoid.is_none() { "Humanoid" } else { "HumanoidRootPart" }
            )),
        }
        if let Some(s) = self.play.as_mut() {
            s.spawns += 1;
            s.character_client_pending = Some(m);
        }
        // Server: CharacterAdded, then the old character's Destroying.
        self.with_side(Side::Server, |rt, _, _| {
            rt.fire(player, "CharacterAdded", vec![rt.inst(m)]);
            rt.dispatch();
        });
        destroy_old(self);
    }

    /// The client's half of a character a script set (`adopt_character`),
    /// once the model has replicated (one parented later comes later): the
    /// property, with the model's LocalScripts held until the client's
    /// CharacterAdded; the camera on its Humanoid; CharacterAdded; the
    /// scripts — a spawn's order (`spawn_character`).
    fn character_client_half(&mut self) {
        let Some((player, m)) = self
            .play
            .as_ref()
            .and_then(|s| s.character_client_pending.map(|m| (s.player, m)))
        else {
            return;
        };
        if !self.doc.exists(m) {
            if let Some(s) = self.play.as_mut() {
                s.character_client_pending = None;
            }
            return;
        }
        self.replicate_now();
        let (Some(cp), Some(cm)) = self
            .play
            .as_ref()
            .map(|s| (s.map.s2c.get(&player).copied(), s.map.s2c.get(&m).copied()))
            .unwrap_or((None, None))
        else {
            return;
        };
        if let Some(s) = self.play.as_mut() {
            s.character_client_pending = None;
        }
        self.record(RepOp::Prop(player, "Character".into()));
        self.with_side(Side::Client, |rt, _, _| {
            if let Some(mut w) = rt.world_mut() {
                w.hold_character_scripts = true;
            }
        });
        self.replicate_now();
        let held = self
            .with_side(Side::Client, |rt, _, _| {
                rt.world_mut()
                    .map(|mut w| {
                        w.hold_character_scripts = false;
                        std::mem::take(&mut w.held)
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        let humanoid = self
            .doc
            .dom
            .get_by_ref(m)
            .and_then(|i| {
                i.children()
                    .iter()
                    .copied()
                    .find(|c| self.doc.class_of(*c).is_some_and(|k| k == "Humanoid"))
            });
        let (chum, ccam, local) = self
            .play
            .as_ref()
            .map(|s| {
                let chum = humanoid.and_then(|h| s.map.s2c.get(&h).copied());
                let cd = s.other_doc.as_ref();
                let ccam = cd.and_then(|cd| match cd.workspace().and_then(|ws| cd.prop(ws, "CurrentCamera")) {
                    Some(Variant::Ref(c)) if cd.exists(c) => Some(c),
                    _ => None,
                });
                let local = cd.map(|cd| client_scripts(cd, &[Some(cm)])).unwrap_or_default();
                (chum, ccam, local)
            })
            .unwrap_or((None, None, Vec::new()));
        let scripts: Vec<Ref> = held.into_iter().chain(local).collect();
        self.with_side(Side::Client, |rt, _, _| {
            if let (Some(cam), Some(h)) = (ccam, chum) {
                rt.set(cam, "CameraSubject", rt.inst(h));
            }
            rt.fire(cp, "CharacterAdded", vec![rt.inst(cm)]);
            rt.dispatch();
            for r in scripts {
                rt.start_collected(r);
            }
            rt.dispatch();
        });
    }

    fn starter_character(&self) -> Option<(Ref, RigType)> {
        let root = self.doc.dom.root_ref();
        let sp = self.doc.find_child(root, "StarterPlayer")?;
        let sc = self.doc.dom.get_by_ref(sp)?.children().iter().copied().find(|c| {
            self.doc.dom.get_by_ref(*c).is_some_and(|i| i.name == "StarterCharacter" && i.class == "Model")
        })?;
        self.doc.dom.descendants_of(sc).find(|i| i.class == "Humanoid")?;
        let r15 = self.doc.character_is_r15(sc);
        Some((sc, if r15 { RigType::R15 } else { RigType::R6 }))
    }

    /// The place's avatar setting (StarterPlayer.GameSettingsAvatar: R6 /
    /// R15; PlayerChoice leaves it to the avatar).
    pub fn place_rig(&self) -> Option<RigType> {
        let root = self.doc.dom.root_ref();
        self.doc
            .find_child(root, "StarterPlayer")
            .and_then(|sp| rustudio_render::scene::enum_u32(self.doc.prop(sp, "GameSettingsAvatar")))
            .and_then(|v| match v {
                0 => Some(RigType::R6),
                1 => Some(RigType::R15),
                _ => None,
            })
    }

    /// Which rig the next character gets and which input decided it: the
    /// picker when it names one (an explicit choice wins), else the place's
    /// avatar setting, else the signed-in avatar, else the default (R15).
    pub fn rig_choice(&self) -> (RigType, RigSource) {
        if let Some(r) = self.play_rig {
            return (r, RigSource::Picker);
        }
        if let Some(r) = self.place_rig() {
            return (r, RigSource::Place);
        }
        if let Some(a) = self.account.avatar() {
            return (
                if a.r15 { RigType::R15 } else { RigType::R6 },
                RigSource::Avatar,
            );
        }
        let def = if mech::DEFAULT_RIG_R15 {
            RigType::R15
        } else {
            RigType::R6
        };
        (def, RigSource::Default)
    }

    /// Rig type, colours and scales for the next character: the rig from
    /// [`Self::rig_choice`]; colours and (R15) scales from the signed-in
    /// avatar when it has been fetched, else the default body's.
    fn character_look(&self) -> (RigType, rig::BodyColors, rig::Scales) {
        let (rig, _) = self.rig_choice();
        match self.account.avatar() {
            Some(a) => (
                rig,
                a.colors,
                if rig == RigType::R15 {
                    a.scales
                } else {
                    rig::Scales::default()
                },
            ),
            None => (rig, rig::BodyColors::default(), rig::Scales::default()),
        }
    }

    /// A property of the player's Humanoid as its owner (the client) has it.
    fn owned_humanoid_prop(&self, h: Ref, name: &str) -> Option<Variant> {
        let client = self
            .play
            .as_ref()
            .and_then(|s| s.other_doc.as_ref().zip(s.map.s2c.get(&h).copied()));
        match client {
            Some((cd, ch)) => cd.prop(ch, name),
            None => self.doc.prop(h, name),
        }
    }

    fn owned_humanoid_f32(&self, h: Ref, name: &str, default: f32) -> f32 {
        f32_of(self.owned_humanoid_prop(h, name)).unwrap_or(default)
    }

    fn humanoid_f32(&self, h: Ref, name: &str, default: f32) -> f32 {
        f32_of(self.doc.prop(h, name)).unwrap_or(default)
    }

    /// Death: joints break (BreakJointsOnDeath), the parts fall loose, and
    /// the character respawns after Players.RespawnTime.
    fn kill_character(&mut self) {
        if self.play.as_ref().is_some_and(|s| s.mode == RunMode::Client) {
            // Death and respawn belong to the remote server. Stop driving the
            // dead rig but do not schedule a local replacement, break its
            // replicated joints, or rewrite its collision properties here.
            if let Some(s) = self.play.as_mut() {
                s.respawn_at = None;
                if let Some(ch) = s.character.as_mut() {
                    ch.dead = true;
                    ch.state = State::Dead;
                    s.physics.remove_humanoid(ch.model);
                }
            }
            return;
        }
        let auto = self.character_auto_loads();
        let (model, parts) = {
            let Some(s) = self.play.as_mut() else { return };
            let Some(ch) = s.character.as_mut() else {
                return;
            };
            if ch.dead {
                return;
            }
            ch.dead = true;
            ch.state = State::Dead;
            s.respawn_at = auto.then(|| s.time + mech::RESPAWN_TIME as f64);
            let parts: Vec<Ref> = self
                .doc
                .dom
                .get_by_ref(ch.model)
                .map(|_| {
                    self.doc
                        .dom
                        .descendants_of(ch.model)
                        .filter(|i| doc::is_a(&i.class, "BasePart"))
                        .map(|i| i.referent())
                        .collect()
                })
                .unwrap_or_default();
            (ch.model, parts)
        };
        // A streamed character can be removed before a queued death is
        // processed. Its cached model ref no longer supports a DOM traversal.
        if !self.doc.exists(model) {
            if let Some(s) = self.play.as_mut() {
                s.physics.remove_humanoid(model);
            }
            return;
        }
        let motors: Vec<Ref> = self
            .doc
            .dom
            .descendants_of(model)
            .filter(|i| rustudio_engine::rig::is_animated_joint(&i.class))
            .map(|i| i.referent())
            .collect();
        for m in &motors {
            self.doc.dom.transfer_within(*m, Ref::none());
            self.doc.mark_tree(*m);
        }
        // An upgraded R15 body's ball sockets are disabled with it (Studio).
        for b in rustudio_engine::rig::ball_sockets(&self.doc, model) {
            if let Some(inst) = self.doc.dom.get_by_ref_mut(b) {
                inst.properties.insert(ustr("Enabled"), Variant::Bool(false));
            }
            self.doc.mark_prop(b, ustr("Enabled"));
            self.record(RepOp::Prop(b, "Enabled".into()));
        }
        for r in &parts {
            if let Some(inst) = self.doc.dom.get_by_ref_mut(*r) {
                inst.properties
                    .insert(ustr("CanCollide"), Variant::Bool(true));
            }
            self.doc.mark_prop(*r, ustr("CanCollide"));
            // (The client reads it too: Studio's probe T14 sees every limb
            // CanCollide true in the frame the joints go.)
            self.record(RepOp::Prop(*r, "CanCollide".into()));
        }
        if let Some(s) = self.play.as_mut() {
            // The character's assembly splits (BreakJointsOnDeath): each part
            // its own body, keeping the velocity the assembly had.
            {
                let v = s.physics.humanoid_root(model).map(|(_, v, _)| v);
                s.physics.remove_humanoid(model);
                if let Some(v) = v {
                    for r in &parts {
                        s.physics.set_velocity(*r, v);
                    }
                }
            }
            s.physics.skip.retain(|x| !parts.contains(x));
            s.physics.dead_parts.extend(parts.iter().copied());
            // The server takes the loose parts over; the client shows its copy through
            // the interpolation buffer from now on (studio path).
            if s.physics.studio.is_some() && s.client.is_some() {
                for r in &parts {
                    s.handover.insert(*r, Default::default());
                    s.map.buffered.insert(*r);
                }
            }
            s.physics.refresh(parts.iter().copied());
        }
        for m in motors {
            self.record(RepOp::Parent(m));
        }
        if auto {
            self.warn(format!(
                "{} died; respawning in {:.0} s",
                self.player_name(),
                mech::RESPAWN_TIME
            ));
        } else {
            self.warn(format!(
                "{} died (CharacterAutoLoads is off: a script must call LoadCharacter)",
                self.player_name()
            ));
        }
    }

    /// The client copies of the parts the server took over (`kill_character`): once a
    /// frame, after the frame's replication, the server's state goes into each part's
    /// buffer and the client copy takes the buffer's pose (CHAR-NOTES round DEATH).
    fn handover_frame(&mut self) {
        let Some(s) = self.play.as_mut() else { return };
        if s.handover.is_empty() {
            return;
        }
        let now = s.time;
        if s.other_doc.is_none() {
            return;
        }
        let mut writes: Vec<(Ref, Xform)> = Vec::new();
        let gone: Vec<Ref> = s.handover.keys().copied().filter(|r| self.doc.dom.get_by_ref(*r).is_none()).collect();
        for r in gone {
            s.handover.remove(&r);
            s.map.buffered.remove(&r);
        }
        for (r, h) in s.handover.iter_mut() {
            let (Some(c), Some(Variant::CFrame(cf))) = (s.map.s2c.get(r).copied(), self.doc.prop(*r, "CFrame")) else {
                continue;
            };
            let owner = Xform::from_cframe(&cf);
            let (v, w) = s.physics.part_motion(*r).unwrap_or((Vec3::ZERO, Vec3::ZERO));
            let shown = s
                .other_doc
                .as_ref()
                .and_then(|d| match d.prop(c, "CFrame") {
                    Some(Variant::CFrame(x)) => Some(Xform::from_cframe(&x)),
                    _ => None,
                })
                .unwrap_or(owner);
            if let Some(x) = h.frame(now, (owner, v, w), shown) {
                writes.push((c, x));
            }
        }
        if writes.is_empty() {
            return;
        }
        self.with_side(Side::Client, |rt, _, _| {
            if let Some(mut w) = rt.world_mut() {
                let d = w.dm();
                for (c, x) in &writes {
                    if let Some(i) = d.dom.get_by_ref_mut(*c) {
                        i.properties.insert(ustr("CFrame"), Variant::CFrame(x.to_cframe()));
                    }
                    d.mark_prop(*c, ustr("CFrame"));
                }
            }
        });
    }

    fn respawn(&mut self) {
        if self.play.as_ref().is_some_and(|s| s.mode == RunMode::Client) {
            // Also guard against an already queued or stale solo respawn.
            if let Some(s) = self.play.as_mut() { s.respawn_at = None; }
            return;
        }
        if let Some(old) = self.play.as_ref().and_then(|s| s.character.as_ref()).map(|c| c.model) {
            self.fire_character_removing(old);
        }
        // The tool it held goes with it (it isn't put back in the Backpack).
        self.drop_equipped();
        self.unequip_client_tool_dropped();
        // The old character leaves Workspace before the new one is stored and
        // CharacterAdded fires, and is destroyed (Destroying on it and all it
        // holds; a no-op when a script destroyed it already) only after: the        // Character setter's pre-store hook emits
        // CharacterRemoving, detaches and defers the disposal
        // (Studio Play's server: Removing,
        // detach -> new CharacterAdded -> old Destroying).
        let old = self.play.as_mut().and_then(|s| s.character.take()).map(|c| c.model);
        if let Some(old) = old {
            self.with_side(Side::Server, |rt, _, _| {
                rt.apply_parent(old, Ref::none());
                rt.dispatch();
            });
        }
        self.spawn_character();
        if let Some(old) = old {
            self.with_side(Side::Server, |rt, _, _| {
                rt.apply_destroy(old);
                rt.dispatch();
            });
        }
    }

    /// Copies StarterGear on every spawn and refreshes the StarterPack
    /// tools on later spawns. Returns the copies for client LocalScripts.
    fn refill_backpack(&mut self, player: Ref, first: bool) -> Vec<Ref> {
        let Some(bp) = self.doc.find_child(player, "Backpack") else {
            return Vec::new();
        };
        if !first {
            let old = self.doc.dom.get_by_ref(bp)
                .map(|i| i.children().to_vec())
                .unwrap_or_default();
            self.with_side(Side::Server, |rt, _, _| {
                for c in &old {
                    rt.apply_destroy(*c);
                }
            });
        }
        let pack = (!first)
            .then(|| self.doc.find_child(self.doc.dom.root_ref(), "StarterPack"))
            .flatten();
        let gear = self.doc.find_child(player, "StarterGear");
        let mut copies = Vec::new();
        for source in [pack, gear].into_iter().flatten() {
            let children = self.doc.dom.get_by_ref(source)
                .map(|i| i.children().to_vec())
                .unwrap_or_default();
            for child in children {
                let copy = self.doc.dom.clone_within(child);
                self.doc.dom.transfer_within(copy, bp);
                self.doc.mark_tree(copy);
                self.record(RepOp::Parent(copy));
                copies.push(copy);
            }
        }
        if copies.is_empty() {
            return copies;
        }
        let scripts: Vec<Ref> = copies
            .iter()
            .flat_map(|c| self.server_scripts(Some(*c)))
            .collect();
        self.with_side(Side::Server, |rt, _, _| {
            for r in scripts {
                rt.start_collected(r);
            }
            rt.dispatch();
        });
        copies
    }

    /// After the client's scripts ran: UserInputService.MouseBehavior /
    /// MouseIconEnabled (the view grabs the cursor) and UserGameSettings.RotationType.
    fn read_client_input_state(&mut self) {
        let Some(s) = self.play.as_mut() else { return };
        // A live client's DataModel is `self.doc` (`RunMode::Client`), not Play
        // Solo's `other_doc` — reading `other_doc` there read nothing, so
        // MouseBehavior, the cursor and the rotation type a joined place's own
        // scripts set were all ignored.
        if s.mode == RunMode::Client {
            // (the same two things, off the replicated document)
            let doc = &self.doc;
            if let Some(u) = doc.find_child(doc.dom.root_ref(), "UserInputService") {
                let inst = doc.dom.get_by_ref(u);
                s.mouse_behavior = match inst.and_then(|i| i.properties.get(&ustr("MouseBehavior"))) {
                    Some(Variant::Enum(e)) => e.to_u32(),
                    _ => 0,
                };
                s.mouse_icon = !matches!(
                    inst.and_then(|i| i.properties.get(&ustr("MouseIconEnabled"))),
                    Some(Variant::Bool(false))
                );
            }
            let content = |r: Ref, name: &str| match doc.prop(r, name) {
                Some(Variant::String(t)) => Some(t),
                Some(Variant::ContentId(c)) => Some(c.as_str().to_string()),
                Some(Variant::Content(c)) => c.as_uri().map(|u| u.to_string()),
                _ => None,
            }
            .filter(|t| !t.trim().is_empty());
            let uis_icon = doc
                .find_child(doc.dom.root_ref(), "UserInputService")
                .and_then(|u| content(u, "MouseIcon"));
            let mouse = s
                .client
                .as_ref()
                .and_then(|c| c.world.as_ref())
                .and_then(|w| w.input.mouse);
            s.cursor_image = uis_icon.or_else(|| mouse.and_then(|m| content(m, "Icon")));
            if let Some(c) = s.client.as_ref() {
                let rot: Option<String> = c
                    .runtime
                    .lua
                    .globals()
                    .get::<mlua::Table>("__rs_user_game_settings")
                    .ok()
                    .and_then(|t| t.get::<Value>("RotationType").ok())
                    .and_then(|v| match v {
                        Value::UserData(ud) => ud.borrow::<LEnumItem>().ok().map(|e| e.name.clone()),
                        _ => None,
                    });
                s.camera_relative = rot.as_deref() == Some("CameraRelative");
            }
            return;
        }
        if let Some(cd) = s.other_doc.as_ref() {
            if let Some(u) = cd.find_child(cd.dom.root_ref(), "UserInputService") {
                let inst = cd.dom.get_by_ref(u);
                s.mouse_behavior = match inst.and_then(|i| i.properties.get(&ustr("MouseBehavior")))
                {
                    Some(Variant::Enum(e)) => e.to_u32(),
                    _ => 0,
                };
                s.mouse_icon = !matches!(
                    inst.and_then(|i| i.properties.get(&ustr("MouseIconEnabled"))),
                    Some(Variant::Bool(false))
                );
            }
            // The cursor image: UserInputService.MouseIcon wins over the
            // PlayerMouse's Icon (Roblox); "" means the system arrow.
            let content = |r: Ref, name: &str| match cd.prop(r, name) {
                Some(Variant::String(t)) => Some(t),
                Some(Variant::ContentId(c)) => Some(c.as_str().to_string()),
                Some(Variant::Content(c)) => c.as_uri().map(|u| u.to_string()),
                _ => None,
            }
            .filter(|t| !t.trim().is_empty());
            let uis_icon = cd
                .find_child(cd.dom.root_ref(), "UserInputService")
                .and_then(|u| content(u, "MouseIcon"));
            let mouse = s
                .client
                .as_ref()
                .and_then(|c| c.world.as_ref())
                .and_then(|w| w.input.mouse);
            s.cursor_image = uis_icon.or_else(|| mouse.and_then(|m| content(m, "Icon")));
        }
        if let Some(c) = s.client.as_ref() {
            let rot: Option<String> = c
                .runtime
                .lua
                .globals()
                .get::<mlua::Table>("__rs_user_game_settings")
                .ok()
                .and_then(|t| t.get::<Value>("RotationType").ok())
                .and_then(|v| match v {
                    Value::UserData(ud) => ud.borrow::<LEnumItem>().ok().map(|e| e.name.clone()),
                    _ => None,
                });
            s.camera_relative = rot.as_deref() == Some("CameraRelative");
        }
    }

    /// Each joint's Motor6D.Transform as its owner (the client) has it: what
    /// the Animator's tracks, or the game's own scripts, wrote this frame.
    /// Keyed by the server's motor; unset ones are left out.
    fn joint_transforms(&self) -> HashMap<Ref, Xform> {
        let mut out = HashMap::new();
        let Some(s) = self.play.as_ref() else {
            return out;
        };
        let Some(ch) = s.character.as_ref() else {
            return out;
        };
        for j in &ch.rig.joints {
            let client = s.other_doc.as_ref().zip(s.map.s2c.get(&j.motor).copied());
            let inst = match client {
                Some((cd, m)) => cd.dom.get_by_ref(m),
                None => self.doc.dom.get_by_ref(j.motor),
            };
            let Some(inst) = inst else { continue };
            let transform = match inst.properties.get(&ustr("Transform")) {
                Some(Variant::CFrame(cf)) => Some(Xform::from_cframe(cf)),
                _ => None,
            };
            let angle = if matches!(inst.class.as_str(), "Motor" | "Motor6D") {
                match inst.properties.get(&ustr("CurrentAngle")) {
                    Some(Variant::Float32(a)) if a.is_finite() && a.abs() > 1e-7 => Some(*a),
                    Some(Variant::Float64(a)) if a.is_finite() && a.abs() > 1e-7 => Some(*a as f32),
                    _ => None,
                }
            } else {
                None
            };
            let motion = match (angle, transform) {
                (Some(a), Some(t)) => {
                    let rz = Xform { pos: Vec3::ZERO, rot: Mat3::from_rotation_z(a) };
                    Some(Xform { pos: rz.apply(t.pos), rot: rz.rot * t.rot })
                }
                (Some(a), None) => Some(Xform { pos: Vec3::ZERO, rot: Mat3::from_rotation_z(a) }),
                (None, Some(t)) => Some(t),
                (None, None) => None,
            };
            if let Some(m) = motion {
                out.insert(j.motor, m);
            }
        }
        out
    }

    /// The client Humanoid's MoveDirection (at most length 1; it only has a
    /// vertical part while swimming) and AutoRotate, for the server-side
    /// `humanoid`.
    fn client_move_request(&self, humanoid: Ref) -> (Vec3, bool) {
        let Some(s) = self.play.as_ref() else {
            return (Vec3::ZERO, true);
        };
        // **A live client's Humanoid is in the one document it has.** In Play
        // Solo the walk goes from the client's Humanoid to the server's through
        // `s2c`; a joined client *is* the client, `self.doc` is the replicated
        // place, and `other_doc`/`s2c` are empty by construction — so this
        // returned `(ZERO, true)` for every joined session and the character
        // never walked, whatever the stick said. `humanoid` is a ref in
        // `self.doc` there, which is exactly the one to read.
        let live = s.mode == RunMode::Client;
        let (cd, h) = if live {
            (&self.doc, humanoid)
        } else {
            let Some((cd, h)) = s.other_doc.as_ref().zip(s.map.s2c.get(&humanoid).copied()) else {
                return (Vec3::ZERO, true);
            };
            (cd, h)
        };
        let dir = match cd.prop(h, "MoveDirection") {
            Some(Variant::Vector3(v)) => Vec3::new(v.x, v.y, v.z),
            _ => Vec3::ZERO,
        };
        let dir = if dir.length() > 1.0 {
            dir.normalize()
        } else {
            dir
        };
        let auto = !matches!(cd.prop(h, "AutoRotate"), Some(Variant::Bool(false)));
        (if dir.is_finite() { dir } else { Vec3::ZERO }, auto)
    }

    /// Seats (Seat / VehicleSeat), as Roblox does them: touching an enabled,
    /// empty seat (or Seat:Sit) sits the humanoid — a SeatWeld from the seat
    /// to the HumanoidRootPart, Seat.Occupant, Humanoid.Sit and SeatPart —
    /// and jumping, Sit = false, a removed SeatWeld or a gone / disabled seat
    /// gets it up again. The welds and properties are made by the server's
    /// library (`__rs_seat` / `__rs_unseat`) so they replicate and fire
    /// Changed like a script's.
    fn update_seat(&mut self, humanoid: Ref, jump: bool, dt: f32) -> Option<SeatChange> {
        let (seat, touching, cooldown, root, dead, asked, seat_off, seen) = {
            let s = self.play.as_mut()?;
            let asked = s.game.sit_on.take();
            let off = s.game.states_off.contains("Seated");
            let ch = s.character.as_mut()?;
            ch.seat_cooldown = (ch.seat_cooldown - dt).max(0.0);
            let seen = std::mem::replace(&mut ch.seat_seen, ch.touching.clone());
            (
                ch.seat,
                ch.touching.clone(),
                ch.seat_cooldown,
                ch.rig.root,
                ch.dead,
                asked,
                off,
                seen,
            )
        };
        let usable = |doc: &Document, r: Ref| {
            doc.class_of(r)
                .is_some_and(|c| c == "Seat" || c == "VehicleSeat")
                && doc.dom.get_by_ref(r).is_some_and(|i| i.parent().is_some())
                && !matches!(doc.prop(r, "Disabled"), Some(Variant::Bool(true)))
        };
        // The client's Sit going from true to false (its LocalScript stood up).
        let client_sit = matches!(self.owned_humanoid_prop(humanoid, "Sit"), Some(Variant::Bool(true)));
        let client_stood = {
            let ch = self.play.as_mut().and_then(|s| s.character.as_mut());
            ch.map(|c| std::mem::replace(&mut c.client_sit, client_sit) && !client_sit).unwrap_or(false)
        };
        if let Some(seat) = seat {
            let gone = !usable(&self.doc, seat)
                || self.doc.find_named(seat, "SeatWeld").is_none()
                || client_stood
                || matches!(self.doc.prop(humanoid, "Sit"), Some(Variant::Bool(false)));
            if !(jump || gone || dead) {
                return None;
            }
            self.with_side(Side::Server, |rt, _, _| {
                rt.spawn_global("__rs_unseat", vec![rt.inst(humanoid), rt.inst(seat)]);
                rt.dispatch();
            });
            // Out of the seat: the capsule rises clear of the seat's top (it
            // sat sunk into it).
            let top = rustudio_render::scene::xform_of(&self.doc, seat).map(|xf| {
                let h = match self.doc.prop(seat, "Size") {
                    Some(Variant::Vector3(v)) => v.y,
                    _ => 1.0,
                };
                xf.pos.y + h / 2.0
            });
            if let Some(ch) = self.play.as_mut().and_then(|s| s.character.as_mut()) {
                ch.seat = None;
                ch.dynamic.seat_left = Some(seat);
                ch.seat_cooldown = mech::SEAT_COOLDOWN_S;
                if let Some(top) = top {
                    let clear = top
                        + mech::CHARACTER_HALF_HEIGHT
                        + mech::CHARACTER_RADIUS
                        + mech::CHARACTER_HOVER;
                    ch.body.pos.y = ch.body.pos.y.max(clear);
                }
            }
            return Some(SeatChange {
                active: false,
                seat: Some(seat),
            });
        }
        if dead || seat_off {
            return None;
        }
        let empty = |doc: &Document, r: Ref| match doc.prop(r, "Occupant") {
            Some(Variant::Ref(o)) => o.is_none() || o == humanoid,
            _ => true,
        };
        // Only a touch that began (Studio: standing on a seat after jumping
        // off it doesn't sit again; round 22 movement_probe seat).
        // The seat just left doesn't seat again for a while; another one
        // does at once (Studio 0.747: a different Seat touched 0.7 s after
        // leaving one seats the character, the same one doesn't).
        let left = self.play.as_ref().and_then(|s| s.character.as_ref()).and_then(|c| c.dynamic.seat_left);
        let touched = touching
            .iter()
            .copied()
            .filter(|r| !seen.contains(r))
            .filter(|r| cooldown <= 0.0 || Some(*r) != left)
            .find(|r| usable(&self.doc, *r) && empty(&self.doc, *r));
        // With the dynamic Humanoid a touch seats `SEAT_TOUCH_FRAMES` later
        // (the server's SeatWeld on its way back: play_humanoid.rs).
        let touched = {
            let ch = self.play.as_mut().and_then(|s| s.character.as_mut())?;
            match (ch.dynamic.seat_wait, touched) {
                (None, Some(r)) => {
                    ch.dynamic.seat_wait = Some((r, hum_glue::SEAT_TOUCH_FRAMES - 1));
                    None
                }
                (Some((r, 0)), _) => {
                    ch.dynamic.seat_wait = None;
                    Some(r).filter(|r| usable(&self.doc, *r) && empty(&self.doc, *r))
                }
                (Some((r, n)), _) => {
                    ch.dynamic.seat_wait = Some((r, n - 1));
                    None
                }
                (None, None) => None,
            }
        };
        let pick = asked.filter(|r| usable(&self.doc, *r)).or(touched)?;
        self.with_side(Side::Server, |rt, _, _| {
            rt.spawn_global(
                "__rs_seat",
                vec![rt.inst(humanoid), rt.inst(pick), rt.inst(root)],
            );
            rt.dispatch();
        });
        if let Some(ch) = self.play.as_mut().and_then(|s| s.character.as_mut()) {
            ch.seat = Some(pick);
        }
        // Mirror the character's new seated CFrames onto the client document
        // right away so that when SeatWeld replicates to the client,
        // entering_joint_moves sees the character already at the seat rather
        // than pulling an unanchored vehicle to the character's old position.
        if let Some(root_xf) = rustudio_render::scene::xform_of(&self.doc, root) {
            let pose = self
                .play
                .as_ref()
                .and_then(|s| s.character.as_ref())
                .map(|ch| ch.rig.solve(root_xf, &ch.dynamic.transforms));
            if let Some(pose) = pose {
                if let Some(s) = self.play.as_mut() {
                    if let Some(cdoc) = s.other_doc.as_mut() {
                        rig::write_pose(cdoc, &pose, Some(&s.map.s2c));
                    }
                    if let Some(ch) = s.character.as_mut() {
                        ch.last_root = Some(root_xf);
                    }
                }
            }
        }
        Some(SeatChange {
            active: true,
            seat: Some(pick),
        })
    }

    /// Players.CharacterAutoLoads (default true).
    pub(super) fn character_auto_loads(&self) -> bool {
        let root = self.doc.dom.root_ref();
        !self.doc.find_child(root, "Players").is_some_and(|p| {
            matches!(
                self.doc.prop(p, "CharacterAutoLoads"),
                Some(Variant::Bool(false))
            )
        })
    }

    /// Join the outstanding job. Bench summaries also use this to read the
    /// completed world's counts after collecting their final display frame.
    pub(crate) fn wait_for_play_physics(&mut self) {
        let Some(s) = self.play.as_mut() else { return };
        let Some(pending) = s.pending_frame.as_mut() else { return };
        if let Some(job) = pending.job.take() {
            let (physics, ready) = job.join();
            s.physics.0 = Some(physics);
            pending.ready = Some(ready);
        }
    }

    fn capture_play_keys(&mut self, keyboard: &PlayKeyboard) -> PlayKeys {
        // Keys: character movement and UserInputService (client side).
        // A focused TextBox has the keys: the character doesn't hear them, but
        // UserInputService still does, with gameProcessedEvent true (chat typing).
        // The key positions are physical, like Roblox's KeyCodes: WASD moves
        // from the keys labelled ZQSD on AZERTY (src/keys.rs).
        let textbox = keyboard.textbox;
        // No-UI runs report every key Roblox has a KeyCode for (F5–F12, /).
        let all_keys = keyboard.no_ui;
        let blocked = keyboard.blocked
            || self.play.as_ref().is_some_and(|s| s.game.menu_open);
        let typing = blocked || textbox;
        let raw_keys: HashSet<String> = if blocked {
            HashSet::new()
        } else {
            let mut k: HashSet<String> = self
                .phys
                .iter()
                .filter_map(|k| key_name(k, all_keys))
                .map(String::from)
                .collect();
            // egui reports modifiers apart from keys (shift-lock is LeftShift).
            let mods = keyboard.modifiers;
            for (on, name) in [
                (mods.shift || keyboard.shift, "LeftShift"),
                (mods.ctrl, "LeftControl"),
                (mods.alt, "LeftAlt"),
            ] {
                if on {
                    k.insert(name.to_string());
                }
            }
            k
        };
        let keys: HashSet<String> = if typing { HashSet::new() } else { raw_keys.clone() };
        // (name, gameProcessedEvent)
        let (began, ended): (Vec<(String, bool)>, Vec<(String, bool)>) = {
            let s = self.play.as_mut().expect("playing");
            let mut b: Vec<(String, bool)> = raw_keys
                .difference(&s.keys_prev)
                .map(|k| (k.clone(), textbox))
                .collect();
            let mut e: Vec<String> = s.keys_prev.difference(&raw_keys).cloned().collect();
            // A tap that came and went between two frames: began and ended now
            // (processed when a TextBox had the keys as it was pressed, the
            // Enter that submits it included).
            let taps = std::mem::take(&mut s.game.key_taps);
            {
                // (Escape only arrives here in no-UI runs, processed, and gets
                // past the menu it just opened or closed.)
                for (k, processed) in taps {
                    if blocked && k != egui::Key::Escape {
                        continue;
                    }
                    let Some(k) = key_name(k, all_keys) else { continue };
                    let k = k.to_string();
                    if !raw_keys.contains(&k)
                        && !s.keys_prev.contains(&k)
                        && !b.iter().any(|(n, _)| *n == k)
                    {
                        b.push((k.clone(), processed));
                        e.push(k);
                    }
                }
            }
            if !blocked {
                // Shift has no key event in egui, only modifier state: a
                // tap pressed and released between two frames (a hitch, a
                // quick press) would never reach shift lock without this.
                let shift = "LeftShift".to_string();
                if !raw_keys.contains(&shift) && !s.keys_prev.contains(&shift) {
                    if keyboard.shift_tapped {
                        b.push((shift.clone(), textbox));
                        e.push(shift);
                    }
                }
            }
            for (k, p) in &b {
                if *p {
                    s.keys_processed.insert(k.clone());
                }
            }
            let e = e
                .into_iter()
                .map(|k| {
                    let p = s.keys_processed.remove(&k);
                    (k, p)
                })
                .collect();
            s.keys_prev = raw_keys;
            (b, e)
        };
        if !typing && began.iter().any(|(key, processed)| {
            !processed && matches!(key.as_str(), "W" | "A" | "S" | "D" | "Up" | "Down" | "Space")
        }) {
            self.play_input_pose_due = true;
        }
        PlayKeys {
            focused: keyboard.focused,
            keys,
            began,
            ended,
            perf_stats_toggle: !typing && keyboard.perf_stats_toggle,
        }
    }

    /// One frame of the play session.
    pub fn play_tick(&mut self, ctx: &egui::Context, dt: f32, host: &mut dyn GameHost, no_ui: bool, shift: bool) {
        rustudio_core::load_trace::play_frame();
        let keyboard = PlayKeyboard::read(ctx, self.gui.focus.is_some(), no_ui, shift);
        if self.play_thread.is_some() {
            self.threaded_step(keyboard, dt, host);
        } else {
            self.step_play(dt, host, &keyboard, false);
            self.update_close_state();
        }
    }

    /// One Play step while the compositor sends the window no redraws (another
    /// workspace, minimized): nothing is drawn, and the game sees no keys, as
    /// when Studio's window loses focus.
    pub fn play_tick_hidden(&mut self, dt: f32, host: &mut dyn GameHost, no_ui: bool) {
        let keyboard = PlayKeyboard {
            focused: false,
            blocked: true,
            textbox: false,
            modifiers: egui::Modifiers::default(),
            shift_tapped: false,
            perf_stats_toggle: false,
            no_ui,
            shift: false,
        };
        if self.play_thread.is_some() {
            self.threaded_step(keyboard, dt, host);
        } else {
            self.step_play(dt, host, &keyboard, false);
            self.update_close_state();
        }
    }

    /// Whether the gameplay worker should look in on its world's physics
    /// while it waits for the next step (`play_worker_idle`).
    pub(crate) fn play_worker_idle_due(&self) -> bool {
        self.fixed_dt.is_none()
            && self.play.as_ref().is_some_and(|s| {
                s.server_phase.is_none() && s.pending_frame.as_ref().is_some_and(|p| p.job.is_some())
            })
    }

    /// The gameplay worker between steps: once the world's batch has
    /// finished, the tick's server half runs now instead of after the next
    /// display boundary. It needs nothing from that boundary (the keys reach
    /// the client half, which still runs there), and it shortens the next
    /// step's path to its physics batch by the server's scripts and
    /// replication (a test place on a low-end laptop: ~3.3 of ~11 ms). An unfinished
    /// batch is left to the step, which can still hurry it.
    pub(crate) fn play_worker_idle(&mut self) {
        if !self.play_worker_idle_due() {
            return;
        }
        let Some(s) = self.play.as_mut() else { return };
        let Some(pending) = s.pending_frame.as_mut() else { return };
        let Some((physics, ready)) = pending.job.as_ref().and_then(|job| job.try_join()) else { return };
        pending.job = None;
        s.physics.0 = Some(physics);
        pending.ready = Some(ready);
        let Some(pending) = s.pending_frame.take() else { return };
        let _early = rustudio_core::bench::scope("gameplay_early_server");
        self.server_front();
        // (Before the batch's poses land: a script's move of the player's
        // character while it ran, `hum_script_moves`.)
        self.hum_script_moves();
        let result = self.play.as_mut().expect("playing").physics.finish_frame(
            &mut self.doc, pending.ready.expect("joined physics frame"),
        );
        let phase = self.finish_server_phase(pending.input, result);
        if let Some(s) = self.play.as_mut() {
            s.server_phase = Some((phase, pending.deferred_dt));
        }
        self.shown_front();
    }

    pub(crate) fn step_play(&mut self, dt: f32, host: &mut dyn GameHost, keyboard: &PlayKeyboard, render_in_parallel: bool) -> bool {
        let mut dt = dt;
        let mut display_keys = None;
        if let Some((phase, deferred)) = self.play.as_mut().and_then(|s| s.server_phase.take()) {
            // (Its server half ran early: play_worker_idle.)
            dt += deferred;
            self.server_front();
            let keys = display_keys.insert(self.capture_play_keys(keyboard));
            self.finish_client_phase(host, phase, keys);
        }
        if let Some(s) = self.play.as_mut() {
            if let Some(pending) = s.pending_frame.as_mut() {
                if let Some(job) = pending.job.as_ref() {
                    let mut result = job.try_join();
                    if result.is_none() && rustudio_physics::physics::hurry_enabled() && job.should_hurry() {
                        // The world's batch is still running: it yields to this
                        // frame (the Humanoids finish their ticks against the
                        // environment held still; the environment's ticks are owed
                        // and caught up between frames, physics.rs `PhysicsJob::hurry`).
                        // Studio's client steps the local character apart from the
                        // server's world, whose physics never holds up its frame.
                        // (Not when hurrying would gain little: `should_hurry`.)
                        job.hurry();
                        let _wait = rustudio_core::bench::scope("physics_pose_wait");
                        let _tail = rustudio_core::bench::scope("physics_hurry_tail");
                        result = Some(pending.job.take().expect("pending physics job").join());
                    }
                    let result = result.or_else(|| {
                        // During movement, continue as soon as physics is
                        // ready. Threaded Play keeps drawing its last snapshot
                        // while this waits, except at the first input edge.
                        let moving = pending.input.humanoid.as_ref().is_some_and(|h| h.active_input);
                        // On the gameplay worker every step completes: waiting
                        // here blocks only the worker (the viewport keeps
                        // drawing the last publication), while skipping cost a
                        // whole display boundary for a batch that was usually
                        // a few ms from done (a test place on a low-end laptop: 215 of 1,893
                        // displays carried no new state). The direct path
                        // still skips while idle so it never stalls a frame.
                        let must_publish = moving || render_in_parallel;
                        must_publish.then(|| {
                            let _wait = rustudio_core::bench::scope("physics_pose_wait");
                            pending.job.take().expect("pending physics job").join()
                        })
                    });
                    let Some((physics, ready)) = result else {
                        // An unfinished step can miss presentation without
                        // blocking it. Limit the elapsed time the next step
                        // inherits to the same simulation hitch budget.
                        let elapsed = pending.deferred_dt + dt;
                        pending.deferred_dt = elapsed.min(rustudio_core::mech::MAX_FRAME_DT);
                        if elapsed > pending.deferred_dt {
                            rustudio_core::bench::add("physics_elapsed_clipped", f64::from(elapsed - pending.deferred_dt) * 1000.0, 1);
                        }
                        rustudio_core::bench::add("physics_wait_frames", 0.0, 1);
                        return false;
                    };
                    pending.job = None;
                    s.physics.0 = Some(physics);
                    pending.ready = Some(ready);
                }
            }
        }
        if let Some(pending) = self.play.as_mut().and_then(|s| s.pending_frame.take()) {
            dt += pending.deferred_dt;
            self.server_front();
            // (Before the batch's poses land: a script's move of the player's
            // character while it ran, `hum_script_moves`.)
            self.hum_script_moves();
            let result = self.play.as_mut().unwrap().physics.finish_frame(
                &mut self.doc, pending.ready.expect("joined physics frame"),
            );
            // Keyboard edges belong to the upcoming RenderStepped, which
            // feeds the local controller for the batch we prepare below.
            let keys = display_keys.insert(self.capture_play_keys(keyboard));
            self.finish_play_tick(host, pending.input, result, keys);
        }
        let Some(mode) = self.play.as_ref().map(|p| p.mode) else {
            return true;
        };
        // An avatar that arrived after Play started (it wasn't waited for:
        // CharacterAutoLoads off) is the next LoadCharacter's.
        if let (Some(look), Some(s)) = (self.account.avatar(), self.play.as_mut()) {
            for w in [s.server.as_mut().and_then(|server| server.world.as_mut()), s.client.as_mut().and_then(|c| c.world.as_mut())].into_iter().flatten() {
                if w.avatar.is_none() {
                    w.avatar = Some(look.clone());
                }
            }
        }
        // Roblox steps the game by at most 1/15 s a frame: slower frames slow
        // time(), physics and animations, while waits keep wall time (World::realtime).
        let realtime = self.fixed_dt.is_none();
        let elapsed = dt.clamp(0.0, rustudio_core::mech::MAX_FRAME_DT);
        if realtime && dt > elapsed {
            rustudio_core::bench::add("physics_elapsed_clipped", f64::from(dt - elapsed) * 1000.0, 1);
            // How many frames are losing game time *in a row*. One number says
            // whether this is a join's catch-up burst (a few frames, then
            // normal) or every frame of a session (a phone at 10 fps, where the
            // 1/15 s cap is below the real frame time and time() quietly runs
            // slow). `physics_elapsed_clipped` alone cannot tell them apart,
            // and this was read as the former when it was the latter.
            rustudio_core::bench::add("physics_clip_streak", 1.0, 1);
            if self.play.as_mut().is_some_and(|s| {
                let n = s.game.clip_streak + 1;
                s.game.clip_streak = n;
                // A streak long enough to be a steady state says so, once.
                n == 120
            }) {
                self.warn(
                    "Frame rate: the game is running under 15 fps, so time(), physics and animations run slow (the 1/15 s frame cap). This is the frame loop, not the network."
                );
            }
        } else if let Some(s) = self.play.as_mut() {
            s.game.clip_streak = 0;
        }
        let dt = elapsed;
        // The in-game menu's Leave stops the session; Reset Character kills
        // the character on the server (Humanoid.Health = 0, as Roblox does).
        if self.play.as_ref().is_some_and(|s| {
            s.game.leave_request
                || [s.server.as_ref().and_then(|vm| vm.world.as_ref()), s.client.as_ref().and_then(|vm| vm.world.as_ref())]
                    .into_iter().flatten().any(|w| w.shutdown_requested)
        }) {
            self.stop_play(host);
            return true;
        }
        // StudioTestService:EndTest ends the session; the Studio services
        // read the editor's settings (runtime/domains/testing*.rs).
        {
            use rustudio_engine::runtime::domains::testing as t;
            let ended = self.play.as_ref()
                .and_then(|p| p.server.as_ref())
                .and_then(|s| t::take_end_request(&s.runtime.lua));
            if let Some(value) = ended {
                self.stop_play(host);
                host.end_test(value, &self.log);
                return true;
            }
            t::set_editor_state(t::EditorState {
                snap_move: self.snap_move,
                move_inc: self.move_inc,
                snap_rotate: self.snap_rotate,
                rotate_inc: self.rotate_inc,
                local_space: self.local_space,
                ..Default::default()
            });
        }
        if rustudio_core::profiler::active() {
            use rustudio_core::profiler::{counter_unit, frame, Cat, FrameKind, Unit};
            frame(FrameKind::Heartbeat);
            if let Some(s) = self.play.as_ref() {
                let server = s.server.as_ref().map_or(0, |x| x.runtime.lua.used_memory());
                let client = s.client.as_ref().map_or(0, |x| x.runtime.lua.used_memory());
                counter_unit("Luau heap (server)", Cat::Script, Unit::Bytes, server as f64);
                counter_unit("Luau heap (client)", Cat::Script, Unit::Bytes, client as f64);
            }
        }
        self.server_front();
        let reset_requested = self.play.as_mut().is_some_and(|s| {
            let menu = std::mem::take(&mut s.game.reset_request);
            let core = s
                .client
                .as_mut()
                .and_then(|vm| vm.world.as_mut())
                .is_some_and(|w| std::mem::take(&mut w.reset_requested));
            menu || core
        });
        // `RunMode::Client` is a join (`network_client`, start_play): Play Solo
        // is `RunMode::Play` with two DataModels, and there the server is this
        // process, so its reset is a local death.
        if reset_requested {
            if mode == RunMode::Client {
                // There is no local server VM in a live join: the character is
                // the *server's*, so the only reset that exists is a request to
                // it. Hand the character and let the bridge send it; never
                // fabricate a death or a spawn, and refuse a stale character at
                // send time.
                //
                // Read it from the replicated world rather than from
                // `s.character`: that binding is a client-side convenience the
                // camera and controls use, and it is absent on a healthy join
                // when the client did not take the bound-character path. This
                // used to need it, so on such a join Reset Character did
                // nothing at all and said nothing.
                let player = self.local_player_ref();
                let model = self.live_player_character(player);
                let no_player = player.is_none();
                match (player, model) {
                    (Some(_), Some(model)) => {
                        if let Some(s) = self.play.as_mut() {
                            s.game.live_reset_character = Some(model);
                        }
                    }
                    _ => self.warn(format!(
                        "Reset Character: {} — the server owns this character, so it has to do the reset",
                        if no_player { "the local Player is not in the world yet" } else { "the local Player has no Character" }
                    )),
                }
            } else if let Some((h, _)) = self.play.as_ref().and_then(|s| s.character.as_ref().map(|c| (c.humanoid, c.model))) {
                self.with_side(Side::Server, |rt, _, _| {
                    rt.set(h, "Health", Value::Number(0.0));
                });
            }
        }
        // The menu's Settings: UserGameSettings changes on the client.
        let menu_lua = self
            .play
            .as_mut()
            .map(|s| std::mem::take(&mut s.game.menu.lua))
            .unwrap_or_default();
        for code in menu_lua {
            if let Some(e) = self.run_luau_as(Side::Client, &code, rustudio_engine::runtime::security::CORE) {
                self.warn(format!("Settings: {e}"));
            }
        }

        // **Who owns what, a second after the Player bound.** At bind time the
        // server had granted nothing yet, so the ownership line printed then
        // says "0 part(s) simulated here" even for a character this client
        // does own — the number a phone's logcat is read for, and the one
        // number in it that must move. One walk of the parts, once a session.
        if mode == RunMode::Client {
            let due = self.play.as_ref().is_some_and(|s| {
                !s.live_ownership_logged && s.live_ownership_at.is_some_and(|t| s.time - t >= 1.0)
            });
            if due {
                let (ours, theirs) = self.ownership_counts();
                let scope = self
                    .doc
                    .self_peer
                    .map_or("unknown".to_string(), |p| p.to_string());
                self.info(format!(
                    "Live: network ownership now: {ours} part(s) simulated here, \
                     {theirs} not simulated here; our scope is {scope}"
                ));
                log::info!("Live: received Terrain owner={:?}, character locally_owned={}",
                    live_terrain_owner(&self.doc), self.live_character_owned());
                if let Some(s) = self.play.as_mut() {
                    s.live_ownership_logged = true;
                }
            }
        }
        // **The parts that arrived since the last frame, given to physics.**
        // A live place streams its map in after Play starts, so the set of parts
        // is never the one `start_play` saw: a claim that is not reminded of the
        // new ones leaves them drawn but not simulated — a character who walks
        // through a streamed floor. Before the block below, because the claim
        // writes the document and that block holds `self.play`.
        if mode == RunMode::Client {
            self.claim_streamed_parts();
        }
        // Take arriving / previously-created WeldConstraint offsets before
        // physics.sync can first inspect (and cache) their frames. If taken
        // after the solver, the equivalent Weld's C0 would bake in the fallen
        // pose instead of the pose in which the parts arrived.
        {
            let _w = rustudio_core::bench::scope("p1_weld_activation");
            self.activate_weld_offsets();
        }
        // 1. Server script changes from last frame reach physics.
        let sc = rustudio_core::bench::scope("p1_physics_sync");
        {
            let s = self.play.as_mut().expect("playing");
            // A live client (`RunMode::Client`) has no server world at all, and
            // this `expect` is what crashed the phone at 21:09:49 and again on
            // the next launch from the crash marker. Script velocity requests
            // only exist on a side whose scripts ran here; on a live client the
            // server owns them and they arrive as replicated motion.
            let vel = match s.server.as_mut().and_then(|server| server.world.as_mut()) {
                Some(w) => std::mem::take(&mut w.velocity_requests),
                None => Vec::new(),
            };
            // (Who owns what, re-read before the step: the server hands an
            // assembly over when a player touches it and takes it back when they
            // walk away, and a client script can make a part in any frame — so
            // `claim_streamed_parts` above runs every frame in a live client and
            // claims only what is new. `Physics::claim_owned` is what rebuilds
            // an assembly that crossed the line.)
            s.physics.sync(&mut self.doc);
            s.physics.set_streaming_visibility(
                s.map.streaming_collider_revision(),
                s.map.unstreamed_parts(),
            );
            if let Some(c) = s.other_doc.as_mut() {
                s.physics.follow_client(&self.doc, c, &s.map.c2s);
            }
            for (r, v) in vel {
                s.physics.set_velocity(r, v);
            }
            // The client's own loose parts near the character, in this world as
            // stand-ins the character stands on and pushes (studio path,
            // physics_client_link.rs).
            if studio_path() && mode == RunMode::Play {
                let _l = rustudio_core::bench::scope("p1b_client_link");
                let model = s.character.as_ref().map(|c| c.model);
                s.physics.link_client_bodies(&s.client_sim, &s.map.c2s, model);
            }
            s.time += dt as f64;
        }

        drop(sc);
        // Clicks, chat, tool keys and mouse buttons from the viewport.
        self.game_inputs();
        // Studio's frame order (checks/humanoid-physics SPEC §0.1): the
        // RunService events before the world steps fire before it, the
        // Humanoid steps between PreAnimation and the Animator.
        {
            let _s = rustudio_core::bench::scope("p2a_lua_pre");
            // (CameraRelative's turn: on the studio path after the client's
            // RenderStepped, at the end of the last frame, `hum_face_camera`.)
            // A live client turns its character to the camera too: the server
            // replicates motion, but CameraRelative is the client's own turn,
            // and without it a walked character slides sideways.
            if matches!(mode, RunMode::Play | RunMode::Client) && !studio_path() {
                self.hum_face_camera();
            }
            self.lua_pre_physics(mode, dt, 0);
        }
        // 2. Character (owned by the client: written to both DataModels).
        let sc = rustudio_core::bench::scope("p2_character");
        // A live client has no character until the server replicates one: this
        // is where it becomes available, and it is re-bound on every respawn.
        // One property read on the frames where there is nothing to do.
        if mode == RunMode::Client {
            // **The join's own Player arrives after Play starts.** The server
            // sends the world, then the clients; `start_play` runs on the frame
            // the first instance lands, so the single call it made found no
            // `Players.LocalPlayer`, and nothing ever tried again — no
            // CoreScripts, no PlayerModule, no LocalScripts, no camera bound to
            // a character, for the whole session. This is the retry, and it is
            // cheap once it has succeeded (one bool).
            self.setup_live_client_player(None);
            self.bind_live_character();
        }
        let mut hum_out: Option<hum_glue::HumFrameOut> = None;
        // `RunMode::Client` too. This is what runs the Humanoid: its state
        // machine, jump, the animation driver and the camera's subject. Leaving
        // it Play-only is why a joined game had a character in it that nothing
        // stepped — and why the thumbstick had nothing to move.
        // **The character steps only when it is ours.** A joined client's
        // `Humanoid.RootPart` is usually granted to it (`NetworkOwnerV3` = our
        // scope) and then it is the client's to integrate, exactly as in Roblox;
        // but a server script can keep a character on the server
        // (`SetNetworkOwner(nil)`), and stepping that one here is a second
        // simulation of a body the server is moving — a rubber-banded walk the
        // player cannot steer. The pose then arrives through replication, and the
        // controller's own state (the Humanoid's state machine, the Animator, the
        // camera's subject) still runs, which is what the `hum_post` half does.
        let character_owned = mode != RunMode::Client || self.live_character_owned();
        if matches!(mode, RunMode::Play | RunMode::Client) && self.play_has_character()
            && character_owned
            && !self.play.as_ref().is_some_and(|s| s.map.gameplay_paused())
        {
            let _s = rustudio_core::bench::scope("p2_player_humanoid");
            hum_out = Some(self.hum_pre(dt));
            // (the roots the Animator's markers / Stepped / PreSimulation
            // write against: `hum_stepped_root`)
            self.hum_roots_seen();
        }
        {
            let _s = rustudio_core::bench::scope("p2_npc_pre");
            self.npc_pre(dt);
        }
        {
            let _s = rustudio_core::bench::scope("p2b_lua_pre");
            self.lua_pre_physics(mode, dt, 1);
        }
        // The client's writes to its character in Stepped / PreSimulation (a mover's
        // value, AssemblyLinearVelocity) are this frame's (probe T26_presim_*).
        if hum_out.is_some() {
            let _s = rustudio_core::bench::scope("p2_client_writes");
            if let Some(model) = self.play.as_ref().and_then(|s| s.character.as_ref()).map(|c| c.model) {
                self.hum_client_writes(model);
            }
        }
        // Changes from Stepped / PreSimulation reach this frame's solve.
        // Take new weld offsets before sync can cache their first frames.
        {
            let _w = rustudio_core::bench::scope("p2_weld_activation");
            self.activate_weld_offsets();
        }
        {
            let _s = rustudio_core::bench::scope("p2_stepped_sync");
            if let Some(s) = self.play.as_mut() {
                let vel = s.server.as_mut().and_then(|server| server.world.as_mut()).map(|w| std::mem::take(&mut w.velocity_requests)).unwrap_or_default();
                s.physics.sync(&mut self.doc);
                if let Some(c) = s.other_doc.as_mut() {
                    s.physics.follow_client(&self.doc, c, &s.map.c2s);
                }
                for (r, v) in vel {
                    s.physics.set_velocity(r, v);
                }
            }
            // If `sync` rebuilt the vehicle assembly (e.g. on the frame SeatWeld was
            // created), re-attach the seated character's FixedJoint to the live seat body.
            if let Some((model, seat, seat_root)) = self
                .play
                .as_ref()
                .and_then(|s| s.character.as_ref())
                .and_then(|c| c.seat.map(|seat| (c.model, seat)))
                .and_then(|(m, seat)| self.seat_root_xform().map(|xf| (m, seat, xf)))
            {
                if let Some(s) = self.play.as_mut() {
                    s.physics.seat_humanoid(model, Some((seat, seat_root)));
                }
            }
        }
        if hum_out.is_some() {
            self.hum_stepped_root();
            self.hum_roots_seen();
        }
        if hum_out.is_some() {
            let _pose = rustudio_core::bench::scope("p2_humanoid_pose");
            self.hum_pose();
        }
        {
            let _pose = rustudio_core::bench::scope("p2_npc_pose");
            self.npc_pose();
            self.server_pose_rigs();
        }

        drop(sc);
        // Keep the rendered document on the UI thread while the solver works
        // on its owned world. Commit and replicate at the next frame boundary.
        // **A WeldConstraint's offset is taken before the solver can move its
        // parts** (see `activate_weld_offsets`): derived after the step, a
        // weld would lock its parts together where the solver let them fall.
        {
            let _w = rustudio_core::bench::scope("p3_weld_activation");
            self.activate_weld_offsets();
        }
        let sc = rustudio_core::bench::scope("p3_physics_step");
        {
            let _t = rustudio_core::bench::scope("p3_touch_interest");
            self.sync_touch_interest();
        }
        let input = PlayFrameInput {
            mode, dt, realtime, humanoid: hum_out, local_input_edge: self.play_input_pose_due,
        };
        let s = self.play.as_mut().expect("playing");
        let owned_root = s.owned_root_pose();
        let mut physics = s.physics.0.take().expect("physics is ready");
        physics.set_realtime(realtime);
        let queued = if realtime {
            let skip = physics.skip.clone();
            physics.start_frame(&mut self.doc, dt).map(|job| (job, skip))
        } else {
            Err(physics)
        };
        match queued {
            Ok((job, skip)) => {
                s.pending_frame = Some(PendingPlayFrame {
                    input, job: Some(job), ready: None, deferred_dt: 0.0, skip, owned_root,
                });
                self.shown_front();
            }
            Err(mut physics) => {
                let result = physics.step(&mut self.doc, dt);
                s.physics.0 = Some(physics);
                drop(sc);
                let keys = display_keys.get_or_insert_with(|| self.capture_play_keys(keyboard));
                self.finish_play_tick(host, input, result, keys);
            }
        }
        true
    }

    /// **A WeldConstraint holds the relative pose its parts had when it became
    /// active, and that pose is taken before the solver can pull them apart.**
    /// The `Weld` equivalent is `C0 = Part0.CFrame:Inverse() * Part1.CFrame`
    /// with an identity `C1`; computed after a step, it is the pose the solver
    /// already fell into, and the weld locks the parts there. So every
    /// offset-less WeldConstraint this client meets — from the wire, or a
    /// script's — is completed here, on the settled document of the frame,
    /// before `physics.step`, and one whose parts arrive in different batches
    /// waits in `weld_pending` for the frame that brings the other.
    fn activate_weld_offsets(&mut self) {
        let marks = self.doc.marks_for(doc::Reader::WeldActivation);
        let weld = |r: Ref| self.doc.class_of(r).as_deref() == Some("WeldConstraint");
        let mut found: Vec<Ref> = Vec::new();
        match marks {
            doc::Marks::All => {
                if let Some(ws) = self.doc.workspace() {
                    let ws = self.doc.dom.descendants_of(ws);
                    for i in ws {
                        if i.class == "WeldConstraint" {
                            found.push(i.referent());
                        }
                    }
                }
                let root = self.doc.dom.root_ref();
                let ws = self.doc.workspace();
                if let Some(root_inst) = self.doc.dom.get_by_ref(root) {
                    for &service in root_inst.children() {
                        if Some(service) == ws {
                            continue;
                        }
                        for i in self.doc.dom.descendants_of(service) {
                            if i.class == "WorldModel" {
                                for desc in self.doc.dom.descendants_of(i.referent()) {
                                    if desc.class == "WeldConstraint" {
                                        found.push(desc.referent());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            doc::Marks::Some(list) => {
                for mark in list.iter() {
                    match mark {
                        doc::Mark::Tree(r) => {
                            // Removal leaves a Tree mark for a referent that is
                            // no longer in the DOM. Never pass that stale ref
                            // to descendants_of (which asserts membership).
                            if !self.doc.exists(*r) {
                                continue;
                            }
                            if weld(*r) {
                                found.push(*r);
                            }
                            for i in self.doc.dom.descendants_of(*r) {
                                if i.class == "WeldConstraint" {
                                    found.push(i.referent());
                                }
                            }
                        }
                        doc::Mark::Prop(r, name) => {
                            if matches!(name.as_str(), "Part0" | "Part1" | "Part0Internal"
                                | "Part1Internal" | "Enabled" | "State" | "CFrame0")
                                && weld(*r)
                            {
                                found.push(*r);
                            }
                        }
                    }
                }
            }
        }
        for r in found {
            let d = &self.doc;
            if self.weld_pending.len() >= 4096 || self.weld_pending.contains(&r) {
                continue;
            }
            if rustudio_core::body::weld_offset(d, r).is_none()
                && rustudio_core::body::joint_enabled(d, r)
            {
                self.weld_pending.push(r);
            }
        }
        if self.weld_pending.is_empty() {
            return;
        }
        let taken = rustudio_engine::runtime::activate_weld_offsets(&mut self.doc, &self.weld_pending);
        if taken > 0 {
            log::info!("Live: took {taken} weld offset(s) before the step");
        }
        let d = &self.doc;
        self.weld_pending.retain(|w| {
            d.exists(*w)
                && d.class_of(*w).as_deref() == Some("WeldConstraint")
                && rustudio_core::body::weld_offset(d, *w).is_none()
        });
    }

    fn finish_play_tick(&mut self, host: &mut dyn GameHost, input: PlayFrameInput, result: StepResult, display_keys: &mut PlayKeys) {
        let phase = self.finish_server_phase(input, result);
        self.finish_client_phase(host, phase, display_keys);
    }

    /// The server half of a finished tick (the world's step published,
    /// touches, server scripts, replication). Its client half follows at
    /// the display boundary with that boundary's keys (`finish_client_phase`);
    /// a gameplay worker whose physics finished early runs this half in
    /// the idle time before the boundary (`play_worker_idle`).
    fn finish_server_phase(&mut self, input: PlayFrameInput, result: StepResult) -> ServerPhase {
        let PlayFrameInput { mode, dt, realtime, humanoid: hum_out, .. } = input;
        let sc = rustudio_core::bench::scope("p3_physics_publish");
        let mut char_touches = None;
        let mut state_change: Option<(State, State)> = None;
        let mut seat_change: Option<SeatChange> = None;
        let mut move_event: Option<(&'static str, f32)> = None;
        let mut running_speed: Option<f32> = None;
        // (a live client has no second document for `hum_post` to write a
        // client `FloorMaterial` into, so nothing writes the variable below;
        // it is still set for the Play Solo path)
        #[allow(unused_assignments)]
        let mut floor_changed: Option<u32> = None;
        let mut humanoid_ref = Ref::none();
        {
            let _s = rustudio_core::bench::scope("p3a_npc_post");
            self.npc_post();
            self.server_pose_rigs();
        }
        if let Some(mut o) = hum_out {
            let _s = rustudio_core::bench::scope("p3a_humanoid_post");
            self.hum_post(&mut o);
            if let Some(s) = self.play.as_mut() {
                s.last_physics_pose_at = Some(std::time::Instant::now());
            }
            char_touches = std::mem::take(&mut o.touches);
            state_change = o.state_change;
            if let (Some((_, next)), Some(s)) = (state_change, self.play.as_mut()) {
                s.state_log.push(next.enum_name().to_string());
                // hum_out exists in client mode only when the locally owned
                // character was stepped. Capture the root before a Dead
                // transition clears the separately published pose.
                if mode == RunMode::Client {
                    if let (Some(ch), Some(item)) = (s.character.as_ref(), LEnumItem::from_name("HumanoidStateType", next.enum_name())) {
                        if s.game.live_humanoid_states.len() < 128 {
                            s.game.live_humanoid_states.push((o.humanoid, ch.rig.root, item.value));
                        } else {
                            log::warn!("Live: humanoid state transition buffer full");
                        }
                    }
                }
            }
            seat_change = o.seat_change.take();
            move_event = o.move_event;
            running_speed = o.running_speed;
            floor_changed = o.floor_changed;
            humanoid_ref = o.humanoid;
        }
        for (r, _) in &result.moved {
            self.record(RepOp::Moved(*r));
        }
        // Below FallenPartsDestroyHeight a part is taken out of the tree: its
        // Parent goes to nil (Studio: ChildRemoved and AncestryChanged fire, not
        // Destroying, and it can be parented back), ancestor Models lose a
        // PrimaryPart that fell, and ancestor Models with no remaining BaseParts
        // are removed as well.
        // **The test is per part, not per session.** Below `FallenPartsDestroyHeight`
        // a part is ours to remove only if this client simulated it: a part the
        // server owns is moved by the server, and it is the *server* that
        // unparents it when the server's own solver sees it fall. Deleting a
        // joined place's parts here is a client editing a DataModel the server
        // still has — the "map disappeared" half of the report.
        //
        // Concretely: an assembly this client owns (rule 3 of
        // `Document::owner`) or made (rule 2) is destroyed below the plane, and a
        // server-owned one is not, whatever a stale body of ours once thought.
        // The character's own parts never are: a character that fell out of the
        // world is respawned, not deleted.
        let fallen = {
            let owner = self.doc.owner();
            match owner {
                None => result.fallen.clone(),
                Some(owner) => result
                    .fallen
                    .iter()
                    .copied()
                    .filter(|r| {
                        let root = match self.doc.prop(*r, "AssemblyRootPart") {
                            Some(Variant::Ref(root)) if !root.is_none() && self.doc.exists(root) => {
                                root
                            }
                            _ => *r,
                        };
                        // The character's own parts are its body's, not the
                        // loose world's: a character that fell out of the map is
                        // respawned, not deleted.
                        !self
                            .play
                            .as_ref()
                            .is_some_and(|s| s.physics.hums.of_part.contains_key(r))
                            && owner.owns(&self.doc, *r, root)
                    })
                    .collect::<Vec<Ref>>(),
            }
        };
        if !fallen.is_empty() {
            let (fallen_signals, fallen_removed) = unparent_fallen_parts(&mut self.doc, &fallen);
            for r in &fallen_removed {
                self.record(RepOp::Parent(*r));
            }
            for (r, old, below) in fallen_signals {
                self.with_side(Side::Server, |rt, _, _| rt.notify_parent(r, old, Ref::none(), below));
            }
            if let Some(s) = self.play.as_mut() {
                s.engine_orphans.extend(fallen_removed);
            }
        }

        drop(sc);
        // Touch events (CanTouch parts only).
        let sc = rustudio_core::bench::scope("p3b_touch_prep");
        // (A part only the client has, met by its character (physics_client_link.rs),
        // is read from the client's document.)
        let client_doc = self.play.as_ref().and_then(|s| s.other_doc.as_ref());
        let can_touch = |doc: &Document, r: Ref| {
            let v = doc.prop(r, "CanTouch").or_else(|| {
                doc.dom.get_by_ref(r).is_none().then(|| client_doc.and_then(|cd| cd.prop(r, "CanTouch"))).flatten()
            });
            !matches!(v, Some(Variant::Bool(false)))
        };
        // The local character's solver can regenerate several manifolds for
        // the same part pair inside a frame. Its pair snapshot also includes
        // contacts with client-only stand-ins. Use it for persistent edges,
        // while the rest of the world keeps its solver events.
        let player = self.play.as_ref().and_then(|s| s.character.as_ref().map(|c| (s, c.model)));
        let is_character_part = |r| player.is_some_and(|(s, model)| s.physics.hums.of_part.get(&r) == Some(&model));
        let mut part_touches = Vec::new();
        let mut transient = rustc_hash::FxHashMap::default();
        for (a, b, began) in result.touches {
            if !can_touch(&self.doc, a) || !can_touch(&self.doc, b) {
                continue;
            }
            let pair = if char_touches.is_none() {
                None
            } else if is_character_part(a) {
                Some((a, b))
            } else if is_character_part(b) {
                Some((b, a))
            } else {
                None
            };
            if let Some(pair) = pair {
                if began {
                    transient.entry(pair).or_insert(false);
                } else if let Some(ended) = transient.get_mut(&pair) {
                    *ended = true;
                }
            } else {
                part_touches.push((a, b, began));
            }
        }
        let character_touch_start = part_touches.len();
        let mut client_only = HashSet::new();
        if let Some(mut now) = char_touches {
            now.retain(|(a, b)| can_touch(&self.doc, *a) && can_touch(&self.doc, *b));
            if let Some(ch) = self.play.as_mut().and_then(|s| s.character.as_mut()) {
                part_touches.extend(now.difference(&ch.touch_pairs).map(|&(a, b)| (a, b, true)));
                part_touches.extend(ch.touch_pairs.difference(&now).map(|&(a, b)| (a, b, false)));
                // A fast crossing can begin and end between snapshots.
                // Keep one complete solver event pair for that crossing.
                for (pair @ (a, b), ended) in transient {
                    if ended && !now.contains(&pair) && !ch.touch_pairs.contains(&pair) {
                        part_touches.extend([(a, b, true), (a, b, false)]);
                    }
                }
                client_only.extend(part_touches[character_touch_start..].iter().map(|&(_, b, _)| b)
                    .filter(|&r| self.doc.dom.get_by_ref(r).is_none()));
                ch.touching = now.iter().map(|&(_, b)| b).collect();
                ch.touching.extend(ch.dynamic.floor_part.filter(|r| {
                    !matches!(self.doc.prop(*r, "CanTouch"), Some(Variant::Bool(false)))
                }));
                ch.touch_pairs = now;
            }
        }
        if mode == RunMode::Client && self.play_owned_root().is_some() {
            // Only real solver transitions against received listeners. Do not
            // invent a contact for proximity, client-only parts, or an
            // unowned/stale character. Preserve the order of transient pairs.
            let contacts = observed_received_contacts(&self.doc, &part_touches[character_touch_start..]);
            if let Some(state) = self.play.as_mut().map(|s| &mut s.game) {
                let available = 256usize.saturating_sub(state.live_contacts.len());
                if contacts.len() > available {
                    log::warn!("Live: contact transition buffer full; {} transition(s) dropped", contacts.len() - available);
                }
                state.live_contacts.extend(contacts.into_iter().take(available));
            }
        }
        let velocities = self
            .play
            .as_ref()
            .map(|s| s.physics.velocities())
            .unwrap_or_default();
        let time = self.play.as_ref().map(|s| s.time).unwrap_or(0.0);
        let mut state_names: HashMap<Ref, &'static str> = self
            .play
            .as_ref()
            .and_then(|s| s.character.as_ref())
            .map(|c| HashMap::from([(c.humanoid, c.state.enum_name())]))
            .unwrap_or_default();
        // The other Humanoids (play_npc.rs): their states and this frame's
        // StateChanged / Running / Climbing / Swimming events.
        let npc_events: Vec<npc::NpcEvent> = match self.play.as_mut() {
            Some(s) => {
                state_names.extend(s.npcs.states());
                std::mem::take(&mut s.npcs.events)
            }
            None => Vec::new(),
        };
        let seat_server = seat_change.as_ref().and_then(|c| c.seat);
        drop(sc);
        let sc = rustudio_core::bench::scope("p4_server_lua");
        let root = self.doc.dom.root_ref();
        let run_service = self.doc.find_child(root, "RunService");
        let humanoid_server = humanoid_ref.is_some().then_some(humanoid_ref);
        let mut phase = ServerPhase {
            mode, dt, realtime, part_touches, character_touch_start, client_only, velocities,
            state_names, npc_events, state_change, seat_change, move_event, running_speed, humanoid_server,
            seat_server, server_out: Default::default(),
        };
        phase.server_out = self
            .with_side(Side::Server, |rt, _, _| {
                if let Some(mut w) = rt.world_mut() {
                    w.velocities = phase.velocities.iter().map(|(k, v)| (*k, *v)).collect();
                    w.humanoid_states.clone_from(&phase.state_names);
                }
                phase.fire_touches(rt, None);
                phase.fire_humanoid(rt, humanoid_server, seat_server, false);
                phase.fire_npcs(rt, None);
                if let Some(rs) = run_service {
                    // A server frame in Studio's order (Run mode probe):
                    // PreAnimation (then the Animator), Stepped,
                    // PreSimulation, PostSimulation, Heartbeat (then tweens).
                    // (With the dynamic Humanoid the first three fired before
                    // the world steps: lua_pre_physics.)
                    rt.fire(rs, "PostSimulation", vec![Value::Number(dt as f64)]);
                    rt.fire(rs, "Heartbeat", vec![Value::Number(dt as f64)]);
                }
                if let Some(mut w) = rt.world_mut() {
                    w.realtime = realtime;
                }
                rt.step(dt as f64);
                rt.world_mut()
                    .map(|mut w| {
                        (
                            std::mem::take(&mut w.died),
                            std::mem::take(&mut w.load_character),
                            std::mem::take(&mut w.character_set),
                        )
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        self.game_requests(Side::Server);

        drop(sc);
        // 5. Replicate to the client, then client scripts.
        let sc = rustudio_core::bench::scope("p5_replicate");
        // The server's Animator track slots, then the frame's replication.
        self.with_side(Side::Server, |rt, _, _| rustudio_engine::anim_replicate::publish(&rt.lua));
        if let Some(s) = self.play.as_mut() {
            s.map.begin_frame(dt as f64);
        }
        self.replicate();
        self.handover_frame();
        drop(sc);
        phase
    }

    /// The client half of a finished tick: client scripts with the keys of
    /// this display boundary, the client's own simulation, respawns, the view.
    fn finish_client_phase(&mut self, host: &mut dyn GameHost, mut phase: ServerPhase, display_keys: &mut PlayKeys) {
        let PlayKeys { focused: focused_now, keys, began, ended, perf_stats_toggle } = display_keys;
        let focused_now = *focused_now;
        let began = std::mem::take(began);
        let ended = std::mem::take(ended);
        let (mode, dt, realtime) = (phase.mode, phase.dt, phase.realtime);
        // While the session closes the client has left (Studio closes the
        // PlayClient first): its scripts no longer run.
        let mode = if self.play.as_ref().is_some_and(|s| s.closing.is_some()) { RunMode::Run } else { mode };
        let (humanoid_server, seat_server) = (phase.humanoid_server, phase.seat_server);
        let velocities = std::mem::take(&mut phase.velocities);
        let state_names = std::mem::take(&mut phase.state_names);
        // A server script wrote Player.Character this frame: the remotes it
        // fired after the write reach the client after the write's client
        // half (step 6: the property, CharacterAdded), as Roblox keeps a
        // property change and a remote fired after it in one order.
        // (Forsaken's ActorCreated handler reads
        // LocalPlayer.Character.Humanoid: delivered before the half, it
        // found the character the server had just destroyed — "Humanoid is
        // not a valid member" — and the thread that builds the ability bar
        // died with it.)
        let remotes_after_adopt = !phase.server_out.2.is_empty()
            || self.play.as_ref().is_some_and(|s| s.character_client_pending.is_some());
        let sc = rustudio_core::bench::scope("p6_client_lua");
        // Separately sample this thread's CPU time: the wall scope can also
        // include preemption and waits. These counters follow the gameplay
        // worker's normal scope handover to the display thread.
        let client_sample = if mode == RunMode::Client && self.frame_no % 16 == 0 {
            let cpu = rustudio_core::bench::thread_cpu_ms();
            (cpu.is_finite() && cpu > 0.0).then(|| (std::time::Instant::now(), cpu))
        } else {
            None
        };
        // **`RunMode::Client` too.** This whole block — CoreScripts' frame,
        // PlayerModule, RenderStepped / Heartbeat / Stepped, UserInputService,
        // GuiService, touch, and the place's own LocalScripts — was Play Solo's
        // alone, so a joined game ran no client Luau at all: its camera never
        // followed anything, its GUI never ticked, and a character the server
        // replicated stood still. (The logcat: CoreGui and Players arrive, and
        // not one client script ever runs.)
        //
        // What a live client does *not* have is the other side of the map: no
        // local server, so `s.map.s2c` means nothing and `other_doc` is `None`.
        // On a join the client's own `Ref`s *are* the world's (`self.doc`), so
        // every `s2c` lookup below is the identity and the few places that read
        // `other_doc` read `self.doc` — each one spelled out as `if live`.
        let live = mode == RunMode::Client;
        if matches!(mode, RunMode::Play | RunMode::Client) {
            let prep = rustudio_core::bench::scope("p6a_prep");
            // Server → client refs for just what this phase looks up (touches,
            // the character, humanoid states, moving parts): cloning the whole
            // map (116k instances) was 0.75 ms a frame.
            let current_seat = self
                .play
                .as_ref()
                .and_then(|s| s.character.as_ref())
                .and_then(|c| c.seat);
            // On a live client the server's refs *are* this document's refs, so
            // each `s2c` lookup below takes that branch: `map_s2c` is the
            // filtered server→client map whose pairs are the identity there.
            let map_s2c: rustudio_core::RefMap = self
                .play
                .as_ref()
                .map(|s| {
                    let full = &s.map.s2c;
                    phase.part_touches
                        .iter()
                        .flat_map(|(a, b, _)| [*a, *b])
                        .chain(humanoid_server)
                        .chain(seat_server)
                        .chain(current_seat)
                        .chain(velocities.keys().copied())
                        .chain(state_names.keys().copied())
                        .chain(s.character.as_ref().map(|c| c.rig.root))
                        .filter_map(|r| client_phase_ref(live, full, r).map(|c| (r, c)))
                        .collect()
                })
                .unwrap_or_default();
            let (crs, cuis) = match if live {
                Some(&self.doc)
            } else {
                self.play.as_ref().and_then(|s| s.other_doc.as_ref())
            } {
                Some(cd) => {
                    let r = cd.dom.root_ref();
                    (
                        cd.find_child(r, "RunService"),
                        cd.find_child(r, "UserInputService"),
                    )
                }
                None => (None, None),
            };
            self.game_client_inputs();
            self.check_client_tool();
            let client_touches = self
                .play
                .as_mut()
                .map(|s| std::mem::take(&mut s.client_touches))
                .unwrap_or_default();
            // (on a live client the client's ref is the server's: `map_s2c`
            // holds exactly the identity pairs it was built with)
            let humanoid_client = humanoid_server.and_then(|h| {
                if live {
                    Some(h)
                } else {
                    map_s2c.get(&h).copied()
                }
            });
            let client_states = state_names
                .iter()
                .filter_map(|(k, v)| {
                    if live {
                        Some((*k, *v))
                    } else {
                        map_s2c.get(k).map(|c| (*c, *v))
                    }
                })
                .collect();
            let (gui_events, gui_layout, mouse_events, menu_events, menu_open) =
                match self.play.as_mut() {
                    Some(s) => (
                        std::mem::take(&mut s.game.gui_events),
                        std::mem::take(&mut s.game.gui_layout),
                        std::mem::take(&mut s.game.uis_mouse),
                        std::mem::take(&mut s.game.menu_events),
                        s.game.menu_open,
                    ),
                    None => Default::default(),
                };
            let server_buttons = gui_events.iter()
                .filter(|event| matches!(event, GuiEvent::Fire(_, "MouseButton1Down" | "MouseButton1Up" | "MouseButton1Click" | "MouseButton2Down" | "MouseButton2Up" | "MouseButton2Click", _)))
                .cloned()
                .collect();
            // The game's fingers and their gestures (touch screens).
            let (touches, touch_gestures) = match self.play.as_mut() {
                Some(s) => {
                    s.game.touches_fed = 0;
                    (std::mem::take(&mut s.game.touches), std::mem::take(&mut s.game.touch_gestures))
                }
                None => Default::default(),
            };
            let gui_service = if live {
                let cd = &self.doc;
                cd.find_child(cd.dom.root_ref(), "GuiService")
            } else {
                self.play
                    .as_ref()
                    .and_then(|s| s.other_doc.as_ref())
                    .and_then(|cd| cd.find_child(cd.dom.root_ref(), "GuiService"))
            };
            // Mouse over the game view: position (GUI coordinates, under the
            // top bar), motion and wheel since last frame.
            let (mouse_xy, mouse_delta, mouse_moved, mouse_move_processed, wheel, wheel_processed) =
                match self.play.as_mut() {
                    Some(s) => {
                        let xy = s.game.last_pointer.map(|p| p.xy).unwrap_or([0.0, 0.0]);
                        (
                            xy,
                            std::mem::take(&mut s.mouse_delta),
                            std::mem::take(&mut s.mouse_moved),
                            std::mem::take(&mut s.mouse_move_processed),
                            std::mem::take(&mut s.wheel),
                            std::mem::take(&mut s.wheel_processed),
                        )
                    }
                    None => ([0.0, 0.0], glam::Vec2::ZERO, false, false, 0.0, false),
                };
            let (mx, my) = (
                mouse_xy[0] as f64,
                (mouse_xy[1] - mech::GUI_TOP_INSET) as f64,
            );
            // The OS window gained or lost focus since last frame.

            let window_focus_change = self.play.as_mut().and_then(|s| {
                (s.window_focused != focused_now).then(|| {
                    s.window_focused = focused_now;
                    focused_now
                })
            });
            let accepts_gamepad = focused_now && self.play_game_input() && !menu_open;
            let gamepads = self
                .play
                .as_mut()
                .map(|s| s.gamepads.poll(accepts_gamepad))
                .unwrap_or_default();
            // Moving parts' velocities on the client, its own character's too.
            let client_velocities: rustc_hash::FxHashMap<Ref, Vec3> = {
                let mut v: rustc_hash::FxHashMap<Ref, Vec3> = velocities
                    .iter()
                    .filter_map(|(k, v)| {
                        if live {
                            return Some((*k, *v));
                        }
                        map_s2c.get(k).map(|c| (*c, *v))
                    })
                    .collect();
                if let Some((root, vel)) = self
                    .play
                    .as_ref()
                    .and_then(|s| s.character.as_ref())
                    .map(|c| (c.rig.root, c.velocity))
                {
                    if live {
                        v.insert(root, vel);
                    } else if let Some(cr) = map_s2c.get(&root) {
                        v.insert(*cr, vel);
                    }
                }
                v
            };
            // What the client simulates itself (parts its scripts made or
            // cloned) reads the client world's motion, as in Studio.
            let client_own = self
                .play
                .as_ref()
                .map(|s| s.client_sim.own_motion(&s.map.c2s))
                .unwrap_or_default();
            let mut client_velocities = client_velocities;
            client_velocities.extend(client_own.iter().map(|(r, m)| (*r, m.0)));
            drop(prep);
            let vehicle_input: Option<(Ref, Ref, f32, f32)> = current_seat
                .filter(|&seat| self.doc.class_of(seat).as_deref() == Some("VehicleSeat"))
                .and_then(|seat| {
                    if live {
                        Some((seat, seat))
                    } else {
                        map_s2c.get(&seat).copied().map(|cseat| (seat, cseat))
                    }
                })
                .map(|(seat, cseat)| {
                    let fwd = keys.contains("W") || keys.contains("Up");
                    let back = keys.contains("S") || keys.contains("Down");
                    let right = keys.contains("D") || keys.contains("Right");
                    let left = keys.contains("A") || keys.contains("Left");
                    let mut tf = (i32::from(fwd) - i32::from(back)) as f32;
                    let mut sf = (i32::from(right) - i32::from(left)) as f32;
                    if tf == 0.0 && sf == 0.0 {
                        for input in &gamepads.inputs {
                            if input.key == "Thumbstick1" {
                                if input.position.y.abs() > 0.14 {
                                    tf = input.position.y.clamp(-1.0, 1.0);
                                }
                                if input.position.x.abs() > 0.14 {
                                    sf = input.position.x.clamp(-1.0, 1.0);
                                }
                            }
                        }
                    }
                    (seat, cseat, tf, sf)
                });
            let mut vehicle_changed: Option<(Ref, i32, f32, i32, f32)> = None;
            // The client's own joints follow this frame's replicated parts
            // before its scripts run: parts only the client has (a place's
            // LocalScript-built limbs on a server Torso) were still where the
            // last frame's solve (p6d, after RenderStepped) left them, so
            // Heartbeat and RenderStepped read limbs a frame behind a moving
            // torso (0.27 studs at a walk, 60 fps). In Studio the owner's
            // step poses its whole assembly before PostSimulation.
            {
                let _cj = rustudio_core::bench::scope("p6a_client_joints");
                // (a live client's own joints are the world's: its character's
                // rig is solved by `play_humanoid`, not by a second document)
                if !live {
                    if let Some(s) = self.play.as_mut() {
                        if let Some(cd) = s.other_doc.as_mut() {
                            s.client_joints.solve(cd, &s.map.c2s);
                        }
                    }
                }
            }
            let lua_sc = rustudio_core::bench::scope("p6b_lua");
            let server_doc_id = self.doc.id;
            self.with_side(Side::Client, |rt, _, _| {
                if live {
                    rustudio_engine::anim_replicate::sync_live(&rt.lua, std::iter::empty());
                }
                if let Some((seat, cseat, tf, sf)) = vehicle_input {
                    let ti = if tf > 0.0 { 1 } else if tf < 0.0 { -1 } else { 0 };
                    let si = if sf > 0.0 { 1 } else if sf < 0.0 { -1 } else { 0 };
                    let (cur_t, cur_tf, cur_s, cur_sf) = rt
                        .world_mut()
                        .map(|w| {
                            let d = w.d();
                            let i32p = |k: &str| match d.prop(cseat, k) {
                                Some(Variant::Int32(n)) => n,
                                Some(Variant::Float32(f)) => f as i32,
                                _ => 0,
                            };
                            let f32p = |k: &str| match d.prop(cseat, k) {
                                Some(Variant::Float32(f)) => f,
                                Some(Variant::Int32(n)) => n as f32,
                                _ => 0.0,
                            };
                            (i32p("Throttle"), f32p("ThrottleFloat"), i32p("Steer"), f32p("SteerFloat"))
                        })
                        .unwrap_or((0, 0.0, 0, 0.0));
                    if cur_t != ti || (cur_tf - tf).abs() > 1e-4 || cur_s != si || (cur_sf - sf).abs() > 1e-4 {
                        if cur_t != ti {
                            rt.apply_prop(cseat, "Throttle", Variant::Int32(ti));
                        }
                        if (cur_tf - tf).abs() > 1e-4 {
                            rt.apply_prop(cseat, "ThrottleFloat", Variant::Float32(tf));
                        }
                        if cur_s != si {
                            rt.apply_prop(cseat, "Steer", Variant::Int32(si));
                        }
                        if (cur_sf - sf).abs() > 1e-4 {
                            rt.apply_prop(cseat, "SteerFloat", Variant::Float32(sf));
                        }
                        vehicle_changed = Some((seat, ti, tf, si, sf));
                    }
                }
                if let Some(mut w) = rt.world_mut() {
                    w.velocities = client_velocities;
                    // Angular velocities / awake counts for the client's
                    // scripts (domains/world_part.rs reads them by document).
                    let _s = rustudio_core::bench::scope("p6b_mirror");
                    rustudio_physics::physics::live::mirror(server_doc_id, w.d().id, &map_s2c);
                    rustudio_physics::physics::live::overlay_spins(
                        w.d().id,
                        client_own.iter().map(|(r, m)| (*r, (m.1, m.2))),
                    );
                    drop(_s);
                    w.keys_down = keys.clone();
                    w.humanoid_states = client_states;
                    if !gui_layout.is_empty() {
                        // (the client's plugin widgets keep their boxes:
                        // plugin_host/widgets_ui.rs lays them out)
                        let old = std::mem::replace(&mut w.input.gui_layout, gui_layout);
                        host.keep_play_layout(&old, &mut w.input.gui_layout);
                    }
                    w.input.menu_open = menu_open;
                }
                // AbsoluteSize / AbsolutePosition / ViewportSize changes from
                // the new layout (a resized window refits screen-sized GUIs).
                {
                    let _s = rustudio_core::bench::scope("p6b_layout_changes");
                    let _ = rustudio_engine::runtime::ext::fire_layout_changes(&rt.lua);
                }
                let input_scope = rustudio_core::bench::scope("p6b_input_events");
                // GuiService.MenuOpened / MenuClosed (the Esc menu).
                if let Some(gs) = gui_service {
                    for open in &menu_events {
                        rt.fire(gs, if *open { "MenuOpened" } else { "MenuClosed" }, vec![]);
                    }
                }
                // Input reaches ContextActionService's bound actions, then
                // UserInputService (InputBegan / InputChanged / InputEnded,
                // PointerAction for the wheel), one InputObject per device.
                let ev = |state: &str,
                          uit: &str,
                          key: &str,
                          pos: (f64, f64, f64),
                          delta: (f64, f64),
                          gpe: bool| {
                    let s = |x: &str| Value::String(rt.lua.create_string(x).expect("lua string"));
                    rt.spawn_global(
                        "__rs_input_event",
                        vec![
                            s(state),
                            s(uit),
                            s(key),
                            Value::Number(pos.0),
                            Value::Number(pos.1),
                            Value::Number(pos.2),
                            Value::Number(delta.0),
                            Value::Number(delta.1),
                            Value::Boolean(gpe),
                        ],
                    );
                    // (one resumption point per input: runtime.rs)
                    rt.input_resumption_point();
                };
                rt.spawn_global("__rs_input_frame_end", vec![Value::Number(dt as f64)]);
                // The device's motion sensors' new samples (touch screens).
                if rustudio_engine::touch_input::game_touch() {
                    rt.spawn_global("__rs_sensor_frame", vec![]);
                }
                // A press reaches UserInputService.InputBegan before the GUI's
                // MouseButton1Down / Up / Click / Activated, even when press and
                // release land in the same frame (the harness's --click).
                let mouse_buttons = |begin: bool| {
                    for (button, down, processed) in &mouse_events {
                        if *down != begin {
                            continue;
                        }
                        let uit = if *button == 1 { "MouseButton1" } else { "MouseButton2" };
                        ev(
                            if *down { "Begin" } else { "End" },
                            uit,
                            "Unknown",
                            (mx, my, 0.0),
                            (0.0, 0.0),
                            *processed,
                        );
                    }
                };
                mouse_buttons(true);
                game::fire_gui_events(rt, gui_events, gui_service);
                // Fingers, after the GUI's events for them: the input action
                // system and the bound actions, then UserInputService's
                // InputBegan / TouchStarted … (src/library.luau
                // `__rs_touch_event`); then the gestures.
                for t in &touches {
                    let s = |x: &str| Value::String(rt.lua.create_string(x).expect("lua string"));
                    let began_on = rt.lua.create_table().expect("lua table");
                    for r in &t.began_on {
                        let _ = began_on.push(rt.inst(*r));
                    }
                    rt.spawn_global(
                        "__rs_touch_event",
                        vec![
                            s(t.state.name()),
                            Value::Number(t.id as f64),
                            Value::Number(t.x as f64),
                            Value::Number(t.y as f64),
                            Value::Number(t.dx as f64),
                            Value::Number(t.dy as f64),
                            Value::Boolean(t.sunk),
                            Value::Table(began_on),
                        ],
                    );
                    // The finger's handlers before its next event changes
                    // its InputObject (runtime.rs input_resumption_point).
                    rt.input_resumption_point();
                }
                for g in &touch_gestures {
                    use crate::touch_gestures::Gesture;
                    let s = |x: &str| Value::String(rt.lua.create_string(x).expect("lua string"));
                    let points = |pts: &[(f32, f32)]| {
                        let t = rt.lua.create_table().expect("lua table");
                        for (x, y) in pts {
                            let _ = t.push(rustudio_engine::ltypes::LVector2(glam::Vec2::new(*x, *y)));
                        }
                        Value::Table(t)
                    };
                    let n = |v: f32| Value::Number(v as f64);
                    let args = match g {
                        Gesture::Tap { positions, gpe } => vec![s("Tap"), points(positions), Value::Nil, Value::Nil, Value::Nil, Value::Nil, Value::Nil, Value::Boolean(*gpe)],
                        Gesture::TapInWorld { pos, processed_by_ui } => {
                            vec![s("TapInWorld"), points(&[*pos]), Value::Nil, Value::Nil, Value::Nil, Value::Nil, Value::Nil, Value::Boolean(*processed_by_ui)]
                        }
                        Gesture::LongPress { positions, state, gpe } => {
                            vec![s("LongPress"), points(positions), Value::Nil, Value::Nil, Value::Nil, Value::Nil, s(state.name()), Value::Boolean(*gpe)]
                        }
                        Gesture::Pan { positions, translation, velocity, state, gpe } => vec![
                            s("Pan"),
                            points(positions),
                            n(translation.0),
                            n(translation.1),
                            n(velocity.0),
                            n(velocity.1),
                            s(state.name()),
                            Value::Boolean(*gpe),
                        ],
                        Gesture::Pinch { positions, scale, velocity, state, gpe } => {
                            vec![s("Pinch"), points(positions), n(*scale), n(*velocity), Value::Nil, Value::Nil, s(state.name()), Value::Boolean(*gpe)]
                        }
                        Gesture::Rotate { positions, rotation, velocity, state, gpe } => {
                            vec![s("Rotate"), points(positions), n(*rotation), n(*velocity), Value::Nil, Value::Nil, s(state.name()), Value::Boolean(*gpe)]
                        }
                        Gesture::Swipe { direction, touches, gpe } => {
                            vec![s("Swipe"), Value::Nil, Value::Number(*touches as f64), Value::Nil, Value::Nil, Value::Nil, s(direction.name()), Value::Boolean(*gpe)]
                        }
                    };
                    rt.spawn_global("__rs_touch_gesture", args);
                }
                game::step_smooth_scrolls(rt, dt);
                if let Some(on) = window_focus_change {
                    rt.spawn_global("__rs_window_focus", vec![Value::Boolean(on)]);
                }
                if mouse_moved {
                    ev(
                        "Change",
                        "MouseMovement",
                        "Unknown",
                        (mx, my, 0.0),
                        (mouse_delta.x as f64, mouse_delta.y as f64),
                        mouse_move_processed,
                    );
                }
                if wheel != 0.0 {
                    ev(
                        "Change",
                        "MouseWheel",
                        "Unknown",
                        (mx, my, wheel as f64),
                        (0.0, 0.0),
                        wheel_processed,
                    );
                }
                // Button releases after the GUI's events (Up / Click / Activated).
                mouse_buttons(false);
                drop(input_scope);
                let touch_scope = rustudio_core::bench::scope("p6b_touch_humanoid");
                phase.fire_touches(rt, Some(&map_s2c));
                for (a, b, started) in &client_touches {
                    let (ev, twin) = if *started { ("Touched", "LocalSimulationTouched") } else { ("TouchEnded", "StoppedTouching") };
                    rt.fire(*a, ev, vec![rt.inst(*b)]);
                    rt.fire(*b, ev, vec![rt.inst(*a)]);
                    if *started {
                        rustudio_engine::rig::fire_humanoid_touched(rt, *a, *b);
                    }
                    rt.fire(*a, twin, vec![rt.inst(*b)]);
                    rt.fire(*b, twin, vec![rt.inst(*a)]);
                }
                let cseat = seat_server.and_then(|s| {
                    if live {
                        Some(s)
                    } else {
                        map_s2c.get(&s).copied()
                    }
                });
                // Roblox switches CurrentCamera.CameraSubject to a VehicleSeat
                // on sit (activating PlayerModule's VehicleCamera) and restores
                // it to the Humanoid on stand.
                if let (Some(sc), Some(chum)) = (&phase.seat_change, humanoid_client) {
                    let cam_update = rt.world_mut().and_then(|w| {
                        let d = w.d();
                        let ws = d.workspace()?;
                        let cam = match d.prop(ws, "CurrentCamera") {
                            Some(Variant::Ref(c)) if d.exists(c) => c,
                            _ => return None,
                        };
                        let cur = match d.prop(cam, "CameraSubject") {
                            Some(Variant::Ref(r)) if r.is_some() => Some(r),
                            _ => None,
                        };
                        if sc.active {
                            let s = cseat?;
                            if d.class_of(s).as_deref() == Some("VehicleSeat") && cur == Some(chum) {
                                Some((cam, s))
                            } else {
                                None
                            }
                        } else if cur.is_some()
                            && (cur == cseat
                                || cur.is_some_and(|r| {
                                    !d.exists(r) || d.class_of(r).as_deref() == Some("VehicleSeat")
                                }))
                        {
                            Some((cam, chum))
                        } else {
                            None
                        }
                    });
                    if let Some((cam, subj)) = cam_update {
                        rt.set(cam, "CameraSubject", rt.inst(subj));
                    }
                }
                phase.fire_humanoid(rt, humanoid_client, cseat, true);
                phase.fire_npcs(rt, Some(&map_s2c));
                drop(touch_scope);
                let gamepad_scope = rustudio_core::bench::scope("p6b_gamepad_keys");
                if let Some(mut w) = rt.world_mut() {
                    w.input.gamepads = gamepads.connected;
                }
                if let Some(uis) = cuis {
                    let pad = |i: usize| {
                        LEnumItem::from_name("UserInputType", &format!("Gamepad{}", i + 1))
                            .and_then(|e| rustudio_engine::ltypes::enum_value(&rt.lua, e).ok())
                            .unwrap_or(Value::Nil)
                    };
                    for i in 0..8 {
                        if gamepads.removed & (1 << i) != 0 {
                            rt.fire(uis, "GamepadDisconnected", vec![pad(i)]);
                        }
                        if gamepads.added & (1 << i) != 0 {
                            rt.fire(uis, "GamepadConnected", vec![pad(i)]);
                        }
                    }
                }
                if !gamepads.inputs.is_empty() {
                    rustudio_engine::gui::share().selection_visible = true;
                }
                for input in &gamepads.inputs {
                    ev(
                        input.state,
                        &format!("Gamepad{}", input.slot + 1),
                        input.key,
                        (f64::from(input.position.x), f64::from(input.position.y), 0.0),
                        (f64::from(input.delta.x), f64::from(input.delta.y)),
                        false,
                    );
                }
                // Ctrl+Shift+F7 toggles PerformanceStats overlay (like Studio/Client).
                let perf_shortcut = *perf_stats_toggle
                    || (began.iter().any(|(k, processed)| !processed && k == "F7")
                        && keys.contains("LeftControl")
                        && keys.contains("LeftShift"));
                if perf_shortcut {
                    let _ = rustudio_engine::runtime::security::with_main_identity(
                        &rt.lua,
                        rustudio_engine::runtime::security::CORE,
                        || {
                            rt.lua
                                .load(r#"local g = UserSettings():GetService("UserGameSettings"); g.PerformanceStatsVisible = not g.PerformanceStatsVisible"#)
                                .set_name("=perf_stats_shortcut")
                                .exec()
                        },
                    );
                }
                for (list, state) in [(&began, "Begin"), (&ended, "End")] {
                    for (k, processed) in list {
                        ev(state, "Keyboard", k, (0.0, 0.0, 0.0), (0.0, 0.0), *processed);
                    }
                }
                drop(gamepad_scope);
                if let Some(rs) = crs {
                    // A client frame in Roblox's order: PreRender (RenderStepped),
                    // PreAnimation, PreSimulation (Stepped), PostSimulation (Heartbeat).
                    // With the split frame order (the dynamic Humanoid) the
                    // events before the world steps fired there, and
                    // RenderStepped is the last thing before the frame is
                    // drawn: Studio renders the state RenderStepped leaves,
                    // so the camera a script placed there and the character
                    // it followed are drawn together (fired before the world
                    // steps, the drawn character was a frame of motion ahead
                    // of its camera: checks/humanoid-physics/feel).
                    let d = || Value::Number(dt as f64);
                    {
                        // PostSimulation and Heartbeat with everything they
                        // resume (waits end at Heartbeat) run before
                        // RenderStepped fires: what a thread connects or
                        // sets when Heartbeat:Wait() or task.wait() returns
                        // is there for the render step that follows, as in
                        // Studio, where that render step opens the next
                        // frame. (Fired together, the render step missed a
                        // connection made at Heartbeat and a script's first
                        // Move came a frame late: tools/fidelity sprint.)
                        {
                            let _s = rustudio_core::bench::scope("p6b_heartbeat_fire");
                            rt.fire(rs, "PostSimulation", vec![d()]);
                            rt.fire(rs, "Heartbeat", vec![d()]);
                        }
                        if let Some(mut w) = rt.world_mut() {
                            w.realtime = realtime;
                        }
                        {
                            // This is the usual live path (RunService exists),
                            // so include it in the same counter as the fallback.
                            let _s = rustudio_core::bench::scope("p6b_rt_step");
                            rt.step(dt as f64);
                        }
                        if studio_path() {
                            if let Some(mut w) = rt.world_mut() {
                                hum_glue::scriptable_camera_focus(w.dm());
                            }
                        }
                        {
                            let _s = rustudio_core::bench::scope("p6b_render_fire");
                            rt.fire(rs, "RenderStepped", vec![d()]);
                            rt.fire(rs, "PreRender", vec![d()]);
                        }
                        {
                            let _s = rustudio_core::bench::scope("p6b_render_dispatch");
                            rt.dispatch();
                        }
                    }
                }
                if let Some(mut w) = rt.world_mut() {
                    w.realtime = realtime;
                }
                let _s = rustudio_core::bench::scope("p6b_rt_step");
                if crs.is_none() {
                    rt.step(dt as f64);
                }
            });
            drop(lua_sc);
            if let Some((seat, ti, tf, si, sf)) = vehicle_changed {
                self.with_side(Side::Server, |rt, _, _| {
                    rt.apply_prop(seat, "Throttle", Variant::Int32(ti));
                    rt.apply_prop(seat, "ThrottleFloat", Variant::Float32(tf));
                    rt.apply_prop(seat, "Steer", Variant::Int32(si));
                    rt.apply_prop(seat, "SteerFloat", Variant::Float32(sf));
                    rt.dispatch();
                });
            }
            self.fire_server_gui_buttons(server_buttons);
            let req = rustudio_core::bench::scope("p6c_requests");
            self.game_requests(Side::Client);
            self.read_client_input_state();
            // Shift lock / first person: the root turns to the camera RenderStepped
            // left, before the frame is drawn (play_humanoid.rs `hum_face_camera`).
            // **A live client runs it too.** `RunMode::Play` only left every
            // joined session with a body that never turned with its camera:
            // `client_camera_heading` reads the client's `Camera`, and on a live
            // client that is `self.doc` (group 2). `camera_relative` is what
            // decides whether the place asked for it; the mode does not.
            if matches!(mode, RunMode::Play | RunMode::Client) && studio_path() {
                self.hum_face_camera();
            }
            if !remotes_after_adopt {
                // (else after step 6's character write: `remotes_after_adopt`)
                self.deliver_remotes();
            }
            // Client -> Server Animator replication for the local player's character
            // (in Play Solo, the owning client drives its character's Animator and
            // replicates those tracks back to the local server Animator; live client
            // sessions have no local Side::Server runtime).
            if !live {
                if let Some((s_anim, c_anim)) = self.play.as_ref().and_then(|s| {
                    let hum = s.character.as_ref()?.humanoid;
                    let sa = self
                        .doc
                        .dom
                        .get_by_ref(hum)?
                        .children()
                        .iter()
                        .copied()
                        .find(|r| self.doc.class_of(*r).is_some_and(|c| c == "Animator"))?;
                    let ca = s.map.s2c.get(&sa).copied()?;
                    Some((sa, ca))
                }) {
                    let snaps = self
                        .with_side(Side::Client, |rt, _, _| {
                            rustudio_engine::anim_replicate::collect_client_tracks(&rt.lua, c_anim)
                        })
                        .unwrap_or_default();
                    self.with_side(Side::Server, |rt, _, _| {
                        rustudio_engine::anim_replicate::sync_from_client(&rt.lua, s_anim, &snaps);
                    });
                }
            }
            drop(req);
            // Pose only remote rigs with active mirrored tracks, then carry
            // client-only welds from their resulting limb positions. This is
            // local presentation, never an ownership grant or network upload.
            let _cj = rustudio_core::bench::scope("p6d_client_joints");
            let mut animated = if live {
                self.with_live_client(|rt| rustudio_engine::anim_replicate::live_animated_models(&rt.lua)).unwrap_or_default()
            } else { Default::default() };
            if let Some(s) = self.play.as_mut() {
                if live {
                    let local_model = s.character.as_ref().map(|c| c.model);
                    if let Some(model) = local_model {
                        animated.remove(&model);
                    }
                    s.client_joints.solve_live(&mut self.doc, &animated, local_model);
                } else if let Some(cd) = s.other_doc.as_mut() {
                    s.client_joints.solve(cd, &s.map.c2s);
                }
            }
            // Animator.Transform was written in this client phase. The owner's
            // rig was intentionally excluded from the generic live-rig pass;
            // apply that fresh pose once now, as Studio's Motor6D joint stage
            // does after Animator, rather than displaying last tick's sample.
            if live {
                self.hum_late_pose();
            }
            drop(_cj);
            let _cp = rustudio_core::bench::scope("p6e_client_physics");
            // (a live client steps no second document below, so nothing there
            // can fall; the variable stays because the Play Solo branch writes it)
            #[allow(unused_mut)]
            let server_doc = self.doc.id;
            let mut client_fallen_signals: Vec<(Ref, Ref, Vec<Ref>)> = Vec::new();
            if let Some(s) = self.play.as_mut() {
                // Velocities client scripts gave parts (the character's own
                // stay for client_root_movers).
                let own: HashSet<Ref> = if live {
                    s.physics.skip.iter().copied().collect()
                } else {
                    s.physics.skip.iter().filter_map(|r| s.map.s2c.get(r).copied()).collect()
                };
                let vel: Vec<(Ref, glam::Vec3)> = match s.client.as_mut().and_then(|c| c.world.as_mut()) {
                    Some(mut w) => {
                        let (keep, take) = std::mem::take(&mut w.velocity_requests)
                            .into_iter()
                            .partition(|(r, _)| own.contains(r));
                        w.velocity_requests = keep;
                        take
                    }
                    None => Vec::new(),
                };
                // … and the assemblies this player owns besides its character
                // (SetNetworkOwner(player)): in Studio the owning client simulates
                // them, so its scripts' AssemblyLinearVelocity / AssemblyAngularVelocity
                // writes and impulses move them for everyone (probe T23_kickvel /
                // T23_kickimp: a client-owned swing set going by a LocalScript swings
                // and carries the character standing on it). Here the server's world
                // is the one simulation: they go there. (Replicated parts the client
                // does not own stay as they were: Studio ignores those writes.)
                // (RUSTUDIO_SOLVER=studio only: the rapier path keeps its behaviour.)
                let player = s.player;
                let roots: Vec<Ref> = if studio_path() {
                    rustudio_engine::runtime::domains::world::part::player_owned_roots_of(server_doc, player)
                } else {
                    Vec::new()
                };
                let owned = s.physics.owned_bodies(&roots);
                s.physics.client_owned = owned.clone();
                let vel: Vec<(Ref, glam::Vec3)> = if owned.is_empty() {
                    vel
                } else {
                    let (mine, rest): (Vec<_>, Vec<_>) =
                        vel.into_iter().partition(|(r, _)| s.map.c2s.get(r).is_some_and(|sr| s.physics.in_bodies(*sr, &owned)));
                    for (r, v) in mine {
                        if let Some(sr) = s.map.c2s.get(&r).copied() {
                            s.physics.set_velocity(sr, v);
                        }
                    }
                    if let Some(cid) = s.other_doc.as_ref().map(|d| d.id) {
                        let pick = |r: Ref| s.map.c2s.get(&r).is_some_and(|sr| s.physics.in_bodies(*sr, &owned));
                        let sets = rustudio_physics::physics::live::take_spin_sets_of(cid, pick);
                        let adds = rustudio_physics::physics::live::take_spins_of(cid, pick);
                        for (r, w, add) in sets.into_iter().map(|(r, w)| (r, w, false)).chain(adds.into_iter().map(|(r, w)| (r, w, true))) {
                            if let Some(sr) = s.map.c2s.get(&r).copied() {
                                s.physics.set_spin(sr, w, add);
                            }
                        }
                    }
                    rest
                };
                // What the character's step did to those stand-ins goes to the bodies.
                let linked = studio_path() && s.physics.link_active();
                if linked {
                    let kicks = s.physics.link_kicks();
                    let bodies = s.physics.link_bodies();
                    s.client_sim.kick(&kicks, &bodies);
                }
                // **A live client has no client world of its own.** `other_doc`
                // is Play Solo's second DataModel (the client copy the local
                // server replicates into); a join's world is `self.doc` and its
                // parts are the server's, so there is nothing here to step.
                if live {
                    // (nothing to step: see above)
                } else if let Some(cd) = s.other_doc.as_mut() {
                    let out = s.client_sim.step(&s.physics, cd, &s.map.s2c, &s.map.c2s, &vel, dt);
                    if linked {
                        let motion = s.client_sim.link_motion();
                        s.physics.link_note_motion(&motion, dt);
                    }
                    let can_touch = |r: Ref| !matches!(cd.prop(r, "CanTouch"), Some(Variant::Bool(false)));
                    s.client_touches
                        .extend(out.touches.into_iter().filter(|(a, b, _)| can_touch(*a) && can_touch(*b)));
                    let (c_sigs, _) = unparent_fallen_parts(cd, &out.fallen);
                    client_fallen_signals.extend(c_sigs);
                    // Its step published the client world's stats under the
                    // client's document: the server's mirror goes back under
                    // them for scripts that run before the next frame's.
                    if s.client_sim.has_bodies() {
                        rustudio_physics::physics::live::mirror(server_doc_id, cd.id, &s.map.s2c);
                        let own = s.client_sim.own_motion(&s.map.c2s);
                        rustudio_physics::physics::live::overlay_spins(cd.id, own.into_iter().map(|(r, m)| (r, (m.1, m.2))));
                    }
                }
            }
            for (r, old, below) in client_fallen_signals {
                self.with_side(Side::Client, |rt, _, _| rt.notify_parent(r, old, Ref::none(), below));
            }
        }
        drop(sc);
        if let Some((wall, cpu)) = client_sample {
            let cpu_end = rustudio_core::bench::thread_cpu_ms();
            if cpu_end.is_finite() && cpu_end >= cpu {
                rustudio_core::bench::add("p6_client_sample_cpu", cpu_end - cpu, 1);
                rustudio_core::bench::add("p6_client_sample_wall", wall.elapsed().as_secs_f64() * 1000.0, 1);
            }
        }

        self.collect_garbage(dt, host);

        // 6. Deaths, scripts' Player.Character writes, respawns.
        let (died, reload, set) = std::mem::take(&mut phase.server_out);
        let my_humanoid = self
            .play
            .as_ref()
            .and_then(|s| s.character.as_ref())
            .map(|c| c.humanoid);
        if my_humanoid.is_some_and(|h| died.contains(&h)) {
            if let Some(s) = self.play.as_mut() {
                s.state_log.push("Dead".into());
            }
            self.kill_character();
        }
        for (player, model) in set {
            self.adopt_character(player, model);
        }
        self.character_client_half();
        if remotes_after_adopt {
            // (held back above, until the character write's client half)
            self.deliver_remotes();
        }
        let due = self
            .play
            .as_ref()
            .is_some_and(|s| s.respawn_at.is_some_and(|t| s.time >= t));
        if due || !reload.is_empty() {
            self.respawn();
        }
        let initial_due = self.play.as_mut().is_some_and(|s| {
            let Some(frames) = s.initial_spawn_frames.as_mut() else { return false };
            *frames -= 1;
            if *frames != 0 {
                return false;
            }
            s.initial_spawn_frames = None;
            true
        });
        if initial_due && self.character_auto_loads() {
            self.spawn_character();
        }
        self.replicate();

        self.game_tick_end();

        // Only the camera we seeded is eligible for this temporary follow. A
        // script that moved or replaced it wins before this frame is rendered.
        if mode == RunMode::Client {
            let follow = self.play.as_mut().and_then(|s| s.live_camera_follow.take());
            if let Some(mut follow) = follow {
                let notified = self.play.as_ref().and_then(|s| s.live_notified_character);
                // During a replacement (or the nil gap), hold our last frame
                // instead of following a detached old rig or dropping the
                // fallback before the new root arrives. A provisional hint is
                // allowed to follow while the server has not given a ref.
                let waiting = if follow.provisional {
                    notified.is_some_and(|m| m != follow.model)
                } else {
                    notified != Some(follow.model)
                };
                let pos = if waiting {
                    Some(follow.character_pos)
                } else {
                    live_character_root_pose(&self.doc, follow.model).map(|xf| xf.pos)
                };
                let keep = pos.is_some_and(|pos| follow_seeded_live_camera(&mut self.doc, &mut follow, pos));
                if keep {
                    if let Some(s) = self.play.as_mut() {
                        s.live_camera_follow = Some(follow);
                    }
                }
            }
        }

        // 7. The view is the client's Workspace.CurrentCamera, whatever its
        // CameraType: Roblox's CameraModule (or the place's own camera
        // script) moves it. Looking at the server side frees the editor camera.
        // A live client draws the world itself, so its camera is in `self.doc`;
        // Play Solo puts the client's DataModel in `other_doc` while the server
        // is in front. Reading `other_doc` for `Client` gave `None` and left the
        // editor camera in place over a joined game.
        let client_cam = if mode == RunMode::Client {
            Some(&self.doc)
        } else {
            (mode == RunMode::Play
                && self
                    .play
                    .as_ref()
                    .is_some_and(|s| s.showing == Side::Client))
            .then(|| self.play.as_ref().and_then(|s| s.other_doc.as_ref()))
            .flatten()
        }
        .and_then(|cd| {
            let ws = cd.workspace()?;
            let cam = match cd.prop(ws, "CurrentCamera") {
                Some(Variant::Ref(r)) if cd.exists(r) => r,
                _ => cd.find_child(ws, "Camera")?,
            };
            let xf = rustudio_render::scene::xform_of(cd, cam)?;
            let fov = f32_of(cd.prop(cam, "FieldOfView")).unwrap_or(mech::FOV_DEG);
            // ProjectionType Orthographic (domains/world_camera.rs).
            let ortho = (rustudio_render::scene::enum_u32(cd.prop(cam, "ProjectionType")) == Some(1)).then(|| {
                (
                    f32_of(cd.prop(cam, "OrthographicSize")).unwrap_or(35.0),
                    rustudio_render::scene::enum_u32(cd.prop(cam, "OrthographicMode")).unwrap_or(0),
                )
            });
            let stretch = f32_of(cd.prop(cam, "ViewStretch")).unwrap_or(1.0);
            Some((xf, fov, ortho, stretch))
        });
        if let Some((xf, fov, ortho, stretch)) = client_cam {
            self.cam.ortho = ortho;
            self.cam.stretch = stretch;
            let look = -xf.rot.z_axis;
            self.cam.pos = xf.pos;
            self.cam.set_rotation(xf.rot);
            self.cam.focus = xf.pos + look * 10.0;
            self.cam.fov_deg = fov;
            self.cam.mode = CameraMode::Fly;
        } else {
            self.cam.ortho = None;
            self.cam.stretch = 1.0;
        }
        // RUSTUDIO_FEEL_TRACE: what this frame draws (the view's camera and
        // the character's root as they are when the tick ends), for
        // checks/humanoid-physics/feel.
        if feel_trace() {
            if let Some(s) = self.play.as_ref() {
                let root = s.character.as_ref().and_then(|c| {
                    let cr = s.map.s2c.get(&c.rig.root).copied()?;
                    rustudio_render::scene::xform_of(s.other_doc.as_ref()?, cr)
                });
                if let Some(r) = root {
                    let yaw = |look: Vec3| (-look.x).atan2(-look.z);
                    rustudio_core::log::tee_log(&format!(
                        "FEELR|{:.4}|{:.4}|{:.4},{:.4},{:.4}|{:.5}|{:.4},{:.4},{:.4}|{:.5}",
                        s.time,
                        dt,
                        r.pos.x,
                        r.pos.y,
                        r.pos.z,
                        yaw(-r.rot.z_axis),
                        self.cam.pos.x,
                        self.cam.pos.y,
                        self.cam.pos.z,
                        yaw(self.cam.forward()),
                    ));
                }
            }
        }
        self.shown_front();
    }


    /// Runs a Luau chunk on one side of the Play session (test harness);
    /// its prints go to Output like a script's. Returns an error message.
    pub fn run_luau(&mut self, side: Side, code: &str) -> Option<String> {
        self.run_luau_as(side, code, rustudio_engine::runtime::security::COMMAND)
    }

    /// `run_luau` at identity `id` (the in-game menu runs as a CoreScript).
    pub fn run_luau_as(&mut self, side: Side, code: &str, id: u8) -> Option<String> {
        if self.play_thread.is_some() {
            return self.threaded_luau(side, code, id);
        }
        self.server_front();
        let r = self.with_side(side, |rt, _, _| {
            // The given identity, for this chunk and what it spawns.
            let out = rustudio_engine::runtime::security::with_main_identity(&rt.lua, id, || {
                // Scripts' _G and shared, with every host global.
                let env = rustudio_engine::globals_parity::harness_env(&rt.lua)?;
                // As a thread, like the Studio command bar: the chunk may
                // yield (task.wait), and its errors still come back here.
                let f = rt.lua.load(code).set_name("=harness").set_environment(env).into_function()?;
                let th = rustudio_engine::runtime::domains::assets_cloud::scene::create_thread(&rt.lua, f)?;
                th.resume::<mlua::MultiValue>(()).map(|_| ())
            })
            .err()
            .map(|e| rustudio_engine::runtime::describe_error(&e));
            rt.dispatch();
            out
        });
        self.shown_front();
        r.flatten()
    }

    /// The chat button state and free rectangle of the client's top bar.
    /// Whether Roblox's real CoreScripts TopBar has verifiably mounted:
    /// the StarterScript started AND the TopBar called
    /// GuiService:SetTopbarInset (raw `World.topbar_inset` is Some). A
    /// hollow load (patch installed, scripts present, nothing mounted)
    /// returns false, so the native fallback top bar/chat/menu and the
    /// fallback stick/jump stay alive and the game stays playable.
    pub fn core_scripts_mounted(&self) -> bool {
        let Some(s) = self.play.as_ref() else { return false };
        s.game.core_scripts_started && self.play_topbar().1.is_some()
    }

    pub(crate) fn play_topbar(&self) -> (bool, Option<rustudio_engine::ltypes::LRect>) {
        let Some(s) = self.play.as_ref() else {
            return (true, None);
        };
        if let Some(view) = s.presentation.as_ref() {
            return (view.chat_on, view.topbar_inset);
        }
        s.client
            .as_ref()
            .and_then(|c| c.world.as_ref())
            .map_or((true, None), |w| (!w.core_gui_off.contains("Chat"), w.topbar_inset))
    }

    /// `with_side` from outside the Play tick (the editor's UI, the plugin
    /// host): the server is put in front first and the shown side back
    /// after, so each side's runtime gets its own DataModel whichever side
    /// the editor shows.
    pub fn with_play_side<R>(
        &mut self,
        side: Side,
        f: impl FnOnce(&Runtime, Option<&Document>, &mut RepMap) -> R,
    ) -> Option<R> {
        self.server_front();
        let r = self.with_side(side, f);
        self.shown_front();
        r
    }

    /// The Play session's sides (server, and the client in Play).
    pub fn play_sides(&self) -> Vec<Side> {
        match self.play.as_ref() {
            Some(s) if s.mode == RunMode::Play => vec![Side::Server, Side::Client],
            // A networked client has no server side at all: the world it draws
            // is the remote one, replicated into its document.
            Some(s) if s.mode == RunMode::Client => vec![Side::Client],
            Some(_) => vec![Side::Server],
            None => Vec::new(),
        }
    }

    /// A side's Lua state between frames (read its app data; don't call
    /// into the runtime with it).
    pub fn play_side_lua(&self, side: Side) -> Option<&mlua::Lua> {
        let s = self.play.as_ref()?;
        match side {
            Side::Server => s.server.as_ref().map(|server| &server.runtime.lua),
            Side::Client => s.client.as_ref().map(|c| &c.runtime.lua),
        }
    }

    /// A side's DataModel between frames (the shown one is `self.doc`).
    pub fn play_side_doc_mut(&mut self, side: Side) -> Option<&mut Document> {
        let s = self.play.as_mut()?;
        if s.showing == side {
            Some(&mut self.doc)
        } else {
            s.other_doc.as_mut()
        }
    }

    /// The other side's DataModel while playing (the one not shown).
    pub fn play_other_doc(&self) -> Option<&Document> {
        self.play.as_ref()?.other_doc.as_ref()
    }

    /// Status text for the toolbar / status bar.
    pub fn play_status(&self) -> Option<String> {
        if self.play_thread.is_some() {
            return self.threaded_status();
        }
        let s = self.play.as_ref()?;
        let what = if s.mode == RunMode::Play {
            "Playing"
        } else {
            "Running"
        };
        let ch = match &s.character {
            Some(c) if c.dead => " · respawning".to_string(),
            Some(c) => {
                let h = if s.showing == Side::Server {
                    self.humanoid_f32(c.humanoid, "Health", 100.0)
                } else {
                    100.0
                };
                format!(" · {} · health {h:.0}", c.state.enum_name())
            }
            None => String::new(),
        };
        let side = if s.client.is_some() {
            format!(" · viewing {}", s.showing.label())
        } else {
            String::new()
        };
        Some(format!("{what} {:.1} s{ch}{side}", s.time))
    }
}

/// `RUSTUDIO_FEEL_TRACE` is set (the per-frame FEELR lines, with RUSTUDIO_LOG_TEE).
fn feel_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTUDIO_FEEL_TRACE").is_some())
}

fn script_enabled(d: &Document, r: Ref) -> bool {
    !matches!(d.prop(r, "Disabled"), Some(Variant::Bool(true)))
        && !matches!(d.prop(r, "Enabled"), Some(Variant::Bool(false)))
}

/// LocalScripts (and RunContext=Client Scripts) under the given client instances.
/// What a character spawn leaves in PlayerGui: a LayerCollector (ScreenGui,
/// BillboardGui, SurfaceGui) with ResetOnSpawn false. Everything else there
/// goes (measured in Studio Play, a script's Folder too).
fn kept_on_spawn(d: &Document, r: Ref) -> bool {
    d.class_of(r).is_some_and(|c| doc::is_a(&c, "LayerCollector"))
        && matches!(d.prop(r, "ResetOnSpawn"), Some(Variant::Bool(false)))
}

/// Puts Studio's data model patch in the client's DataModel
/// (core_scripts::install). Returns what to start and a line for Output.
///
/// What a client's DataModel needs before its CoreScripts can run, put into
/// `cdoc`: `Stats.PerformanceStats` with its native `StatsItem` children (they
/// cannot be made with `Instance.new`, and DevConsole and the PerformanceStats
/// panel read them), then the patch itself — `CoreGui.RobloxGui` and its
/// modules, `CorePackages`, and the CoreScripts by name.
///
/// One function for both clients: Play installs into its replicated client
/// copy and a live join installs into `self.doc`, which *is* its client copy.
/// Two copies of this used to exist and the live half had none at all, which is
/// why a joined place had no TopBar, no Esc menu and no chat.
fn install_client_core(cdoc: &mut Document, live: bool) -> Result<(rustudio_core::core_scripts::Installed, String), String> {
    let root = cdoc.dom.root_ref();
    let stats = cdoc.find_child(root, "Stats").unwrap_or_else(|| {
        cdoc.dom
            .insert(root, InstanceBuilder::new("Stats").with_name("Stats"))
    });
    let perf = cdoc
        .dom
        .get_by_ref(stats)
        .and_then(|s| {
            s.children()
                .iter()
                .copied()
                .find(|c| cdoc.dom.get_by_ref(*c).is_some_and(|i| i.name == "PerformanceStats"))
        })
        .unwrap_or_else(|| {
            cdoc.dom
                .insert(stats, InstanceBuilder::new("Folder").with_name("PerformanceStats"))
        });
    for n in [
        "Memory", "CPU", "GPU", "NetworkSent", "NetworkReceived", "Ping",
        "MaxMemory", "MaxCPU", "MaxGPU", "MaxNetworkSent", "MaxNetworkReceived", "MaxPing",
    ] {
        let exists = cdoc.dom.get_by_ref(perf).is_some_and(|p| {
            p.children()
                .iter()
                .any(|c| cdoc.dom.get_by_ref(*c).is_some_and(|i| i.name == n))
        });
        if !exists {
            cdoc.dom.insert(
                perf,
                InstanceBuilder::new("StatsItem")
                    .with_name(n)
                    .with_property("DisplayName", rbx_dom_weak::types::Variant::String(n.into())),
            );
        }
    }
    if live {
        let started = std::time::Instant::now();
        match rustudio_engine::player_experience::install(cdoc) {
            Ok(installed) => {
                let note = format!("Player InExperience CoreGui: {} modules and {} CoreScripts ({} ms)",
                    installed.modules.len(), installed.scripts.len(), started.elapsed().as_millis());
                rustudio_core::load_trace::mark("play: Player InExperience core scripts installed");
                return Ok((installed, note));
            }
            Err(why) => {
                log::warn!("Live: Player InExperience unavailable ({why}); falling back to Studio CoreGui");
                return load_core_scripts(cdoc).map(|(installed, note)|
                    (installed, format!("Player InExperience unavailable ({why}); Studio fallback: {note}")));
            }
        }
    }
    load_core_scripts(cdoc)
}

fn load_core_scripts(cdoc: &mut Document) -> Result<(rustudio_core::core_scripts::Installed, String), String> {
    let path = rustudio_core::core_scripts::patch_path().ok_or_else(|| {
        format!("CoreScripts: no {} in the Studio install", rustudio_core::core_scripts::PATCH)
    })?;
    let t0 = std::time::Instant::now();
    let (installed, cached) =
        rustudio_core::core_scripts::install_cached(cdoc, &path).map_err(|e| format!("CoreScripts: {e}"))?;
    let note = format!(
        "CoreScripts: {} modules and {} CoreScripts from {} ({} ms, {})",
        installed.modules.len(),
        installed.scripts.len(),
        path.display(),
        t0.elapsed().as_millis(),
        if cached { "cached" } else { "decoded" }
    );
    rustudio_core::load_trace::mark("play: core scripts installed");
    Ok((installed, note))
}

fn client_scripts(cd: &Document, under: &[Option<Ref>]) -> Vec<Ref> {
    let mut out = Vec::new();
    for u in under.iter().flatten() {
        // The ref may have gone: a live document is written every frame, and
        // `descendants_of` panics rather than returning nothing.
        if cd.dom.get_by_ref(*u).is_none() {
            continue;
        }
        for i in cd.dom.descendants_of(*u) {
            let client_script = i.class == "Script"
                && rustudio_render::scene::enum_u32(cd.prop(i.referent(), "RunContext")) == Some(2);
            if (i.class == "LocalScript" || client_script) && script_enabled(cd, i.referent()) {
                out.push(i.referent());
            }
        }
    }
    out
}

/// The character's pose: capsule → HumanoidRootPart → Motor6D chain, each
/// joint turned by its Motor6D.Transform.
fn character_pose(ch: &Character, transforms: &HashMap<Ref, Xform>) -> Vec<(Ref, Xform)> {
    let rot = Mat3::from_rotation_y(ch.yaw) * Mat3::from_rotation_x(ch.pitch);
    let root = Xform {
        pos: ch.body.pos + Vec3::Y * ch.root_lift,
        rot,
    };
    ch.rig.solve(root, transforms)
}

/// The Humanoid controller's view of a character (round 22): its hip
/// (R6: the 2-stud legs), root size and the box its torso, head and
/// root fill in the root's frame, from the root's bottom up (Studio's limbs
/// don't collide; anything under the root's bottom is the floor rays' job).
fn hum_shape(doc: &Document, model: Ref, root_lift: f32) -> rustudio_physics::physics::HumShape {
    let root = doc.character_root(model);
    let root_xf = root.and_then(|r| rustudio_render::scene::xform_of(doc, r));
    let size = root.and_then(|r| rustudio_render::scene::vec3_of(doc.prop(r, "Size"))).unwrap_or(Vec3::new(2.0, 2.0, 1.0));
    let hip = rig::root_height(doc, model) - size.y * 0.5;
    let mut lo = -size * 0.5;
    let mut hi = size * 0.5;
    for inst in doc.dom.descendants_of(model) {
        if !doc::is_a(&inst.class, "BasePart") {
            continue;
        }
        let r = inst.referent();
        let s = rustudio_render::scene::vec3_of(doc.prop(r, "Size")).unwrap_or(Vec3::ONE);
        if !matches!(inst.name.as_str(), "UpperTorso" | "LowerTorso" | "Torso" | "Head") {
            continue;
        }
        let (Some(rx), Some(px)) = (root_xf, rustudio_render::scene::xform_of(doc, r)) else { continue };
        let inv = rx.rot.transpose();
        for i in 0..8 {
            let c = Vec3::new(
                if i & 1 == 0 { -s.x } else { s.x },
                if i & 2 == 0 { -s.y } else { s.y },
                if i & 4 == 0 { -s.z } else { s.z },
            ) * 0.5;
            let w = px.pos + px.rot * c;
            let l = inv * (w - rx.pos);
            lo = lo.min(l);
            hi = hi.max(l);
        }
    }
    // From the root's bottom up, whatever hangs lower.
    lo.y = -size.y * 0.5;
    let mut mass = 0.0f32;
    let mut parts = 0u32;
    for inst in doc.dom.descendants_of(model) {
        if doc::is_a(&inst.class, "BasePart") {
            parts += 1;
            if let Some(s) = rustudio_render::scene::vec3_of(doc.prop(inst.referent(), "Size")) {
                mass += s.x * s.y * s.z * mech::PART_DENSITY;
            }
        }
    }
    let r6 = !doc.character_is_r15(model);
    rustudio_physics::physics::HumShape { hip, root_size: size, box_lo: lo, box_hi: hi, root_lift, mass, parts, r6 }
}

/// RUSTUDIO_SOLVER=studio (or studio-nextgen): the Play-side changes that came with the
/// Studio solver port (client-owned assemblies' script velocities, shift lock's turn
/// before the frame is drawn) apply; the default rapier path keeps its old behaviour.
fn studio_path() -> bool {
    rustudio_physics::solver::kind() != rustudio_physics::solver::SolverKind::Rapier
}

impl Game {
    /// The parts whose touches a script hears, on either side (`World::touch_refs`):
    /// the part itself, or every part of a character whose Humanoid.Touched is heard
    /// (rig.rs `fire_humanoid_touched`: the model's direct BasePart children). Given to
    /// the physics when a side's set grew.
    fn sync_touch_interest(&mut self) {
        let Some(s) = self.play.as_mut() else { return };
        let Some(server) = s.server.as_ref() else { return };
        let srev = server.with_world(|w| w.touch_rev).unwrap_or(0);
        let crev = s.client.as_ref().and_then(|c| c.with_world(|w| w.touch_rev)).unwrap_or(0);
        if s.touch_seen == Some((srev, crev)) {
            return;
        }
        s.touch_seen = Some((srev, crev));
        let mut refs: Vec<Ref> = server.with_world(|w| w.touch_refs.iter().copied().collect()).unwrap_or_default();
        let client: Vec<Ref> = s.client.as_ref().and_then(|c| c.with_world(|w| w.touch_refs.iter().copied().collect())).unwrap_or_default();
        for r in client {
            refs.push(r);
            if let Some(sr) = s.map.c2s.get(&r) {
                refs.push(*sr);
            }
        }
        let mut parts: rustc_hash::FxHashSet<Ref> = Default::default();
        for r in refs {
            parts.insert(r);
            for d in [Some(&self.doc), s.other_doc.as_ref()].into_iter().flatten() {
                let Some(i) = d.dom.get_by_ref(r) else { continue };
                if i.class != "Humanoid" {
                    continue;
                }
                let model = i.parent();
                for c in d.dom.get_by_ref(model).map(|m| m.children().to_vec()).unwrap_or_default() {
                    if d.dom.get_by_ref(c).is_some_and(|ci| doc::is_a(&ci.class, "BasePart")) {
                        parts.insert(c);
                        if let Some(sr) = s.map.c2s.get(&c) {
                            parts.insert(*sr);
                        }
                    }
                }
            }
        }
        s.physics.set_touch_interest(parts);
    }
}

#[cfg(test)]
mod client_start_order_tests {
    use crate::game::Game;
    use rbx_dom_weak::InstanceBuilder;
    use rustudio_engine::runtime::{RunMode, Side};

    #[test]
    fn play_uses_workspace_signal_behavior_on_both_sides() {
        use super::SignalMode;
        use rbx_dom_weak::{types::Enum, ustr};

        let mut game = Game::new(None);
        let workspace = game.doc.workspace().unwrap();
        game.doc.dom.get_by_ref_mut(workspace).unwrap().properties.insert(
            ustr("SignalBehavior2"),
            Enum::from_u32(2).into(),
        );
        game.start_play(RunMode::Play, &mut (), false, None);
        let play = game.play.as_ref().unwrap();
        for side in [&play.server, &play.client] {
            let world = side.as_ref().unwrap().world.as_ref().unwrap();
            assert_eq!(world.signal_mode, SignalMode::Deferred);
        }
    }

    /// Studio Play: a ReplicatedFirst LocalScript runs before the
    /// StarterPlayerScripts and StarterGui ones. A Future test place's
    /// boot cover (made in ReplicatedFirst, found and removed by a
    /// StarterPlayerScripts script) stayed black because rustudio ran the
    /// PlayerScripts first, which made a second cover nobody removed.
    #[test]
    fn replicated_first_local_scripts_run_first() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let ls = |src: &str| InstanceBuilder::new("LocalScript").with_property("Source", src.to_string());
        let rf = game.doc.find_child(root, "ReplicatedFirst")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("ReplicatedFirst").with_name("ReplicatedFirst")));
        let sp = game.doc.find_child(root, "StarterPlayer")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("StarterPlayer").with_name("StarterPlayer")));
        let sps = game.doc.find_child(sp, "StarterPlayerScripts")
            .unwrap_or_else(|| game.doc.dom.insert(sp, InstanceBuilder::new("StarterPlayerScripts").with_name("StarterPlayerScripts")));
        let sg = game.doc.find_child(root, "StarterGui")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("StarterGui").with_name("StarterGui")));
        let gui = game.doc.dom.insert(sg, InstanceBuilder::new("ScreenGui").with_name("G"));
        game.doc.dom.insert(sps, ls(r#"
            _G.order = (_G.order or "") .. "sps,"
            local pg = game:GetService("Players").LocalPlayer:WaitForChild("PlayerGui")
            _G.found = pg:FindFirstChild("Cover") ~= nil
        "#));
        game.doc.dom.insert(gui, ls(r#"_G.order = (_G.order or "") .. "gui,""#));
        game.doc.dom.insert(rf, ls(r#"
            _G.order = (_G.order or "") .. "rf,"
            local c = Instance.new("ScreenGui")
            c.Name = "Cover"
            c.Parent = game:GetService("Players").LocalPlayer:WaitForChild("PlayerGui")
        "#));
        game.start_play(RunMode::Play, &mut (), false, None);
        assert!(game.is_playing());
        let ctx = egui::Context::default();
        for _ in 0..30 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game.run_luau(Side::Client, r#"
                assert(string.sub(_G.order or "", 1, 3) == "rf,", "order " .. tostring(_G.order))
                assert(_G.found == true, "PlayerScripts script did not see ReplicatedFirst's cover")
            "#),
            None
        );
    }

    fn tick(game: &mut Game, n: usize) {
        let ctx = egui::Context::default();
        for _ in 0..n {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
    }

    #[test]
    fn solo_death_still_schedules_and_creates_a_replacement() {
        let mut game = Game::new(None);
        game.play_shows_client = false;
        game.start_play(RunMode::Play, &mut (), false, None);
        tick(&mut game, 6);
        let first = game.play.as_ref().unwrap().character.as_ref().unwrap().model;
        game.kill_character();
        assert!(game.play.as_ref().unwrap().respawn_at.is_some());
        game.respawn();
        let replacement = game.play.as_ref().unwrap().character.as_ref().unwrap().model;
        assert_ne!(first, replacement);
        assert!(!game.play.as_ref().unwrap().character.as_ref().unwrap().dead);
    }

    #[test]
    fn death_after_character_model_was_removed_does_not_traverse_a_stale_ref() {
        let mut game = Game::new(None);
        game.play_shows_client = false;
        game.start_play(RunMode::Play, &mut (), false, None);
        tick(&mut game, 6);
        let model = game.play.as_ref().unwrap().character.as_ref().unwrap().model;
        game.doc.dom.destroy(model);
        game.kill_character();
        assert!(game.play.as_ref().unwrap().character.as_ref().unwrap().dead);
    }

    #[test]
    fn engine_join_and_spawn_notify_server_scripts_before_client_gui() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let sss = game.doc.find_child(root, "ServerScriptService").unwrap();
        let sg = game.doc.find_child(root, "StarterGui").unwrap();
        game.doc.dom.insert(sss, InstanceBuilder::new("Script").with_property("Source", r#"
            local players = game:GetService("Players")
            players.ChildAdded:Connect(function(player)
                assert(player:IsA("Player") and player:FindFirstChildOfClass("Backpack"))
                Instance.new("Folder", player).Name = "Joined"
            end)
            players.PlayerAdded:Connect(function(player)
                player.Changed:Connect(function(property)
                    if property == "Character" then
                        Instance.new("Folder", player.Character).Name = "Assigned"
                        local tool = Instance.new("Tool")
                        tool.TextureId = "rbxassetid://123"
                        tool.Parent = player.Backpack
                    end
                end)
            end)
            workspace.ChildAdded:Connect(function(model)
                if players:GetPlayerFromCharacter(model) then
                    Instance.new("Folder", model).Name = "Parented"
                end
            end)
        "#.to_string()));
        let gui = game.doc.dom.insert(sg, InstanceBuilder::new("ScreenGui"));
        game.doc.dom.insert(gui, InstanceBuilder::new("LocalScript").with_property("Source", r#"
            local player = game:GetService("Players").LocalPlayer
            assert(player:FindFirstChild("Joined"), "join data missing when GUI started")
            assert(player.Character:FindFirstChild("Assigned"), "Character Changed data missing when GUI started")
            assert(player.Character:FindFirstChild("Parented"), "Workspace ChildAdded data missing when GUI started")
            local tool = player.Backpack:FindFirstChildOfClass("Tool")
            assert(tool and tool.TextureId == "rbxassetid://123", "spawn loadout missing when GUI started")
            _G.spawnReady = true
        "#.to_string()));
        game.start_play(RunMode::Play, &mut (), false, None);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local player = game:GetService("Players").LocalPlayer
                assert(player.Character == nil and _G.spawnReady == nil, "character or GUI ran at join")
                assert(not player:FindFirstChild("Joined"), "join data arrived in the bootstrap snapshot")
            "#),
            None
        );
        tick(&mut game, 5);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local player = game:GetService("Players").LocalPlayer
                assert(player:FindFirstChild("Joined"), "join data did not replicate")
                assert(player.Character == nil and _G.spawnReady == nil, "character or GUI ran before the sixth heartbeat")
            "#),
            None
        );
        tick(&mut game, 1);
        assert_eq!(
            game.run_luau(Side::Client, r#"assert(_G.spawnReady == true, "spawn GUI did not see initialized data")"#),
            None
        );
    }

    /// The player joins a server that has run its first frames
    /// (`server_head_start`): what a server module built in a `spawn()` at
    /// require time is in the join snapshot, as on Roblox, where a join
    /// takes seconds on a live server and frames in Studio. (Forsaken's
    /// ServerStarter makes workspace.Map and moves the lobby into it in a
    /// spawn(); a StarterPlayerScripts script of the game indexes
    /// workspace.Map.Lobby at its start.) Server scripts still start
    /// before the player exists.
    #[test]
    fn server_spawned_setup_is_in_the_join_snapshot() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let sss = game.doc.find_child(root, "ServerScriptService").unwrap();
        game.doc.dom.insert(sss, InstanceBuilder::new("Script").with_property("Source", r#"
            _G.players_at_start = #game:GetService("Players"):GetPlayers()
            spawn(function()
                local map = Instance.new("Folder")
                map.Name = "Map"
                map.Parent = workspace
                Instance.new("Folder", map).Name = "Lobby"
            end)
            task.spawn(function()
                game:GetService("RunService").Heartbeat:Wait()
                Instance.new("Folder", workspace).Name = "Misc"
            end)
        "#.to_string()));
        let sp = game.doc.find_child(root, "StarterPlayer").unwrap();
        let sps = game.doc.find_child(sp, "StarterPlayerScripts").unwrap();
        game.doc.dom.insert(sps, InstanceBuilder::new("LocalScript").with_property("Source", r#"
            _G.lobby_at_start = workspace:FindFirstChild("Map") ~= nil
                and workspace.Map:FindFirstChild("Lobby") ~= nil
            _G.misc_at_start = workspace:FindFirstChild("Misc") ~= nil
        "#.to_string()));
        game.start_play(RunMode::Play, &mut (), false, None);
        assert_eq!(
            game.run_luau(Side::Server, r#"assert(_G.players_at_start == 0, "a player existed when server scripts started")"#),
            None
        );
        assert_eq!(
            game.run_luau(Side::Client, r#"
                assert(_G.lobby_at_start == true, "the spawn()'d workspace.Map.Lobby was not in the join snapshot")
                assert(_G.misc_at_start == true, "the Heartbeat-waited workspace.Misc was not in the join snapshot")
            "#),
            None
        );
    }

    #[test]
    fn legacy_player_gui_clicks_reach_server_scripts() {
        use rustudio_engine::gui::{GuiArg, GuiEvent};

        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let sg = game.doc.find_child(root, "StarterGui").unwrap();
        game.doc.dom.insert(sg, InstanceBuilder::new("ScreenGui").with_child(
            InstanceBuilder::new("TextButton").with_child(
                InstanceBuilder::new("Script").with_property("Source", r#"
                    _G.events = {}
                    script.Parent.MouseButton1Down:Connect(function(x, y)
                        table.insert(_G.events, x .. "," .. y)
                    end)
                    script.Parent.MouseButton1Click:Connect(function()
                        table.insert(_G.events, "clicked")
                    end)
                    script.Parent.Activated:Connect(function()
                        table.insert(_G.events, "activated")
                    end)
                "#.to_string()),
            ),
        ));
        game.play_shows_client = false;
        game.start_play(RunMode::Play, &mut (), false, None);
        tick(&mut game, 6);
        let s = game.play.as_ref().unwrap();
        let gui = game.doc.find_child(s.player, "PlayerGui").unwrap();
        let button = game.doc.dom.descendants_of(gui).find(|i| i.class == "TextButton").unwrap().referent();
        let client = s.map.s2c[&button];
        game.fire_server_gui_buttons(vec![
            GuiEvent::Fire(client, "MouseButton1Down", vec![GuiArg::Num(12.0), GuiArg::Num(34.0)]),
            GuiEvent::Fire(client, "MouseButton1Click", vec![]),
            GuiEvent::Fire(client, "Activated", vec![]),
        ]);
        assert_eq!(
            game.run_luau(Side::Server, r#"assert(table.concat(_G.events, ";") == "12,34;clicked")"#),
            None,
        );
    }

    /// Studio Play (measured): ReplicatedFirst, then StarterPlayerScripts
    /// (no character yet), then CharacterAdded, and only then StarterGui's
    /// LocalScripts, copied into PlayerGui when the character spawns. A
    /// CharacterAdded handler's deferred work runs before they start.
    #[test]
    fn starter_gui_copies_in_after_character_added() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let ls = |src: &str| InstanceBuilder::new("LocalScript").with_property("Source", src.to_string());
        let sp = game.doc.find_child(root, "StarterPlayer")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("StarterPlayer").with_name("StarterPlayer")));
        let sps = game.doc.find_child(sp, "StarterPlayerScripts")
            .unwrap_or_else(|| game.doc.dom.insert(sp, InstanceBuilder::new("StarterPlayerScripts").with_name("StarterPlayerScripts")));
        let sg = game.doc.find_child(root, "StarterGui")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("StarterGui").with_name("StarterGui")));
        let gui = game.doc.dom.insert(sg, InstanceBuilder::new("ScreenGui").with_name("G"));
        let sss = game.doc.find_child(root, "ServerScriptService")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("ServerScriptService")));
        game.doc.dom.insert(sss, InstanceBuilder::new("Script").with_property("Source", r#"
            local heartbeat = game:GetService("RunService").Heartbeat
            game:GetService("Players").PlayerAdded:Connect(function(player)
                local early = Instance.new("Folder")
                early.Name = "Early"
                early.Parent = player
                for _ = 1, 5 do heartbeat:Wait() end
                local afterBeat = Instance.new("Folder")
                afterBeat.Name = "AfterBeat"
                afterBeat.Parent = player
            end)
        "#.to_string()));
        game.doc.dom.insert(sps, ls(r#"
            local p = game:GetService("Players").LocalPlayer
            _G.log = { "sps char=" .. tostring(p.Character ~= nil) .. " g=" .. tostring(p.PlayerGui:FindFirstChild("G") ~= nil) }
            assert(not p:FindFirstChild("Early"), "PlayerAdded changes arrived in the bootstrap packet")
            p.ChildAdded:Connect(function(child)
                if child.Name == "Early" or child.Name == "AfterBeat" then
                    table.insert(_G.log, child.Name)
                end
            end)
            -- made before the first spawn: Studio keeps both through it
            Instance.new("ScreenGui", p.PlayerGui).Name = "PreGui"
            Instance.new("Folder", p.PlayerGui).Name = "PreFolder"
            p.CharacterAdded:Connect(function()
                table.insert(_G.log, "added")
                task.defer(function() table.insert(_G.log, "deferred") end)
            end)
        "#));
        game.doc.dom.insert(gui, ls(r#"
            local p = game:GetService("Players").LocalPlayer
            assert(p:FindFirstChild("AfterBeat"), "the GUI started before the player's replicated data")
            table.insert(_G.log, "gui char=" .. tostring(p.Character ~= nil))
        "#));
        game.start_play(RunMode::Play, &mut (), false, None);
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local got = table.concat(_G.log, ",")
                assert(got == "sps char=false g=false,Early,AfterBeat,added,deferred,gui char=true", got)
                local pg = game:GetService("Players").LocalPlayer.PlayerGui
                assert(pg:FindFirstChild("PreGui") and pg:FindFirstChild("PreFolder"), "first spawn reset PlayerGui")
            "#),
            None
        );
    }

    /// Studio Play's respawn (measured): a ResetOnSpawn ScreenGui in PlayerGui
    /// is replaced by a fresh StarterGui copy, one a LocalScript made goes, a
    /// Folder too; a ResetOnSpawn false one (copied or made) stays, never
    /// copied twice.
    #[test]
    fn respawn_resets_player_gui() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let sg = game.doc.find_child(root, "StarterGui")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("StarterGui").with_name("StarterGui")));
        game.doc.dom.insert(sg, InstanceBuilder::new("ScreenGui").with_name("Resets"));
        game.doc.dom.insert(sg, InstanceBuilder::new("ScreenGui").with_name("Keeps").with_property("ResetOnSpawn", false));
        game.start_play(RunMode::Play, &mut (), false, None);
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local pg = game:GetService("Players").LocalPlayer.PlayerGui
                _G.r, _G.k = pg:WaitForChild("Resets"), pg:WaitForChild("Keeps")
                local a = Instance.new("ScreenGui"); a.Name = "MadeResets"; a.Parent = pg
                local b = Instance.new("ScreenGui"); b.Name = "MadeKeeps"; b.ResetOnSpawn = false; b.Parent = pg
                local f = Instance.new("Folder"); f.Name = "MadeFolder"; f.Parent = pg
            "#),
            None
        );
        assert_eq!(game.run_luau(Side::Server, "game:GetService('Players'):GetPlayers()[1]:LoadCharacter()"), None);
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local pg = game:GetService("Players").LocalPlayer.PlayerGui
                local function n(name) local k = 0 for _, c in pg:GetChildren() do if c.Name == name then k += 1 end end return k end
                assert(n("Resets") == 1 and pg.Resets ~= _G.r, "Resets not replaced")
                assert(n("Keeps") == 1 and pg.Keeps == _G.k, "Keeps copied again or replaced")
                assert(n("MadeResets") == 0, "MadeResets survived")
                assert(n("MadeKeeps") == 1, "MadeKeeps went")
                assert(n("MadeFolder") == 0, "MadeFolder survived")
            "#),
            None
        );
    }

    #[test]
    fn chat_modules_folder_added_when_load_default_chat_enabled() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        if game.doc.find_child(root, "Chat").is_none() {
            game.doc.dom.insert(root, InstanceBuilder::new("Chat").with_name("Chat"));
        }
        game.start_play(RunMode::Play, &mut (), false, None);
        assert_eq!(
            game.run_luau(Side::Server, r#"assert(game:GetService("Chat"):FindFirstChild("ChatModules") ~= nil, "missing ChatModules")"#),
            None
        );

        let mut game_off = Game::new(None);
        let root_off = game_off.doc.dom.root_ref();
        let chat_off = game_off
            .doc
            .find_child(root_off, "Chat")
            .unwrap_or_else(|| game_off.doc.dom.insert(root_off, InstanceBuilder::new("Chat").with_name("Chat")));
        game_off
            .doc
            .dom
            .get_by_ref_mut(chat_off)
            .unwrap()
            .properties
            .insert(rbx_dom_weak::ustr("LoadDefaultChat"), rbx_dom_weak::types::Variant::Bool(false));
        game_off.start_play(RunMode::Play, &mut (), false, None);
        assert_eq!(
            game_off.run_luau(Side::Server, r#"assert(game:GetService("Chat"):FindFirstChild("ChatModules") == nil, "unexpected ChatModules")"#),
            None
        );
    }
}

#[cfg(test)]
mod character_weld_and_fall_tests {
    use crate::game::Game;
    use rbx_dom_weak::{ustr, InstanceBuilder};
    use rustudio_core::doc;
    use rustudio_engine::runtime::{RunMode, Side};

    fn tick(game: &mut Game, n: usize) {
        let ctx = egui::Context::default();
        for _ in 0..n {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
    }

    fn with_floor() -> Game {
        let mut game = Game::new(None);
        let ws = game.doc.workspace().expect("workspace");
        game.doc.dom.insert(ws, InstanceBuilder::new("Part").with_name("Floor")
            .with_property("Anchored", true)
            .with_property("Size", rbx_dom_weak::types::Vector3::new(200.0, 2.0, 200.0))
            .with_property("CFrame", rbx_dom_weak::types::CFrame::new(rbx_dom_weak::types::Vector3::new(0.0, -1.0, 0.0), rbx_dom_weak::types::Matrix3::identity())));
        game
    }

    #[test]
    fn live_owned_character_uses_animator_transform_in_the_same_render_phase() {
        use glam::{Mat3, Vec3};
        use rbx_dom_weak::types::{CFrame, Matrix3, Variant, Vector3};
        use rustudio_core::math::Xform;

        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let ws = game.doc.workspace().unwrap();
        let players = game.doc.find_child(game.doc.dom.root_ref(), "Players").unwrap();
        let player = game.doc.dom.insert(players, InstanceBuilder::new("Player"));
        let model = game.doc.dom.insert(ws, InstanceBuilder::new("Model"));
        let root_frame = Xform { pos: Vec3::new(3.0, 8.0, -2.0), rot: Mat3::IDENTITY };
        let root = game.doc.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart")
            .with_property("CFrame", root_frame.to_cframe())
            .with_property("NetworkOwnerV3", Variant::Int64(42)));
        let torso = game.doc.dom.insert(model, InstanceBuilder::new("Part").with_name("Torso"));
        let arm = game.doc.dom.insert(model, InstanceBuilder::new("Part").with_name("Right Arm"));
        game.doc.dom.insert(model, InstanceBuilder::new("Humanoid").with_property("RootPart", Variant::Ref(root)));
        let ident = CFrame::identity();
        game.doc.dom.insert(model, InstanceBuilder::new("Motor6D").with_name("RootJoint")
            .with_property("Part0", Variant::Ref(root)).with_property("Part1", Variant::Ref(torso))
            .with_property("C0", ident).with_property("C1", ident));
        let shoulder_c0 = CFrame::new(Vector3::new(0.0, 1.0, 0.0), Matrix3::identity());
        let shoulder = game.doc.dom.insert(model, InstanceBuilder::new("Motor6D").with_name("Right Shoulder")
            .with_property("Part0", Variant::Ref(torso)).with_property("Part1", Variant::Ref(arm))
            .with_property("C0", shoulder_c0).with_property("C1", ident));
        game.doc.self_peer = Some(42);
        game.doc.replicated_peer.insert(root, 1);
        game.doc.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        game.doc.set_prop_live(player, ustr("Character"), Variant::Ref(model));
        game.play.as_mut().unwrap().player = player;
        game.bind_live_character();
        assert!(game.live_character_owned(), "the test character must have a confirmed local owner");

        // Stand in for this frame's Animator, which runs after physics in the
        // live-client loop: the late joint stage must consume this new Transform.
        let swing = Xform { pos: Vec3::ZERO, rot: Mat3::from_rotation_x(0.65) };
        game.doc.set_prop_live(shoulder, ustr("Transform"), Variant::CFrame(swing.to_cframe()));
        game.hum_late_pose();
        let expected = game.play.as_ref().unwrap().character.as_ref().unwrap()
            .rig.solve(root_frame, &std::collections::HashMap::from([(shoulder, swing)]))
            .into_iter().collect::<std::collections::HashMap<_, _>>();
        let actual = rustudio_render::scene::xform_of(&game.doc, arm).unwrap();
        assert!((actual.pos - expected[&arm].pos).length() < 1e-4,
            "late Animator pose not presented: actual={actual:?} expected={:?}", expected[&arm]);
        assert!(actual.rot.abs_diff_eq(expected[&arm].rot, 1e-4),
            "late Animator rotation not presented: actual={actual:?} expected={:?}", expected[&arm]);

        let before = actual;
        game.doc.set_prop_live(root, ustr("NetworkOwnerV3"), Variant::Int64(7));
        game.doc.set_prop_live(shoulder, ustr("Transform"), Variant::CFrame(Xform {
            pos: Vec3::ZERO, rot: Mat3::from_rotation_x(-0.8),
        }.to_cframe()));
        game.hum_late_pose();
        assert_eq!(rustudio_render::scene::xform_of(&game.doc, arm).unwrap(), before,
            "a server-owned character must stay replication-driven");
    }

    #[test]
    fn live_rig_finds_weldconstraints_inside_a_streamed_container() {
        use rbx_dom_weak::types::{CFrame, Matrix3, Variant, Vector3};

        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let ws = game.doc.workspace().unwrap();
        let players = game.doc.find_child(game.doc.dom.root_ref(), "Players").unwrap();
        let player = game.doc.dom.insert(players, InstanceBuilder::new("Player"));
        let model = game.doc.dom.insert(ws, InstanceBuilder::new("Model"));
        game.doc.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let root = game.doc.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart"));
        let arm = game.doc.dom.insert(model, InstanceBuilder::new("Part").with_name("Right Arm"));
        game.doc.dom.insert(model, InstanceBuilder::new("Motor6D").with_name("RootJoint")
            .with_property("Part0", Variant::Ref(root))
            .with_property("Part1", Variant::Ref(arm))
            .with_property("C0", CFrame::identity())
            .with_property("C1", CFrame::identity()));
        game.doc.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        game.doc.set_prop_live(player, ustr("Character"), Variant::Ref(model));
        game.play.as_mut().unwrap().player = player;
        game.bind_live_character();
        game.refresh_live_character_rig(); // establish the reader before arrival

        // The server streams a container with a joint to the character under
        // that container, rather than parenting the WeldConstraint beneath an
        // endpoint Part. The marked Tree is the container, not the joint.
        let equipment = game.doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("Equipment"));
        let part = game.doc.dom.insert(equipment, InstanceBuilder::new("Part").with_name("Plate"));
        let offset = CFrame::new(Vector3::new(0.0, 0.0, -2.0), Matrix3::identity());
        let weld = game.doc.dom.insert(equipment, InstanceBuilder::new("WeldConstraint")
            .with_property("Part0", Variant::Ref(arm))
            .with_property("Part1", Variant::Ref(part))
            .with_property("State", 3i32)
            .with_property("CFrame0", offset));
        game.doc.mark_tree(equipment);
        game.refresh_live_character_rig();

        let ch = game.play.as_ref().unwrap().character.as_ref().unwrap();
        assert!(ch.live_outside_joints.contains(&weld), "streamed container joint was not indexed");
        assert!(ch.rig.attached.iter().any(|a| a.handle == part && a.part == arm && !a.loose),
            "the external WeldConstraint was not included in the rig pose: {:?}", ch.rig.attached);
    }

    #[test]
    fn weld_activation_skips_tree_marks_for_destroyed_instances() {
        let mut game = Game::new(None);
        let ws = game.doc.workspace().unwrap();
        let gone = game.doc.dom.insert(ws, InstanceBuilder::new("Model"));
        game.doc.dom.insert(gone, InstanceBuilder::new("WeldConstraint"));
        // Initialize this reader before queuing the removal mark; subsequent
        // journal reads receive the stale Tree ref, as on a live stream-out.
        let _ = game.doc.marks_for(doc::Reader::WeldActivation);
        game.doc.dom.destroy(gone);
        game.doc.mark_tree(gone);
        game.activate_weld_offsets();
        assert!(game.weld_pending.is_empty());
    }

    /// Two unanchored parts receive a WeldConstraint with no stored offset.
    /// The different velocities would pull them apart in the first solver
    /// frame; the pre-step activation must take the arrival offset first, so
    /// the pair stays at the relative pose it had when received.
    #[test]
    fn weld_constraint_takes_arrival_pose_before_unanchored_parts_move() {
        use glam::Vec3;
        use rbx_dom_weak::types::{CFrame, Matrix3, Variant, Vector3};
        use rustudio_core::math::Xform;

        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let ws = game.doc.workspace().unwrap();
        let frame = |x: f32| CFrame::new(Vector3::new(x, 100.0, 0.0), Matrix3::identity());
        let p0 = game.doc.dom.insert(ws, InstanceBuilder::new("Part")
            .with_property("Anchored", false)
            .with_property("CanCollide", false)
            .with_property("CFrame", frame(0.0))
            .with_property("AssemblyLinearVelocity", Vector3::new(0.0, 0.0, 0.0)));
        let p1 = game.doc.dom.insert(ws, InstanceBuilder::new("Part")
            .with_property("Anchored", false)
            .with_property("CanCollide", false)
            .with_property("CFrame", frame(4.0))
            .with_property("AssemblyLinearVelocity", Vector3::new(120.0, 0.0, 0.0)));
        let weld = game.doc.dom.insert(ws, InstanceBuilder::new("WeldConstraint")
            .with_property("Part0", Variant::Ref(p0))
            .with_property("Part1", Variant::Ref(p1))
            .with_property("State", Variant::Int32(1)));
        for r in [p0, p1, weld] {
            game.doc.mark_tree(r);
        }
        tick(&mut game, 1);

        let pose = |r| match game.doc.prop(r, "CFrame") {
            Some(Variant::CFrame(cf)) => Xform::from_cframe(&cf),
            other => panic!("missing CFrame for {r:?}: {other:?}"),
        };
        let a = pose(p0);
        let b = pose(p1);
        let delta = a.inverse().apply(b.pos);
        assert!((delta - Vec3::new(4.0, 0.0, 0.0)).length() < 0.05,
            "the WeldConstraint must keep the arrival offset, got {delta:?}");
        let saved = rustudio_core::body::weld_offset(&game.doc, weld).expect("pre-step offset stored");
        assert!((saved.pos - Vec3::new(4.0, 0.0, 0.0)).length() < 1e-4,
            "the offset must come from arrival, not the fallen pose: {saved:?}");
    }

    /// A part a server script welds onto the character after it spawned
    /// (the weld made while the part is still unparented, then the part put
    /// in the character, as a game's accessory copy does) moves with the
    /// character as one assembly, as in Studio. It used to be simulated loose
    /// as well, fell away and was culled at FallenPartsDestroyHeight.
    #[test]
    fn part_welded_onto_character_after_spawn_rides_with_it() {
        let mut game = with_floor();
        game.start_play(RunMode::Play, &mut (), false, None);
        tick(&mut game, 60);
        assert_eq!(game.run_luau(Side::Server, r#"
            local ch = game:GetService("Players"):GetPlayers()[1].Character
            assert(ch, "no character")
            local head = ch:FindFirstChild("Head")
            local p = Instance.new("Part")
            p.Name = "Carried"; p.Size = Vector3.new(1, 1, 1); p.CanCollide = false; p.Massless = true
            p.CFrame = head.CFrame
            local w = Instance.new("Weld"); w.Part0 = head; w.Part1 = p; w.Parent = p
            p.Parent = ch
        "#), None);
        tick(&mut game, 180);
        assert_eq!(game.run_luau(Side::Server, r#"
            local ch = game:GetService("Players"):GetPlayers()[1].Character
            local p = ch:FindFirstChild("Carried")
            assert(p, "the welded part left the character")
            local d = (p.Position - ch.Head.Position).Magnitude
            assert(d < 0.5, "welded part " .. d .. " studs from the head")
        "#), None);
    }

    /// Existing weld properties may replicate after the joint and part already
    /// exist. A tree-only cache invalidation misses both the new connection and
    /// later edits to its offset.
    #[test]
    fn character_attachment_refreshes_when_existing_weld_changes() {
        let mut game = with_floor();
        game.start_play(RunMode::Play, &mut (), false, None);
        tick(&mut game, 60);
        assert_eq!(game.run_luau(Side::Server, r#"
            local ch = game:GetService("Players"):GetPlayers()[1].Character
            local p = Instance.new("Part")
            p.Name = "LateWeldPart"; p.CanCollide = false; p.Massless = true
            p.CFrame = ch.Head.CFrame * CFrame.new(3, 0, 0); p.Parent = ch
            local w = Instance.new("Weld"); w.Name = "LateWeld"; w.Parent = p
        "#), None);
        tick(&mut game, 5);
        assert_eq!(game.run_luau(Side::Server, r#"
            local ch = game:GetService("Players"):GetPlayers()[1].Character
            local w = ch.LateWeldPart.LateWeld
            w.Part0 = ch.Head; w.Part1 = ch.LateWeldPart; w.C0 = CFrame.new(0, 2, 0)
        "#), None);
        tick(&mut game, 5);
        assert_eq!(game.run_luau(Side::Server, r#"
            local ch = game:GetService("Players"):GetPlayers()[1].Character
            local offset = ch.Head.CFrame:PointToObjectSpace(ch.LateWeldPart.Position)
            assert((offset - Vector3.new(0, 2, 0)).Magnitude < 0.1, "late weld was not applied")
            ch.LateWeldPart.LateWeld.C0 = CFrame.new(0, 3, 0)
        "#), None);
        tick(&mut game, 5);
        assert_eq!(game.run_luau(Side::Server, r#"
            local ch = game:GetService("Players"):GetPlayers()[1].Character
            local offset = ch.Head.CFrame:PointToObjectSpace(ch.LateWeldPart.Position)
            assert((offset - Vector3.new(0, 3, 0)).Magnitude < 0.1, "changed weld offset was not applied")
        "#), None);
    }

    #[test]
    fn player_uses_workspace_fallen_parts_height() {
        let mut game = with_floor();
        let workspace = game.doc.workspace().unwrap();
        game.doc.set_prop_live(workspace, "FallenPartsDestroyHeight".into(), (-1000.0f32).into());
        game.start_play(RunMode::Play, &mut (), false, None);
        tick(&mut game, 10);
        assert_eq!(game.run_luau(Side::Server, r#"
            local character = game:GetService("Players"):GetPlayers()[1].Character
            character:PivotTo(CFrame.new(0, -600, 0))
        "#), None);
        tick(&mut game, 10);
        assert_eq!(game.run_luau(Side::Server, r#"
            local character = game:GetService("Players"):GetPlayers()[1].Character
            assert(character.HumanoidRootPart.Position.Y < -500)
            assert(character.Humanoid.Health > 0)
            character:PivotTo(CFrame.new(0, -1100, 0))
        "#), None);
        tick(&mut game, 10);
        assert!(game.play.as_ref().unwrap().character.as_ref().unwrap().dead);
    }

    /// Studio (measured in Play): a part below FallenPartsDestroyHeight goes
    /// to Parent nil: ChildRemoved and AncestryChanged fire, Destroying does
    /// not, and it can be parented back.
    #[test]
    fn fallen_part_is_unparented_with_signals() {
        let mut game = with_floor();
        game.start_play(RunMode::Play, &mut (), false, None);
        tick(&mut game, 10);
        assert_eq!(game.run_luau(Side::Server, r#"
            _G.fall = {}
            local m = Instance.new("Model"); m.Name = "FallTest"; m.Parent = workspace
            local p = Instance.new("Part"); p.Size = Vector3.new(1, 1, 1)
            p.Position = Vector3.new(50, -490, 50); p.Parent = m
            p.AncestryChanged:Connect(function(_, par) table.insert(_G.fall, "ancestry " .. tostring(par)) end)
            p.Destroying:Connect(function() table.insert(_G.fall, "destroying") end)
            m.ChildRemoved:Connect(function(c) table.insert(_G.fall, "removed " .. c.Name) end)
            _G.fallPart = p
        "#), None);
        tick(&mut game, 180);
        assert_eq!(game.run_luau(Side::Server, r#"
            local got = table.concat(_G.fall, ",")
            assert(_G.fallPart.Parent == nil, "still parented: " .. got)
            assert(string.find(got, "removed Part", 1, true), got)
            assert(string.find(got, "ancestry nil", 1, true), got)
            assert(not string.find(got, "destroying", 1, true), got)
            _G.fallPart.Parent = workspace
            assert(_G.fallPart.Parent == workspace)
        "#), None);
    }

    /// When a Model's PrimaryPart falls below FallenPartsDestroyHeight,
    /// PrimaryPart clears to nil and an ancestor Model left without BaseParts
    /// is removed from the tree (matching Studio).
    #[test]
    fn fallen_primary_part_clears_primary_part_and_empty_model() {
        let mut game = Game::new(None);
        game.start_play(RunMode::Play, &mut (), false, None);
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 10);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local m = Instance.new("Model"); m.Name = "FallModel"
                local p = Instance.new("Part"); p.Name = "Handle"; p.Size = Vector3.new(1, 1, 1)
                p.Position = Vector3.new(80, -490, 80); p.Parent = m
                m.PrimaryPart = p
                m.Parent = workspace
                _G.fm = m
                _G.fp = p
            "#),
            None
        );
        tick(&mut game, 180);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                assert(_G.fp.Parent == nil, "Handle should unparent")
                assert(_G.fm.PrimaryPart == nil, "PrimaryPart should clear to nil")
                assert(_G.fm.Parent == nil, "empty Model should unparent after last BasePart fell")
            "#),
            None
        );
    }
}

#[cfg(test)]
mod spawn_script_order_tests {
    use crate::game::Game;
    use rbx_dom_weak::InstanceBuilder;
    use rustudio_engine::runtime::{RunMode, Side};

    /// Studio Play: on each spawn the client
    /// runs CharacterAdded, then the new ResetOnSpawn GUI's LocalScript, then the
    /// new character's LocalScript (StarterCharacterScripts). rustudio started the
    /// character's scripts with CharacterAdded, before the GUI's.
    #[test]
    fn gui_local_scripts_start_before_the_characters() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let ls = |src: &str| InstanceBuilder::new("LocalScript").with_property("Source", src.to_string());
        let child = |game: &mut Game, parent, class: &str| {
            game.doc.find_child(parent, class)
                .unwrap_or_else(|| game.doc.dom.insert(parent, InstanceBuilder::new(class).with_name(class)))
        };
        let sp = child(&mut game, root, "StarterPlayer");
        let scs = child(&mut game, sp, "StarterCharacterScripts");
        let sps = child(&mut game, sp, "StarterPlayerScripts");
        let sg = child(&mut game, root, "StarterGui");
        let gui = game.doc.dom.insert(sg, InstanceBuilder::new("ScreenGui").with_name("G"));
        game.doc.dom.insert(sps, ls(r#"
            _G.log = {}
            game:GetService("Players").LocalPlayer.CharacterAdded:Connect(function() table.insert(_G.log, "added") end)
        "#));
        game.doc.dom.insert(gui, ls(r#"table.insert(_G.log, "gui")"#));
        game.doc.dom.insert(scs, ls(r#"table.insert(_G.log, "char")"#).with_name("Probe"));
        game.start_play(RunMode::Play, &mut (), false, None);
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local got = table.concat(_G.log, ",")
                assert(got == "added,gui,char", got)
            "#),
            None
        );
        assert_eq!(game.run_luau(Side::Server, "game:GetService('Players'):GetPlayers()[1]:LoadCharacter()"), None);
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local got = table.concat(_G.log, ",")
                assert(got == "added,gui,char,added,gui,char", got)
            "#),
            None
        );
    }
}

/// Unparent parts that fell below `Workspace.FallenPartsDestroyHeight`.
/// Matches Studio: clears `PrimaryPart` (preserving `WorldPivotData`) on any
/// ancestor `Model` whose `PrimaryPart` fell, unparents the fallen part, and
/// also unparents ancestor `Model`s (other than Workspace/characters) left
/// with no remaining `BasePart` descendants. Returns `(signals, removed)`.
fn unparent_fallen_parts(doc: &mut Document, fallen: &[Ref]) -> (Vec<(Ref, Ref, Vec<Ref>)>, Vec<Ref>) {
    let mut signals: Vec<(Ref, Ref, Vec<Ref>)> = Vec::new();
    let mut removed: Vec<Ref> = Vec::new();
    for &r in fallen {
        let Some(old) = doc.dom.get_by_ref(r).map(|i| i.parent()) else { continue };
        if old.is_none() {
            continue;
        }
        // Clear PrimaryPart on any ancestor Model pointing to `r` or its subtree.
        let mut clear_models: Vec<(Ref, Option<rbx_dom_weak::types::CFrame>)> = Vec::new();
        let mut cur = old;
        while cur.is_some() {
            let Some(inst) = doc.dom.get_by_ref(cur) else { break };
            if doc::is_a(&inst.class, "Model") {
                if let Some(Variant::Ref(pp)) = doc.prop(cur, "PrimaryPart") {
                    if pp.is_some() && (pp == r || doc.is_ancestor(r, pp)) {
                        let cf = match doc.prop(pp, "CFrame") {
                            Some(Variant::CFrame(c)) => Some(c),
                            _ => None,
                        };
                        clear_models.push((cur, cf));
                    }
                }
            }
            cur = inst.parent();
        }
        for (model, cf) in clear_models {
            doc.set_prop_live(model, "PrimaryPart".into(), Variant::Ref(Ref::none()));
            if let Some(c) = cf {
                doc.set_prop_live(model, "WorldPivotData".into(), Variant::OptionalCFrame(Some(c)));
            }
        }
        let below: Vec<Ref> = std::iter::once(r)
            .chain(doc.dom.descendants_of(r).map(|i| i.referent()).filter(|d| *d != r))
            .collect();
        doc.dom.transfer_within(r, Ref::none());
        doc.mark_tree(r);
        signals.push((r, old, below));
        removed.push(r);

        // Studio removes ancestor Models left without any BasePart descendants
        // after a part falls below FallenPartsDestroyHeight (excluding Workspace
        // and character models carrying a Humanoid).
        let mut anc = old;
        while anc.is_some() {
            let Some(inst) = doc.dom.get_by_ref(anc) else { break };
            if inst.class != "Model" {
                break;
            }
            let has_part_or_hum = doc
                .dom
                .descendants_of(anc)
                .any(|d| d.referent() != anc && (doc::is_a(&d.class, "BasePart") || d.class == "Humanoid"));
            if has_part_or_hum {
                break;
            }
            let m_old = inst.parent();
            let m_below: Vec<Ref> = std::iter::once(anc)
                .chain(doc.dom.descendants_of(anc).map(|i| i.referent()).filter(|d| *d != anc))
                .collect();
            doc.dom.transfer_within(anc, Ref::none());
            doc.mark_tree(anc);
            if m_old.is_some() {
                signals.push((anc, m_old, m_below));
            }
            removed.push(anc);
            anc = m_old;
        }
    }
    (signals, removed)
}

#[cfg(test)]
mod respawn_gui_tests {
    use crate::game::Game;
    use rbx_dom_weak::types::{self as rbx_types, Variant};
    use rbx_dom_weak::InstanceBuilder;
    use rustudio_engine::runtime::{RunMode, Side};

    /// Studio 0.748 (a test place's HP bar): on each
    /// spawn after the first, PlayerGui's ResetOnSpawn children are destroyed and
    /// StarterGui's copied in again, with Player.Character already the new model, so
    /// the copy's LocalScript reads the new Humanoid (100 / 100). rustudio kept the
    /// first copy, still bound to the dead Humanoid (HP 0 / 100).
    #[test]
    fn respawn_recopies_reset_on_spawn_guis_bound_to_the_new_humanoid() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let sg = match game.doc.find_child(root, "StarterGui") {
            Some(s) => s,
            None => game.doc.dom.insert(root, InstanceBuilder::new("StarterGui").with_name("StarterGui")),
        };
        let script = |counter: &str| {
            format!(
                r#"local p = game:GetService("Players").LocalPlayer
                local c = p.Character or p.CharacterAdded:Wait()
                local h = c:WaitForChild("Humanoid")
                script.Parent:SetAttribute("hp", h.Health)
                _G.{counter} = (_G.{counter} or 0) + 1"#
            )
        };
        for (name, reset) in [("Reset", true), ("Keep", false)] {
            let g = game.doc.dom.insert(
                sg,
                InstanceBuilder::new("ScreenGui").with_name(name).with_property("ResetOnSpawn", reset),
            );
            game.doc.dom.insert(
                g,
                InstanceBuilder::new("LocalScript").with_name("Bind").with_property("Source", script(name)),
            );
        }
        game.start_play(RunMode::Play, &mut (), false, None);
        assert!(game.is_playing());
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local plr = game:GetService("Players"):GetPlayers()[1]
                if not plr.Character then plr:LoadCharacter() end
            "#),
            None
        );
        tick(&mut game, 60);
        assert_eq!(
            game.run_luau(Side::Client, "local pg = game:GetService('Players').LocalPlayer.PlayerGui
                assert(pg.Reset:GetAttribute('hp') == 100, 'first hp ' .. tostring(pg.Reset:GetAttribute('hp')))
                _G.keepGui = pg.Keep"),
            None
        );
        // Dies (Health 0), then respawns.
        assert_eq!(
            game.run_luau(Side::Server, "game:GetService('Players'):GetPlayers()[1].Character.Humanoid.Health = 0"),
            None
        );
        tick(&mut game, 10);
        assert_eq!(game.run_luau(Side::Server, "game:GetService('Players'):GetPlayers()[1]:LoadCharacter()"), None);
        tick(&mut game, 60);
        assert_eq!(
            game.run_luau(Side::Client, "local pg = game:GetService('Players').LocalPlayer.PlayerGui
                local n = 0
                for _, g in pg:GetChildren() do if g.Name == 'Reset' then n += 1 end end
                assert(n == 1, n .. ' Reset guis')
                assert(_G.Reset == 2, 'Reset ran ' .. tostring(_G.Reset))
                assert(pg.Reset:GetAttribute('hp') == 100, 'hp after respawn ' .. tostring(pg.Reset:GetAttribute('hp')))
                assert(_G.Keep == 1, 'Keep ran ' .. tostring(_G.Keep))
                assert(pg.Keep == _G.keepGui, 'Keep was replaced')"),
            None
        );
    }

    /// Sitting in an unanchored VehicleSeat moves the character onto the seat
    /// without pulling the vehicle toward the character, switches
    /// CurrentCamera.CameraSubject to the VehicleSeat on the client, and
    /// unseating zeroes Throttle/Steer and restores CameraSubject to Humanoid.
    #[test]
    fn vehicle_seat_seating_camera_subject_and_unseat() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let ws = game.doc.workspace().unwrap();
        let car = game.doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("Car"));
        let chassis = game.doc.dom.insert(
            car,
            InstanceBuilder::new("Part")
                .with_name("Chassis")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(6.0, 1.0, 10.0)))
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(40.0, 3.0, 0.0),
                    rbx_types::Matrix3::identity(),
                )))
                .with_property("Anchored", Variant::Bool(false)),
        );
        let seat = game.doc.dom.insert(
            car,
            InstanceBuilder::new("VehicleSeat")
                .with_name("DriveSeat")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(2.0, 1.0, 2.0)))
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(40.0, 4.0, 0.0),
                    rbx_types::Matrix3::identity(),
                )))
                .with_property("Anchored", Variant::Bool(false)),
        );
        game.doc.dom.insert(
            seat,
            InstanceBuilder::new("WeldConstraint")
                .with_name("SeatToChassis")
                .with_property("Part0", Variant::Ref(chassis))
                .with_property("Part1", Variant::Ref(seat)),
        );
        // Floor under spawn and car.
        game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Floor")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(200.0, 2.0, 200.0)))
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(20.0, 0.0, 0.0),
                    rbx_types::Matrix3::identity(),
                )))
                .with_property("Anchored", Variant::Bool(true)),
        );
        let _ = root;
        game.start_play(RunMode::Play, &mut (), false, None);
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local plr = game:GetService("Players"):GetPlayers()[1]
                local hum = plr.Character:WaitForChild("Humanoid")
                workspace.Car.DriveSeat:Sit(hum)
            "#),
            None
        );
        tick(&mut game, 15);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local seat = workspace.Car.DriveSeat
                local ch = workspace.Car.Chassis
                assert(seat.Occupant ~= nil, "Occupant should be set")
                assert(ch.Position.X > 35, "unanchored car must not teleport to spawn: " .. tostring(ch.Position))
                local cam = workspace.CurrentCamera
                assert(cam.CameraSubject == seat, "CameraSubject should switch to VehicleSeat, got " .. tostring(cam.CameraSubject))
            "#),
            None
        );
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local plr = game:GetService("Players"):GetPlayers()[1]
                plr.Character.Humanoid.Sit = false
            "#),
            None
        );
        tick(&mut game, 15);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local plr = game:GetService("Players").LocalPlayer
                local hum = plr.Character.Humanoid
                local seat = workspace.Car.DriveSeat
                assert(seat.Occupant == nil, "Occupant should clear on unseat")
                assert(seat.Throttle == 0 and seat.Steer == 0, "Throttle/Steer should zero on unseat")
                local cam = workspace.CurrentCamera
                assert(cam.CameraSubject == hum, "CameraSubject should restore to Humanoid, got " .. tostring(cam.CameraSubject))
            "#),
            None
        );
    }

    /// Custom StarterPlayer.StarterCharacter models keep their authored Motor6D
    /// joints rather than being upgraded to read-only-C0 AnimationConstraints.
    #[test]
    fn custom_starter_character_keeps_motor6ds() {
        let mut game = Game::new(None);
        let sp = game.doc.find_child(game.doc.dom.root_ref(), "StarterPlayer").unwrap();
        let sc = rustudio_engine::rig::insert_character(
            &mut game.doc.dom,
            sp,
            "StarterCharacter",
            rustudio_engine::rig::RigType::R15,
            &rustudio_engine::rig::BodyColors::default(),
            &rustudio_engine::rig::Scales::default(),
            rbx_dom_weak::InstanceBuilder::new("Humanoid"),
        );
        assert!(game.doc.dom.descendants_of(sc).any(|i| i.class == "Motor6D"));
        game.start_play(RunMode::Play, &mut (), false, None);
        let ctx = egui::Context::default();
        for _ in 0..30 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local ch = game:GetService("Players").LocalPlayer.Character
                assert(ch, "character missing")
                local waist = ch.UpperTorso:FindFirstChild("Waist")
                assert(waist and waist:IsA("Motor6D"), "expected Motor6D Waist, got " .. tostring(waist and waist.ClassName))
                local c0 = waist.C0
                waist.C0 = c0 * CFrame.Angles(0.1, 0, 0)
            "#),
            None
        );
    }

    #[test]
    fn first_character_load_resets_camera_type_to_custom_but_respawn_preserves_scriptable() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let players = match game.doc.find_child(root, "Players") {
            Some(p) => p,
            None => game
                .doc
                .dom
                .insert(root, InstanceBuilder::new("Players").with_name("Players")),
        };
        if let Some(i) = game.doc.dom.get_by_ref_mut(players) {
            i.properties.insert(
                rbx_dom_weak::ustr("CharacterAutoLoads"),
                rbx_dom_weak::types::Variant::Bool(false),
            );
        }
        game.start_play(RunMode::Play, &mut (), false, None);
        assert!(game.is_playing());
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 5);
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"local cam = workspace.CurrentCamera
                cam.CameraType = Enum.CameraType.Scriptable
                assert(cam.CameraType == Enum.CameraType.Scriptable)"#,
            ),
            None
        );
        assert_eq!(
            game.run_luau(
                Side::Server,
                "game:GetService('Players'):GetPlayers()[1]:LoadCharacter()",
            ),
            None
        );
        tick(&mut game, 10);
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"local cam = workspace.CurrentCamera
                assert(cam.CameraType == Enum.CameraType.Custom, 'first load should reset to Custom, got ' .. tostring(cam.CameraType))
                assert(cam.CameraSubject ~= nil and cam.CameraSubject:IsA('Humanoid'), 'subject should be Humanoid')
                cam.CameraType = Enum.CameraType.Scriptable"#,
            ),
            None
        );
        assert_eq!(
            game.run_luau(
                Side::Server,
                "game:GetService('Players'):GetPlayers()[1]:LoadCharacter()",
            ),
            None
        );
        tick(&mut game, 10);
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"local cam = workspace.CurrentCamera
                assert(cam.CameraType == Enum.CameraType.Scriptable, 'respawn should preserve Scriptable, got ' .. tostring(cam.CameraType))"#,
            ),
            None
        );
    }

    #[test]
    fn remote_event_fire_before_client_connect_is_delivered_on_connect() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let rs = game
            .doc
            .find_child(root, "ReplicatedStorage")
            .unwrap_or_else(|| {
                game.doc
                    .dom
                    .insert(root, InstanceBuilder::new("ReplicatedStorage").with_name("ReplicatedStorage"))
            });
        game.doc
            .dom
            .insert(rs, InstanceBuilder::new("RemoteEvent").with_name("WaveEvent"));
        let sss = game
            .doc
            .find_child(root, "ServerScriptService")
            .unwrap_or_else(|| {
                game.doc.dom.insert(
                    root,
                    InstanceBuilder::new("ServerScriptService").with_name("ServerScriptService"),
                )
            });
        game.doc.dom.insert(
            sss,
            InstanceBuilder::new("Script")
                .with_name("WaveSender")
                .with_property(
                    "Source",
                    r#"
                    local Players = game:GetService("Players")
                    local re = game:GetService("ReplicatedStorage"):WaitForChild("WaveEvent")
                    -- Fired before any player has joined: must reach zero clients.
                    re:FireAllClients("pre-join-ignored")
                    Players.PlayerAdded:Connect(function(p)
                        re:FireClient(p, "early-1")
                        re:FireClient(p, "early-2")
                    end)
                    "#,
                ),
        );
        let sp = game
            .doc
            .find_child(root, "StarterPlayer")
            .unwrap_or_else(|| {
                game.doc
                    .dom
                    .insert(root, InstanceBuilder::new("StarterPlayer").with_name("StarterPlayer"))
            });
        let sps = game
            .doc
            .find_child(sp, "StarterPlayerScripts")
            .unwrap_or_else(|| {
                game.doc.dom.insert(
                    sp,
                    InstanceBuilder::new("StarterPlayerScripts")
                        .with_name("StarterPlayerScripts"),
                )
            });
        game.doc.dom.insert(
            sps,
            InstanceBuilder::new("LocalScript")
                .with_name("LateListener")
                .with_property(
                    "Source",
                    r#"
                    local re = game:GetService("ReplicatedStorage"):WaitForChild("WaveEvent")
                    -- Delay connecting past the first frames, like Knit bootstrapping controllers.
                    task.wait(0.1)
                    _G.received = {}
                    re.OnClientEvent:Connect(function(tag)
                        table.insert(_G.received, tag)
                    end)
                    "#,
                ),
        );

        game.start_play(RunMode::Play, &mut (), false, None);
        assert!(game.is_playing());
        let ctx = egui::Context::default();
        for _ in 0..20 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"local got = table.concat(_G.received or {}, ",")
                assert(got == "early-1,early-2", "expected queued remotes, got: " .. got)"#,
            ),
            None
        );
    }
}

#[cfg(test)]
mod character_set_tests {
    use crate::game::Game;
    use glam::{Mat3, Vec3};
    use rustudio_core::math::Xform;
    use rbx_dom_weak::types::{CFrame, Matrix3, Ref, Variant, Vector3};
    use rbx_dom_weak::{ustr, InstanceBuilder};
    use rustudio_engine::runtime::{RunMode, Side};

    fn tick(game: &mut Game, n: usize) {
        let ctx = egui::Context::default();
        for _ in 0..n {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
    }

    /// A rig as a game keeps one in ReplicatedStorage: HumanoidRootPart,
    /// Torso and Head on Motor6Ds, an R6 Humanoid, and a LocalScript of its
    /// own (its controls).
    fn rig_in_storage(game: &mut Game) -> Ref {
        let root = game.doc.dom.root_ref();
        let rs = match game.doc.find_child(root, "ReplicatedStorage") {
            Some(r) => r,
            None => game.doc.dom.insert(root, InstanceBuilder::new("ReplicatedStorage").with_name("ReplicatedStorage")),
        };
        let rig = game.doc.dom.insert(rs, InstanceBuilder::new("Model").with_name("SwapRig"));
        let at = |y: f32| CFrame::new(Vector3::new(0.0, y, 0.0), Matrix3::identity());
        let mut part = |name: &str, size: (f32, f32, f32), y: f32| -> Ref {
            game.doc.dom.insert(
                rig,
                InstanceBuilder::new("Part")
                    .with_name(name)
                    .with_property("Size", Vector3::new(size.0, size.1, size.2))
                    .with_property("CFrame", at(y)),
            )
        };
        let hrp = part("HumanoidRootPart", (2.0, 2.0, 1.0), 3.0);
        let torso = part("Torso", (2.0, 2.0, 1.0), 3.0);
        let head = part("Head", (2.0, 1.0, 1.0), 4.5);
        game.doc.dom.insert(
            hrp,
            InstanceBuilder::new("Motor6D").with_name("RootJoint").with_property("Part0", hrp).with_property("Part1", torso),
        );
        game.doc.dom.insert(
            torso,
            InstanceBuilder::new("Motor6D")
                .with_name("Neck")
                .with_property("Part0", torso)
                .with_property("Part1", head)
                .with_property("C0", at(1.0))
                .with_property("C1", at(-0.5)),
        );
        game.doc.dom.insert(
            rig,
            InstanceBuilder::new("Humanoid").with_property("RigType", rbx_dom_weak::types::Enum::from_u32(0)),
        );
        game.doc.dom.insert(
            rig,
            InstanceBuilder::new("LocalScript")
                .with_name("RigControl")
                .with_property("Source", "_G.rigScript = (_G.rigScript or 0) + 1".to_string()),
        );
        if let Some(m) = game.doc.dom.get_by_ref_mut(rig) {
            m.properties.insert(ustr("PrimaryPart"), Variant::Ref(hrp));
        }
        rig
    }

    const WATCH: &str = r#"
        _G.added = {}
        _G.removing = {}
        PLR.CharacterAdded:Connect(function(c) table.insert(_G.added, c) end)
        PLR.CharacterRemoving:Connect(function(c) table.insert(_G.removing, c) end)
    "#;

    #[test]
    fn live_observed_contacts_require_received_listener_and_parts() {
        use super::observed_received_contacts;
        use rustudio_core::doc::Document;
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let character = doc.dom.insert(ws, InstanceBuilder::new("Part"));
        let other = doc.dom.insert(ws, InstanceBuilder::new("Part"));
        let local = doc.dom.insert(ws, InstanceBuilder::new("Part"));
        let listener = doc.dom.insert(other, InstanceBuilder::new("TouchTransmitter").with_name("TouchInterest"));
        for r in [character, other, listener] { doc.replicated_peer.insert(r, 1); }
        let observed = [(character, other, true), (character, other, false), (character, local, true)];
        assert_eq!(observed_received_contacts(&doc, &observed), vec![(character, other, listener, true), (character, other, listener, false)]);
        doc.replicated_peer.remove(&listener);
        assert!(observed_received_contacts(&doc, &observed).is_empty());

        // Character/tool-side TouchTransmitter (e.g. equipped weapon Handle or
        // Smiler limb carrying the server's TouchInterest) must also be accepted.
        let weapon_listener = doc.dom.insert(character, InstanceBuilder::new("TouchTransmitter").with_name("TouchInterest"));
        doc.replicated_peer.insert(weapon_listener, 1);
        assert_eq!(
            observed_received_contacts(&doc, &observed),
            vec![(character, other, weapon_listener, true), (character, other, weapon_listener, false)],
        );
    }

    #[test]
    fn live_touch_delivery_uses_the_replicated_document_refs() {
        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let ws = game.doc.workspace().unwrap();
        let a = game.doc.dom.insert(ws, InstanceBuilder::new("Part").with_name("TouchA"));
        let b = game.doc.dom.insert(ws, InstanceBuilder::new("Part").with_name("TouchB"));
        game.with_live_client(|rt| {
            rt.lua.globals().set("A", rt.inst(a)).unwrap();
            rt.lua.globals().set("B", rt.inst(b)).unwrap();
            rt.lua.load(r#"
                _G.touchLog = {}
                A.Touched:Connect(function(other) table.insert(_G.touchLog, other == B and "begin" or "wrong") end)
                A.TouchEnded:Connect(function(other) table.insert(_G.touchLog, other == B and "end" or "wrong") end)
            "#).exec().unwrap();
        }).unwrap();
        let empty = rustudio_core::RefMap::default();
        assert_eq!(super::client_phase_ref(false, &empty, a), None, "solo requires a copied ref");
        let map: rustudio_core::RefMap = [a, b].into_iter()
            .filter_map(|r| super::client_phase_ref(true, &empty, r).map(|mapped| (r, mapped)))
            .collect();
        let phase = super::ServerPhase {
            mode: RunMode::Client, dt: 0.0, realtime: false,
            part_touches: vec![(a, b, true), (a, b, false)], character_touch_start: 0,
            client_only: Default::default(), velocities: Default::default(), state_names: Default::default(),
            npc_events: Vec::new(), state_change: None, seat_change: None, move_event: None,
            running_speed: None, humanoid_server: None, seat_server: None, server_out: Default::default(),
        };
        game.with_live_client(|rt| {
            phase.fire_touches(rt, Some(&map));
            rt.dispatch();
            rt.lua.load(r#"assert(table.concat(_G.touchLog, ",") == "begin,end", table.concat(_G.touchLog, ","))"#).exec().unwrap();
        }).unwrap();
    }

    #[test]
    fn live_client_tick_places_local_weld_without_moving_replicated_anchor() {
        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        assert!(game.is_playing(), "the live runtime must start before testing a tick");
        let ws = game.doc.workspace().unwrap();
        let frame = |x, y, z| CFrame::new(Vector3::new(x, y, z), Matrix3::identity());
        let anchor = game.doc.dom.insert(ws, InstanceBuilder::new("Part")
            .with_property("Anchored", true).with_property("CFrame", frame(10.0, 4.0, 0.0)));
        let local = game.doc.dom.insert(ws, InstanceBuilder::new("Part")
            .with_property("CanCollide", false).with_property("Massless", true)
            .with_property("CFrame", frame(0.0, 0.0, 0.0)));
        let weld = game.doc.dom.insert(local, InstanceBuilder::new("Weld")
            .with_property("Part0", anchor).with_property("Part1", local)
            .with_property("C0", frame(0.0, 2.0, 0.0)).with_property("C1", frame(0.0, 0.0, 0.0)));
        game.doc.replicated_peer.insert(anchor, 1);
        game.doc.mark_tree(anchor);
        game.doc.mark_tree(local);
        game.doc.mark_tree(weld);
        tick(&mut game, 3);
        let pos = |g: &Game, r| match g.doc.prop(r, "CFrame") {
            Some(Variant::CFrame(cf)) => (cf.position.x, cf.position.y, cf.position.z),
            other => panic!("missing part CFrame: {other:?}"),
        };
        assert_eq!(pos(&game, anchor), (10.0, 4.0, 0.0));
        assert_eq!(pos(&game, local), (10.0, 6.0, 0.0));
        game.doc.set_prop_live(anchor, ustr("CFrame"), Variant::CFrame(frame(20.0, 4.0, 1.0)));
        tick(&mut game, 3);
        assert_eq!(pos(&game, anchor), (20.0, 4.0, 1.0));
        assert_eq!(pos(&game, local), (20.0, 6.0, 1.0));
    }

    #[test]
    fn live_character_refreshes_late_root_and_joint_endpoints_without_granting_ownership() {
        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let ws = game.doc.workspace().unwrap();
        let players = game.doc.find_child(game.doc.dom.root_ref(), "Players").unwrap();
        let player = game.doc.dom.insert(players, InstanceBuilder::new("Player"));
        let model = game.doc.dom.insert(ws, InstanceBuilder::new("Model"));
        let hum = game.doc.dom.insert(model, InstanceBuilder::new("Humanoid"));
        game.doc.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        game.doc.set_prop_live(player, ustr("Character"), Variant::Ref(model));
        game.play.as_mut().unwrap().player = player;
        game.bind_live_character();
        assert!(game.play.as_ref().unwrap().character.as_ref().unwrap().rig.root.is_none());
        assert!(!game.live_character_owned());
        let frame = Xform { pos: Vec3::new(3.0, 5.0, 7.0), rot: Mat3::IDENTITY };
        let root = game.doc.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart")
            .with_property("CFrame", frame.to_cframe()));
        game.doc.replicated_peer.insert(root, 1);
        game.doc.self_peer = Some(42);
        game.doc.mark_tree(root);
        game.bind_live_character();
        assert_eq!(game.play.as_ref().unwrap().character.as_ref().unwrap().rig.root, root);
        assert!(!game.live_character_owned(), "streaming a root is not a grant");
        assert!(game.play_owned_root().is_none());
        game.doc.set_prop_live(root, ustr("NetworkOwnerV3"), Variant::Int64(42));
        game.bind_live_character();
        assert!(game.live_character_owned());
        game.play.as_mut().unwrap().physics.add_humanoid(&game.doc, model, root, &[(root, frame)]);
        assert_eq!(game.play_owned_root().unwrap().root, root);
        let limb = game.doc.dom.insert(model, InstanceBuilder::new("Part").with_name("UpperTorso"));
        let motor = game.doc.dom.insert(model, InstanceBuilder::new("Motor6D").with_property("Part0", root));
        game.doc.mark_tree(limb);
        game.doc.mark_tree(motor);
        game.bind_live_character();
        assert!(game.play.as_ref().unwrap().character.as_ref().unwrap().rig.joints.is_empty());
        game.doc.set_prop_live(motor, ustr("Part1"), Variant::Ref(limb));
        game.bind_live_character();
        let ch = game.play.as_ref().unwrap().character.as_ref().unwrap();
        assert_eq!(ch.rig.joints.len(), 1, "property-only endpoint arrival refreshes the chain");
        assert_eq!(ch.rig.joints[0].part1, limb);
        assert!(game.play_owned_root().is_some(), "joint refresh preserves the existing body");
        game.doc.set_prop_live(motor, ustr("Part1"), Variant::Ref(Ref::none()));
        game.bind_live_character();
        assert!(game.play.as_ref().unwrap().character.as_ref().unwrap().rig.joints.is_empty());
        game.doc.set_prop_live(root, ustr("NetworkOwnerV3"), Variant::Int64(7));
        assert!(!game.live_character_owned());
        assert!(game.play_owned_root().is_none(), "revoking the grant stops uplink");
        game.doc.dom.destroy(root);
        game.doc.mark_tree(root);
        game.bind_live_character();
        assert!(game.play.as_ref().unwrap().character.as_ref().unwrap().rig.root.is_none());
        assert!(!game.play.as_ref().unwrap().physics.has_humanoid(model));
        assert_eq!(game.play.as_ref().unwrap().character.as_ref().unwrap().humanoid, hum);
    }

    #[test]
    fn live_confirmed_menu_reset_is_handed_off_without_local_death() {
        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let ws = game.doc.workspace().unwrap();
        let players = game.doc.find_child(game.doc.dom.root_ref(), "Players").unwrap();
        let player = game.doc.dom.insert(players, InstanceBuilder::new("Player"));
        let model = game.doc.dom.insert(ws, InstanceBuilder::new("Model"));
        let hum = game.doc.dom.insert(model, InstanceBuilder::new("Humanoid"));
        game.doc.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart")
            .with_property("CFrame", Xform { pos: Vec3::new(0.0, 5.0, 0.0), rot: Mat3::IDENTITY }.to_cframe()));
        game.doc.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        game.doc.set_prop_live(player, ustr("Character"), Variant::Ref(model));
        game.play.as_mut().unwrap().player = player;
        game.bind_live_character();
        game.play.as_mut().unwrap().game.reset_request = true;
        tick(&mut game, 1);
        let play = game.play.as_mut().unwrap();
        assert_eq!(play.game.live_reset_character.take(), Some(model));
        assert!(!play.character.as_ref().unwrap().dead);
        assert!(!play.game.reset_request);
        tick(&mut game, 1);
        assert!(game.play.as_ref().unwrap().game.live_reset_character.is_none(), "no automatic repeat");
        assert_ne!(game.doc.prop(hum, "Health"), Some(Variant::Float32(0.0)));
    }

    /// The phone's case: the server made the character and the client never
    /// took the bound-character path, so `s.character` is empty while
    /// `Players.LocalPlayer.Character` names the model. Reset must still be
    /// handed to the bridge — it used to need `s.character` and so did
    /// nothing, silently, on exactly this join.
    #[test]
    fn live_menu_reset_reads_the_server_character_without_a_bound_character() {
        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let ws = game.doc.workspace().unwrap();
        let players = game.doc.find_child(game.doc.dom.root_ref(), "Players").unwrap();
        let player = game.doc.dom.insert(players, InstanceBuilder::new("Player"));
        let server_character = game.doc.dom.insert(ws, InstanceBuilder::new("Model"));
        game.doc.dom.insert(server_character, InstanceBuilder::new("Humanoid"));
        game.doc.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        game.doc.set_prop_live(player, ustr("Character"), Variant::Ref(server_character));
        assert!(game.play.as_ref().unwrap().character.is_none(), "no locally bound character");
        game.play.as_mut().unwrap().game.reset_request = true;
        tick(&mut game, 1);
        assert_eq!(
            game.play.as_mut().unwrap().game.live_reset_character.take(),
            Some(server_character),
            "the server's character is what gets named in the request"
        );
    }

    /// And when there is no character to name, say so instead of nothing.
    #[test]
    fn live_menu_reset_without_a_character_warns_and_sends_nothing() {
        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let players = game.doc.find_child(game.doc.dom.root_ref(), "Players").unwrap();
        let player = game.doc.dom.insert(players, InstanceBuilder::new("Player"));
        game.doc.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        game.play.as_mut().unwrap().game.reset_request = true;
        tick(&mut game, 1);
        assert!(game.play.as_mut().unwrap().game.live_reset_character.is_none());
        assert!(
            game.log.iter().any(|l| l.text.contains("Reset Character")),
            "a reset that cannot be sent is reported: {:?}",
            game.log.iter().map(|l| l.text.clone()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn live_forced_dead_enters_state_instead_of_discarding_request() {
        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let ws = game.doc.workspace().unwrap();
        let model = game.doc.dom.insert(ws, InstanceBuilder::new("Model"));
        let root = game.doc.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart")
            .with_property("CFrame", Xform { pos: Vec3::new(0.0, 5.0, 0.0), rot: Mat3::IDENTITY }.to_cframe()));
        let hum = game.doc.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let ch = game.character_at(model, rustudio_engine::rig::RigType::R6, hum, Vec3::new(0.0, 5.0, 0.0), 0.0);
        game.play.as_mut().unwrap().character = Some(ch);
        game.play.as_mut().unwrap().game.forced_state = Some("Dead".into());
        let output = game.hum_pre(1.0 / 60.0);
        assert!(matches!(output.state_change, Some((_, rustudio_core::body::State::Dead))));
        assert!(game.play.as_ref().unwrap().character.as_ref().unwrap().dead);
        assert!(game.doc.exists(root));
    }

    #[test]
    fn live_repeated_move_to_replaces_target_and_fires_on_client() {
        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let ws = game.doc.workspace().unwrap();
        let model = game.doc.dom.insert(ws, InstanceBuilder::new("Model"));
        let root = game.doc.dom.insert(model, InstanceBuilder::new("Part").with_name("HumanoidRootPart")
            .with_property("CFrame", Xform { pos: Vec3::new(0.0, 5.0, 0.0), rot: Mat3::IDENTITY }.to_cframe()));
        let hum = game.doc.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let ch = game.character_at(model, rustudio_engine::rig::RigType::R6, hum, Vec3::new(0.0, 5.0, 0.0), 0.0);
        game.play.as_mut().unwrap().character = Some(ch);
        game.with_live_client(|rt| {
            rt.lua.globals().set("H", rt.inst(hum)).unwrap();
            rt.lua.load(r#"
                results = {}
                H.MoveToFinished:Connect(function(reached) table.insert(results, reached) end)
                for i = 1, 100 do H:MoveTo(Vector3.new(i, 5, 0)) end
            "#).exec().unwrap();
        }).unwrap();
        game.play.as_mut().unwrap().time = 10.0;
        game.game_requests(Side::Client);
        let first = game.play.as_ref().unwrap().game.move_target.unwrap();
        assert_eq!(first.target, Vec3::new(100.0, 5.0, 0.0));
        assert_eq!(first.since, 10.0);
        game.with_live_client(|rt| rt.lua.load("H:MoveTo(Vector3.new(200, 5, 0))").exec().unwrap()).unwrap();
        game.play.as_mut().unwrap().time = 17.0;
        game.game_requests(Side::Client);
        assert_eq!(game.play.as_ref().unwrap().game.move_target.unwrap().since, 17.0, "reissue restarts the timeout");
        game.play.as_mut().unwrap().time = 19.0;
        game.hum_pre(1.0 / 60.0);
        assert!(game.play.as_ref().unwrap().game.move_target.is_some(), "old deadline must not end the new request");
        game.play.as_mut().unwrap().time = 26.0;
        game.hum_pre(1.0 / 60.0);
        game.with_live_client(|rt| {
            rt.dispatch();
            rt.lua.load("assert(#results == 1 and results[1] == false)").exec().unwrap();
            rt.lua.load("H:MoveTo(Vector3.new(0, 5, 0))").exec().unwrap();
        }).unwrap();
        game.game_requests(Side::Client);
        game.hum_pre(1.0 / 60.0);
        game.with_live_client(|rt| {
            rt.dispatch();
            rt.lua.load("assert(#results == 2 and results[2] == true)").exec().unwrap();
        }).unwrap();
        assert!(game.doc.exists(root));
    }

    #[test]
    fn live_camera_binds_streamed_humanoid_without_root_and_respects_game_control() {
        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let players = game.doc.find_child(game.doc.dom.root_ref(), "Players").unwrap();
        let ws = game.doc.workspace().unwrap();
        let player = game.doc.dom.insert(players, InstanceBuilder::new("Player"));
        let camera = game.doc.dom.insert(ws, InstanceBuilder::new("Camera")
            .with_property("CameraType", Variant::Enum(rbx_dom_weak::types::Enum::from_u32(rustudio_core::mech::CAMERA_TYPE_CUSTOM)))
            .with_property("CFrame", CFrame::new(Vector3::new(1.0, 2.0, 3.0), Matrix3::identity())));
        game.doc.set_prop_live(ws, ustr("CurrentCamera"), Variant::Ref(camera));
        game.doc.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        if let Some(session) = game.play.as_mut() { session.player = player; session.live_bound = true; }
        game.with_live_client(|rt| {
            rt.lua.globals().set("CAM", rt.inst(camera)).unwrap();
            rt.lua.load("_G.subjectChanges = 0; CAM:GetPropertyChangedSignal('CameraSubject'):Connect(function() _G.subjectChanges += 1 end)").exec().unwrap();
        }).unwrap();
        let spawn = |game: &mut Game| {
            let model = game.doc.dom.insert(ws, InstanceBuilder::new("Model"));
            let humanoid = game.doc.dom.insert(model, InstanceBuilder::new("Humanoid"));
            game.doc.mark_tree(model);
            game.doc.set_prop_live(player, ustr("Character"), Variant::Ref(model));
            game.bind_live_character();
            (model, humanoid)
        };
        let (first, h1) = spawn(&mut game);
        assert!(super::live_character_root_pose(&game.doc, first).is_none());
        assert_eq!(game.doc.prop(camera, "CameraSubject"), Some(Variant::Ref(h1)));
        game.with_live_client(|rt| rt.lua.load("assert(_G.subjectChanges == 1)").exec().unwrap()).unwrap();
        game.doc.set_prop_live(player, ustr("Character"), Variant::Ref(Ref::none()));
        game.bind_live_character();
        let (_, h2) = spawn(&mut game);
        assert_eq!(game.doc.prop(camera, "CameraSubject"), Some(Variant::Ref(h2)), "stale previous subject is retargeted");
        game.with_live_client(|rt| rt.lua.load("assert(_G.subjectChanges == 2)").exec().unwrap()).unwrap();
        let spectator = game.doc.dom.insert(ws, InstanceBuilder::new("Part"));
        game.doc.set_prop_live(camera, ustr("CameraSubject"), Variant::Ref(spectator));
        let _ = spawn(&mut game);
        assert_eq!(game.doc.prop(camera, "CameraSubject"), Some(Variant::Ref(spectator)), "spectator keeps control");
        game.doc.set_prop_live(camera, ustr("CameraSubject"), Variant::Ref(Ref::none()));
        game.doc.set_prop_live(camera, ustr("CameraType"), Variant::Enum(rbx_dom_weak::types::Enum::from_u32(6)));
        let _ = spawn(&mut game);
        assert_eq!(game.doc.prop(camera, "CameraSubject"), Some(Variant::Ref(Ref::none())), "Scriptable keeps control");
    }

    #[test]
    fn live_first_character_takes_default_camera_from_prespawn_scriptable() {
        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let players = game.doc.find_child(game.doc.dom.root_ref(), "Players").unwrap();
        let ws = game.doc.workspace().unwrap();
        let player = game.doc.dom.insert(players, InstanceBuilder::new("Player"));
        // A loading script left the camera Scriptable at a lobby part
        // before the server spawns us.
        let lobby_part = game.doc.dom.insert(ws, InstanceBuilder::new("Part"));
        let camera = game.doc.dom.insert(ws, InstanceBuilder::new("Camera")
            .with_property("CameraType", Variant::Enum(rbx_dom_weak::types::Enum::from_u32(6)))
            .with_property("CameraSubject", Variant::Ref(lobby_part))
            .with_property("CFrame", CFrame::new(Vector3::new(1.0, 2.0, 3.0), Matrix3::identity())));
        game.doc.set_prop_live(ws, ustr("CurrentCamera"), Variant::Ref(camera));
        game.doc.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        if let Some(session) = game.play.as_mut() { session.player = player; session.live_bound = true; }
        let model = game.doc.dom.insert(ws, InstanceBuilder::new("Model"));
        let humanoid = game.doc.dom.insert(model, InstanceBuilder::new("Humanoid"));
        game.doc.mark_tree(model);
        game.doc.set_prop_live(player, ustr("Character"), Variant::Ref(model));
        game.bind_live_character();
        assert_eq!(
            rustudio_render::scene::enum_u32(game.doc.prop(camera, "CameraType")),
            Some(rustudio_core::mech::CAMERA_TYPE_CUSTOM),
            "first spawn resets a pre-spawn Scriptable camera to Custom"
        );
        assert_eq!(
            game.doc.prop(camera, "CameraSubject"),
            Some(Variant::Ref(humanoid)),
            "first spawn puts the camera on our character"
        );
        // A later respawn keeps the game's spectator choice.
        game.doc.set_prop_live(player, ustr("Character"), Variant::Ref(Ref::none()));
        game.bind_live_character();
        game.doc.set_prop_live(camera, ustr("CameraSubject"), Variant::Ref(lobby_part));
        let model2 = game.doc.dom.insert(ws, InstanceBuilder::new("Model"));
        let _humanoid2 = game.doc.dom.insert(model2, InstanceBuilder::new("Humanoid"));
        game.doc.mark_tree(model2);
        game.doc.set_prop_live(player, ustr("Character"), Variant::Ref(model2));
        game.bind_live_character();
        assert_eq!(
            game.doc.prop(camera, "CameraSubject"),
            Some(Variant::Ref(lobby_part)),
            "respawn spectator camera kept"
        );
    }

    #[test]
    fn live_manual_character_replacement_delivers_lifecycle_before_humanoid() {
        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        assert!(game.is_playing());
        let root = game.doc.dom.root_ref();
        let players = game.doc.find_child(root, "Players").unwrap();
        let ws = game.doc.workspace().unwrap();
        let player = game.doc.dom.insert(players, InstanceBuilder::new("Player").with_name("Local"));
        let cam = game.doc.dom.insert(ws, InstanceBuilder::new("Camera")
            .with_property("CameraType", Variant::Enum(rbx_dom_weak::types::Enum::from_u32(rustudio_core::mech::CAMERA_TYPE_CUSTOM))));
        game.doc.set_prop_live(ws, ustr("CurrentCamera"), Variant::Ref(cam));
        game.doc.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        if let Some(session) = game.play.as_mut() {
            session.player = player;
            session.live_bound = true;
        }
        game.with_live_client(|rt| {
            rt.lua.globals().set("PLR", rt.inst(player)).unwrap();
            rt.lua.load(WATCH).exec().unwrap();
        }).unwrap();
        let first = game.doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("First"));
        game.doc.mark_tree(first);
        game.doc.set_prop_live(player, ustr("Character"), Variant::Ref(first));
        game.bind_live_character();
        game.bind_live_character();
        game.with_live_client(|rt| rt.lua.load(r#"assert(#_G.added == 1 and _G.added[1] == PLR.Character); assert(#_G.removing == 0)"#).exec().unwrap()).unwrap();
        assert!(game.play.as_ref().unwrap().character.is_none(), "physics waits for a Humanoid");
        let hum = game.doc.dom.insert(first, InstanceBuilder::new("Humanoid"));
        game.doc.dom.insert(first, InstanceBuilder::new("Part").with_name("HumanoidRootPart").with_property("CFrame", CFrame::new(Vector3::new(10.0, 5.0, 0.0), Matrix3::identity())));
        game.doc.mark_tree(hum);
        game.bind_live_character();
        assert_eq!(game.play.as_ref().unwrap().character.as_ref().unwrap().model, first);
        assert_eq!(game.doc.prop(cam, "CameraSubject"), Some(Variant::Ref(hum)));
        let motor = game.doc.dom.insert(first, InstanceBuilder::new("Motor6D"));
        game.kill_character();
        assert!(game.play.as_ref().unwrap().character.as_ref().unwrap().dead);
        assert!(game.play.as_ref().unwrap().respawn_at.is_none(), "a live death must not schedule a local spawn");
        assert_eq!(game.doc.dom.get_by_ref(motor).unwrap().parent(), first, "the server owns replicated joints");
        game.doc.set_prop_live(player, ustr("Character"), Variant::Ref(Ref::none()));
        game.bind_live_character();
        assert!(game.play.as_ref().unwrap().character.is_none(), "no old character during respawn");
        let second = game.doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("Second"));
        game.doc.mark_tree(second);
        game.doc.set_prop_live(player, ustr("Character"), Variant::Ref(second));
        game.bind_live_character();
        game.bind_live_character();
        game.with_live_client(|rt| rt.lua.load(r#"assert(#_G.removing == 1 and _G.removing[1].Name == "First"); assert(#_G.added == 2 and _G.added[2] == PLR.Character)"#).exec().unwrap()).unwrap();
        let hum2 = game.doc.dom.insert(second, InstanceBuilder::new("Humanoid"));
        game.doc.dom.insert(second, InstanceBuilder::new("Part").with_name("HumanoidRootPart").with_property("CFrame", CFrame::new(Vector3::new(50.0, 5.0, 0.0), Matrix3::identity())));
        game.doc.mark_tree(hum2);
        game.bind_live_character();
        assert_eq!(game.play.as_ref().unwrap().character.as_ref().unwrap().model, second);
        assert_eq!(game.doc.prop(cam, "CameraSubject"), Some(Variant::Ref(hum2)));
        // Even a stale timer or a misrouted LoadCharacter must not replace the
        // new server character with a client-only model.
        game.play.as_mut().unwrap().respawn_at = Some(0.0);
        tick(&mut game, 1);
        game.respawn();
        game.spawn_character();
        assert!(game.play.as_ref().unwrap().respawn_at.is_none());
        assert_eq!(game.doc.prop(player, "Character"), Some(Variant::Ref(second)));
        assert_eq!(game.play.as_ref().unwrap().character.as_ref().unwrap().model, second);
        assert!(game.doc.exists(second));
        game.with_live_client(|rt| rt.lua.load(r#"assert(#_G.added == 2 and #_G.removing == 1)"#).exec().unwrap()).unwrap();
    }

    /// A server script's `player.Character = rig` (a game's rig swap: the
    /// rig cloned from storage into Workspace, then the write), as Roblox
    /// treats it — a spawn: CharacterRemoving for the old character, which
    /// goes; CharacterAdded for the rig on both sides; the client's
    /// Player.Character the rig, the camera on its Humanoid, its own
    /// LocalScript started; and the player's input moves it from where it
    /// stood. rustudio stored the property and nothing more: the controller
    /// went on driving the old model (which the game then destroyed) and the
    /// rig stood in Workspace as an NPC, dead to input.
    #[test]
    fn server_set_character_is_the_player_character() {
        let mut game = Game::new(None);
        rig_in_storage(&mut game);
        game.start_play(RunMode::Play, &mut (), false, None);
        assert!(game.is_playing());
        tick(&mut game, 90);
        assert_eq!(
            game.run_luau(Side::Server, &format!("local PLR = game:GetService('Players'):GetPlayers()[1]; assert(PLR.Character, 'no character'); _G.old = PLR.Character {WATCH}")),
            None
        );
        assert_eq!(
            game.run_luau(Side::Client, &format!("local PLR = game:GetService('Players').LocalPlayer; _G.old = PLR.Character {WATCH}")),
            None
        );
        // The swap: the rig 12 studs ahead of the character, then the write.
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local plr = game:GetService("Players"):GetPlayers()[1]
                local old = plr.Character
                local rig = game:GetService("ReplicatedStorage").SwapRig:Clone()
                local base = old.HumanoidRootPart.CFrame * CFrame.new(0, 0, -12)
                for _, p in rig:GetChildren() do
                    if p:IsA("BasePart") then
                        p.CFrame = base * CFrame.new(0, p.Position.Y - 3, 0)
                    end
                end
                rig.Parent = workspace
                _G.rig = rig
                _G.rigStart = rig.HumanoidRootPart.Position
                plr.Character = rig
                assert(plr.Character == rig, "Character reads back the rig")
            "#),
            None
        );
        tick(&mut game, 10);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local plr = game:GetService("Players"):GetPlayers()[1]
                assert(plr.Character == _G.rig, "server Character: " .. tostring(plr.Character))
                assert(#_G.removing == 1 and _G.removing[1] == _G.old, "server CharacterRemoving " .. #_G.removing)
                assert(#_G.added == 1 and _G.added[1] == _G.rig, "server CharacterAdded " .. #_G.added)
                assert(_G.old.Parent == nil, "the old character is still in " .. tostring(_G.old.Parent))
                assert(_G.rig.Parent == workspace, "the rig left Workspace")
            "#),
            None
        );
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local plr = game:GetService("Players").LocalPlayer
                local ch = plr.Character
                assert(ch and ch.Name == "SwapRig" and ch ~= _G.old, "client Character: " .. tostring(ch))
                assert(#_G.removing == 1 and _G.removing[1] == _G.old, "client CharacterRemoving " .. #_G.removing)
                assert(#_G.added == 1 and _G.added[1] == ch, "client CharacterAdded " .. #_G.added)
                assert(workspace.CurrentCamera.CameraSubject == ch.Humanoid, "camera on " .. tostring(workspace.CurrentCamera.CameraSubject))
                assert(_G.rigScript == 1, "the rig's LocalScript ran " .. tostring(_G.rigScript) .. " times")
                assert(_G.old.Parent == nil, "the old character is still in " .. tostring(_G.old.Parent))
            "#),
            None
        );
        // The player's input moves the rig: Player:Move, as the control
        // scripts do each frame.
        for _ in 0..90 {
            assert_eq!(
                game.run_luau(Side::Client, "game:GetService('Players').LocalPlayer:Move(Vector3.new(1, 0, 0), false)"),
                None
            );
            tick(&mut game, 1);
        }
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local p = _G.rig.HumanoidRootPart.Position
                local d = p - _G.rigStart
                assert(d.X > 4, "the rig moved " .. tostring(d) .. " on the player's input")
                assert(p.Y > 0 and p.Y < 6, "the rig stands at " .. tostring(p))
                assert((_G.rig.Head.Position - p).Magnitude < 3, "the rig's head is " .. tostring(_G.rig.Head.Position))
            "#),
            None
        );
        // Character = nil: no character, on both sides, the rig gone as a
        // respawn's old character goes.
        assert_eq!(game.run_luau(Side::Server, "game:GetService('Players'):GetPlayers()[1].Character = nil"), None);
        tick(&mut game, 10);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local plr = game:GetService("Players"):GetPlayers()[1]
                assert(plr.Character == nil, "server Character: " .. tostring(plr.Character))
                assert(#_G.removing == 2 and _G.removing[2] == _G.rig, "server CharacterRemoving " .. #_G.removing)
                assert(_G.rig.Parent == nil, "the rig is still in " .. tostring(_G.rig.Parent))
            "#),
            None
        );
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local plr = game:GetService("Players").LocalPlayer
                assert(plr.Character == nil, "client Character: " .. tostring(plr.Character))
                assert(#_G.removing == 2, "client CharacterRemoving " .. #_G.removing)
            "#),
            None
        );
    }

    /// A remote the server fires right after its `player.Character = rig`
    /// reaches the client after the write (the property, CharacterAdded),
    /// as Roblox keeps a property change and a remote fired after it in one
    /// order — a game's "actor created" handler reads
    /// LocalPlayer.Character.Humanoid at once (Forsaken's ActorNetwork; it
    /// builds the ability bar in the same thread). Delivered before the
    /// write's client half, it found the old character, which the server
    /// had just destroyed: "Humanoid is not a valid member of Model", and
    /// no abilities. (play.rs finish_client_phase `remotes_after_adopt`.)
    #[test]
    fn remote_fired_after_a_character_write_sees_the_new_character() {
        let mut game = Game::new(None);
        rig_in_storage(&mut game);
        let root = game.doc.dom.root_ref();
        let rs = game.doc.find_child(root, "ReplicatedStorage").unwrap();
        game.doc.dom.insert(rs, InstanceBuilder::new("RemoteEvent").with_name("ActorCreated"));
        game.start_play(RunMode::Play, &mut (), false, None);
        assert!(game.is_playing());
        tick(&mut game, 90);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local plr = game:GetService("Players").LocalPlayer
                _G.old = plr.Character
                _G.seen = {}
                game:GetService("ReplicatedStorage").ActorCreated.OnClientEvent:Connect(function(rig)
                    local ch = plr.Character
                    table.insert(_G.seen, {
                        isRig = ch == rig,
                        isOld = ch == _G.old,
                        humanoid = ch and ch:FindFirstChildOfClass("Humanoid") ~= nil,
                    })
                end)
            "#),
            None
        );
        // Forsaken's order: the old character destroyed, the rig written,
        // the remote fired — in one server thread.
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local plr = game:GetService("Players"):GetPlayers()[1]
                local rig = game:GetService("ReplicatedStorage").SwapRig:Clone()
                rig.Parent = workspace
                plr.Character:Destroy()
                plr.Character = rig
                game:GetService("ReplicatedStorage").ActorCreated:FireAllClients(rig)
            "#),
            None
        );
        tick(&mut game, 10);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                assert(#_G.seen == 1, "the remote reached the client " .. #_G.seen .. " times")
                local s = _G.seen[1]
                assert(not s.isOld, "the handler found the old, destroyed character")
                assert(s.isRig, "the handler's LocalPlayer.Character is not the rig")
                assert(s.humanoid, "the handler's character has no Humanoid")
            "#),
            None
        );
    }

    #[test]
    fn live_custom_rig_welded_assembly_owner_and_rig_type_resync() {
        let mut game = Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let ws = game.doc.workspace().unwrap();
        let players = game.doc.find_child(game.doc.dom.root_ref(), "Players").unwrap();
        let player = game.doc.dom.insert(players, InstanceBuilder::new("Player"));
        game.doc.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        if let Some(session) = game.play.as_mut() {
            session.player = player;
            session.live_bound = true;
        }
        let model = game.doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("Mech"));
        let hum = game.doc.dom.insert(
            model,
            InstanceBuilder::new("Humanoid")
                .with_property("RigType", rbx_dom_weak::types::Enum::from_u32(0))
                .with_property("HipHeight", 1.5f32),
        );
        let frame = Xform { pos: Vec3::new(0.0, 5.0, 0.0), rot: Mat3::IDENTITY };
        let hrp = game.doc.dom.insert(
            model,
            InstanceBuilder::new("Part")
                .with_name("HumanoidRootPart")
                .with_property("Size", Vector3::new(1.0, 1.0, 1.0))
                .with_property("CFrame", frame.to_cframe()),
        );
        // Giant welded hull receives the server's NetworkOwnerV3 (AssemblyRootPart is NotReplicated).
        let hull = game.doc.dom.insert(
            model,
            InstanceBuilder::new("Part")
                .with_name("Hull")
                .with_property("Size", Vector3::new(6.0, 6.0, 6.0))
                .with_property("CFrame", frame.to_cframe()),
        );
        let weld = game.doc.dom.insert(
            model,
            InstanceBuilder::new("WeldConstraint")
                .with_property("Part0", hrp)
                .with_property("Part1", hull),
        );
        for r in [model, hum, hrp, hull, weld] {
            game.doc.replicated_peer.insert(r, 1);
            game.doc.mark_tree(r);
        }
        game.doc.self_peer = Some(42);
        game.doc.set_prop_live(player, ustr("Character"), Variant::Ref(model));
        game.bind_live_character();
        assert!(!game.live_character_owned(), "no grant on either root or welded hull yet");

        // Grant ownership on the larger welded Hull, not on HumanoidRootPart.
        game.doc.set_prop_live(hull, ustr("NetworkOwnerV3"), Variant::Int64(42));
        game.bind_live_character();
        assert!(
            game.live_character_owned(),
            "welded assembly root carrying NetworkOwnerV3 must grant local character ownership"
        );

        // Revoking NetworkOwnerV3 on the Hull must revoke local ownership.
        game.doc.set_prop_live(hull, ustr("NetworkOwnerV3"), Variant::Int64(7));
        assert!(!game.live_character_owned(), "revoking Hull owner must stop local ownership");

        // RigType / HipHeight property updates resync rig_type and shape without a tree mark.
        assert_eq!(game.play.as_ref().unwrap().character.as_ref().unwrap().rig_type, rustudio_engine::rig::RigType::R6);
        let before_lift = game.play.as_ref().unwrap().character.as_ref().unwrap().root_lift;
        game.doc.set_prop_live(hum, ustr("RigType"), Variant::Enum(rbx_dom_weak::types::Enum::from_u32(1)));
        game.doc.set_prop_live(hum, ustr("HipHeight"), Variant::Float32(4.0));
        game.bind_live_character();
        let ch = game.play.as_ref().unwrap().character.as_ref().unwrap();
        assert_eq!(ch.rig_type, rustudio_engine::rig::RigType::R15, "explicit RigType=R15 update must resync ch.rig_type");
        assert!(
            (ch.root_lift - before_lift - 2.5).abs() < 1e-3,
            "HipHeight 1.5 -> 4.0 must update root_lift by +2.5 (before={before_lift}, after={})",
            ch.root_lift
        );
    }
}

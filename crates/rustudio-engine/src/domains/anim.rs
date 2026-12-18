//! Engine API domain: anim (Humanoid state API, Animator, AnimationTrack,
//! animation clips, curves, keyframes, IKControl, Motor / Motor6D /
//! JointInstance). See crates/rustudio-engine/src/domains/mod.rs for the hook contract and
//! checks/parity/anim.md for the Studio measurements behind each member.
//!
//! - anim_lib.luau: curves (FloatCurve / RotationCurve / ValueCurve /
//!   MarkerCurve / EulerRotationCurve / Vector3Curve / CompositeValueCurve),
//!   Keyframe / Pose / KeyframeSequence, the clip providers, the Animator /
//!   AnimationTrack extras, AnimationNodeDefinition, AnimationRigData and the
//!   Humanoid members written in Luau (statuses, GetAppliedDescription,
//!   ReplaceBodyPartR15, BuildRigFromAttachments, GetRelativeVelocityAtFloor).
//! - anim_ik.rs: IKControl solving and its getters.
//! - anim_types.rs: RotationCurveKey / ValueCurveKey.
//! - here: dispatch, Humanoid Set/GetStateEnabled (+ StateEnabledChanged),
//!   Motor stepping, JointInstance.Active, the Animator's read-only values.
//!
//! What Studio can't do here either (behaviour copied from Studio 0.746):
//! the Humanoid status calls answer false and fire nothing;
//! CompositeValueCurve is flag-disabled (empty); ValueCurve is inert for
//! scripts; GetClipEvaluatorAsync / RegisterEvaluationParallelCallback /
//! AnimationTrack target calls raise Studio's "not enabled / not available"
//! errors; RTAnimationTracker's TrackerError / TrackerPrompt never fire
//! (no camera / face tracker); Motor6D.ChildName / ParentName are
//! NotScriptable ("not a valid member", as Studio says).
#![allow(unused_imports, unused_variables)]

use std::collections::{HashMap, HashSet};

use glam::{Mat3, Vec3};
use mlua::{Function, Lua, MultiValue, Value};
use rbx_dom_weak::types::{Ref, Variant};

use crate::runtime::*;

#[path = "anim_ik.rs"]
mod anim_ik;
#[path = "anim_types.rs"]
pub mod anim_types;
#[path = "anim_tween.rs"]
pub mod anim_tween;
#[path = "anim_tracks.rs"]
pub mod anim_tracks;
#[path = "anim_retarget.rs"]
pub mod anim_retarget;

/// Native steps queued among the frame's RunService events
/// (`Runtime::fire`), run at their place in the signal queue: Studio steps
/// TweenService after the client's PreRender handlers (the server's
/// Heartbeat ones) and the Animator after the PreAnimation handlers.
pub const HOOK_TWEEN: &str = "\0tween";
pub const HOOK_ANIMATE: &str = "\0animate";

/// The frame hook that follows a RunService event on this side, if any.
pub fn hook_after(side: Side, event: &str) -> Option<&'static str> {
    match event {
        "PreAnimation" => Some(HOOK_ANIMATE),
        "PreRender" if side == Side::Client => Some(HOOK_TWEEN),
        "Heartbeat" if side != Side::Client => Some(HOOK_TWEEN),
        _ => None,
    }
}

/// Runs a queued frame hook (from the signal flush / dispatch).
pub fn run_hook(lua: &Lua, name: &str, args: &[Value]) {
    let dt = match args.first() {
        Some(Value::Number(n)) => *n,
        _ => 0.0,
    };
    let r = match name {
        HOOK_TWEEN => {
            let _s = rustudio_core::bench::scope("tween_step");
            anim_tween::step(lua, dt)
        }
        HOOK_ANIMATE => {
            let _s = rustudio_core::bench::scope("animate_step");
            animate(lua, dt)
        }
        _ => Ok(()),
    };
    if let Err(e) = r {
        if let Ok(mut w) = world(lua) {
            w.output.push((rustudio_core::log::Level::Error, format!("{name}: {e}")));
        }
    }
}

/// The Animator's step: tracks (anim_tracks.rs), then IKControls.
fn animate(lua: &Lua, dt: f64) -> mlua::Result<()> {
    anim_tracks::step(lua, dt)?;
    after(lua, dt as f32)
}

pub const METHODS: &[(&str, &str)] = &[
    // Humanoid
    ("AddStatus", "Humanoid"),
    ("RemoveStatus", "Humanoid"),
    ("HasStatus", "Humanoid"),
    ("GetStatuses", "Humanoid"),
    ("AddCustomStatus", "Humanoid"),
    ("RemoveCustomStatus", "Humanoid"),
    ("HasCustomStatus", "Humanoid"),
    ("GetAppliedDescription", "Humanoid"),
    ("GetRelativeVelocityAtFloor", "Humanoid"),
    ("ReplaceBodyPartR15", "Humanoid"),
    ("BuildRigFromAttachments", "Humanoid"),
    ("SetStateEnabled", "Humanoid"),
    ("GetStateEnabled", "Humanoid"),
    // Animator / AnimationController / AnimationTrack
    ("GetTrackByAnimationId", "Animator"),
    ("StepAnimations", "Animator"),
    ("ApplyJointVelocities", "Animator"),
    ("RegisterEvaluationParallelCallback", "Animator"),
    ("GetPlayingAnimationTracks", "AnimationController"),
    ("GetParameter", "AnimationTrack"),
    ("SetParameter", "AnimationTrack"),
    ("GetParameterDefaults", "AnimationTrack"),
    ("GetTargetNames", "AnimationTrack"),
    ("GetTargetInstance", "AnimationTrack"),
    ("SetTargetInstance", "AnimationTrack"),
    // Providers
    ("RegisterAnimationClip", "AnimationClipProvider"),
    ("RegisterActiveAnimationClip", "AnimationClipProvider"),
    ("GetClipEvaluatorAsync", "AnimationClipProvider"),
    // AnimationNodeDefinition / AnimationRigData
    ("AddInputPin", "AnimationNodeDefinition"),
    ("RemoveInputPin", "AnimationNodeDefinition"),
    ("GetOrderedInputPinNames", "AnimationNodeDefinition"),
    ("SetOrderedInputPinNames", "AnimationNodeDefinition"),
    ("LoadFromModel", "AnimationRigData"),
    // Keyframes
    ("AddPose", "Keyframe"),
    ("RemovePose", "Keyframe"),
    ("GetPoses", "Keyframe"),
    ("AddMarker", "Keyframe"),
    ("RemoveMarker", "Keyframe"),
    ("GetMarkers", "Keyframe"),
    ("AddKeyframe", "KeyframeSequence"),
    ("RemoveKeyframe", "KeyframeSequence"),
    ("GetKeyframes", "KeyframeSequence"),
    ("AddSubPose", "Pose"),
    ("RemoveSubPose", "Pose"),
    ("GetSubPoses", "Pose"),
    // Curves
    ("GetKeys", "FloatCurve"),
    ("GetKeyAtIndex", "FloatCurve"),
    ("GetKeyIndicesAtTime", "FloatCurve"),
    ("GetValueAtTime", "FloatCurve"),
    ("InsertKey", "FloatCurve"),
    ("RemoveKeyAtIndex", "FloatCurve"),
    ("SetKeys", "FloatCurve"),
    ("GetKeys", "RotationCurve"),
    ("GetKeyAtIndex", "RotationCurve"),
    ("GetKeyIndicesAtTime", "RotationCurve"),
    ("GetValueAtTime", "RotationCurve"),
    ("InsertKey", "RotationCurve"),
    ("RemoveKeyAtIndex", "RotationCurve"),
    ("SetKeys", "RotationCurve"),
    ("GetKeys", "ValueCurve"),
    ("GetKeyAtIndex", "ValueCurve"),
    ("GetKeyIndicesAtTime", "ValueCurve"),
    ("GetValueAtTime", "ValueCurve"),
    ("InsertKey", "ValueCurve"),
    ("InsertKeyValue", "ValueCurve"),
    ("RemoveKeyAtIndex", "ValueCurve"),
    ("SetKeys", "ValueCurve"),
    ("GetMarkers", "MarkerCurve"),
    ("GetMarkerAtIndex", "MarkerCurve"),
    ("InsertMarkerAtTime", "MarkerCurve"),
    ("RemoveMarkerAtIndex", "MarkerCurve"),
    ("X", "EulerRotationCurve"),
    ("Y", "EulerRotationCurve"),
    ("Z", "EulerRotationCurve"),
    ("GetAnglesAtTime", "EulerRotationCurve"),
    ("GetRotationAtTime", "EulerRotationCurve"),
    ("X", "Vector3Curve"),
    ("Y", "Vector3Curve"),
    ("Z", "Vector3Curve"),
    ("GetValueAtTime", "Vector3Curve"),
    ("GetComponentCurves", "CompositeValueCurve"),
    ("GetValueAtTime", "CompositeValueCurve"),
    // IKControl / Motor
    ("GetChainCount", "IKControl"),
    ("GetChainLength", "IKControl"),
    ("GetNodeLocalCFrame", "IKControl"),
    ("GetNodeWorldCFrame", "IKControl"),
    ("GetRawFinalTarget", "IKControl"),
    ("GetSmoothedFinalTarget", "IKControl"),
    ("SetDesiredAngle", "Motor"),
];

/// Methods that yield, written in Luau and set in `__rs_lua_methods`
/// (anim_lib.luau's YIELDING table) so they run on the calling thread.
pub const LUA_METHODS: &[(&str, &str)] = &[
    ("PlayEmote", "Humanoid"),
    ("PlayEmoteAsync", "Humanoid"),
    ("ApplyAvatarRulesAsync", "Humanoid"),
    ("GetAnimationClipAsync", "AnimationClipProvider"),
    ("GetAnimations", "AnimationClipProvider"),
    ("GetAnimationsAsync", "AnimationClipProvider"),
    ("GetAnimations", "KeyframeSequenceProvider"),
    ("GetAnimationsAsync", "KeyframeSequenceProvider"),
];

/// Events this domain adds. The status events and the tracker events
/// exist in Studio and never fire there (dead status API; no tracker
/// device); InputPinsChanged fires on every pin call.
pub const EVENTS: &[(&str, &str)] = &[
    ("StatusAdded", "Humanoid"),
    ("StatusRemoved", "Humanoid"),
    ("CustomStatusAdded", "Humanoid"),
    ("CustomStatusRemoved", "Humanoid"),
    ("InputPinsChanged", "AnimationNodeDefinition"),
    ("TrackerError", "RTAnimationTracker"),
    ("TrackerPrompt", "RTAnimationTracker"),
];

/// Per-Lua-state animation state.
#[derive(Default)]
struct AnimState {
    scanned: Option<(u64, u64)>,
    doc_id: u64,
    dirty: bool,
    /// Only Motor / Motor6D instances currently moving toward DesiredAngle
    /// (`MaxVelocity > 0` and `|DesiredAngle - CurrentAngle| >= 1e-7`).
    /// Keeps `dstep_anim` O(active) instead of scanning thousands of idle
    /// Motor6Ds in a large place every frame.
    active_motors: HashSet<Ref>,
    ik_set: HashSet<Ref>,
    iks: Vec<Ref>,
    ik: HashMap<Ref, anim_ik::IkState>,
    /// Downloaded animation models being decoded off the gameplay thread.
    /// Kept per VM so a stopped session cannot hand its results to the next.
    clip_decodes: rustudio_core::asset_work::Jobs<Option<rbx_dom_weak::WeakDom>>,
    /// Downloaded animation clips decoded & converted into `NativeSeq` off the
    /// gameplay thread (zero live DOM instances, zero Luau pose tables, zero
    /// `Mark::Tree` journal churn for KeyframeSequences).
    native_clips: rustudio_core::asset_work::Jobs<anim_tracks::DecodedClip>,
}

fn state(lua: &Lua) -> mlua::AppDataRefMut<'_, AnimState> {
    if lua.app_data_ref::<AnimState>().is_none() {
        lua.set_app_data(AnimState::default());
    }
    lua.app_data_mut::<AnimState>().expect("anim state")
}

pub(super) enum NativeClipPoll {
    Ready(anim_tracks::DecodedClip),
    Pending,
    Unavailable,
}

/// Starts or polls a worker-thread animation clip decode for `aid`.
pub(super) fn poll_native_clip(lua: &Lua, aid: u64) -> NativeClipPoll {
    if rbx_dom_weak::deterministic() {
        return match rustudio_core::assets::public_ready(aid) {
            None => NativeClipPoll::Pending,
            Some(Err(_)) => NativeClipPoll::Unavailable,
            Some(Ok(())) => {
                let rustudio_core::assets::Fetch::Ready(bytes) =
                    rustudio_core::assets::public_prefetch(aid)
                else {
                    return NativeClipPoll::Unavailable;
                };
                NativeClipPoll::Ready(anim_tracks::decode_clip_from_bytes(&bytes))
            }
        };
    }
    let key = aid.to_string();
    {
        let mut s = state(lua);
        s.native_clips.poll();
        if let Some(result) = s.native_clips.take(&key) {
            return NativeClipPoll::Ready(result);
        }
        if s.native_clips.running(&key) {
            return NativeClipPoll::Pending;
        }
    }
    match rustudio_core::assets::public_ready(aid) {
        None => NativeClipPoll::Pending,
        Some(Err(_)) => NativeClipPoll::Unavailable,
        Some(Ok(())) => {
            let rustudio_core::assets::Fetch::Ready(bytes) =
                rustudio_core::assets::public_prefetch(aid)
            else {
                return NativeClipPoll::Unavailable;
            };
            let mut s = state(lua);
            s.native_clips
                .start(&key, move || anim_tracks::decode_clip_from_bytes(&bytes));
            NativeClipPoll::Pending
        }
    }
}

/// Hands an already-decoded CurveAnimation WeakDom to `__rs_anim_asset_async`
/// so the Luau fallback does not decode the asset bytes a second time.
pub(super) fn stash_curve_dom(lua: &Lua, aid: u64, dom: rbx_dom_weak::WeakDom) {
    state(lua).clip_decodes.put_back(aid.to_string(), Some(dom));
}

/// Checks whether a clip decode is already finished or in flight without
/// touching disk via `public_prefetch`.
enum ClipPoll {
    Ready(Option<rbx_dom_weak::WeakDom>),
    Running,
    NotStarted,
}

fn poll_clip_decode_existing(lua: &Lua, id: u64) -> ClipPoll {
    let key = id.to_string();
    let mut s = state(lua);
    s.clip_decodes.poll();
    if let Some(result) = s.clip_decodes.take(&key) {
        return ClipPoll::Ready(result);
    }
    if s.clip_decodes.running(&key) {
        return ClipPoll::Running;
    }
    ClipPoll::NotStarted
}

/// Starts or polls one decoded clip. The shared asset pool limits CPU workers;
/// the decoded document is transferred into the live world only on its VM thread.
fn poll_clip_decode(lua: &Lua, id: u64, bytes: std::sync::Arc<Vec<u8>>) -> Option<Option<rbx_dom_weak::WeakDom>> {
    let key = id.to_string();
    let mut s = state(lua);
    s.clip_decodes.poll();
    if let Some(result) = s.clip_decodes.take(&key) {
        return Some(result);
    }
    if !s.clip_decodes.running(&key) {
        s.clip_decodes.start(&key, move || rustudio_core::doc::Document::decode(&bytes).ok());
    }
    None
}

fn mine(class: &str, name: &str) -> bool {
    METHODS
        .iter()
        .any(|(m, b)| *m == name && rustudio_core::doc::is_a(class, b))
}

pub fn call(lua: &Lua, name: &str, this: Ref, args: &MultiValue) -> Option<mlua::Result<MultiValue>> {
    let class = world(lua).ok()?.d().class_of(this)?;
    if !mine(&class, name) {
        return None;
    }
    Some(call_inner(lua, name, this, &class, args))
}

fn arg_at(args: &MultiValue, i: usize) -> Value {
    args.get(i).cloned().unwrap_or(Value::Nil)
}

fn call_inner(lua: &Lua, name: &str, this: Ref, class: &str, args: &MultiValue) -> mlua::Result<MultiValue> {
    match name {
        "SetStateEnabled" => {
            let e = opt_ud::<crate::ltypes::LEnumItem>(&arg_at(args, 1))
                .filter(|e| e.enum_type == "HumanoidStateType")
                .ok_or_else(|| rt_err("SetStateEnabled: HumanoidStateType expected"))?;
            let on = !matches!(arg_at(args, 2), Value::Boolean(false) | Value::Nil);
            {
                let mut w = world(lua)?;
                let set = w.states_disabled.entry(this).or_default();
                if on {
                    set.remove(&*e.name);
                } else {
                    set.insert(e.name.to_string());
                }
                w.requests.state_enabled.push((this, e.name.to_string(), on));
            }
            // Studio fires StateEnabledChanged on every call, changed or not.
            let item = crate::ltypes::enum_value(lua, e)?;
            world(lua)?.fire(this, "StateEnabledChanged", vec![item, Value::Boolean(on)]);
            Ok(MultiValue::new())
        }
        "GetStateEnabled" => {
            let off = opt_ud::<crate::ltypes::LEnumItem>(&arg_at(args, 1)).is_some_and(|e| {
                world(lua)
                    .ok()
                    .and_then(|w| w.states_disabled.get(&this).map(|s| s.contains(&*e.name)))
                    .unwrap_or(false)
            });
            Ok(MultiValue::from_iter([Value::Boolean(!off)]))
        }
        "SetDesiredAngle" => {
            let v = match arg_at(args, 1) {
                Value::Number(n) => n as f32,
                Value::Integer(n) => n as f32,
                ref v => {
                    return Err(rt_err(format!(
                        "Unable to cast {} to float",
                        anim_types::cast_name(v)
                    )))
                }
            };
            store_prop(lua, this, "DesiredAngle", Variant::Float32(v))?;
            let mut s = state(lua);
            s.active_motors.insert(this);
            s.dirty = true;
            Ok(MultiValue::new())
        }
        "StepAnimations" => {
            let dt = match arg_at(args, 1) {
                Value::Number(n) => n,
                Value::Integer(n) => n as f64,
                Value::Nil => 0.0,
                ref v => {
                    return Err(rt_err(format!(
                        "Unable to cast {} to float",
                        anim_types::cast_name(v)
                    )))
                }
            };
            anim_tracks::step_animator(lua, this, dt)?;
            Ok(MultiValue::new())
        }
        "ApplyJointVelocities" => {
            apply_joint_velocities(lua, &arg_at(args, 1))?;
            Ok(MultiValue::new())
        }
        "GetChainCount" | "GetChainLength" | "GetNodeLocalCFrame" | "GetNodeWorldCFrame"
        | "GetRawFinalTarget" | "GetSmoothedFinalTarget" => {
            let index = match arg_at(args, 1) {
                Value::Number(n) => n as i64,
                Value::Integer(n) => n as i64,
                Value::Nil if !name.starts_with("GetNode") => 0,
                ref v => {
                    return Err(rt_err(format!(
                        "Unable to cast {} to int",
                        anim_types::cast_name(v)
                    )))
                }
            };
            let st = state(lua).ik.get(&this).cloned();
            let w = world(lua)?;
            let v = anim_ik::getter(lua, w.d(), this, st.as_ref(), name, index)?;
            Ok(MultiValue::from_iter([v]))
        }
        _ => {
            let f: Function = lua.named_registry_value("rs_anim_call")?;
            let mut a = MultiValue::new();
            a.push_back(Value::String(lua.create_string(name)?));
            a.push_back(inst_value(lua, this)?);
            a.extend(args.iter().skip(1).cloned());
            f.call(a)
        }
    }
}

pub fn prop_get(lua: &Lua, r: Ref, class: &str, key: &str) -> mlua::Result<Option<Value>> {
    match (class, key) {
        ("Animator", "EvaluationThrottled") => return Ok(Some(Value::Boolean(false))),
        ("Animator", "RootMotionWeight") => return Ok(Some(Value::Number(0.0))),
        ("Animator", "RootMotion") => {
            return Ok(Some(mlua::IntoLua::into_lua(
                crate::ltypes::LCFrame(anim_ik::ident()),
                lua,
            )?))
        }
        // Studio derives an AnimationConstraint's parts and frames from its
        // attachments.
        ("AnimationConstraint", "Part0" | "Part1" | "C0" | "C1") => {
            let derived = {
                let w = world(lua)?;
                let d = w.d();
                let has_att = matches!(d.prop(r, "Attachment0"), Some(Variant::Ref(a)) if a.is_some());
                if has_att { rustudio_core::body::joint_frames(d, r) } else { None }
            };
            let Some((p0, p1, c0, c1)) = derived else { return Ok(None) };
            return Ok(Some(match key {
                "Part0" => inst_value(lua, p0)?,
                "Part1" => inst_value(lua, p1)?,
                "C0" => mlua::IntoLua::into_lua(crate::ltypes::LCFrame(c0), lua)?,
                _ => mlua::IntoLua::into_lua(crate::ltypes::LCFrame(c1), lua)?,
            }));
        }
        ("Motor6D", "ChildName" | "ParentName") => {
            let full = world(lua)?.full_name(r);
            return Err(rt_err(format!("{key} is not a valid member of Motor6D \"{full}\"")));
        }
        (_, "Active") if rustudio_core::doc::is_a(class, "JointInstance") => {
            let w = world(lua)?;
            let d = w.d();
            let part = |k: &str| match d.prop(r, k) {
                Some(Variant::Ref(p)) if p.is_some() && d.exists(p) => Some(p),
                _ => None,
            };
            let on = !matches!(d.prop(r, "Enabled"), Some(Variant::Bool(false)))
                && part("Part0").is_some()
                && part("Part1").is_some()
                && d.workspace().is_some_and(|ws| d.is_ancestor(ws, r));
            return Ok(Some(Value::Boolean(on)));
        }
        ("FloatCurve" | "MarkerCurve" | "RotationCurve", "Length")
        | ("ValueCurve", "Length" | "ValueType")
        | ("KeyframeSequence" | "CurveAnimation" | "AnimationClip" | "AnimationGraphDefinition", "Length")
        | ("RTAnimationTracker", _)
        | ("AnimationStreamTrack", _) => {}
        _ => return Ok(None),
    }
    let f: Function = lua.named_registry_value("rs_anim_props")?;
    let (handled, v): (bool, Value) = f.call((inst_value(lua, r)?, class, key))?;
    Ok(handled.then_some(v))
}

pub fn newindex(lua: &Lua, r: Ref, class: &str, key: &str, value: &Value) -> mlua::Result<bool> {
    match class {
        "IKControl" => {
            state(lua).dirty = true;
            Ok(false)
        }
        "Motor" | "Motor6D" => {
            if matches!(key, "DesiredAngle" | "CurrentAngle" | "MaxVelocity") {
                let mut s = state(lua);
                s.active_motors.insert(r);
                s.dirty = true;
            }
            Ok(false)
        }
        "RTAnimationTracker" | "AnimationStreamTrack" => {
            let f: Function = lua.named_registry_value("rs_anim_writes")?;
            f.call((inst_value(lua, r)?, class, key, value.clone()))
        }
        _ => Ok(false),
    }
}

pub fn write_acts(class: &str, key: &str) -> bool {
    matches!(
        (class, key),
        ("Motor" | "Motor6D", "DesiredAngle" | "MaxVelocity")
            | ("IKControl", _)
            | ("Motor6D", "Transform")
    )
}

pub fn install(lua: &Lua) -> mlua::Result<()> {
    anim_types::install(lua)?;
    anim_tween::install(lua)?;
    anim_tracks::install(lua)?;
    let create = lua.create_function(|lua, class: String| {
        let r = super::super::ext::create_any(lua, &class)?;
        inst_value(lua, r)
    })?;
    let fire = lua.create_function(|lua, args: MultiValue| {
        let mut it = args.into_iter();
        let target = it
            .next()
            .and_then(|v| opt_inst(&v))
            .ok_or_else(|| rt_err("fire: Instance expected"))?;
        let name = match it.next() {
            Some(Value::String(s)) => s.to_str()?.to_string(),
            _ => return Err(rt_err("fire: event name expected")),
        };
        world(lua)?.fire(target, &name, it.collect());
        Ok(())
    })?;
    let setbin = lua.create_function(|lua, (inst, key, data): (Value, String, mlua::LuaString)| {
        let r = opt_inst(&inst).ok_or_else(|| rt_err("setbin: Instance expected"))?;
        let bytes: Vec<u8> = data.as_bytes().to_vec();
        store_prop(lua, r, &key, Variant::BinaryString(bytes.into()))
    })?;
    // An animation asset already downloaded (__rs_asset_ready said true),
    // decoded into a Model: the Animator loads clips itself, on either side,
    // not through InsertService (server-only, and it yields).
    lua.globals().set(
        "__rs_anim_asset",
        lua.create_function(|lua, id: f64| {
            let rustudio_core::assets::Fetch::Ready(bytes) = rustudio_core::assets::public_prefetch(id as u64) else {
                return Ok(Value::Nil);
            };
            let Ok(mut tmp) = rustudio_core::doc::Document::decode(&bytes) else {
                return Ok(Value::Nil);
            };
            let r = super::super::ext::create_any(lua, "Model")?;
            {
                let mut w = world(lua)?;
                for child in tmp.root().children().to_vec() {
                    tmp.transfer(child, &mut w.dm().dom, r);
                }
            }
            inst_value(lua, r)
        })?,
    )?;
    // The Animator can retry a pending load each frame. Keep the yielding
    // AnimationClipProvider path above synchronous; it has different semantics.
    lua.globals().set(
        "__rs_anim_asset_async",
        lua.create_function(|lua, id: f64| {
            let aid = id as u64;
            let decoded = if rbx_dom_weak::deterministic() {
                if let ClipPoll::Ready(res) = poll_clip_decode_existing(lua, aid) {
                    Some(res)
                } else {
                    let rustudio_core::assets::Fetch::Ready(bytes) =
                        rustudio_core::assets::public_prefetch(aid)
                    else {
                        return Ok((Value::Nil, false));
                    };
                    Some(rustudio_core::doc::Document::decode(&bytes).ok())
                }
            } else {
                // Check existing/finished decode jobs first so retrying frames
                // do not re-read the cached asset from disk via public_prefetch.
                match poll_clip_decode_existing(lua, aid) {
                    ClipPoll::Ready(res) => Some(res),
                    ClipPoll::Running => None,
                    ClipPoll::NotStarted => {
                        let rustudio_core::assets::Fetch::Ready(bytes) =
                            rustudio_core::assets::public_prefetch(aid)
                        else {
                            return Ok((Value::Nil, false));
                        };
                        poll_clip_decode(lua, aid, bytes)
                    }
                }
            };
            let Some(decoded) = decoded else { return Ok((Value::Nil, true)) };
            let Some(mut tmp) = decoded else { return Ok((Value::Nil, false)) };
            let r = super::super::ext::create_any(lua, "Model")?;
            {
                let mut w = world(lua)?;
                for child in tmp.root().children().to_vec() {
                    tmp.transfer(child, &mut w.dm().dom, r);
                }
            }
            Ok((inst_value(lua, r)?, false))
        })?,
    )?;
    // Snapshot the default clip-loader globals installed by runtime + library
    // + anim so `anim_tracks::load` can take its zero-DOM worker-thread fast
    // path while transparently deferring to Luau whenever a test overrides any
    // of these globals.
    {
        let g = lua.globals();
        if let Ok(v) = g.get::<Value>("__rs_anim_load") {
            lua.set_named_registry_value("rs_default_anim_load", v)?;
        }
        if let Ok(v) = g.get::<Value>("__rs_anim_asset_async") {
            lua.set_named_registry_value("rs_default_anim_asset_async", v)?;
        }
        if let Ok(v) = g.get::<Value>("__rs_asset_ready") {
            lua.set_named_registry_value("rs_default_asset_ready", v)?;
        }
    }
    // StarterPlayer.AvatarJointUpgrade (rig.rs) and the upgraded joint
    // builder, for BuildRigFromAttachments / ReplaceBodyPartR15.
    lua.globals().set(
        "__rs_anim_joint_upgrade",
        lua.create_function(|lua, ()| Ok(crate::rig::joint_upgrade(world(lua)?.d())))?,
    )?;
    lua.globals().set(
        "__rs_anim_joint_spec",
        lua.create_function(|lua, name: String| {
            let Some(sp) = crate::rig::upgrade_spec(&name) else { return Ok(Value::Nil) };
            let t = lua.create_table()?;
            t.set("UpperAngle", sp.upper)?;
            t.set("TwistLowerAngle", sp.twist.0)?;
            t.set("TwistUpperAngle", sp.twist.1)?;
            t.set("MaxFrictionTorque", sp.friction)?;
            if let Some((r0, r1)) = sp.rotation {
                t.set("Rotation0", lua.create_sequence_from(r0)?)?;
                t.set("Rotation1", lua.create_sequence_from(r1)?)?;
            }
            Ok(Value::Table(t))
        })?,
    )?;
    let (call, props, writes): (Function, Function, Function) = lua
        .load(include_str!("anim_lib.luau"))
        .set_name("=rustudio.anim")
        .call((create, fire, setbin))?;
    lua.set_named_registry_value("rs_anim_call", call)?;
    lua.set_named_registry_value("rs_anim_props", props)?;
    lua.set_named_registry_value("rs_anim_writes", writes)?;
    Ok(())
}

fn motor_is_active(d: &rustudio_core::doc::Document, r: Ref) -> bool {
    let Some(inst) = d.dom.get_by_ref(r) else {
        return false;
    };
    if !matches!(inst.class.as_str(), "Motor" | "Motor6D") {
        return false;
    }
    let k_cur = rbx_dom_weak::ustr("CurrentAngle");
    let k_want = rbx_dom_weak::ustr("DesiredAngle");
    if !inst.properties.contains_key(&k_cur) && !inst.properties.contains_key(&k_want) {
        return false;
    }
    let f = |k: &str| rustudio_render::scene::f32_of(d.prop(r, k)).unwrap_or(0.0);
    let cur = f("CurrentAngle");
    let want = f("DesiredAngle");
    let vel = f("MaxVelocity").abs();
    vel > 0.0 && (want - cur).abs() >= 1e-7
}

/// Updates active Motors / Motor6Ds and IKControls incrementally from the
/// document's change journal (`Mark::Tree` and `Mark::Prop`).
fn rescan(lua: &Lua) -> mlua::Result<()> {
    let (prev_doc, mut active_motors, mut ik_set) = {
        let mut s = state(lua);
        (
            s.doc_id,
            std::mem::take(&mut s.active_motors),
            std::mem::take(&mut s.ik_set),
        )
    };
    let (doc_id, version, iks_opt) = {
        let mut w = world(lua)?;
        let d = w.dm();
        let marks = d.marks_for(rustudio_core::doc::Reader::Anim);
        let iks_opt = match marks {
            rustudio_core::doc::Marks::Some(marks) if prev_doc == d.id => {
                let k_cur = rbx_dom_weak::ustr("CurrentAngle");
                let k_want = rbx_dom_weak::ustr("DesiredAngle");
                let k_vel = rbx_dom_weak::ustr("MaxVelocity");
                let mut tree_changed = false;
                let mut iks_dirty = false;
                for m in marks {
                    match m {
                        rustudio_core::doc::Mark::Tree(t) => {
                            tree_changed = true;
                            if d.dom.get_by_ref(t).is_none() {
                                continue;
                            }
                            for inst in d.dom.descendants_of(t) {
                                let r = inst.referent();
                                match inst.class.as_str() {
                                    "Motor" | "Motor6D" => {
                                        if motor_is_active(d, r) {
                                            active_motors.insert(r);
                                        }
                                    }
                                    "IKControl" => {
                                        if ik_set.insert(r) {
                                            iks_dirty = true;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        rustudio_core::doc::Mark::Prop(r, key) => {
                            let Some(inst) = d.dom.get_by_ref(r) else {
                                continue;
                            };
                            match inst.class.as_str() {
                                "Motor" | "Motor6D"
                                    if key == k_cur || key == k_want || key == k_vel =>
                                {
                                    if motor_is_active(d, r) {
                                        active_motors.insert(r);
                                    } else {
                                        active_motors.remove(&r);
                                    }
                                }
                                "IKControl" => {
                                    iks_dirty = true;
                                }
                                _ => {}
                            }
                        }
                    }
                }
                if tree_changed {
                    active_motors.retain(|r| d.dom.get_by_ref(*r).is_some());
                    let before = ik_set.len();
                    ik_set.retain(|r| d.dom.get_by_ref(*r).is_some());
                    if ik_set.len() != before {
                        iks_dirty = true;
                    }
                }
                if iks_dirty {
                    let list: Vec<Ref> = ik_set.iter().copied().collect();
                    Some(anim_ik::by_priority(d, &list))
                } else {
                    None
                }
            }
            _ => {
                active_motors.clear();
                ik_set.clear();
                let mut ik_list = Vec::new();
                for inst in d.dom.descendants() {
                    let r = inst.referent();
                    match inst.class.as_str() {
                        "Motor" | "Motor6D" => {
                            if motor_is_active(d, r) {
                                active_motors.insert(r);
                            }
                        }
                        "IKControl" => {
                            ik_set.insert(r);
                            ik_list.push(r);
                        }
                        _ => {}
                    }
                }
                Some(anim_ik::by_priority(d, &ik_list))
            }
        };
        (d.id, (d.id, d.journal_end()), iks_opt)
    };
    let mut s = state(lua);
    s.doc_id = doc_id;
    s.active_motors = active_motors;
    if let Some(iks) = iks_opt {
        s.ik.retain(|k, _| ik_set.contains(k));
        s.iks = iks;
    }
    s.ik_set = ik_set;
    s.dirty = false;
    s.scanned = Some(version);
    Ok(())
}

fn scan_version(lua: &Lua) -> mlua::Result<(u64, u64)> {
    let w = world(lua)?;
    Ok((w.d().id, w.d().journal_end()))
}

pub(super) fn needs_step(lua: &Lua) -> bool {
    let Ok(version) = scan_version(lua) else { return false };
    lua.app_data_ref::<AnimState>()
        .is_none_or(|s| s.dirty || s.scanned != Some(version) || !s.active_motors.is_empty())
}

pub fn step(lua: &Lua, dt: f64) -> mlua::Result<()> {
    if world(lua)?.mode == RunMode::Edit {
        return Ok(());
    }
    let version = scan_version(lua)?;
    let need = {
        let s = state(lua);
        s.scanned != Some(version) || s.dirty
    };
    if need {
        rescan(lua)?;
    }
    step_motors(lua, dt as f32)
}

/// Motor / Motor6D: CurrentAngle moves to DesiredAngle at MaxVelocity per 1/60 s
/// (Studio 0.746: 0.025 per 1/240 s step at MaxVelocity 0.1). Plain `Motor` on
/// the server places Part1 directly (`Part0 · C0 · Rz(CurrentAngle) · C1⁻¹`);
/// `Motor6D` and client-side motors advance `CurrentAngle` and let the rig /
/// joint solver apply `C0 · Rz(CurrentAngle) · Transform · C1⁻¹`.
fn step_motors(lua: &Lua, dt: f32) -> mlua::Result<()> {
    let motors: Vec<Ref> = {
        let s = state(lua);
        if s.active_motors.is_empty() {
            return Ok(());
        }
        s.active_motors.iter().copied().collect()
    };
    let mut writes: Vec<(Ref, f32, Option<(Ref, rustudio_core::math::Xform)>)> = Vec::new();
    let mut done: Vec<Ref> = Vec::new();
    {
        let w = world(lua)?;
        let is_server = w.side == Side::Server;
        let is_live_client = w.mode == RunMode::Client;
        let d = w.d();
        let f = |r: Ref, k: &str| rustudio_render::scene::f32_of(d.prop(r, k)).unwrap_or(0.0);
        for m in motors {
            let Some(inst) = d.dom.get_by_ref(m) else {
                done.push(m);
                continue;
            };
            let is_motor6d = inst.class == "Motor6D";
            if !is_server && !is_live_client && !is_motor6d {
                done.push(m);
                continue;
            }
            let (cur, want, vel) = (f(m, "CurrentAngle"), f(m, "DesiredAngle"), f(m, "MaxVelocity").abs());
            if vel <= 0.0 || (want - cur).abs() < 1e-7 {
                done.push(m);
                continue;
            }
            let stepv = vel * 60.0 * dt;
            let new = cur + (want - cur).clamp(-stepv, stepv);
            if (want - new).abs() < 1e-7 {
                done.push(m);
            }
            let place = if is_server && !is_motor6d {
                let part = |k: &str| match d.prop(m, k) {
                    Some(Variant::Ref(p)) if p.is_some() && d.exists(p) => Some(p),
                    _ => None,
                };
                match (part("Part0"), part("Part1")) {
                    (Some(p0), Some(p1)) if !matches!(d.prop(p1, "Anchored"), Some(Variant::Bool(true))) => {
                        let cf = |r: Ref, k: &str| match d.prop(r, k) {
                            Some(Variant::CFrame(c)) => rustudio_core::math::Xform::from_cframe(&c),
                            _ => anim_ik::ident(),
                        };
                        let rz = rustudio_core::math::Xform { pos: Vec3::ZERO, rot: Mat3::from_rotation_z(new) };
                        let xf = anim_ik::mul(
                            &anim_ik::mul(&anim_ik::mul(&cf(p0, "CFrame"), &cf(m, "C0")), &rz),
                            &cf(m, "C1").inverse(),
                        );
                        Some((p1, xf))
                    }
                    _ => None,
                }
            } else {
                None
            };
            writes.push((m, new, place));
        }
    }
    if !done.is_empty() {
        let mut s = state(lua);
        for m in done {
            s.active_motors.remove(&m);
        }
    }
    for (m, a, place) in writes {
        store_prop(lua, m, "CurrentAngle", Variant::Float32(a))?;
        if let Some((p, xf)) = place {
            store_prop(lua, p, "CFrame", anim_ik::to_variant(&xf))?;
        }
    }
    Ok(())
}

/// Animator:ApplyJointVelocities(motors): transfers the last Animator frame's
/// joint Transform velocity onto each motor's unanchored Part1 assembly.
/// Formula measured exact to 5 decimals against Studio 0.748:
///   delta = C0 * T_curr * T_prev^-1 * C0^-1
///   v_part1 = v_part0 + R_part0 * (delta.pos / dt)
///   w_part1 = w_part0 + R_part0 * (axis_angle(delta.rot) / dt)
/// Skipped when Part1 is anchored or joined to an anchored part via an enabled joint.
fn apply_joint_velocities(lua: &Lua, arg: &Value) -> mlua::Result<()> {
    let Value::Table(tbl) = arg else {
        return Ok(());
    };
    let mut motors: Vec<Ref> = Vec::new();
    for pair in tbl.pairs::<Value, Value>() {
        let (_, v) = pair?;
        if let Some(r) = opt_inst(&v) {
            motors.push(r);
        } else if let Value::Table(sub) = v {
            if let Ok(first) = sub.get::<Value>(1) {
                if let Some(r) = opt_inst(&first) {
                    motors.push(r);
                }
            }
        }
    }
    if motors.is_empty() {
        return Ok(());
    }
    let mut updates: Vec<(Ref, Vec3, Vec3, Vec3)> = Vec::new();
    let doc_id = {
        let w = world(lua)?;
        let d = w.d();
        let doc_id = d.id;
        for m in motors {
            let Some((t_prev, t_curr, dt)) = anim_tracks::last_joint_delta(lua, m) else {
                continue;
            };
            if dt <= 1e-9 {
                continue;
            }
            let Some((p0, p1, c0, _c1)) = rustudio_core::body::joint_frames(d, m) else {
                continue;
            };
            if matches!(d.prop(p1, "Anchored"), Some(Variant::Bool(true))) {
                continue;
            }
            // If the motor itself is enabled and Part0 is anchored, Part1's assembly
            // is grounded (Studio 0.748 leaves AssemblyLinear/AngularVelocity at 0).
            let m_enabled = !matches!(d.prop(m, "Enabled"), Some(Variant::Bool(false)));
            if m_enabled && matches!(d.prop(p0, "Anchored"), Some(Variant::Bool(true))) {
                continue;
            }
            // Check if any enabled joint on p1 connects to an anchored part.
            let p1_grounded = d
                .dom
                .get_by_ref(p1)
                .map(|i| {
                    i.children().iter().any(|&c| {
                        let Some(ci) = d.dom.get_by_ref(c) else { return false };
                        if !matches!(
                            ci.class.as_str(),
                            "Motor6D" | "Weld" | "WeldConstraint" | "Motor" | "Snap" | "RigidConstraint" | "AnimationConstraint"
                        ) {
                            return false;
                        }
                        if matches!(d.prop(c, "Enabled"), Some(Variant::Bool(false))) {
                            return false;
                        }
                        if let Some((a, b)) = rustudio_core::body::joint_parts(d, c) {
                            let other = if a == p1 { b } else if b == p1 { a } else { return false };
                            matches!(d.prop(other, "Anchored"), Some(Variant::Bool(true)))
                        } else {
                            false
                        }
                    })
                })
                .unwrap_or(false);
            if p1_grounded {
                continue;
            }
            let p0_xf = match d.prop(p0, "CFrame") {
                Some(Variant::CFrame(c)) => rustudio_core::math::Xform::from_cframe(&c),
                _ => anim_ik::ident(),
            };
            let p1_pos = match d.prop(p1, "CFrame") {
                Some(Variant::CFrame(c)) => rustudio_core::math::Xform::from_cframe(&c).pos,
                _ => Vec3::ZERO,
            };
            let t_delta = anim_ik::mul(&t_curr, &t_prev.inverse());
            let delta = anim_ik::mul(&anim_ik::mul(&c0, &t_delta), &c0.inverse());
            let inv_dt = 1.0 / (dt as f32);
            let v_rel = p0_xf.rot * (delta.pos * inv_dt);
            let mut q = glam::Quat::from_mat3(&delta.rot).normalize();
            if q.w < 0.0 {
                q = -q;
            }
            let (axis, angle) = q.to_axis_angle();
            let w_rel = p0_xf.rot * (axis * (angle * inv_dt));
            let v0 = w.velocities.get(&p0).copied().unwrap_or(Vec3::ZERO);
            let w0 = rustudio_physics::physics::live::with_stats(doc_id, |s| s.spin.get(&p0).map(|x| x.0))
                .flatten()
                .unwrap_or(Vec3::ZERO);
            updates.push((p1, v0 + v_rel, w0 + w_rel, p1_pos));
        }
        doc_id
    };
    if updates.is_empty() {
        return Ok(());
    }
    let mut spins_overlay = Vec::with_capacity(updates.len());
    {
        let mut w = world(lua)?;
        for &(p1, v, ang, pos) in &updates {
            w.velocities.insert(p1, v);
            w.velocity_requests.push((p1, v));
            rustudio_physics::physics::live::queue_spin_set(doc_id, p1, ang);
            spins_overlay.push((p1, (ang, pos)));
        }
    }
    rustudio_physics::physics::live::overlay_spins(doc_id, spins_overlay);
    for (p1, v, ang, _) in updates {
        let lv = Variant::Vector3(rbx_dom_weak::types::Vector3::new(v.x, v.y, v.z));
        let av = Variant::Vector3(rbx_dom_weak::types::Vector3::new(ang.x, ang.y, ang.z));
        let _ = store_prop(lua, p1, "AssemblyLinearVelocity", lv);
        let _ = store_prop(lua, p1, "AssemblyAngularVelocity", av);
    }
    Ok(())
}

/// After the Animator's tracks: every IKControl, lowest Priority first.
fn after(lua: &Lua, dt: f32) -> mlua::Result<()> {
    let iks = state(lua).iks.clone();
    for ik in iks {
        let mut st = state(lua).ik.get(&ik).cloned().unwrap_or_default();
        let out = {
            let w = world(lua)?;
            if !w.d().exists(ik) {
                continue;
            }
            anim_ik::solve(w.d(), ik, &mut st, dt)
        };
        state(lua).ik.insert(ik, st);
        for (m, t) in out.into_iter().flatten() {
            store_prop(lua, m, "Transform", anim_ik::to_variant(&t))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn animation_clip_decode_jobs_are_per_vm_and_report_failure() {
        use super::poll_clip_decode;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let a = mlua::Lua::new();
        let b = mlua::Lua::new();
        let good = Arc::new(b"<roblox version=\"4\"><Item class=\"KeyframeSequence\" referent=\"RBX1\"><Properties><string name=\"Name\">Walk</string></Properties></Item></roblox>".to_vec());
        let bad = Arc::new(b"not a model".to_vec());
        assert!(poll_clip_decode(&a, 42, good.clone()).is_none());
        assert!(poll_clip_decode(&b, 42, bad.clone()).is_none());
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut a_result = None;
        let mut b_result = None;
        while (a_result.is_none() || b_result.is_none()) && Instant::now() < deadline {
            if a_result.is_none() { a_result = poll_clip_decode(&a, 42, good.clone()); }
            if b_result.is_none() { b_result = poll_clip_decode(&b, 42, bad.clone()); }
            std::thread::sleep(Duration::from_millis(1));
        }
        let dom = a_result.expect("valid decode completed").expect("valid model");
        let child = dom.root().children()[0];
        assert_eq!(dom.get_by_ref(child).unwrap().class.as_str(), "KeyframeSequence");
        assert!(b_result.expect("invalid decode completed").is_none());
    }
    use rustudio_core::doc::Document;
    use crate::runtime::{RunMode, Runtime, World};
    use rbx_dom_weak::InstanceBuilder;

    #[test]
    fn animation_sequence_waits_for_decode_without_caching_pending_as_failure() {
        let mut doc = Document::new_place();
        doc.ensure_services();
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(doc, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.lua.load(r#"
            local model = Instance.new("Model")
            local clip = Instance.new("KeyframeSequence")
            clip.Parent = model
            local key = Instance.new("Keyframe")
            key.Time = 1
            key.Parent = clip
            local calls = 0
            __rs_asset_ready = function() return true end
            __rs_anim_asset_async = function()
                calls += 1
                if calls == 1 then return nil, true end
                return model, false
            end
            local seq, pending = __rs_anim_load("rbxassetid://987654321")
            assert(seq == nil and pending == true)
            seq, pending = __rs_anim_load("rbxassetid://987654321")
            assert(seq and seq.length == 1 and not pending)
            assert(calls == 2)
            assert(__rs_anim_load("rbxassetid://987654321") == seq)
        "#).exec().unwrap();
    }

    /// A TimePosition written while the clip was still loading reads back
    /// at once and applies the moment the sequence arrives: a late asset
    /// joins the sender's position instead of restarting at 0 (the
    /// sound/animation sync fix, animation side).
    /// A TimePosition written while the clip was still loading reads back
    /// at once and applies the moment the sequence arrives: a late asset
    /// joins the sender's position instead of restarting at 0 (the
    /// sound/animation sync fix, animation side). Deliberately not run()
    /// through a Script instance: script envs keep bare global writes
    /// local, and `load_sequence` has to see these loader overrides —
    /// `rt.lua.load(...).exec()` runs on the shared globals, as the
    /// direct-load test above does.
    #[test]
    fn time_position_written_while_loading_applies_when_the_clip_arrives() {
        let mut doc = Document::new_place();
        doc.ensure_services();
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(doc, RunMode::Run));
        rt.bind_globals().unwrap();
        let t = rt
            .lua
            .load(
                r#"
local model = Instance.new("Model")
local clip = Instance.new("KeyframeSequence")
clip.Parent = model
local key = Instance.new("Keyframe")
key.Time = 4
key.Parent = clip
__rs_asset_ready = function() return true end
local calls = 0
__rs_anim_asset_async = function()
    calls += 1
    if calls <= 2 then return nil, true end
    return model, false
end
local m = Instance.new("Model", workspace)
local animator = Instance.new("Animator", Instance.new("AnimationController", m))
local a = Instance.new("Animation")
a.AnimationId = "rbxassetid://987654321"
local t = animator:LoadAnimation(a)
t:Play(0, 1, 0)
t.TimePosition = 2
-- Still loading: the request reads back instead of collapsing to 0.
assert(t.TimePosition == 2, "tp0=" .. tostring(t.TimePosition))
return t
"#,
            )
            .eval::<mlua::Value>()
            .unwrap();
        let rs = {
            let w = rt.world_mut().unwrap();
            w.d().find_child(w.d().dom.root_ref(), "RunService").unwrap()
        };
        // The track's step polls the loader: two pending answers, then the
        // sequence. 45 frames at 1/60 cover it with room to spare.
        for _ in 0..45 {
            rt.fire(rs, "PreAnimation", vec![mlua::Value::Number(1.0 / 60.0)]);
            rt.step(1.0 / 60.0);
        }
        rt.lua
            .load(
                r#"
local t = ...
-- The clip arrived: playback continues from 2, not from 0.
assert(t.Length == 4, "len=" .. tostring(t.Length))
assert(t.TimePosition >= 2, "tp=" .. tostring(t.TimePosition))
"#,
            )
            .call::<()>(t)
            .unwrap();
    }

    /// Runs a server Script for up to `frames` frames (PreAnimation fired
    /// each one, as Play does) and checks it printed `anim-pass`.
    fn run(source: &str, frames: usize) {
        run_with(source, frames, |_| {});
    }

    fn run_with(source: &str, frames: usize, setup: impl FnOnce(&mut Document)) {
        let mut d = Document::new_place();
        setup(&mut d);
        let parent = d.find_child(d.dom.root_ref(), "ServerScriptService").unwrap();
        let s = d.dom.insert(
            parent,
            InstanceBuilder::new("Script")
                .with_name("AnimDomain")
                .with_property("Source", format!("game:GetService('RunService')\n{source}")),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.run_script(s);
        let rs = {
            let w = rt.world_mut().unwrap();
            w.d().find_child(w.d().dom.root_ref(), "RunService").unwrap()
        };
        for _ in 0..frames {
            rt.fire(rs, "PreAnimation", vec![mlua::Value::Number(1.0 / 60.0)]);
            rt.step(1.0 / 60.0);
        }
        let output = rt.leave().output;
        assert!(output.iter().any(|(_, s)| s.contains("anim-pass")), "{output:?}");
    }

    #[test]
    fn float_curve_keys_as_studio() {
        run(r#"
local function eq(a, b) assert(a == b, tostring(a) .. " ~= " .. tostring(b)) end
local function near(a, b) assert(math.abs(a - b) < 1e-4, tostring(a) .. " ~= " .. tostring(b)) end
local c = Instance.new("FloatCurve")
eq(c.Length, 0); eq(c:GetValueAtTime(1), nil)
local r = c:InsertKey(FloatCurveKey.new(1, 10, Enum.KeyInterpolationMode.Linear)); eq(r[1], true); eq(r[2], 0)
r = c:InsertKey(FloatCurveKey.new(0, 0, Enum.KeyInterpolationMode.Linear)); eq(r[1], true); eq(r[2], 0)
r = c:InsertKey(FloatCurveKey.new(1, 20, Enum.KeyInterpolationMode.Linear)); eq(r[1], false); eq(r[2], 1)
eq(c.Length, 2); near(c:GetValueAtTime(0.5), 10); near(c:GetValueAtTime(-1), 0); near(c:GetValueAtTime(5), 20)
local i = c:GetKeyIndicesAtTime(9); eq(i[1], 1); eq(i[2], 2)
eq(select(2, pcall(c.GetKeyAtIndex, c, 0)), "FloatCurve index is out of range")
eq(c:RemoveKeyAtIndex(1, 10), 2); eq(c:RemoveKeyAtIndex(1), 0)
eq(select(2, pcall(c.RemoveKeyAtIndex, c, 0)), "Invalid argument provided: startingIndex.")
eq(c:SetKeys({FloatCurveKey.new(2, 1), FloatCurveKey.new(1, 0), FloatCurveKey.new(2, 5)}), 2)
near(c:GetValueAtTime(1.5), 0.5)
local k = FloatCurveKey.new(0, 0, Enum.KeyInterpolationMode.Cubic); k.RightTangent = 1
local k2 = FloatCurveKey.new(1, 0, Enum.KeyInterpolationMode.Cubic); k2.LeftTangent = -1
c:SetKeys({k, k2}); near(c:GetValueAtTime(0.5), 0.25); near(c:GetValueAtTime(0.25), 0.1875)
eq(c:GetKeys()[1].RightTangent, 1); eq(c:GetKeys()[1].LeftTangent, nil)
c:SetKeys({FloatCurveKey.new(1,0), FloatCurveKey.new(2,0), FloatCurveKey.new(3,0)})
for _, case in {{0,1}, {1.5,1}, {2,2}, {3,2}, {4,2}} do eq(c:GetKeyIndicesAtTime(case[1])[1], case[2]) end
eq(select(2, pcall(c.SetKeys, c, {1, 2})), "Variant cast failed")
local m = Instance.new("MarkerCurve")
m:InsertMarkerAtTime(1, "A"); m:InsertMarkerAtTime(0.5, "B"); r = m:InsertMarkerAtTime(0.5, "C")
eq(r[1], false); eq(m.Length, 2); eq(m:GetMarkers()[1].Value, "C"); eq(m:GetMarkerAtIndex(2).Time, 1)
local rc = Instance.new("RotationCurve")
rc:InsertKey(RotationCurveKey.new(0, CFrame.new(), Enum.KeyInterpolationMode.Linear))
rc:InsertKey(RotationCurveKey.new(1, CFrame.Angles(0, math.pi/2, 0), Enum.KeyInterpolationMode.Linear))
near(rc:GetValueAtTime(0.5).LookVector.X, -math.sin(math.pi/4))
eq(select(2, pcall(rc.SetKeys, rc, {RotationCurveKey.new(0, CFrame.new())})), "Variant cast failed")
eq(typeof(rc:GetKeys()[1]), "RotationCurveKey"); eq(rc:GetKeys()[1].LeftTangent, 0)
local e = Instance.new("EulerRotationCurve")
local x = e:X(); eq(x.Name, "X"); eq(x.Parent, e)
x:InsertKey(FloatCurveKey.new(0, 0, Enum.KeyInterpolationMode.Linear)); x:InsertKey(FloatCurveKey.new(1, 1, Enum.KeyInterpolationMode.Linear))
local a = e:GetAnglesAtTime(0.5); near(a[1], 0.5); eq(a[2], nil)
local v = Instance.new("ValueCurve"); eq(v.ValueType, "nil"); eq(#v:InsertKeyValue(0, 1), 0)
local cv = Instance.new("CompositeValueCurve"); eq(#cv:GetComponentCurves(), 0)
print("anim-pass")
"#, 1);
    }

    #[test]
    fn animator_rebinds_while_a_track_keeps_playing() {
        let probe = include_str!("../../../../tools/parity_probe/joint_offsets/rebind_motor.luau");
        run(&format!("{probe}\nprint(\"anim-pass\")"), 80);
    }

    #[test]
    fn curve_animation_from_script_keys_plays() {
        run(r#"
local model = Instance.new("Model", workspace)
local animator = Instance.new("Animator", Instance.new("AnimationController", model))
local root = Instance.new("Part", model); root.Name = "Root"
local limb = Instance.new("Part", model); limb.Name = "Limb"
local motor = Instance.new("Motor6D", root); motor.Part0 = root; motor.Part1 = limb
local clip = Instance.new("CurveAnimation"); clip.Loop = true
local f = Instance.new("Folder", clip); f.Name = "Root"
local g = Instance.new("Folder", f); g.Name = "Limb"
local pos = Instance.new("Vector3Curve", g); pos.Name = "Position"
local x = pos:X()
x:InsertKey(FloatCurveKey.new(0, 0, Enum.KeyInterpolationMode.Linear))
x:InsertKey(FloatCurveKey.new(1, 4, Enum.KeyInterpolationMode.Linear))
local rot = Instance.new("RotationCurve", g); rot.Name = "Rotation"
rot:InsertKey(RotationCurveKey.new(0, CFrame.new(), Enum.KeyInterpolationMode.Linear))
rot:InsertKey(RotationCurveKey.new(1, CFrame.Angles(0, 0, 1), Enum.KeyInterpolationMode.Linear))
assert(math.abs(clip.Length - 1) < 1e-4, clip.Length)
local a = Instance.new("Animation")
a.AnimationId = game:GetService("AnimationClipProvider"):RegisterAnimationClip(clip)
local t = animator:LoadAnimation(a); t:Play(0, 1, 0); t.TimePosition = 0.25
task.wait(0.05)
assert(math.abs(motor.Transform.X - 1) < 0.02, motor.Transform.X)
assert(math.abs(motor.Transform.RightVector.Y - math.sin(0.25)) < 0.02, motor.Transform.RightVector.Y)
assert(animator:GetTrackByAnimationId(a.AnimationId) == t)
local kfs = Instance.new("KeyframeSequence"); local kf = Instance.new("Keyframe"); kfs:AddKeyframe(kf); kf.Time = 2
assert(kfs.Length == 2 and #kfs:GetKeyframes() == 1)
local p = Instance.new("Pose"); kf:AddPose(p); assert(#kf:GetPoses() == 1)
kf:RemovePose(p); assert(p.Parent == nil)
print("anim-pass")
"#, 30);
    }

    #[test]
    fn humanoid_state_api_and_statuses() {
        run(r#"
local h = Instance.new("Humanoid")
local ev = {}
h.StateEnabledChanged:Connect(function(s, on) table.insert(ev, s.Name .. tostring(on)) end)
h.StatusAdded:Connect(function() table.insert(ev, "status") end)
assert(h:AddStatus(Enum.Status.Poison) == false and h:HasStatus(Enum.Status.Poison) == false)
assert(h:AddCustomStatus("x") == false and #h:GetStatuses() == 0)
h:SetStateEnabled(Enum.HumanoidStateType.Climbing, false)
h:SetStateEnabled(Enum.HumanoidStateType.Climbing, false)
assert(h:GetStateEnabled(Enum.HumanoidStateType.Climbing) == false)
task.wait()
assert(table.concat(ev, ",") == "Climbingfalse,Climbingfalse", table.concat(ev, ","))
local d = h:GetAppliedDescription()
assert(d:IsA("HumanoidDescription") and d.Parent == nil and h:FindFirstChildOfClass("HumanoidDescription"))
assert(d ~= h:GetAppliedDescription())
local nd = Instance.new("AnimationNodeDefinition"); local pins = 0
nd.InputPinsChanged:Connect(function() pins += 1 end)
nd:AddInputPin("A"); nd:AddInputPin("B"); nd:AddInputPin("A"); nd:RemoveInputPin("Z")
task.wait()
assert(pins == 4 and table.concat(nd:GetOrderedInputPinNames(), "") == "ABA")
assert(select(2, pcall(h.PlayEmote, h, "wave")) == "No emote exists with name wave")
assert(select(2, pcall(h.ApplyAvatarRulesAsync, h, nil)) == "Argument 1 missing or nil")
assert(select(2, pcall(h.ApplyAvatarRulesAsync, h, Instance.new("AvatarRules"))) == "AvatarSettings service not found")
local motor = Instance.new("Motor"); motor:SetDesiredAngle(1); assert(motor.DesiredAngle == 1)
assert(motor.Active == false)
print("anim-pass")
"#, 5);
    }

    /// BuildRigFromAttachments with the joint upgrade on (Studio's default)
    /// makes AnimationConstraints + ball sockets that an Animator poses and
    /// whose parts / frames read from the attachments; Disabled keeps Motor6Ds.
    #[test]
    fn upgraded_joints_build_and_animate() {
        run(r#"
local function rig()
    local m = Instance.new("Model", workspace)
    local function part(name, y)
        local p = Instance.new("Part", m); p.Name = name; p.CFrame = CFrame.new(0, y, 0); return p
    end
    local hrp, torso, arm = part("HumanoidRootPart", 3), part("UpperTorso", 3), part("RightUpperArm", 3)
    local function att(p, name, pos) local a = Instance.new("Attachment", p); a.Name = name; a.Position = pos; return a end
    att(hrp, "RootRigAttachment", Vector3.new()); att(torso, "RootRigAttachment", Vector3.new())
    att(torso, "RightShoulderRigAttachment", Vector3.new(1, 0.5, 0)); att(arm, "RightShoulderRigAttachment", Vector3.new(-0.5, 0.5, 0))
    local h = Instance.new("Humanoid", m)
    Instance.new("Animator", h)
    return m, h
end
local m, h = rig()
h:BuildRigFromAttachments()
local sh = m.RightUpperArm:FindFirstChild("RightShoulder")
assert(sh and sh:IsA("AnimationConstraint"), sh and sh.ClassName)
assert(sh.IsKinematic and sh.MaxTorque == 3000)
assert(sh.Part0 == m.UpperTorso and sh.Part1 == m.RightUpperArm, tostring(sh.Part0))
assert(sh.C0.Position == Vector3.new(1, 0.5, 0))
local bs = m.RightUpperArm:FindFirstChild("RightShoulderBallSocket")
assert(bs and bs.UpperAngle == 110 and bs.TwistLowerAngle == -85 and bs.Attachment0.Name == "JointRotation")
assert(m.UpperTorso:FindFirstChild("Root") and not m.UpperTorso:FindFirstChild("RootBallSocket"))
-- an Animator poses it
local seq = Instance.new("KeyframeSequence"); seq.Loop = true
for i = 0, 1 do
    local k = Instance.new("Keyframe", seq); k.Time = i
    local p = Instance.new("Pose", k); p.Name = "UpperTorso"
    local q = Instance.new("Pose", p); q.Name = "RightUpperArm"; q.CFrame = CFrame.new(0, 2, 0)
end
local a = Instance.new("Animation")
a.AnimationId = game:GetService("KeyframeSequenceProvider"):RegisterKeyframeSequence(seq)
local t = h:LoadAnimation(a); t:Play(0)
task.wait(0.1)
assert(math.abs(sh.Transform.Y - 2) < 1e-3, tostring(sh.Transform))
-- ReplaceBodyPartR15 rebuilds the upgraded joint on the new part.
h.RigType = Enum.HumanoidRigType.R15
local new = Instance.new("Part"); new.Name = "NewArm"
local att = Instance.new("Attachment", new); att.Name = "RightShoulderRigAttachment"; att.Position = Vector3.new(-0.5, 0.5, 0)
assert(h:ReplaceBodyPartR15(Enum.BodyPartR15.RightUpperArm, new) == true)
assert(new.Parent == m and not m:FindFirstChild("RightUpperArm"))
local j = new:FindFirstChild("RightShoulder")
assert(j and j:IsA("AnimationConstraint") and j.Part0 == m.UpperTorso and new:FindFirstChild("RightShoulderBallSocket"))
assert(h:ReplaceBodyPartR15(Enum.BodyPartR15.Head, Instance.new("Part")) == false)
print("anim-pass")
"#, 20);
        // StarterPlayer.AvatarJointUpgrade = Disabled keeps Motor6D rigs.
        let mut d = rustudio_core::doc::Document::new_place();
        let sp = d.find_child(d.dom.root_ref(), "StarterPlayer").unwrap();
        d.dom.get_by_ref_mut(sp).unwrap().properties.insert(
            rbx_dom_weak::ustr("AvatarJointUpgrade"),
            rbx_dom_weak::types::Variant::Enum(rbx_dom_weak::types::Enum::from_u32(1)),
        );
        assert!(!crate::rig::joint_upgrade(&d));
        assert!(crate::rig::joint_upgrade(&rustudio_core::doc::Document::new_place()));
    }

    /// A RotationCurve as Studio 0.746 saved it (3 keys: Y 0, 1, 2 rad at
    /// t 0, 1, 2, Linear) reads back and plays in a CurveAnimation.
    #[test]
    fn studio_saved_rotation_curve_plays() {
        let hex = "01000000030000000d0000000000000000000000000000803f00000000000000000d000000004377f53e0000000040a9603f00000000000000000d00000000a56a573f0000000040510a3f000000000000000001000000030000000000000060090000c0120000";
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        run_with(r#"
local clip = workspace.Clip
local rc = clip.Root.Limb.Rotation
local keys = rc:GetKeys()
assert(#keys == 3 and rc.Length == 3, #keys)
assert(math.abs(keys[2].Time - 1) < 1e-4 and keys[2].Interpolation == Enum.KeyInterpolationMode.Linear)
local _, y = rc:GetValueAtTime(1.5):ToOrientation()
assert(math.abs(y - 1.5) < 1e-3, y)
assert(math.abs(clip.Length - 2) < 1e-4, clip.Length)
local model = Instance.new("Model", workspace)
local animator = Instance.new("Animator", Instance.new("AnimationController", model))
local root = Instance.new("Part", model); root.Name = "Root"
local limb = Instance.new("Part", model); limb.Name = "Limb"
local motor = Instance.new("Motor6D", root); motor.Part0 = root; motor.Part1 = limb
local a = Instance.new("Animation")
a.AnimationId = game:GetService("AnimationClipProvider"):RegisterAnimationClip(clip)
local t = animator:LoadAnimation(a); t:Play(0, 1, 0); t.TimePosition = 0.5
task.wait(0.05)
local _, ty = motor.Transform:ToOrientation()
assert(math.abs(ty - 0.5) < 0.01, ty)
-- a script edit writes Studio's bytes back
rc:InsertKey(RotationCurveKey.new(3, CFrame.Angles(0, 3, 0), Enum.KeyInterpolationMode.Linear))
print("anim-pass")
"#, 10, |d| {
            let ws = d.workspace().unwrap();
            let clip = d.dom.insert(ws, InstanceBuilder::new("CurveAnimation").with_name("Clip"));
            let root = d.dom.insert(clip, InstanceBuilder::new("Folder").with_name("Root"));
            let limb = d.dom.insert(root, InstanceBuilder::new("Folder").with_name("Limb"));
            d.dom.insert(
                limb,
                InstanceBuilder::new("RotationCurve")
                    .with_name("Rotation")
                    .with_property("ValuesAndTimes", rbx_dom_weak::types::BinaryString::from(bytes)),
            );
        });
    }

    #[test]
    fn motor_steps_and_ik_reaches() {
        run(r#"
local function near(a, b, e) assert(math.abs(a - b) < (e or 0.02), tostring(a) .. " ~= " .. tostring(b)) end
local a = Instance.new("Part", workspace); a.Anchored = true; a.CFrame = CFrame.new(10, 10, 0)
local b = Instance.new("Part", workspace); b.CFrame = CFrame.new(10, 10, 3)
local m = Instance.new("Motor"); m.Part0 = a; m.Part1 = b; m.C1 = CFrame.new(0, 0, -3); m.Parent = a
m.MaxVelocity = 0.1; m.DesiredAngle = 1
assert(m.Active)
task.wait(0.1)
near(m.CurrentAngle, 0.6, 0.11)
task.wait(0.3)
near(m.CurrentAngle, 1, 1e-4)
-- A two-bone arm: shoulder at the origin, 1 + 1 long, pointing down.
local model = Instance.new("Model", workspace)
local base = Instance.new("Part", model); base.Name = "Base"; base.Anchored = true; base.CFrame = CFrame.new(0, 0, 0)
local upper = Instance.new("Part", model); upper.Name = "Upper"; upper.CFrame = CFrame.new(0, -0.5, 0)
local lower = Instance.new("Part", model); lower.Name = "Lower"; lower.CFrame = CFrame.new(0, -1.5, 0)
local hand = Instance.new("Part", model); hand.Name = "Hand"; hand.CFrame = CFrame.new(0, -2, 0)
local function joint(name, p0, p1, c0, c1)
    local j = Instance.new("Motor6D"); j.Name = name; j.Part0 = p0; j.Part1 = p1; j.C0 = c0; j.C1 = c1; j.Parent = p1; return j
end
local sh = joint("Shoulder", base, upper, CFrame.new(), CFrame.new(0, 0.5, 0))
local el = joint("Elbow", upper, lower, CFrame.new(0, -0.5, 0), CFrame.new(0, 0.5, 0))
local wr = joint("Wrist", lower, hand, CFrame.new(0, -0.5, 0), CFrame.new())
local tgt = Instance.new("Part", workspace); tgt.Anchored = true; tgt.CFrame = CFrame.new(1, -1, 0.5)
local ik = Instance.new("IKControl", model)
ik.ChainRoot = upper; ik.EndEffector = hand; ik.Target = tgt; ik.Type = Enum.IKControlType.Position; ik.SmoothTime = 0
assert(ik:GetChainCount() == 2, ik:GetChainCount())
near(ik:GetChainLength(), 2, 1e-4)
near(ik:GetNodeLocalCFrame(2).Y, -1, 1e-4)
assert(ik:GetNodeWorldCFrame(0) == CFrame.new())
task.wait(0.2)
-- Forward kinematics of the solved joints: the wrist node on the target.
local w = ik:GetNodeWorldCFrame(3).Position
near((w - tgt.Position).Magnitude, 0, 0.01)
near((ik:GetRawFinalTarget().Position - tgt.Position).Magnitude, 0, 0.01)
-- Out of reach: 0.9913 of full stretch.
tgt.CFrame = CFrame.new(0, 5, 0)
task.wait(0.3)
near(ik:GetNodeWorldCFrame(3).Position.Magnitude, 2 * 0.9913, 0.01)
print("anim-pass")
"#, 60);
    }
}

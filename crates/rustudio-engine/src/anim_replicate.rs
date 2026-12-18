//! Animator track replication, as Studio does it: each Animator has 16
//! replicated hidden slots, `AnimationId{i}`, `AnimTrackMetadata{i}`,
//! `AnimTrackPlayState{i}` and `AnimTrackWeight{i}` (API dump; reflected
//! get/set pairs, e.g. slot 0's PlayState get Studio / set Studio,
//! registered at Studio). The server writes a slot when one of its
//! tracks starts, stops, changes speed / weight / looping / priority or
//! ends, not every frame; the slot replicates like any property and the
//! client runs its own track from it (the setter re-syncs the
//! client Animator's tracks). Transform never replicates: each side poses
//! its own Motor6Ds.
//!
//! Slot layouts — the wire's, in the wire's order (`docs/rove-docs.md`,
//! PropertyTypes 65/66/67), for Play-mode slots and live slots alike:
//! - AnimTrackPlayState: u8 playing, f32 speed, f64 ref_step (13 B)
//! - AnimTrackMetadata: u8 looped, i16 priority (3 B)
//! - AnimTrackWeight: f32 weight, f32 fade, f64 ref_step (16 B)
//! - AnimationId: Studio's is the asset number (int64); rustudio keeps the
//!   whole content id string (local and rbxtemp ids have no number).
//!
//! Here the structs are stored as BinaryString values in those layouts.
//!
//! **The wire's field meanings are not Studio's in-memory ones.** The double
//! is a *reference step* on a 240 Hz clock, not a time position:
//! `Animator::computeTimePositionFromRefStepId` (0x1058d8f14) is
//! `speed · (step_now − ref_step) / 240`, its inverse is
//! `computeRefStepIdFromTimePosition`, and `computeRemainingFadeTime` measures
//! a fade the same way. Studio keeps the same three fields in its own order in
//! memory (`rbx/AnimatorProp.c`: double at +64, float at +72, bool at +76),
//! with three bytes of padding that rustudio once used to carry a restart
//! generation. Nothing derived from the in-memory order is stored here any
//! more: a restart is a moved reference step, and Play-mode slots are written
//! in the wire layout too, so there is one set of meanings to reason about.

use std::collections::HashMap;

use mlua::{Function, Lua, Value};
use rbx_dom_weak::types::{BinaryString, Ref, Variant};
use rbx_dom_weak::ustr;

use crate::runtime::domains::anim::anim_tracks;
use crate::runtime::{RepOp, Side};

/// Animator slots (AnimationId0..15 in the API dump).
pub const SLOTS: usize = 16;

/// What a slot says, minus the time position (which moves every frame and
/// is only sent with a change).
#[derive(Clone, PartialEq, Debug, Default)]
struct Snap {
    id: String,
    playing: bool,
    speed: f32,
    target: f32,
    fade: f32,
    looped: bool,
    priority: u16,
    /// Play restart counter, for the combined-update path only (`OnCombinedUpdate`
    /// carries it as the owner's Play). It is **not** on the slot wire and no
    /// longer in our own slots either; there a restart is a moved `anchor`.
    play_gen: u32,
    /// The slot's reference step for the time position (the play state's
    /// double: `Animator::getRefStepIdForTimePositionForSlot`). The position
    /// is `speed · (step_now − ref_step) / 240`
    /// (`Animator::computeTimePositionFromRefStepId`), so a replay or a seek
    /// re-anchors it and that is the only restart signal a real server sends.
    anchor: f64,
}

/// Server side: the tracks in each Animator's slots and what was sent.
#[derive(Default)]
struct Published {
    slots: HashMap<Ref, Vec<Option<(Ref, Snap)>>>,
}

/// Client side: the local track running each replicated slot.
#[derive(Default)]
struct Mirrored {
    slots: HashMap<(Ref, usize), (Value, Snap)>,
    /// The slots mirrored while the animator was **not** the LocalPlayer's: the
    /// server's track for somebody else's character. A join's Player arrives
    /// after its rig, so a slot mirrored before that belongs to our own
    /// character now and has to stop (`sync_live`); a track mirrored on our own
    /// rig is the server's `LoadAnimation(...):Play()` on our character and
    /// keeps playing (`anim_slot_own_applied`).
    remote: std::collections::HashSet<(Ref, usize)>,
    helper: Option<Function>,
}

/// Server side: local tracks mirrored from the owning client's character Animator.
#[derive(Default)]
struct ClientMirrored {
    by_animator: HashMap<Ref, HashMap<Ref, (Value, Snap)>>,
    helper: Option<Function>,
}

/// One client-played track snapshot carried from Client -> Server for the local
/// player's character Animator.
#[derive(Clone, Debug)]
pub struct ClientTrackSnap {
    pub track: Ref,
    pub id: String,
    pub playing: bool,
    pub speed: f32,
    pub target: f32,
    pub fade: f32,
    pub time: f64,
    pub looped: bool,
    pub priority: u16,
    pub play_gen: u32,
}

pub fn is_slot_prop(name: &str) -> Option<usize> {
    for p in ["AnimationId", "AnimTrackMetadata", "AnimTrackPlayState", "AnimTrackWeight"] {
        if let Some(n) = name.strip_prefix(p) {
            return n.parse::<usize>().ok().filter(|i| *i < SLOTS);
        }
    }
    None
}

/// The wire clock is 240 Hz (`Animator::computeTimePositionFromRefStepId`).
const STEP_HZ: f64 = 240.0;

/// The wire's `PropertyType 65`: `u8 playing, f32 speed, f64 ref_step`.
fn play_state(playing: bool, speed: f32, anchor: f64) -> Variant {
    let mut b = Vec::with_capacity(13);
    b.push(playing as u8);
    b.extend_from_slice(&speed.to_le_bytes());
    b.extend_from_slice(&anchor.to_le_bytes());
    Variant::BinaryString(BinaryString::from(b))
}

/// The wire's `PropertyType 67`: `f32 weight, f32 fade, f64 ref_step`.
fn weight(target: f32, fade: f32, anchor: f64) -> Variant {
    let mut b = Vec::with_capacity(16);
    b.extend_from_slice(&target.to_le_bytes());
    b.extend_from_slice(&fade.to_le_bytes());
    b.extend_from_slice(&anchor.to_le_bytes());
    Variant::BinaryString(BinaryString::from(b))
}

/// The wire's `PropertyType 66`: `u8 looped, i16 priority`.
fn metadata(looped: bool, priority: i16) -> Variant {
    let mut b = Vec::with_capacity(3);
    b.push(looped as u8);
    b.extend_from_slice(&priority.to_le_bytes());
    Variant::BinaryString(BinaryString::from(b))
}

/// Where a live session thinks the server's step clock stands. The reference
/// step of a play state was taken when the server wrote it, so its arrival is
/// the best origin this client has: zero latency is assumed, which makes an
/// elapsed interval read slightly short and never long.
#[derive(Default, Clone, Copy)]
struct ServerClock {
    local: f64,
    step: f64,
    valid: bool,
}

fn set_server_clock(lua: &Lua, now_local: f64, step: f64) {
    lua.set_app_data(ServerClock { local: now_local, step, valid: true });
}

fn server_step_now(lua: &Lua, now_local: f64) -> Option<f64> {
    lua.app_data_ref::<ServerClock>()
        .filter(|c| c.valid)
        .map(|c| c.step + (now_local - c.local) * STEP_HZ)
}

fn bytes(v: Option<&Variant>) -> Vec<u8> {
    match v {
        Some(Variant::BinaryString(b)) => AsRef::<[u8]>::as_ref(b).to_vec(),
        _ => Vec::new(),
    }
}

fn f64_at(b: &[u8], i: usize) -> f64 {
    b.get(i..i + 8).map(|s| f64::from_le_bytes(s.try_into().unwrap())).unwrap_or(0.0)
}

fn f32_at(b: &[u8], i: usize) -> f32 {
    b.get(i..i + 4).map(|s| f32::from_le_bytes(s.try_into().unwrap())).unwrap_or(0.0)
}

/// Server: writes the slots of every Animator whose tracks changed. Run
/// once a frame after the Animator step, before replication.
pub fn publish(lua: &Lua) {
    let Ok(w) = crate::runtime::world(lua) else { return };
    if w.side != Side::Server || !w.has_peer {
        return;
    }
    let now = w.time;
    drop(w);
    let reps = anim_tracks::replicated_state(lua);
    if reps.is_empty() && lua.app_data_ref::<Published>().is_none_or(|p| p.slots.is_empty()) {
        return;
    }
    if lua.app_data_ref::<Published>().is_none() {
        lua.set_app_data(Published::default());
    }
    let Ok(mut w) = crate::runtime::world(lua) else { return };
    let mut p = lua.app_data_mut::<Published>().expect("published slots");
    let mut by_owner: HashMap<Ref, Vec<&anim_tracks::TrackRep>> = HashMap::new();
    for r in &reps {
        if r.mirrored {
            continue;
        }
        if w.d().class_of(r.owner).is_some_and(|c| c == "Animator") {
            by_owner.entry(r.owner).or_default().push(r);
        }
    }
    let mut owners: Vec<Ref> = p.slots.keys().copied().collect();
    owners.extend(by_owner.keys().copied().filter(|o| !p.slots.contains_key(o)));
    let mut writes: Vec<(Ref, String, Variant)> = Vec::new();
    for owner in owners {
        let tracks = by_owner.remove(&owner).unwrap_or_default();
        let slots = p.slots.entry(owner).or_insert_with(|| vec![None; SLOTS]);
        // Tracks keep their slot; ended ones free it; new ones take the
        // lowest free one (more than 16 at once: the rest aren't sent).
        let mut fresh: Vec<Option<(Ref, Snap, f64)>> = vec![None; SLOTS];
        let mut unplaced = Vec::new();
        for t in &tracks {
            let id = t
                .anim
                .and_then(|a| rustudio_render::scene::content_string(w.d().prop(a, "AnimationId")))
                .unwrap_or_default();
            let snap = Snap {
                id,
                playing: t.playing,
                speed: t.speed as f32,
                target: t.target as f32,
                fade: t.fade as f32,
                looped: t.looped,
                priority: t.priority as u16,
                play_gen: (t.play_gen & 0x00FF_FFFF) as u32,
                anchor: 0.0,
            };
            match slots.iter().position(|s| s.as_ref().is_some_and(|s| s.0 == t.track)) {
                Some(i) => fresh[i] = Some((t.track, snap, t.time)),
                None => unplaced.push((t.track, snap, t.time)),
            }
        }
        for u in unplaced {
            if let Some(i) = fresh.iter().position(|s| s.is_none()) {
                fresh[i] = Some(u);
            }
        }
        // Reference steps are this side's own clock (`time · 240`) in Play
        // mode, which is exact: both ends of an in-process slot share it.
        let step = now * STEP_HZ;
        for i in 0..SLOTS {
            let prev = slots[i].as_ref().map(|s| (s.0, s.1.clone()));
            let Some((track, mut snap, time)) = fresh[i].clone() else {
                if prev.is_some() {
                    writes.push((owner, format!("AnimationId{i}"), Variant::String(String::new())));
                    writes.push((owner, format!("AnimTrackPlayState{i}"), play_state(false, 0.0, 0.0)));
                    slots[i] = None;
                }
                continue;
            };
            // A slot's reference step marks where its position starts, so a
            // start or a replay re-anchors it to now — that is the restart
            // signal the other side reacts to — while a speed, weight or
            // metadata change keeps the anchor it has, so the receiver
            // adjusts the track it is already running instead of restarting
            // it. (The engine re-anchors on a speed change too, because its
            // position is derived; ours lives in the track, so it must not.)
            let started = snap.playing
                && match &prev {
                    None => true,
                    Some((ptrack, p)) => {
                        *ptrack != track || p.id != snap.id || !p.playing || p.play_gen != snap.play_gen
                    }
                };
            snap.anchor = if started {
                // The step this track stands at now: zero after a start or a
                // replay, its real position for a slot that only just became
                // free. A stopped slot keeps its anchor, so nothing is
                // rewritten while it waits.
                let speed = if snap.speed.abs() > 1e-6 { f64::from(snap.speed) } else { 1.0 };
                (step - time * STEP_HZ / speed).min(step)
            } else {
                prev.as_ref().map_or(0.0, |(_, p)| p.anchor)
            };
            if prev.as_ref().map(|(_, p)| p) == Some(&snap) {
                continue;
            }
            writes.push((owner, format!("AnimationId{i}"), Variant::String(snap.id.clone())));
            writes.push((owner, format!("AnimTrackMetadata{i}"), metadata(snap.looped, snap.priority as i16)));
            writes.push((owner, format!("AnimTrackWeight{i}"), weight(snap.target, snap.fade, step)));
            writes.push((owner, format!("AnimTrackPlayState{i}"), play_state(snap.playing, snap.speed, snap.anchor)));
            slots[i] = Some((track, snap));
        }
        if slots.iter().all(|s| s.is_none()) {
            p.slots.remove(&owner);
        }
    }
    drop(p);
    for (owner, name, v) in writes {
        let d = w.dm();
        let Some(i) = d.dom.get_by_ref_mut(owner) else { continue };
        i.properties.insert(ustr(&name), v);
        d.mark_prop(owner, ustr(&name));
        w.record(RepOp::Prop(owner, name));
    }
}

/// The client side of a slot: a local AnimationTrack loaded, played,
/// stopped and adjusted through the same API a LocalScript uses, so the
/// client poses the rig and fires AnimationPlayed / Stopped itself.
const HELPER: &str = r#"
return function(op, animator, track, id, looped, priority, fade, weight, speed, time)
    if op == "find" then
        -- A track of this animation playing here already (same asset
        -- number: the http / https / rbxassetid forms are one animation).
        local want = string.match(id, "%d+$") or id
        for _, t in animator:GetPlayingAnimationTracks() do
            local a = t.Animation
            local have = a and (string.match(a.AnimationId, "%d+$") or a.AnimationId)
            if have == want then return t end
        end
        return nil
    elseif op == "loadplain" then
        local a = Instance.new("Animation")
        a.AnimationId = id
        return animator:LoadAnimation(a)
    elseif op == "load" then
        local a = Instance.new("Animation")
        a.AnimationId = id
        local t = animator:LoadAnimation(a)
        t.Looped = looped
        for _, e in Enum.AnimationPriority:GetEnumItems() do
            if e.Value == priority then t.Priority = e end
        end
        return t
    elseif op == "meta" then
        track.Looped = looped
        for _, e in Enum.AnimationPriority:GetEnumItems() do
            if e.Value == priority then track.Priority = e end
        end
    elseif op == "play" then
        track:Play(fade, weight, speed)
        track.TimePosition = time
    elseif op == "stop" then
        track:Stop(fade)
    elseif op == "speed" then
        track:AdjustSpeed(speed)
    elseif op == "weight" then
        track:AdjustWeight(weight, fade)
    elseif op == "time" then
        track.TimePosition = time
    elseif op == "priority" then
        for _, e in Enum.AnimationPriority:GetEnumItems() do
            if e.Value == priority then track.Priority = e end
        end
    elseif op == "looped" then
        track.Looped = looped
    end
end
"#;

// The combined-update implementation below is adapted from rustudio upstream
// 8791ffc96721 (cl1ents / rustudio contributors), GPL-3.0-only. See
// UPSTREAM-NOTICES.md for the upstream source and local modifications.
fn helper(lua: &Lua) -> Option<Function> {
    if lua.app_data_ref::<Mirrored>().is_none() { lua.set_app_data(Mirrored::default()); }
    let mut m = lua.app_data_mut::<Mirrored>().expect("mirrored slots");
    if m.helper.is_none() {
        m.helper = lua.load(HELPER).set_name("=rustudio.anim_replicate").eval::<Function>().ok();
    }
    m.helper.clone()
}

/// Client: brings the local tracks of these (Animator, slot)s in line with
/// what the server sent.
pub fn sync(lua: &Lua, dirty: Vec<(Ref, usize)>) {
    if dirty.is_empty() {
        return;
    }
    if lua.app_data_ref::<Mirrored>().is_none() {
        lua.set_app_data(Mirrored::default());
    }
    let helper = {
        let mut m = lua.app_data_mut::<Mirrored>().expect("mirrored slots");
        if m.helper.is_none() {
            m.helper = lua.load(HELPER).set_name("=rustudio.anim_replicate").eval::<Function>().ok();
        }
        m.helper.clone()
    };
    let Some(helper) = helper else { return };
    let mut seen = std::collections::HashSet::new();
    for (animator, slot) in dirty {
        if !seen.insert((animator, slot)) {
            continue;
        }
        if let Err(e) = sync_slot(lua, &helper, animator, slot) {
            if let Ok(mut w) = crate::runtime::world(lua) {
                w.output.push((rustudio_core::log::Level::Warn, format!("Animator replication: {e}")));
            }
        }
    }
}

fn sync_slot(lua: &Lua, helper: &Function, animator: Ref, slot: usize) -> mlua::Result<()> {
    let snap = {
        let w = crate::runtime::world(lua)?;
        let Some(i) = w.d().dom.get_by_ref(animator) else { return Ok(()) };
        let prop = |n: &str| i.properties.get(&ustr(&format!("{n}{slot}")));
        let id = match prop("AnimationId") {
            Some(Variant::String(s)) => s.clone(),
            _ => String::new(),
        };
        let ps = bytes(prop("AnimTrackPlayState"));
        let wt = bytes(prop("AnimTrackWeight"));
        let md = bytes(prop("AnimTrackMetadata"));
        let speed = if ps.len() == 13 { f32_at(&ps, 1) } else { 1.0 };
        let anchor = if ps.len() == 13 { f64_at(&ps, 5) } else { 0.0 };
        let priority = md.get(1..3).map(|b| i16::from_le_bytes([b[0], b[1]])).unwrap_or(0);
        Snap {
            id,
            // Wire order (PropertyType 65): playing, speed, ref_step.
            playing: ps.first().is_some_and(|b| *b != 0),
            speed,
            // PropertyType 67: weight, fade, the step of the change.
            target: if wt.len() == 16 { f32_at(&wt, 0) } else { 1.0 },
            fade: if wt.len() == 16 { f32_at(&wt, 4).max(0.0) } else { 0.0 },
            // PropertyType 66: looped, priority.
            looped: md.first().is_some_and(|b| *b != 0),
            priority: u16::try_from(priority).unwrap_or(0),
            play_gen: 0,
            anchor,
        }
    };
    // The anchor is not a position this side can evaluate: the peer's step
    // clock is not shared, so a start begins at zero and a moved anchor
    // re-anchors against the previous one (`reanchor_time`).
    apply_snap(lua, helper, animator, slot, snap, 0.0)
}

/// Where a track stands after the server re-anchored it, in seconds.
///
/// `Animator::computeTimePositionFromRefStepId` (`animation/Animator.c`,
/// 0x1058d8f14) is `speed · (step_now − ref_step) / 240` — a 240 Hz step —
/// and `computeRefStepIdFromTimePosition` is its inverse. Steps only move
/// forward, so the shift between the old and the new anchor is the shift in
/// position, and a replay (the anchor jumps forward to now) lands at 0
/// without needing the server's step clock.
fn reanchor_time(prev_anchor: f64, anchor: f64, speed: f32, time: f64) -> f64 {
    (time + f64::from(speed) * (prev_anchor - anchor) / 240.0).max(0.0)
}

fn apply_snap(lua: &Lua, helper: &Function, animator: Ref, slot: usize, snap: Snap, time: f64) -> mlua::Result<()> {
    let me = crate::runtime::inst_value(lua, animator)?;
    let old = lua.app_data_mut::<Mirrored>().and_then(|mut m| m.slots.remove(&(animator, slot)));
    let mut time = time;
    let call = |op: &str, track: &Value, s: &Snap, at: f64| -> mlua::Result<Value> {
        helper.call((op, me.clone(), track.clone(), s.id.clone(), s.looped, s.priority, s.fade, s.target, s.speed, at))
    };
    if snap.id.is_empty() {
        // The track ended on the server (faded out): end ours.
        if let Some((track, s)) = old {
            if s.playing {
                call("stop", &track, &Snap { fade: 0.0, ..s }, time)?;
            }
        }
        return Ok(());
    }
    let (track, prev) = match old {
        Some((track, s)) if s.id == snap.id => (track, Some(s)),
        other => {
            if let Some((track, s)) = other {
                call("stop", &track, &Snap { fade: 0.0, ..s }, time)?;
            }
            let t = call("load", &Value::Nil, &snap, time)?;
            anim_tracks::mark_mirrored(lua, &t);
            // Which side of the join this mirror started on decides whether a
            // local identity arriving later stops it.
            let remote = !is_local_character(lua, animator);
            if let Some(mut m) = lua.app_data_mut::<Mirrored>() {
                if remote {
                    m.remote.insert((animator, slot));
                } else {
                    m.remote.remove(&(animator, slot));
                }
            }
            (t, None)
        }
    };
    let prev_playing = prev.as_ref().is_some_and(|p| p.playing);
    if let Some(p) = &prev {
        if p.looped != snap.looped || p.priority != snap.priority {
            call("meta", &track, &snap, time)?;
        }
    }
    match (prev_playing, snap.playing) {
        (false, true) => {
            call("play", &track, &snap, time)?;
        }
        (true, false) => {
            call("stop", &track, &snap, time)?;
        }
        (true, true) => {
            let p = prev.as_ref().expect("prev");
            // The engine restarts a track by **re-anchoring its reference
            // step**, not by sending a generation: a reply of the same
            // animation in the same slot with `playing` still true looks
            // identical unless the anchor moves. That is why a second emote
            // did nothing while the first played. Our own Play-mode slots
            // move it only for a start or a replay, so this stays a restart.
            let reanchored = snap.anchor != 0.0 && p.anchor != snap.anchor;
            if p.play_gen != snap.play_gen || reanchored {
                if reanchored {
                    time = reanchor_time(p.anchor, snap.anchor, snap.speed, time);
                }
                call("play", &track, &snap, time)?;
            } else {
                if p.speed != snap.speed {
                    call("speed", &track, &snap, time)?;
                }
                if p.target != snap.target || p.fade != snap.fade {
                    call("weight", &track, &snap, time)?;
                }
            }
        }
        (false, false) => {}
    }
    if let Some(mut m) = lua.app_data_mut::<Mirrored>() {
        m.slots.insert((animator, slot), (track, snap));
    }
    Ok(())
}

// ------------------------------------------------------ combined updates
//
// A game server doesn't use the slots: the character's owner fires
// `Animator.OnCombinedUpdate` for each change to one of its tracks; the
// server plays its own copy and forwards the update to the other clients.

/// `OnCombinedUpdate`'s last argument: which of the others to apply.
pub mod mask {
    /// Play (bool true) or Stop (bool false).
    pub const PLAY: i64 = 0x01;
    pub const WEIGHT: i64 = 0x02;
    pub const SPEED: i64 = 0x04;
    pub const TIME: i64 = 0x08;
    pub const PRIORITY: i64 = 0x10;
    pub const LOOPED: i64 = 0x40;
}

/// One `Animator.OnCombinedUpdate(animation, playing, fadeTime, weight,
/// speed, timePosition, priority, looped, mask)`.
#[derive(Clone, Debug, PartialEq)]
pub struct CombinedUpdate {
    pub id: String,
    pub playing: bool,
    pub fade: f32,
    pub weight: f32,
    pub speed: f32,
    pub time: f32,
    /// AnimationPriority enum value; Core (1000) when the PRIORITY bit is clear.
    pub priority: u32,
    pub looped: bool,
    pub mask: i64,
}

/// AnimationPriority.Core, which senders write when the priority bit is clear.
const CORE: u32 = 1000;

/// What the owner last sent for each (Animator, animation id).
#[derive(Default, Clone)]
pub struct OwnerSent(HashMap<(Ref, String), Snap>);

/// The owner's side: an update for every change to the tracks of
/// `animators` since the last call. A Play carries the priority and looped
/// bits too (what `AnimationTrack::play` sends once its clip has loaded);
/// ending a track sends its Stop. Tracks [`apply_remote`] made for the
/// server's own updates aren't the owner's and aren't sent back.
pub fn owner_updates(lua: &Lua, animators: &std::collections::HashSet<Ref>, sent: &mut OwnerSent) -> Vec<(Ref, CombinedUpdate)> {
    let reps = anim_tracks::replicated_state(lua);
    let made: std::collections::HashSet<Ref> = lua
        .app_data_ref::<RemoteTracks>()
        .map(|r| r.0.values().filter_map(|(t, _)| <crate::runtime::LInst as mlua::FromLua>::from_lua(t.clone(), lua).ok().map(|l| l.0)).collect())
        .unwrap_or_default();
    let Ok(w) = crate::runtime::world(lua) else { return Vec::new() };
    // One state per (Animator, id): a playing track wins over a fading one.
    let mut now: HashMap<(Ref, String), (Snap, f64)> = HashMap::new();
    for t in reps.iter().filter(|t| animators.contains(&t.owner) && !t.mirrored && !made.contains(&t.track)) {
        let Some(id) = t.anim.and_then(|a| rustudio_core::doc::content_string(w.d().prop(a, "AnimationId"))) else { continue };
        let snap = Snap {
            id: id.clone(),
            playing: t.playing,
            speed: t.speed as f32,
            target: t.target as f32,
            fade: t.fade as f32,
            looped: t.looped,
            priority: t.priority.min(u32::from(u16::MAX)) as u16,
            play_gen: (t.play_gen & 0x00FF_FFFF) as u32,
            anchor: 0.0,
        };
        let key = (t.owner, id);
        if now.get(&key).is_none_or(|(s, _)| !s.playing) {
            now.insert(key, (snap, t.time));
        }
    }
    drop(w);
    let update = |animator: Ref, s: &Snap, time: f64, mask: i64| {
        (
            animator,
            CombinedUpdate {
                id: s.id.clone(),
                playing: s.playing,
                fade: s.fade,
                weight: s.target,
                speed: s.speed,
                time: if mask & mask::TIME != 0 { time as f32 } else { 0.0 },
                priority: if mask & mask::PRIORITY != 0 { u32::from(s.priority) } else { CORE },
                looped: s.looped,
                mask,
            },
        )
    };
    let mut out = Vec::new();
    for (key, (snap, time)) in &now {
        let changed = match sent.0.get(key) {
            None if snap.playing => mask::PLAY | mask::PRIORITY | mask::LOOPED,
            None => 0,
            Some(old) if old.playing != snap.playing => {
                if snap.playing {
                    mask::PLAY | mask::PRIORITY | mask::LOOPED
                } else {
                    mask::PLAY
                }
            }
            Some(old) if snap.playing && old.play_gen != snap.play_gen => {
                mask::PLAY | mask::PRIORITY | mask::LOOPED
            }
            Some(old) if snap.playing => {
                let mut m = 0;
                if (old.speed - snap.speed).abs() > 1e-3 {
                    m |= mask::SPEED;
                }
                if (old.target - snap.target).abs() > 1e-3 || old.fade != snap.fade {
                    m |= mask::WEIGHT;
                }
                if old.priority != snap.priority {
                    m |= mask::PRIORITY;
                }
                if old.looped != snap.looped {
                    m |= mask::LOOPED;
                }
                m
            }
            Some(_) => 0,
        };
        if changed != 0 {
            out.push(update(key.0, snap, *time, changed));
            sent.0.insert(key.clone(), snap.clone());
        }
    }
    let ended: Vec<(Ref, String)> = sent.0.keys().filter(|k| !now.contains_key(*k)).cloned().collect();
    for key in ended {
        let old = sent.0.remove(&key).expect("sent key");
        if old.playing {
            out.push(update(key.0, &Snap { playing: false, ..old }, 0.0, mask::PLAY));
        }
    }
    out
}

/// The tracks the server's updates run on this client.
#[derive(Default)]
struct RemoteTracks(HashMap<(Ref, String), (Value, bool)>);

/// A server update, applied to its Animator's copy here (a client side
/// ref) as Studio's handler does: speed, weight, then play / stop (a Stop
/// for a track that isn't playing plays it first with a 0.1 s fade, so
/// there is something to fade out), then time position, priority and
/// looped. The track is the one this handler made for the animation, else
/// one of it already playing on the Animator (on this client's own
/// character: its Animate script's, which the server's updates then
/// adjust, as a server script playing on the character does); only Play
/// creates one.
pub fn apply_remote(lua: &Lua, animator: Ref, u: &CombinedUpdate) -> mlua::Result<()> {
    if u.id.is_empty() || u.id.len() > 1024 {
        return Err(mlua::Error::RuntimeError("invalid animation ID".into()));
    }
    if lua.app_data_ref::<RemoteTracks>().is_some_and(|tracks| {
        tracks.0.len() >= 4096 && !tracks.0.contains_key(&(animator, u.id.clone()))
    }) {
        return Err(mlua::Error::RuntimeError("live animation track limit".into()));
    }
    let Some(helper) = helper(lua) else { return Ok(()) };
    if lua.app_data_ref::<RemoteTracks>().is_none() {
        lua.set_app_data(RemoteTracks::default());
    }
    let key = (animator, u.id.clone());
    // (track, playing, made here)
    let mut entry = lua.app_data_ref::<RemoteTracks>().and_then(|r| r.0.get(&key).cloned()).map(|(t, p)| (t, p, true));
    let me = crate::runtime::inst_value(lua, animator)?;
    if entry.is_none() {
        let found: Value = helper.call(("find", me.clone(), Value::Nil, u.id.clone(), u.looped, u.priority, u.fade, u.weight, u.speed, u.time))?;
        if !found.is_nil() {
            entry = Some((found, true, false));
        }
    }
    let call = |op: &str, track: &Value, fade: f32| -> mlua::Result<Value> {
        helper.call((op, me.clone(), track.clone(), u.id.clone(), u.looped, u.priority, fade, u.weight, u.speed, u.time))
    };
    let finite = |v: f32| v.is_finite();
    if let Some((track, ..)) = &entry {
        if u.mask & mask::SPEED != 0 && finite(u.speed) {
            call("speed", track, u.fade)?;
        }
        if u.mask & mask::WEIGHT != 0 && finite(u.weight) && finite(u.fade) {
            call("weight", track, u.fade)?;
        }
    }
    if u.mask & mask::PLAY != 0 && finite(u.fade) && finite(u.weight) && finite(u.speed) {
        let (track, made) = match &entry {
            Some((track, _, made)) => (track.clone(), *made),
            None => {
                let track = call("loadplain", &Value::Nil, u.fade)?;
                // Live presentation poses only mirrored tracks; also prevent
                // this received track from being echoed back as an owner track.
                anim_tracks::mark_mirrored(lua, &track);
                (track, true)
            }
        };
        if u.playing {
            call("play", &track, u.fade)?;
        } else {
            if !entry.as_ref().is_some_and(|(_, playing, _)| *playing) {
                call("play", &track, 0.1)?;
            }
            call("stop", &track, u.fade)?;
        }
        entry = Some((track, u.playing, made));
    }
    if let Some((track, ..)) = &entry {
        if u.mask & mask::TIME != 0 && finite(u.time) {
            call("time", track, u.fade)?;
        }
        if u.mask & mask::PRIORITY != 0 {
            call("priority", track, u.fade)?;
        }
        if u.mask & mask::LOOPED != 0 {
            call("looped", track, u.fade)?;
        }
    }
    if let (Some((track, playing, true)), Some(mut r)) = (entry, lua.app_data_mut::<RemoteTracks>()) {
        r.0.insert(key, (track, playing));
    }
    Ok(())
}

/// Combined events can precede their rig's parent edges. Keep their order per
/// animator and retry after streaming; this is separate from slot replication.
#[derive(Default)]
struct LiveCombinedPending(std::collections::VecDeque<(Ref, CombinedUpdate)>);

pub fn queue_live_combined(lua: &Lua, animator: Ref, update: CombinedUpdate) {
    if lua.app_data_ref::<LiveCombinedPending>().is_none() {
        lua.set_app_data(LiveCombinedPending::default());
    }
    let mut pending = lua.app_data_mut::<LiveCombinedPending>().expect("combined queue");
    if pending.0.len() >= 1024 {
        log::warn!("Live animation: combined-update queue full; update dropped");
        return;
    }
    pending.0.push_back((animator, update));
    drop(pending);
    retry_live_combined(lua);
}

fn retry_live_combined(lua: &Lua) {
    let Some(mut pending) = lua.app_data_mut::<LiveCombinedPending>() else { return };
    if pending.0.is_empty() { return; }
    let mut events = std::mem::take(&mut pending.0);
    drop(pending);
    let mut waiting = std::collections::VecDeque::new();
    let mut blocked = std::collections::HashSet::new();
    while let Some((animator, update)) = events.pop_front() {
        let status = if let Ok(w) = crate::runtime::world(lua) {
            let d = w.d();
            match d.dom.get_by_ref(animator) {
                None => 0, // destroyed or no longer in this DataModel
                Some(i) if i.class != "Animator" || !d.replicated_peer.contains_key(&animator) => 0,
                Some(i) => {
                    let ready = d.dom.get_by_ref(i.parent()).is_some_and(|controller| {
                        matches!(controller.class.as_str(), "Humanoid" | "AnimationController")
                            && d.class_of(controller.parent()).is_some_and(|c| c == "Model")
                            && d.workspace().is_some_and(|ws| d.is_ancestor(ws, controller.parent()))
                    });
                    if ready { 2 } else { 1 }
                }
            }
        } else { 0 };
        if status == 0 { continue; }
        if status == 1 || blocked.contains(&animator) {
            blocked.insert(animator);
            waiting.push_back((animator, update));
        } else if apply_remote(lua, animator, &update).is_err() {
            log::warn!("Live animation: combined update could not be applied");
        }
    }
    if let Some(mut pending) = lua.app_data_mut::<LiveCombinedPending>() {
        // New events could have been queued by callbacks. Older deferred events
        // keep their place ahead of them.
        waiting.append(&mut pending.0);
        pending.0 = waiting;
    }
}

#[cfg(test)]
mod upstream_combined_update_tests {
    use super::*;
    use rustudio_core::doc::Document;
    use crate::runtime::{LInst, RunMode, Runtime, World};
    use mlua::{FromLua, Table};

    /// The owner's Play goes out with its priority and looped bits, its
    /// Stop as a Stop; another client's Animator runs the same animation
    /// from those updates and stops it again.
    #[test]
    fn owner_updates_play_and_stop_on_another_animator() {
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(Document::new_place(), RunMode::Run));
        rt.bind_globals().unwrap();
        let lua = &rt.lua;
        let rigs: Table = lua
            .load(
                r#"
local function animator(name)
    local m = Instance.new("Model", workspace); m.Name = name
    return Instance.new("Animator", Instance.new("AnimationController", m))
end
local owner, other = animator("Owner"), animator("Other")
local clip = Instance.new("CurveAnimation"); clip.Loop = true
local a = Instance.new("Animation")
a.AnimationId = game:GetService("AnimationClipProvider"):RegisterAnimationClip(clip)
local t = owner:LoadAnimation(a)
t.Priority = Enum.AnimationPriority.Action
t.Looped = true
t:Play(0.2, 1, 1)
return {owner = owner, other = other, track = t, id = a.AnimationId}
"#,
            )
            .eval()
            .unwrap();
        let inst = |k: &str| LInst::from_lua(rigs.get::<Value>(k).unwrap(), lua).unwrap().0;
        let (owner, other) = (inst("owner"), inst("other"));
        let id: String = rigs.get("id").unwrap();
        let mut sent = OwnerSent::default();
        let animators = std::collections::HashSet::from([owner]);

        let play = owner_updates(lua, &animators, &mut sent);
        assert_eq!(play.len(), 1, "{play:?}");
        let (from, u) = &play[0];
        assert_eq!(*from, owner);
        assert_eq!((u.id.as_str(), u.playing, u.mask), (id.as_str(), true, mask::PLAY | mask::PRIORITY | mask::LOOPED));
        assert_eq!((u.priority, u.looped, u.fade, u.weight, u.speed), (2, true, 0.2, 1.0, 1.0));
        assert!(owner_updates(lua, &animators, &mut sent).is_empty(), "nothing changed");
        lua.load("local t = ... t:Play(0.2, 1, 1)").call::<()>(rigs.get::<Value>("track").unwrap()).unwrap();
        let restart = owner_updates(lua, &animators, &mut sent);
        assert_eq!(restart.len(), 1, "restarting a playing track must replicate");
        assert_ne!(restart[0].1.mask & mask::PLAY, 0);

        apply_remote(lua, other, u).unwrap();
        let playing: Vec<String> = lua
            .load("local o = ... local r = {} for _, t in o:GetPlayingAnimationTracks() do if t.IsPlaying then table.insert(r, t.Animation.AnimationId) end end return r")
            .call::<Vec<String>>(rigs.get::<Value>("other").unwrap())
            .unwrap();
        assert_eq!(playing, vec![id.clone()]);

        lua.load("local t = ... t:Stop(0.3)").call::<()>(rigs.get::<Value>("track").unwrap()).unwrap();
        let stop = owner_updates(lua, &animators, &mut sent);
        assert_eq!(stop.len(), 1, "{stop:?}");
        assert_eq!((stop[0].1.playing, stop[0].1.mask, stop[0].1.fade), (false, mask::PLAY, 0.3));
        apply_remote(lua, other, &stop[0].1).unwrap();
        let still: usize = lua
            .load("local o = ... local n = 0 for _, t in o:GetPlayingAnimationTracks() do if t.IsPlaying then n += 1 end end return n")
            .call(rigs.get::<Value>("other").unwrap())
            .unwrap();
        assert_eq!(still, 0);
        rt.leave();
    }
}

/// Slots awaiting a usable animator/rig after an ordered live update. Tracks
/// can arrive before their parents; retry without losing the received state.
#[derive(Default)]
struct LivePending(std::collections::HashSet<(Ref, usize)>);

/// Count retry failures without printing asset IDs or flooding every frame.
#[derive(Default)]
struct LiveFailures(std::collections::HashSet<(Ref, usize)>);

/// Counts for the live diagnostic report: pending slots, mirrored slots,
/// active mirrored tracks and those with a decoded animation sequence.
pub fn live_animation_counts(lua: &Lua) -> (usize, usize, usize, usize) {
    let pending = lua.app_data_ref::<LivePending>().map_or(0, |p| p.0.len());
    let slots = lua.app_data_ref::<Mirrored>().map_or(0, |m| m.slots.len());
    let (active, ready) = anim_tracks::mirrored_track_counts(lua);
    (pending, slots, active, ready)
}

/// Apply live wire slots. The wire's reference-step values are retained in the
/// document but cannot be turned into a position without the server's step
/// clock; a newly received track starts at zero and a moved anchor
/// re-anchors (`reanchor_time`), which is what restarts a replay. The one
/// thing the clock estimate in this file is used for is a fade's *remaining*
/// time, because that is a difference of two server-side steps.
pub fn sync_live(lua: &Lua, dirty: impl IntoIterator<Item = (Ref, usize)>) {
    retry_live_combined(lua);
    // Slots mirrored on the local rig are kept (the engine plays a server's
    // track there too, see `sync_live_slot`); only a slot whose Animator is
    // gone is released, so a mirror cannot outlive its instance.
    let dead: std::collections::HashSet<Ref> = {
        let mirrored: Vec<Ref> = lua.app_data_ref::<Mirrored>()
            .map(|m| m.slots.keys().map(|(animator, _)| *animator).collect()).unwrap_or_default();
        match crate::runtime::world(lua) {
            Ok(w) if !mirrored.is_empty() => {
                let d = w.d();
                mirrored.into_iter().filter(|animator| !d.exists(*animator)).collect()
            }
            _ => Default::default(),
        }
    };
    forget_live(lua, &dead);
    // A mirror started before the join's Player arrived belongs to somebody
    // else's character then and to ours now: stop it here, without waiting for
    // another slot write — a join's Player is later than its rig and nothing
    // may change afterwards (`live_remote::tests::
    // live_animation_wire_reaches_runtime_and_poses_remote_rig`). Only those: a
    // server track mirrored on our own rig is the server asking our character
    // to play it and must keep playing.
    let remote_animators: Vec<Ref> = lua
        .app_data_ref::<Mirrored>()
        .map(|m| m.remote.iter().map(|(a, _)| *a).collect())
        .unwrap_or_default();
    if !remote_animators.is_empty() {
        // (one look at the world for the whole sweep: the local character, then
        // a parent walk per mirrored animator — this runs with the packets, not
        // once per animator)
        let ours: std::collections::HashSet<Ref> = {
            let mut ours = std::collections::HashSet::new();
            if let Ok(w) = crate::runtime::world(lua) {
                let d = w.d();
                let local = d
                    .find_child(d.dom.root_ref(), "Players")
                    .and_then(|p| match d.prop(p, "LocalPlayer") { Some(Variant::Ref(r)) => Some(r), _ => None })
                    .and_then(|p| match d.prop(p, "Character") { Some(Variant::Ref(r)) if d.exists(r) => Some(r), _ => None });
                if let Some(model) = local {
                    for a in remote_animators {
                        if a == model || d.is_ancestor(model, a) {
                            ours.insert(a);
                        }
                    }
                }
            }
            ours
        };
        if !ours.is_empty() {
            if let Some(mut m) = lua.app_data_mut::<Mirrored>() {
                m.remote.retain(|(a, _)| !ours.contains(a));
            }
            forget_live(lua, &ours);
        }
    }
    if lua.app_data_ref::<LivePending>().is_none() { lua.set_app_data(LivePending::default()); }
    {
        let mut pending = lua.app_data_mut::<LivePending>().expect("live animation pending");
        pending.0.extend(dirty);
        if pending.0.is_empty() { return; }
    }
    if lua.app_data_ref::<Mirrored>().is_none() { lua.set_app_data(Mirrored::default()); }
    let helper = {
        let mut mirrored = lua.app_data_mut::<Mirrored>().expect("mirrored slots");
        if mirrored.helper.is_none() {
            mirrored.helper = lua.load(HELPER).set_name("=rustudio.live_anim_replicate").eval::<Function>().ok();
        }
        mirrored.helper.clone()
    };
    let Some(helper) = helper else { return };
    let slots: Vec<_> = lua.app_data_ref::<LivePending>().expect("live animation pending").0.iter().copied().collect();
    if lua.app_data_ref::<LiveFailures>().is_none() { lua.set_app_data(LiveFailures::default()); }
    for (animator, slot) in slots {
        match sync_live_slot(lua, &helper, animator, slot) {
            Ok(()) => {
                lua.app_data_mut::<LivePending>().expect("live animation pending").0.remove(&(animator, slot));
                lua.app_data_mut::<LiveFailures>().expect("live animation failures").0.remove(&(animator, slot));
            }
            Err(e) => {
                // Missing parent while streaming is expected; other failures
                // need to be visible but must not be logged every frame.
                if !e.to_string().contains("live animation rig not streamed yet") {
                    let first = lua.app_data_mut::<LiveFailures>().expect("live animation failures").0.insert((animator, slot));
                    if first { log::warn!("Live animation: could not bind replicated track slot; retrying"); }
                }
            }
        }
    }
}

/// Include slots received before the client runtime existed. Later creations
/// and property updates arrive through the live bridge.
pub fn sync_live_initial(lua: &Lua) {
    let slots = {
        let Ok(w) = crate::runtime::world(lua) else { return };
        let d = w.d();
        d.dom.descendants_of(d.dom.root_ref()).filter(|i| i.class == "Animator" && d.replicated_peer.contains_key(&i.referent()))
            .flat_map(|i| i.properties.keys().filter_map(move |name| is_slot_prop(name.as_str()).map(|slot| (i.referent(), slot))))
            .collect::<Vec<_>>()
    };
    sync_live(lua, slots);
}

fn sync_live_slot(lua: &Lua, helper: &Function, animator: Ref, slot: usize) -> mlua::Result<()> {
    let (id, ps, wt, md, now) = {
        let w = crate::runtime::world(lua)?;
        let d = w.d();
        let Some(i) = d.dom.get_by_ref(animator) else { return Ok(()) };
        if i.class != "Animator" || !d.replicated_peer.contains_key(&animator) { return Ok(()) }
        // Animator creation can precede either parent edge. Do not load a
        // track bound to a nil rig; retry after later streaming/tree changes.
        let controller = d.dom.get_by_ref(i.parent());
        let ready = controller.is_some_and(|c| {
            matches!(c.class.as_str(), "Humanoid" | "AnimationController")
                && d.class_of(c.parent()).is_some_and(|class| class == "Model")
                && d.workspace().is_some_and(|ws| d.is_ancestor(ws, c.parent()))
        });
        if !ready { return Err(mlua::Error::RuntimeError("live animation rig not streamed yet".into())); }
        let prop = |n: &str| i.properties.get(&ustr(&format!("{n}{slot}")));
        let Some(Variant::String(id)) = prop("AnimationId") else { return Ok(()) };
        let ps = bytes(prop("AnimTrackPlayState"));
        // An empty ID removes the slot even if the play-state hasn't arrived.
        if !id.is_empty() && ps.len() != 13 { return Ok(()) }
        (id.clone(), ps, bytes(prop("AnimTrackWeight")), bytes(prop("AnimTrackMetadata")), w.time)
    };
    let anchor = if ps.len() == 13 { f64_at(&ps, 5) } else { 0.0 };
    // A play state's reference step was taken when the server wrote it, so
    // receiving one (re-)origins this client's estimate of the server clock.
    if anchor != 0.0 {
        set_server_clock(lua, now, anchor);
    }
    let step_now = server_step_now(lua, now);
    let mut fade = if wt.len() == 16 { f32_at(&wt, 4).max(0.0) } else { 0.0 };
    // A fade is a state, not a duration: the remaining fade is
    // `fade - (step_now - ref_step) / 240` (`Animator::computeRemainingFadeTime`),
    // so a weight slot received late fades shorter instead of starting over.
    let weight_step = if wt.len() == 16 { f64_at(&wt, 8) } else { 0.0 };
    if let Some(step_now) = step_now.filter(|_| weight_step != 0.0) {
        fade = (f64::from(fade) - (step_now - weight_step) / STEP_HZ).max(0.0) as f32;
    }
    let priority = md.get(1..3).map(|b| i16::from_le_bytes([b[0], b[1]])).unwrap_or(0);
    let snap = Snap {
        id,
        // Wire order, which is not the in-memory order: `bool playing`,
        // `f32 speed`, `f64 ref_step` (13 B, PropertyType 65).
        playing: ps.first().is_some_and(|b| *b != 0),
        speed: if ps.len() == 13 { f32_at(&ps, 1) } else { 1.0 },
        target: if wt.len() == 16 { f32_at(&wt, 0) } else { 1.0 },
        fade,
        looped: md.first().is_some_and(|b| *b != 0),
        priority: u16::try_from(priority).unwrap_or(0),
        // The network play state has no Studio restart generation; its
        // restart signal is the reference step.
        play_gen: 0,
        anchor,
    };
    if snap.playing && is_local_character(lua, animator) {
        // The server started a track on *our* rig. The engine plays it here
        // too -- a replicated slot is applied to the local player's Animator
        // like any other, which is what makes a server-side
        // `LoadAnimation(...):Play()` on a player's character show up for
        // that player -- so it is mirrored rather than dropped.
        rustudio_core::bench::add("anim_slot_own_applied", 1.0, 1);
    }
    apply_snap(lua, helper, animator, slot, snap, 0.0)
}

/// Is this Animator inside the LocalPlayer's character?
fn is_local_character(lua: &Lua, animator: Ref) -> bool {
    let Ok(w) = crate::runtime::world(lua) else { return false };
    let d = w.d();
    let mine = d.find_child(d.dom.root_ref(), "Players")
        .and_then(|p| match d.prop(p, "LocalPlayer") { Some(Variant::Ref(r)) => Some(r), _ => None })
        .and_then(|p| match d.prop(p, "Character") { Some(Variant::Ref(r)) if d.exists(r) => Some(r), _ => None });
    mine.is_some_and(|model| animator == model || d.is_ancestor(model, animator))
}

/// Release mirrored tracks and deferred updates when their replicated
/// Animator streams out, so old tracks cannot survive a respawn or stream-in.
pub fn forget_live(lua: &Lua, animators: &std::collections::HashSet<Ref>) {
    if animators.is_empty() { return; }
    if let Some(mut pending) = lua.app_data_mut::<LiveCombinedPending>() {
        pending.0.retain(|(animator, _)| !animators.contains(animator));
    }
    let combined = if let Some(mut tracks) = lua.app_data_mut::<RemoteTracks>() {
        let keys: Vec<_> = tracks.0.keys().filter(|(animator, _)| animators.contains(animator)).cloned().collect();
        keys.into_iter().filter_map(|key| tracks.0.remove(&key).map(|entry| (key.1, entry))).collect::<Vec<_>>()
    } else { Vec::new() };
    if !combined.is_empty() {
        if let Some(helper) = helper(lua) {
            for (id, (track, playing)) in combined {
                if playing {
                    let _: mlua::Result<Value> = helper.call(("stop", Value::Nil, track, id, false, 0u32, 0.0f32, 1.0f32, 1.0f32, 0.0f32));
                }
            }
        }
    }
    if let Some(mut pending) = lua.app_data_mut::<LivePending>() {
        pending.0.retain(|(animator, _)| !animators.contains(animator));
    }
    if let Some(mut failures) = lua.app_data_mut::<LiveFailures>() {
        failures.0.retain(|(animator, _)| !animators.contains(animator));
    }
    let (helper, removed) = if let Some(mut mirrored) = lua.app_data_mut::<Mirrored>() {
        let keys: Vec<_> = mirrored.slots.keys().copied().filter(|(a, _)| animators.contains(a)).collect();
        mirrored.remote.retain(|(a, _)| !animators.contains(a));
        let removed = keys.into_iter().filter_map(|key| mirrored.slots.remove(&key)).collect::<Vec<_>>();
        (mirrored.helper.clone(), removed)
    } else { return };
    if let Some(helper) = helper {
        for (track, s) in removed {
            if s.playing {
                let _: mlua::Result<Value> = helper.call(("stop", Value::Nil, track, s.id, s.looped, s.priority, 0.0_f32, s.target, s.speed, 0.0_f64));
            }
        }
    }
}

/// The models whose local mirrored Animator tracks are actually active. Used
/// only for local pose presentation, never for the network physics uplink.
pub fn live_animated_models(lua: &Lua) -> rustc_hash::FxHashSet<Ref> {
    let tracks = anim_tracks::replicated_state(lua);
    let Ok(w) = crate::runtime::world(lua) else { return Default::default() };
    let d = w.d();
    let local = d.find_child(d.dom.root_ref(), "Players")
        .and_then(|p| match d.prop(p, "LocalPlayer") { Some(Variant::Ref(r)) => Some(r), _ => None })
        .and_then(|p| match d.prop(p, "Character") { Some(Variant::Ref(r)) if d.exists(r) => Some(r), _ => None });
    tracks.into_iter().filter(|t| t.mirrored).filter_map(|t| {
        let animator = d.dom.get_by_ref(t.owner)?;
        if animator.class != "Animator" || !d.replicated_peer.contains_key(&t.owner) { return None; }
        let controller = d.dom.get_by_ref(animator.parent())?;
        if !matches!(controller.class.as_str(), "Humanoid" | "AnimationController") { return None; }
        let model = controller.parent();
        (Some(model) != local && d.class_of(model).is_some_and(|c| c == "Model")).then_some(model)
    }).collect()
}

/// Client: collects non-mirrored active tracks playing on the local player's
/// character Animator so they replicate back to the server Animator (Studio
/// lets the client own its character's Animator and replicates tracks to server).
pub fn collect_client_tracks(lua: &Lua, animator: Ref) -> Vec<ClientTrackSnap> {
    let Ok(w) = crate::runtime::world(lua) else { return Vec::new() };
    if w.side != Side::Client {
        return Vec::new();
    }
    drop(w);
    let reps = anim_tracks::replicated_state(lua);
    let Ok(w) = crate::runtime::world(lua) else { return Vec::new() };
    let mut out = Vec::new();
    for t in reps {
        if t.owner != animator || t.mirrored {
            continue;
        }
        let id = t
            .anim
            .and_then(|a| rustudio_render::scene::content_string(w.d().prop(a, "AnimationId")))
            .unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        out.push(ClientTrackSnap {
            track: t.track,
            id,
            playing: t.playing,
            speed: t.speed as f32,
            target: t.target as f32,
            fade: t.fade as f32,
            time: t.time,
            looped: t.looped,
            priority: t.priority as u16,
            play_gen: (t.play_gen & 0x00FF_FFFF) as u32,
        });
        if out.len() >= SLOTS {
            break;
        }
    }
    out
}

/// Server: mirrors the owning client's character tracks onto `server_animator`,
/// marking them `mirrored = true` so `publish` never echoes them back to the client.
pub fn sync_from_client(lua: &Lua, server_animator: Ref, tracks: &[ClientTrackSnap]) {
    let exists = crate::runtime::world(lua)
        .is_ok_and(|w| w.side == Side::Server && w.d().class_of(server_animator).is_some_and(|c| c == "Animator"));
    if !exists {
        return;
    }
    if tracks.is_empty()
        && lua
            .app_data_ref::<ClientMirrored>()
            .is_none_or(|m| m.by_animator.get(&server_animator).is_none_or(|s| s.is_empty()))
    {
        return;
    }
    if lua.app_data_ref::<ClientMirrored>().is_none() {
        lua.set_app_data(ClientMirrored::default());
    }
    let helper = {
        let mut m = lua.app_data_mut::<ClientMirrored>().expect("client mirrored");
        if m.helper.is_none() {
            m.helper = lua.load(HELPER).set_name("=rustudio.anim_replicate_c2s").eval::<Function>().ok();
        }
        m.helper.clone()
    };
    let Some(helper) = helper else { return };
    if let Err(e) = sync_from_client_inner(lua, &helper, server_animator, tracks) {
        if let Ok(mut w) = crate::runtime::world(lua) {
            w.output.push((rustudio_core::log::Level::Warn, format!("Animator C->S replication: {e}")));
        }
    }
}

fn sync_from_client_inner(
    lua: &Lua,
    helper: &Function,
    server_animator: Ref,
    tracks: &[ClientTrackSnap],
) -> mlua::Result<()> {
    let me = crate::runtime::inst_value(lua, server_animator)?;
    let mut existing = lua
        .app_data_mut::<ClientMirrored>()
        .and_then(|mut m| m.by_animator.remove(&server_animator))
        .unwrap_or_default();
    let mut next: HashMap<Ref, (Value, Snap)> = HashMap::with_capacity(tracks.len());
    let call = |op: &str, track: &Value, s: &Snap, time: f64| -> mlua::Result<Value> {
        helper.call((op, me.clone(), track.clone(), s.id.clone(), s.looped, s.priority, s.fade, s.target, s.speed, time))
    };
    for ct in tracks {
        let snap = Snap {
            id: ct.id.clone(),
            playing: ct.playing,
            speed: ct.speed,
            target: ct.target,
            fade: ct.fade,
            looped: ct.looped,
            priority: ct.priority,
            play_gen: ct.play_gen,
            anchor: 0.0,
        };
        let (track, prev) = match existing.remove(&ct.track) {
            Some((track, s)) if s.id == snap.id => (track, Some(s)),
            other => {
                if let Some((track, s)) = other {
                    if s.playing {
                        call("stop", &track, &Snap { fade: 0.0, ..s }, 0.0)?;
                    }
                }
                let t = call("load", &Value::Nil, &snap, ct.time)?;
                anim_tracks::mark_mirrored(lua, &t);
                (t, None)
            }
        };
        let prev_playing = prev.as_ref().is_some_and(|p| p.playing);
        if let Some(p) = &prev {
            if p.looped != snap.looped || p.priority != snap.priority {
                call("meta", &track, &snap, ct.time)?;
            }
        }
        match (prev_playing, snap.playing) {
            (false, true) => {
                call("play", &track, &snap, ct.time)?;
            }
            (true, false) => {
                call("stop", &track, &snap, ct.time)?;
            }
            (true, true) => {
                let p = prev.as_ref().expect("prev");
                if p.play_gen != snap.play_gen {
                    call("play", &track, &snap, ct.time)?;
                } else {
                    if p.speed != snap.speed {
                        call("speed", &track, &snap, ct.time)?;
                    }
                    if p.target != snap.target || p.fade != snap.fade {
                        call("weight", &track, &snap, ct.time)?;
                    }
                }
            }
            (false, false) => {}
        }
        next.insert(ct.track, (track, snap));
    }
    // End tracks that are no longer active on the client.
    for (_, (track, s)) in existing {
        if s.playing {
            call("stop", &track, &Snap { fade: 0.0, ..s }, 0.0)?;
        }
    }
    if !next.is_empty() {
        if let Some(mut m) = lua.app_data_mut::<ClientMirrored>() {
            m.by_animator.insert(server_animator, next);
        }
    }
    Ok(())
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::runtime::{RunMode, Runtime, World};
    use rbx_dom_weak::InstanceBuilder;
    use rustudio_core::doc::Document;

    /// A replay of the same animation in the same slot only moves the
    /// reference step, so that is what has to restart the mirrored track.
    /// `speed · (step − ref_step) / 240` over the anchor shift puts a replay
    /// back at the start, and a backwards anchor (a seek forward) keeps the
    /// elapsed part.
    #[test]
    fn a_moved_reference_step_re_anchors_the_position() {
        // A replay: the anchor jumps forward 120 steps (half a second).
        assert_eq!(reanchor_time(1000.0, 1120.0, 1.0, 0.0), 0.0);
        // A seek forward: the anchor goes back 240 steps — one second on.
        assert!((reanchor_time(1120.0, 880.0, 1.0, 0.5) - 1.5).abs() < 1e-9);
        // Half speed.
        assert!((reanchor_time(1000.0, 760.0, 0.5, 0.0) - 0.5).abs() < 1e-9);
        // Never before the start of the track.
        assert_eq!(reanchor_time(240.0, 2400.0, 1.0, 0.0), 0.0);
    }

    #[test]
    fn live_animator_retries_after_rig_streams_in() {
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let storage = doc.find_child(doc.dom.root_ref(), "ReplicatedStorage").unwrap();
        let model = doc.dom.insert(storage, InstanceBuilder::new("Model"));
        let hum = doc.dom.insert(model, InstanceBuilder::new("Humanoid"));
        let animator = doc.dom.insert(hum, InstanceBuilder::new("Animator"));
        doc.replicated_peer.insert(animator, 1);
        let mut state = vec![1];
        state.extend_from_slice(&1.0f32.to_le_bytes());
        state.extend_from_slice(&0.0f64.to_le_bytes());
        doc.set_prop_live(animator, ustr("AnimationId0"), Variant::String("rbxassetid://12345".into()));
        doc.set_prop_live(animator, ustr("AnimTrackPlayState0"), Variant::BinaryString(BinaryString::from(state)));
        let rt = Runtime::new().unwrap();
        let mut w = World::new(doc, RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().unwrap();
        // Avoid any real asset/network dependency while still exercising the
        // track API, mirroring and native animation sequence loading.
        rt.lua.load(r#"
            __rs_anim_load = function()
                return {joints = {}, frames = {}, length = 1, loop = true, priority = Enum.AnimationPriority.Core}, false
            end
        "#).exec().unwrap();
        sync_live(&rt.lua, [(animator, 0)]);
        assert_eq!(live_animation_counts(&rt.lua).0, 1, "slot waits for a workspace rig");
        {
            let mut w = crate::runtime::world(&rt.lua).unwrap();
            w.dm().dom.transfer_within(model, ws);
            w.dm().mark_tree(model);
        }
        sync_live(&rt.lua, std::iter::empty());
        let (pending, slots, active, decoded) = live_animation_counts(&rt.lua);
        assert_eq!((pending, slots, active, decoded), (0, 1, 1, 1));
        assert!(live_animated_models(&rt.lua).contains(&model));
        forget_live(&rt.lua, &[animator].into_iter().collect());
        assert_eq!(live_animation_counts(&rt.lua).1, 0);
    }
}

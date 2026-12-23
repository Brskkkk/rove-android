//! Bounded conversion of a received OnClientEvent argument tuple into the
//! engine's existing cross-VM values, plus a bounded startup queue. Unsupported
//! values fail the whole call rather than silently changing argument positions.

use std::collections::{HashSet, VecDeque};

use glam::{Vec2, Vec3};
use rbx_dom_weak::types::Ref;
use rustudio_core::math::Xform;
use rustudio_engine::ltypes::{LEnumItem, LRay, LUDim, LUDim2};
use rustudio_engine::runtime::Xfer;
use serde_json::Value;

const MAX_ARGS: usize = 256;
const MAX_ITEMS: usize = 10_000;
const MAX_BYTES: usize = 65_536;
const MAX_DEPTH: usize = 16;

type Result<T> = std::result::Result<T, &'static str>;

/// Convert supported VM values without inventing wire IDs for local objects.
/// Reject a whole tuple when any part cannot be represented faithfully.
fn outbound_value(value: &Xfer, live: &rustudio_live::live::Live, doc: &rustudio_core::doc::Document, depth: usize, budget: &mut usize) -> Result<Value> {
    if depth > MAX_DEPTH || *budget == 0 { return Err("remote value limit"); }
    *budget -= 1;
    use serde_json::json as j;
    Ok(match value {
        Xfer::Nil => Value::Null,
        Xfer::Bool(b) => j!(*b),
        Xfer::Num(n) if n.is_finite() => j!(*n),
        Xfer::Str(bytes) if bytes.len() <= MAX_BYTES => match std::str::from_utf8(bytes) {
            Ok(s) => j!(s),
            Err(_) => j!({"$bytes_hex": bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()}),
        },
        Xfer::Buffer(bytes) if bytes.len() <= MAX_BYTES => j!({"$buffer_hex": bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()}),
        // Roblox marshals instances the server does not know (client-only
        // parts, camera, PlayerGui-local objects) as nil, not a dropped call.
        Xfer::Inst(r) => j!({"$ref": if r.is_none() { None } else {
            replicated_ancestor(*r, live, doc)
        }}),
        Xfer::EnumItem(e) => j!({"$enum":{"type":e.enum_type,"name":e.name,"value":e.value}}),
        Xfer::Ray(r) if r.origin.is_finite() && r.direction.is_finite() => j!({"$ray":[
            {"$vector3":[r.origin.x,r.origin.y,r.origin.z]},
            {"$vector3":[r.direction.x,r.direction.y,r.direction.z]}]}),
        Xfer::V2(v) if v.is_finite() => j!({"$vector2":[v.x,v.y]}),
        Xfer::V3(v) if v.is_finite() => j!({"$vector3":[v.x,v.y,v.z]}),
        // Xform stores columns; the wire encoder expects a row-major matrix.
        Xfer::CF(c) if c.pos.is_finite() && c.rot.x_axis.is_finite()
            && c.rot.y_axis.is_finite() && c.rot.z_axis.is_finite() => {
            let (x, y, z) = (c.rot.x_axis, c.rot.y_axis, c.rot.z_axis);
            j!({"$cframe":{"position":[c.pos.x,c.pos.y,c.pos.z],
                "rotation":[x.x,y.x,z.x,x.y,y.y,z.y,x.z,y.z,z.z]}})
        }
        Xfer::Brick(color) => j!({"$brickcolor": *color as u16}),
        Xfer::C3(v) if v.iter().all(|n| n.is_finite()) => j!({"$color3":v}),
        Xfer::UDim(v) if v.scale.is_finite() => j!({"$udim":[v.scale,v.offset]}),
        Xfer::UDim2(v) if v.x.scale.is_finite() && v.y.scale.is_finite() => j!({"$udim2":[
            {"$udim":[v.x.scale,v.x.offset]}, {"$udim":[v.y.scale,v.y.offset]}]}),
        Xfer::Table(entries) => {
            if entries.len() > *budget { return Err("remote value limit"); }
            if entries.is_empty() { j!({"$remote_array":[]}) }
            else if entries.iter().all(|(k, _)| matches!(k, Xfer::Num(n) if n.is_finite() && n.fract() == 0.0 && *n >= 1.0 && *n <= entries.len() as f64)) {
                let mut values = vec![Value::Null; entries.len()];
                let mut seen = vec![false; entries.len()];
                for (key, item) in entries {
                    let Xfer::Num(n) = key else { unreachable!() };
                    let i = *n as usize - 1;
                    if seen[i] { return Err("duplicate remote array key"); }
                    seen[i] = true;
                    values[i] = outbound_value(item, live, doc, depth + 1, budget)?;
                }
                j!({"$remote_array":values})
            } else {
                let mut keys = HashSet::new();
                let mut values = Vec::with_capacity(entries.len());
                for (key, item) in entries {
                    let Xfer::Str(bytes) = key else { return Err("unsupported remote table key") };
                    let key = std::str::from_utf8(bytes).map_err(|_| "unsupported remote table key")?;
                    if !keys.insert(key) { return Err("duplicate remote table key"); }
                    values.push(j!([key, outbound_value(item, live, doc, depth + 1, budget)?]));
                }
                j!({"$remote_map":values})
            }
        }
        _ => return Err("unsupported remote datatype"),
    })
}

/// A wire reference must identify this exact instance. A client-only child of
/// a replicated object is not the parent, and must marshal as nil (or fail
/// when it is the RemoteEvent/RemoteFunction receiver).
fn replicated_ancestor(
    r: Ref,
    live: &rustudio_live::live::Live,
    _doc: &rustudio_core::doc::Document,
) -> Option<String> {
    live.id_of(r).map(str::to_owned)
}

/// Serialize a DOM `CFrame` to rove's row-major wire JSON (`{"$cframe": ...}`),
/// re-orthonormalizing the rotation matrix so `validate_and_select_cframe`
/// never rejects minor floating-point drift from Luau `CFrame.Angles` chains.
fn cframe_to_wire_json(cf: rbx_dom_weak::types::CFrame) -> Result<Value> {
    let x = Xform::from_cframe(&cf);
    if !x.pos.is_finite()
        || !x.rot.x_axis.is_finite()
        || !x.rot.y_axis.is_finite()
        || !x.rot.z_axis.is_finite()
    {
        return Err("non-finite RightGrip CFrame");
    }
    let q = glam::Quat::from_mat3(&x.rot);
    if !q.is_finite() || q.length_squared() <= 1e-12 {
        return Err("degenerate RightGrip rotation");
    }
    let r = glam::Mat3::from_quat(q.normalize());
    let (rx, ry, rz) = (r.x_axis, r.y_axis, r.z_axis);
    Ok(serde_json::json!({
        "$cframe": {
            "position": [x.pos.x, x.pos.y, x.pos.z],
            "rotation": [rx.x, ry.x, rz.x, rx.y, ry.y, rz.y, rx.z, ry.z, rz.z],
        }
    }))
}

/// Transfer client events and invocations to the session worker in VM order.
/// A call stays yielded until a correlated server reply or an explicit failure.
pub(crate) fn flush_outgoing_events(
    game: &mut crate::game::Game,
    live: &mut rustudio_live::live::Live,
    handover: &rustudio_join::live_world::LiveWorld,
) {
    use rustudio_engine::runtime::{RemoteKind, RightGripProp};
    let (messages, active) = game.with_live_client(|rt| {
        let messages = rt.world_mut().map(|mut w| std::mem::take(&mut w.outbox)).unwrap_or_default();
        (messages, rt.active_invoke_ids())
    }).unwrap_or_default();
    handover.set_active_invokes(active);
    let doc = &game.doc;
    let mut failed_invokes = Vec::new();
    let mut rejected = 0usize;
    for message in messages {
        let mut send = || -> Result<()> {
            // Translate the local Play Solo message into a restricted native
            // prompt action. The private marker itself never goes on the wire.
            if matches!(&message.kind, RemoteKind::Event)
                && rustudio_engine::runtime::domains::gui_input::is_engine_msg(&message.args) {
                use rustudio_join::live_world::PromptAction;
                if doc.class_of(message.inst).as_deref() != Some("ProximityPrompt") || message.args.len() != 2 {
                    return Err("invalid prompt engine message");
                }
                let action = match &message.args[1] {
                    Xfer::Str(s) if s == b"PromptButtonHoldBegan" => PromptAction::HoldBegan,
                    Xfer::Str(s) if s == b"PromptButtonHoldEnded" => PromptAction::HoldEnded,
                    Xfer::Str(s) if s == b"Triggered" => PromptAction::Triggered,
                    Xfer::Str(s) if s == b"TriggerEnded" => PromptAction::TriggerEnded,
                    _ => return Err("unknown prompt action"),
                };
                let prompt = live.id_of(message.inst).ok_or("prompt is not replicated")?;
                return handover.queue_prompt_action(prompt.to_owned(), action);
            }
            if let RemoteKind::ServerEquipTool(tool) = &message.kind {
                let humanoid = live.id_of(message.inst).ok_or("humanoid is not replicated")?;
                let tool = live.id_of(*tool).ok_or("tool is not replicated")?;
                return handover.queue_workspace_tool_equip(humanoid.to_owned(), tool.to_owned());
            }
            if let RemoteKind::ToolSignal(active) = &message.kind {
                let tool = live.id_of(message.inst).ok_or("tool is not replicated")?;
                let action = if *active { "ToolActivated" } else { "ToolDeactivated" };
                return handover.queue_native_interaction(tool.to_owned(), action.to_owned(), Vec::new());
            }
            if let RemoteKind::ToolParent(parent) = &message.kind {
                let tool = live.id_of(message.inst).ok_or("tool is not replicated")?;
                let parent = live.id_of(*parent).ok_or("tool parent is not replicated")?;
                return handover.queue_tool_parent(tool.to_owned(), parent.to_owned());
            }
            if let RemoteKind::RightGripCreate { tool, hand, handle, c0, c1 } = &message.kind {
                let scope = handover.self_peer().ok_or("session scope not available")?;
                let tool = live.id_of(*tool).ok_or("tool is not replicated")?.to_owned();
                let hand = live.id_of(*hand).ok_or("hand is not replicated")?.to_owned();
                let handle = live.id_of(*handle).ok_or("handle is not replicated")?.to_owned();
                let c0 = cframe_to_wire_json(*c0)?;
                let c1 = cframe_to_wire_json(*c1)?;
                let guid = live.register_local_replicated(scope, message.inst)
                    .ok_or("failed to allocate RightGrip GUID")?;
                if let Err(reason) = handover.queue_right_grip_create(guid, tool, hand, handle, c0, c1) {
                    live.unregister_local_replicated(message.inst);
                    return Err(reason);
                }
                return Ok(());
            }
            if let RemoteKind::RightGripProp(prop) = &message.kind {
                let guid = live.id_of(message.inst).ok_or("RightGrip is not registered")?.to_owned();
                let (property, value) = match prop {
                    RightGripProp::C0(cf) => ("C0", cframe_to_wire_json(*cf)?),
                    RightGripProp::C1(cf) => ("C1", cframe_to_wire_json(*cf)?),
                    RightGripProp::Part0(r) => {
                        let v = if r.is_none() {
                            Value::Null
                        } else {
                            let id = live.id_of(*r).ok_or("RightGrip Part0 is not replicated")?;
                            serde_json::json!({"$ref": id})
                        };
                        ("Part0", v)
                    }
                    RightGripProp::Part1(r) => {
                        let v = if r.is_none() {
                            Value::Null
                        } else {
                            let id = live.id_of(*r).ok_or("RightGrip Part1 is not replicated")?;
                            serde_json::json!({"$ref": id})
                        };
                        ("Part1", v)
                    }
                    RightGripProp::Enabled(b) => ("Enabled", serde_json::json!(*b)),
                };
                return handover.queue_right_grip_change(guid, property.to_owned(), value);
            }
            if matches!(&message.kind, RemoteKind::RightGripRemove) {
                if let Some(guid) = live.unregister_local_replicated(message.inst) {
                    return handover.queue_right_grip_remove(guid);
                }
                return Ok(());
            }
            let node = replicated_ancestor(message.inst, live, doc).ok_or("remote receiver is not received")?;
            if message.args.len() > MAX_ARGS { return Err("remote tuple limit"); }
            let mut budget = MAX_ITEMS;
            let arguments = message.args.iter().map(|v| outbound_value(v, live, doc, 0, &mut budget)).collect::<Result<Vec<_>>>()?;
            match &message.kind {
                RemoteKind::Event => {
                    let unreliable = match doc.class_of(message.inst).as_deref() {
                        Some("RemoteEvent") => false,
                        Some("UnreliableRemoteEvent") => true,
                        _ => return Err("remote receiver has wrong class"),
                    };
                    handover.queue_remote_event(rustudio_join::live_world::ServerEvent { node, arguments, unreliable })
                }
                RemoteKind::Invoke(id) => {
                    if doc.class_of(message.inst).as_deref() != Some("RemoteFunction") {
                        return Err("remote receiver has wrong class");
                    }
                    handover.queue_server_call(rustudio_join::live_world::ServerCall { node, request_id: *id, arguments })
                }
                RemoteKind::ClientReply(request_id, ok) => {
                    if doc.class_of(message.inst).as_deref() != Some("RemoteFunction") {
                        return Err("remote receiver has wrong class");
                    }
                    let (values, error) = if *ok {
                        (arguments, None)
                    } else {
                        let text = match arguments.first() {
                            Some(Value::String(s)) => s.clone(),
                            Some(v @ Value::Object(_)) => hex(v).ok()
                                .map(|b| String::from_utf8_lossy(&b).into_owned())
                                .unwrap_or_else(|| "OnClientInvoke failed".into()),
                            _ => "OnClientInvoke failed".into(),
                        };
                        (Vec::new(), Some(text))
                    };
                    handover.queue_client_reply(rustudio_join::live_world::ClientReply {
                        node, request_id: *request_id, ok: *ok, values, error,
                    })
                }
                RemoteKind::Reply(..)
                | RemoteKind::ToolParent(..)
                | RemoteKind::ServerEquipTool(..)
                | RemoteKind::ToolSignal(..)
                | RemoteKind::RightGripCreate { .. }
                | RemoteKind::RightGripProp(..)
                | RemoteKind::RightGripRemove => Err("unexpected local message in remote encoder"),
            }
        };
        if let Err(reason) = send() {
            if rejected < 3 { log::warn!("Live: client remote message refused before send: {reason}"); }
            if let RemoteKind::Invoke(id) = message.kind { failed_invokes.push((id, reason)); }
            else { rejected += 1; }
        }
    }
    if !failed_invokes.is_empty() {
        game.with_live_client(|rt| {
            for (id, reason) in failed_invokes {
                let error = [Xfer::Str(format!("Live InvokeServer failed: {reason}").into_bytes())];
                rt.finish_invoke(id, false, &error, &|_| None);
            }
            rt.dispatch();
        });
    }
    if rejected != 0 {
        static REFUSED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let before = REFUSED.fetch_add(rejected, std::sync::atomic::Ordering::Relaxed);
        let total = before.saturating_add(rejected);
        if before == 0 || total.checked_next_power_of_two() != before.checked_next_power_of_two() {
            log::warn!("Live: {total} client remote event(s) refused before send");
        }
    }
}

/// Enqueue locally played tracks only for this session's current, owned
/// character. The worker independently revalidates the received hierarchy and
/// event signature; enqueue/write are not evidence of server acceptance.
pub(crate) fn flush_character_animations(
    game: &mut crate::game::Game,
    live: &rustudio_live::live::Live,
    handover: &rustudio_join::live_world::LiveWorld,
    sent: &mut rustudio_engine::anim_replicate::OwnerSent,
) {
    if handover.character_pose().is_none() || game.play_owned_root().is_none() { return; }
    let Some(model) = game.play.as_ref().and_then(|p| p.character.as_ref()).map(|c| c.model) else { return };
    let animators: std::collections::HashSet<_> = game.doc.dom.descendants_of(model)
        .filter(|i| i.class.as_str() == "Animator" && game.doc.replicated_peer.contains_key(&i.referent())
            && live.id_of(i.referent()).is_some())
        .map(|i| i.referent()).collect();
    let mut next = sent.clone();
    let updates = game.with_live_client(|rt| rustudio_engine::anim_replicate::owner_updates(&rt.lua, &animators, &mut next))
        .unwrap_or_default();
    if updates.is_empty() { *sent = next; return; }
    let batch: Vec<_> = updates.into_iter().filter_map(|(animator, u)| {
        // An old character may have been removed between frames. Never send a
        // stale stop to it, or let its missing mapping block the new character.
        if !animators.contains(&animator) { return None; }
        Some(rustudio_join::live_world::CharacterAnimation {
            animator: live.id_of(animator)?.to_owned(), id: u.id, playing: u.playing, fade: u.fade,
            weight: u.weight, speed: u.speed, time: u.time, priority: u.priority, looped: u.looped, mask: u.mask,
        })
    }).collect();
    if batch.is_empty() { *sent = next; return; }
    if let Err(reason) = handover.queue_character_animations(batch) {
        log::warn!("Live: character animations not queued: {reason}");
    } else { *sent = next; }
}

/// Unblock live calls if the session ended or its world stream lost ordering.
pub(crate) fn fail_active_invokes(game: &mut crate::game::Game, reason: &'static str) {
    game.with_live_client(|rt| {
        let error = [Xfer::Str(reason.as_bytes().to_vec())];
        for id in rt.active_invoke_ids() { rt.finish_invoke(id, false, &error, &|_| None); }
        rt.dispatch();
    });
}

/// Finish one replication action, including runtime notifications, before the
/// editor can yield. Reuse the change buffer, but never carry changes across
/// actions or frames on this path.
#[allow(dead_code)]
pub(crate) fn apply_replication_action(
    game: &mut crate::game::Game,
    live: &mut rustudio_live::live::Live,
    converter: &mut rustudio_live::snapshot::ValueConverter,
    pending: &mut Pending,
    changes: &mut Vec<rustudio_live::live::LiveChange>,
    action: &Value,
) -> usize {
    let written = apply_ordered(game, live, converter, pending, changes, std::slice::from_ref(action));
    if !changes.is_empty() && game.play.is_some() {
        crate::live_bridge::replay(game, changes);
    }
    changes.clear();
    written
}

/// A server-side effect request replicated as its schema event:
/// `ParticleEmitter:Emit(n)` arrives as `OnEmitRequested` with the count as
/// the event's numeric argument, `:Clear()` as its sibling name. Only a real
/// emitter matches: another class's same-named event is not ours.
///
/// The wire names are the engine's own (RCCService 2020,
/// `Client/App/v8datamodel`): `CustomParticleEmitter::requestBurst` fires
/// its local signal and then `RemoteEventDesc::replicateEvent(...,
/// OnlyTarget)` for the `"OnEmitRequested"` descriptor, `requestClear` the
/// same for `"OnClearRequested"`; `Trail::requestClear` replicates
/// `"OnClearRequested"` too (a Trail has no burst). `Emit`'s bound function
/// and `Clear`'s are the script-callable halves of those two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FxReq {
    Emit(u32),
    Clear,
}

/// Why a received effect event did not become a request. Named, because the
/// three have different causes and one bounded log line should say which:
/// a silently refused burst is indistinguishable from one that never
/// arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FxRefusal {
    /// The event's `id` names no instance this client has: the server
    /// emitted on something that never replicated here, or whose create is
    /// still ahead of the event.
    Unresolved,
    /// The instance exists but is not a class that fires this event.
    NotAnEmitter,
    /// An event name rustudio does not model.
    UnknownEvent,
}

impl FxRefusal {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            FxRefusal::Unresolved => "id unresolved",
            FxRefusal::NotAnEmitter => "not an emitter",
            FxRefusal::UnknownEvent => "event name not modelled",
        }
    }
}

/// `Emit(n)`'s count. The engine's default is 16 (`ParticleEmitter:Emit`'s
/// `numParticles` in api-dump.json, and `Emit()` in Studio bursts 16), so a
/// missing or unreadable argument is 16: it used to read as one particle,
/// which is invisible — a received burst then looked exactly like a burst
/// that never crossed the wire.
fn fx_count(action: &Value) -> u32 {
    let n = action
        .get("arguments")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().find_map(fx_number))
        .unwrap_or(16.0);
    n.clamp(0.0, 100_000.0) as u32
}

/// A number as rove's decoder writes one, or boxed by a schema that carries
/// its scalar type (`$number` / `$int` / `value`). Both shapes appear in the
/// action stream; reading one and defaulting on the other turned a real
/// count into `Emit()`'s.
fn fx_number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.get("$number").and_then(Value::as_f64))
        .or_else(|| v.get("$int").and_then(Value::as_f64))
        .or_else(|| v.get("value").and_then(Value::as_f64))
}

// (The file's `Result<T>` alias above fixes the error type to `&'static str`,
// so a function with an error type of its own spells out the std one.)
pub(crate) fn server_fx_request(
    action: &Value,
    live: &rustudio_live::live::Live,
    doc: &rustudio_core::doc::Document,
) -> std::result::Result<(Ref, FxReq), FxRefusal> {
    let name = action.get("name").and_then(Value::as_str).ok_or(FxRefusal::UnknownEvent)?;
    let emit = match name {
        "OnEmitRequested" | "Emit" => true,
        "OnClearRequested" | "Clear" => false,
        _ => return Err(FxRefusal::UnknownEvent),
    };
    let id = action.get("id").and_then(Value::as_str).ok_or(FxRefusal::Unresolved)?;
    let r = live.referent(id).filter(|r| doc.exists(*r)).ok_or(FxRefusal::Unresolved)?;
    let class = doc.class_of(r).unwrap_or_default();
    // `Trail:Clear()` is the other replicated effect event; `Trail` has no
    // Emit (api-dump.json: Trail declares `Clear` only).
    let ours = if emit {
        class == "ParticleEmitter"
    } else {
        class == "ParticleEmitter" || class == "Trail"
    };
    if !ours {
        return Err(FxRefusal::NotAnEmitter);
    }
    Ok((r, if emit { FxReq::Emit(fx_count(action)) } else { FxReq::Clear }))
}

/// Apply each interval through a remote event before dispatching it. `changes`
/// also carries unsignalled changes from earlier batches in the same frame;
/// the caller replays any remaining changes after the final batch.
pub(crate) fn apply_ordered(
    game: &mut crate::game::Game,
    live: &mut rustudio_live::live::Live,
    converter: &mut rustudio_live::snapshot::ValueConverter,
    pending: &mut Pending,
    changes: &mut Vec<rustudio_live::live::LiveChange>,
    actions: &[Value],
) -> usize {
    let _scope = rustudio_core::bench::scope("live_apply_ordered");
    // Only a running client can replay removal callbacks and collect detached
    // subtrees. Before handover the join document still uses eager removal.
    live.retain_removed_for_runtime(game.play.as_ref().is_some_and(|s| {
        s.mode == rustudio_engine::runtime::RunMode::Client
    }));
    let mut written = 0;
    let mut start = 0;
    // Splits below replay their changes at their exact wire position (the
    // signals queue in order), but the animator sync + Luau dispatch that
    // replay ends with are deferred to one flush per chunk: during a join
    // backlog a chunk splits dozens of times, and dispatching the whole
    // thread queue at every split turns catch-up into a multi-second
    // frame. Handler execution order is unchanged (fire order is queue
    // order); only the doc state a handler reads shifts from mid-chunk to
    // chunk end, which the prefix applies already approximated.
    let mut deferred_slots: Vec<(Ref, usize)> = Vec::new();
    let mut deferred = false;
    let is_playing = game.play.is_some();
    for (index, action) in actions.iter().enumerate() {
        let kind = action.get("kind").and_then(Value::as_str);
        let is_event = kind == Some("event");
        let name = if is_event {
            action.get("name").and_then(Value::as_str)
        } else {
            None
        };
        let event = is_event && name == Some("OnClientEvent");
        let client_invoke = is_event && name == Some("RemoteOnInvokeClient");
        let animation = is_event && matches!(name, Some("OnCombinedUpdate" | "OnCombinedUpdate2"));
        let sound_event = is_event
            && matches!(name, Some("PlayingUpdatedFromServer" | "TimePositionUpdatedFromServer" | "playbackActionSync"));
        let tool_event = is_event && matches!(name, Some("Activated" | "Deactivated"));
        // A server's ParticleEmitter:Emit / :Clear replicate as their own
        // schema events (the wire name seen for Emit is OnEmitRequested;
        // 1,024+ arrived at one emote and were dropped as uninterpreted).
        // The viewport's effects queue plays them on the client copy.
        let emit_event = is_event
            && matches!(name, Some("OnEmitRequested" | "OnClearRequested" | "Emit" | "Clear"));
        let invoke_result = kind == Some("live_invoke_result");
        // Schema events other than remote invocations (Player appearance,
        // Part ownership, chat/safety config, ...): forward to the signal of
        // the same name on the instance instead of dropping them — scripts
        // waiting on Player.CharacterAppearanceLoaded otherwise stall.
        let schema_event = is_event && matches!(name, Some(
            "NetworkOwnerChanged" | "ServerApplyDescription" | "ServerUpdatedHead"
            | "PlayerCharacterLoaded" | "CharacterAppearanceLoaded"
            | "DeviceTrustLevelReplicated"
            | "ServerToClientPresetChatConfigChangedSignal"
            | "ServerToClientPresetChatUserAccessChangedSignal"
            | "ReconcileCommunicationAccessCompleted" | "OnClientFeatures"
            | "FSTriggeredSignal"));
        // RemoteFunction replies: the worker correlates these into
        // `live_invoke_result` actions (session.rs observe_rpc_record), so
        // the original event action here is already handled — never warn.
        let invoke_reply = is_event
            && matches!(name, Some("RemoteOnInvokeSuccess" | "RemoteOnInvokeError"));
        // During play, dispatch each received attribute at its position, before
        // later writes can overwrite the value observed by its signal handler.
        let attribute = is_playing && (kind == Some("attribute")
            || (kind == Some("set") && action.get("attribute_snapshot").is_some()));
        // Sound state transitions must reach the runtime in wire order, even
        // if a later write in this batch changes Playing or the asset again.
        let sound_state = is_playing && kind == Some("set")
            && action.get("fields").is_some_and(|fields| fields.get("Playing").is_some() || fields.get("SoundId").is_some());
        // ValueBase.Changed carries the value, and handlers may also read it.
        // Flush each received Value before the next action overwrites it. Do
        // not require a resolved class here: the ValueBase may be created in
        // the unprocessed prefix of this same batch.
        let value_state = is_playing && kind == Some("set")
            && action.get("fields").is_some_and(|fields| fields.get("Value").is_some());
        // Player.Character / Humanoid.RigType / Humanoid.HipHeight changes
        // trigger CharacterAdded and character rig rebuilds; keep them ordered
        // at their exact point in the batch during play.
        let character_state = is_playing && kind == Some("set")
            && action.get("fields").is_some_and(|fields| {
                fields.get("Character").is_some()
                    || fields.get("RigType").is_some()
                    || fields.get("HipHeight").is_some()
            });
        // Instance events this client does not interpret: a server-side
        // particle emit or an animation signal would land here as some other
        // schema event name. Bounded (first 16, then powers of two) so a
        // busy schema cannot flood the log; the name is a protocol event
        // name, not game data.
        if is_event && !event && !client_invoke && !animation && !sound_event && !tool_event && !emit_event && !schema_event && !invoke_reply {
            static SKIPPED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = SKIPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if n <= 16 || n.is_power_of_two() {
                let class = action.get("id").and_then(Value::as_str)
                    .and_then(|id| live.referent(id))
                    .and_then(|r| game.doc.class_of(r))
                    .map(|c| c.as_str().to_owned())
                    .unwrap_or_else(|| "unresolved".to_owned());
                log::warn!("join: event action not interpreted class={class} name={} ({n} so far)",
                    name.unwrap_or("?"));
            }
        }
        if !event && !client_invoke && !animation && !sound_event && !tool_event && !emit_event && !schema_event && !invoke_result && !attribute && !sound_state && !value_state && !character_state { continue; }
        if attribute || sound_state || value_state || character_state {
            if start < index {
                let stats = live.apply(&mut game.doc, &actions[start..index], converter);
                written += stats.created + stats.properties + stats.removed;
                changes.extend_from_slice(&stats.changes);
            }
            if !changes.is_empty() {
                if let Some(slots) = crate::live_bridge::replay_queued(game, changes) {
                    deferred_slots.extend(slots);
                    deferred = true;
                }
            }
            changes.clear();
            start = index;
        }
        // Synthetic invoke results are not world actions. Apply and replay all
        // preceding changes before resuming the waiting coroutine.
        let end = if invoke_result { index } else { index + 1 };
        let stats = live.apply(&mut game.doc, &actions[start..end], converter);
        written += stats.created + stats.properties + stats.removed;
        changes.extend_from_slice(&stats.changes);
        if !changes.is_empty() && game.play.is_some() {
            if let Some(slots) = crate::live_bridge::replay_queued(game, changes) {
                deferred_slots.extend(slots);
                deferred = true;
            }
        }
        changes.clear();
        if event {
            match Event::read(action, live, &game.doc) {
                // Event::read validated that the original tuple exists. Keep
                // it borrowed until send knows whether a startup queue size
                // is needed; immediate delivery never serializes it again.
                Ok(event) => { pending.send(game, event, &action["arguments"]); deferred = true; }
                Err(reason) => pending.refuse(reason),
            }
        } else if client_invoke {
            match ClientInvoke::read(action, live, &game.doc) {
                Ok(invoke) => { pending.send_client_invoke(game, invoke, &action["arguments"]); deferred = true; }
                Err(reason) => pending.refuse(reason),
            }
        } else if animation {
            match AnimationEvent::read(action, live, &game.doc) {
                Ok(event) => { pending.send_animation(game, event); deferred = true; }
                Err(reason) => pending.refuse(reason),
            }
        } else if sound_event {
            match SoundEvent::read(action, live, &game.doc) {
                Ok(event) => { pending.send_sound(game, event); deferred = true; }
                Err(reason) => pending.refuse(reason),
            }
        } else if tool_event {
            // Other classes also use Activated. Only forward a received Tool
            // with the exact zero-argument Tool event signature.
            if let Some(event) = ToolEvent::read(action, live, &game.doc) {
                pending.send_tool(game, event);
                deferred = true;
            }
        } else if emit_event {
            rustudio_core::bench::add("fx_emit_seen", 1.0, 1);
            match server_fx_request(action, live, &game.doc) {
                Ok((r, req)) => {
                    rustudio_core::bench::add("fx_emit_applied", 1.0, 1);
                    match req {
                        FxReq::Emit(n) => rustudio_render::effects::emit(game.doc.id, r, n),
                        FxReq::Clear => rustudio_render::effects::clear(game.doc.id, r),
                    }
                }
                Err(why) => {
                    rustudio_core::bench::add("fx_emit_dropped", 1.0, 1);
                    rustudio_core::bench::add(
                        match why {
                            FxRefusal::Unresolved => "fx_emit_unresolved",
                            FxRefusal::NotAnEmitter => "fx_emit_not_emitter",
                            FxRefusal::UnknownEvent => "fx_emit_unknown_name",
                        },
                        1.0,
                        1,
                    );
                    static FX_DROPPED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                    let n = FX_DROPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if n <= 16 || n.is_power_of_two() {
                        // (`class_of` is a `Ustr`; the log line takes a string.)
                        let class = action.get("id").and_then(Value::as_str)
                            .and_then(|id| live.referent(id))
                            .and_then(|r| game.doc.class_of(r))
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "unresolved".to_owned());
                        log::warn!(
                            "join: fx emit not applied name={} class={class} reason={} ({n} so far)",
                            name.unwrap_or("?"), why.as_str()
                        );
                    }
                }
            }
        } else if schema_event {
            match SchemaEvent::read(action, live, &game.doc) {
                Ok(event) => { pending.send_schema_event(game, event); deferred = true; }
                Err(reason) => pending.refuse(reason),
            }
        } else if invoke_result {
            // The resumed coroutine must see earlier handlers run first,
            // as the per-slice dispatch did before deferral.
            if deferred {
                crate::live_bridge::flush_live(game, std::mem::take(&mut deferred_slots));
                deferred = false;
            }
            finish_live_invoke(game, live, action);
        }
        start = index + 1;
    }
    if deferred {
        crate::live_bridge::flush_live(game, std::mem::take(&mut deferred_slots));
    }
    let stats = live.apply(&mut game.doc, &actions[start..], converter);
    written += stats.created + stats.properties + stats.removed;
    changes.extend_from_slice(&stats.changes);
    written
}

/// Finish only a VM token the worker correlated to the active session. A bad
/// tuple fails the call instead of shifting arguments or leaving it suspended.
fn finish_live_invoke(game: &mut crate::game::Game, live: &rustudio_live::live::Live, action: &Value) {
    let Some(id) = action.get("request_id").and_then(Value::as_u64).filter(|id| *id != 0) else { return };
    let result = if action.get("ok").and_then(Value::as_bool) == Some(true) {
        action.get("values").and_then(Value::as_array)
            .ok_or("invalid remote result")
            .and_then(|values| arguments(&serde_json::json!([values]), &|id| live.referent(id).filter(|r| game.doc.exists(*r))))
    } else {
        Err(action.get("error").and_then(Value::as_str).unwrap_or("remote invocation failed"))
    };
    let (ok, values) = match result {
        Ok(values) => (true, values),
        Err(error) => (false, vec![Xfer::Str(error.as_bytes().iter().copied().take(4096).collect())]),
    };
    game.with_live_client(|rt| {
        rt.finish_invoke(id, ok, &values, &|r| rt.has(r).then_some(r));
        rt.dispatch();
    });
}

pub(crate) struct Event {
    remote: Ref,
    args: Vec<Xfer>,
    size: usize,
    reliable: bool,
}

impl Event {
    /// Resolve refs at the point in the ordered stream where the event arrived.
    pub(crate) fn read(action: &Value, live: &rustudio_live::live::Live, doc: &rustudio_core::doc::Document) -> Result<Self> {
        let id = action.get("id").and_then(Value::as_str).ok_or("missing remote id")?;
        let remote = live.referent(id).filter(|r| doc.exists(*r)).ok_or("remote not present")?;
        let class = doc.dom.get_by_ref(remote).ok_or("remote not present")?.class;
        let reliable = match class.as_str() {
            "RemoteEvent" => true,
            "UnreliableRemoteEvent" => false,
            _ => return Err("remote target has wrong class"),
        };
        let tuple = action.get("arguments").ok_or("missing remote arguments")?;
        let args = arguments(tuple, &|id| live.referent(id).filter(|r| doc.exists(*r)))?;
        // Only a reliable event actually queued before a runtime exists needs
        // the serialized size; the tuple is already bounded by `arguments`.
        Ok(Self { remote, args, size: 0, reliable })
    }

    fn deliver(&self, rt: &rustudio_engine::runtime::Runtime) {
        if !rt.has(self.remote) {
            static MISSING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = MISSING.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if n <= 3 || n.is_power_of_two() {
                log::warn!("Live remote runtime: {n} event(s) not delivered because the receiver was absent from the runtime");
            }
            return;
        }
        rt.deliver_event(self.remote, "OnClientEvent", None, &self.args,
            &|r| rt.has(r).then_some(r));
        // No dispatch here: the caller owns it (apply_ordered flushes once
        // per chunk; Pending::flush once per drain), so a chunk carrying
        // many events does not dispatch the thread queue per event.
    }
}

/// Server `RemoteFunction:InvokeClient` (`RemoteOnInvokeClient`). Its wire
/// arguments are `[request_id, [arg0, ...]]`, unlike `OnClientEvent`'s
/// one-argument ValueArray tuple.
struct ClientInvoke {
    remote: Ref,
    request_id: i32,
    args: Vec<Xfer>,
    size: usize,
}

impl ClientInvoke {
    fn read(action: &Value, live: &rustudio_live::live::Live, doc: &rustudio_core::doc::Document) -> Result<Self> {
        let id = action.get("id").and_then(Value::as_str).ok_or("missing remote id")?;
        let remote = live.referent(id).filter(|r| doc.exists(*r)).ok_or("remote not present")?;
        if doc.class_of(remote).as_deref() != Some("RemoteFunction") {
            return Err("remote target is not a RemoteFunction");
        }
        let outer = action.get("arguments").and_then(Value::as_array)
            .filter(|a| a.len() == 2).ok_or("invalid remote callback request")?;
        let request_id = outer[0].as_i64().and_then(|v| i32::try_from(v).ok())
            .ok_or("invalid remote callback request id")?;
        let tuple = outer[1].as_array().ok_or("invalid remote callback arguments")?;
        if tuple.len() > MAX_ARGS { return Err("too many remote arguments"); }
        check_budget(&outer[1])?;
        let args = tuple.iter().map(|v| {
            convert(v, &|id| live.referent(id).filter(|r| doc.exists(*r)), 0)
        }).collect::<Result<Vec<_>>>()?;
        Ok(Self { remote, request_id, args, size: 0 })
    }

    fn deliver(&self, rt: &rustudio_engine::runtime::Runtime) {
        if !rt.has(self.remote) { return; }
        rt.serve_live_client_invoke(self.remote, self.request_id, &self.args,
            &|r| rt.has(r).then_some(r));
    }
}

/// One received server schema event (Player/Humanoid/Part/chat-service
/// signals), forwarded to the signal of the same name on its instance.
/// `ServerApplyDescription` additionally completes as
/// `Humanoid.ApplyDescriptionFinished`, which is the signal scripts wait on.
struct SchemaEvent {
    target: Ref,
    name: String,
    args: Vec<Xfer>,
}

impl SchemaEvent {
    fn read(action: &Value, live: &rustudio_live::live::Live, doc: &rustudio_core::doc::Document) -> Result<Self> {
        let id = action.get("id").and_then(Value::as_str).ok_or("missing event id")?;
        let target = live.referent(id).filter(|r| doc.exists(*r)).ok_or("event target not present")?;
        let name = action.get("name").and_then(Value::as_str).ok_or("missing event name")?.to_owned();
        let args = match action.get("arguments") {
            Some(tuple) => arguments(tuple, &|id| live.referent(id).filter(|r| doc.exists(*r)))?,
            None => Vec::new(),
        };
        Ok(Self { target, name, args })
    }

    fn deliver(&self, rt: &rustudio_engine::runtime::Runtime) {
        if !rt.has(self.target) { return; }
        rt.deliver_event(self.target, &self.name, None, &self.args, &|r| rt.has(r).then_some(r));
        if self.name == "ServerApplyDescription" {
            rt.deliver_event(self.target, "ApplyDescriptionFinished", None, &[], &|r| rt.has(r).then_some(r));
        }
    }
}

/// One received Animator event, validated before it enters the VM.
struct AnimationEvent {
    animator: Ref,
    update: rustudio_engine::anim_replicate::CombinedUpdate,
}

impl AnimationEvent {
    fn read(action: &Value, live: &rustudio_live::live::Live, doc: &rustudio_core::doc::Document) -> Result<Self> {
        let id = action.get("id").and_then(Value::as_str).ok_or("missing animator id")?;
        let animator = live.referent(id).filter(|r| doc.exists(*r) && doc.replicated_peer.contains_key(r))
            .ok_or("animator not received")?;
        if !doc.class_of(animator).is_some_and(|c| c == "Animator") { return Err("animation target is not an Animator"); }
        let name = action.get("name").and_then(Value::as_str).ok_or("missing animation event name")?;
        let args = action.get("arguments").and_then(Value::as_array).ok_or("invalid animation arguments")?;
        let legacy = name == "OnCombinedUpdate2";
        if args.len() != if legacy { 8 } else { 9 } { return Err("invalid animation argument count"); }
        let id = args[0].as_str().filter(|s| !s.is_empty() && s.len() <= 1024).ok_or("invalid animation content")?;
        let number = |i: usize| -> Result<f32> {
            let n = args[i].as_f64().ok_or("invalid animation number")? as f32;
            if n.is_finite() { Ok(n) } else { Err("invalid animation number") }
        };
        let priority = args[6].as_u64().and_then(|v| u32::try_from(v).ok()).ok_or("invalid animation priority")?;
        let mask = args[if legacy { 7 } else { 8 }].as_i64().filter(|v| *v >= 0).ok_or("invalid animation mask")?;
        Ok(Self { animator, update: rustudio_engine::anim_replicate::CombinedUpdate {
            id: id.to_owned(), playing: args[1].as_bool().ok_or("invalid animation playing state")?,
            fade: number(2)?, weight: number(3)?, speed: number(4)?, time: number(5)?, priority,
            looped: if legacy { false } else { args[7].as_bool().ok_or("invalid animation looping state")? },
            mask: if legacy { mask & !rustudio_engine::anim_replicate::mask::LOOPED } else { mask },
        } })
    }
    fn deliver(&self, rt: &rustudio_engine::runtime::Runtime) {
        if !rt.has(self.animator) { return; }
        rustudio_engine::anim_replicate::queue_live_combined(&rt.lua, self.animator, self.update.clone());
    }
    fn size(&self) -> usize { self.update.id.len() + 64 }
}

/// The hidden Sound sync events. `PlayingUpdatedFromServer` is a boolean
/// property update, not Sound:Play(): a true update resumes a paused sound;
/// a false update preserves its position. `TimePositionUpdatedFromServer`
/// carries the sender's playback position in seconds — an event, not a
/// property write, but stored like one so reads and the next Play agree,
/// and a playing or paused sound seeks there at once (the position a late
/// asset has to start from, instead of 0).
enum SoundEvent {
    Playing { sound: Ref, playing: bool },
    Time { sound: Ref, time: f64 },
    Action { sound: Ref, action: i64 },
}
impl SoundEvent {
    fn read(action: &Value, live: &rustudio_live::live::Live, doc: &rustudio_core::doc::Document) -> Result<Self> {
        let id = action.get("id").and_then(Value::as_str).ok_or("missing sound id")?;
        let sound = live.referent(id).filter(|r| doc.exists(*r) && doc.replicated_peer.contains_key(r))
            .ok_or("sound not received")?;
        if !doc.class_of(sound).is_some_and(|c| c == "Sound") { return Err("sound target has wrong class"); }
        let name = action.get("name").and_then(Value::as_str).ok_or("missing sound event name")?;
        let args = action.get("arguments").and_then(Value::as_array).ok_or("invalid sound arguments")?;
        match name {
            "PlayingUpdatedFromServer" => {
                if args.len() != 1 { return Err("invalid sound argument count"); }
                let playing = args[0].as_bool().ok_or("invalid sound playing state")?;
                Ok(Self::Playing { sound, playing })
            }
            "TimePositionUpdatedFromServer" => {
                // The first number is the position in seconds; any second
                // value (a server clock or a length) is not a seek.
                let time = args.first().and_then(Value::as_f64).ok_or("invalid sound time position")?;
                if !time.is_finite() || time < 0.0 { return Err("invalid sound time position"); }
                Ok(Self::Time { sound, time })
            }
            "playbackActionSync" => {
                if args.len() != 1 { return Err("invalid sound action argument count"); }
                let act = args[0].as_i64().ok_or("invalid sound playback action")?;
                Ok(Self::Action { sound, action: act })
            }
            _ => Err("unknown sound sync event"),
        }
    }
    fn deliver(&self, rt: &rustudio_engine::runtime::Runtime) {
        match *self {
            Self::Playing { sound, playing } => {
                if rt.has(sound) {
                    rt.notify_live_sound_playing(sound, playing);
                }
            }
            Self::Time { sound, time } => {
                if rt.has(sound) {
                    rt.notify_live_sound_time(sound, time);
                }
            }
            Self::Action { sound, action } => {
                if rt.has(sound) {
                    rt.notify_live_sound_action(sound, action);
                }
            }
        }
    }
}

/// Native server-to-client Tool signal. Never re-queues an outbound event.
struct ToolEvent { tool: Ref, active: bool }
impl ToolEvent {
    fn read(action: &Value, live: &rustudio_live::live::Live, doc: &rustudio_core::doc::Document) -> Option<Self> {
        let id = action.get("id")?.as_str()?;
        let tool = live.referent(id).filter(|r| doc.exists(*r) && doc.replicated_peer.contains_key(r))?;
        if doc.class_of(tool).as_deref() != Some("Tool") || !action.get("arguments")?.as_array()?.is_empty() { return None; }
        let active = match action.get("name")?.as_str()? { "Activated" => true, "Deactivated" => false, _ => return None };
        Some(Self { tool, active })
    }
    fn deliver(&self, rt: &rustudio_engine::runtime::Runtime) {
        if rt.has(self.tool) {
            rt.fire(self.tool, if self.active { "Activated" } else { "Deactivated" }, vec![]);
        }
    }
}

enum BufferedEvent { Remote(Event), ClientInvoke(ClientInvoke), Animation(AnimationEvent), Sound(SoundEvent), Tool(ToolEvent), Schema(SchemaEvent) }
impl BufferedEvent {
    fn size(&self) -> usize { match self { Self::Remote(e) => e.size, Self::ClientInvoke(e) => e.size, Self::Animation(e) => e.size(), Self::Sound(_) | Self::Tool(_) | Self::Schema(_) => 32 } }
    fn deliver(&self, rt: &rustudio_engine::runtime::Runtime) {
        match self {
            Self::Remote(e) => e.deliver(rt),
            Self::ClientInvoke(e) => e.deliver(rt),
            Self::Animation(e) => e.deliver(rt),
            Self::Sound(e) => e.deliver(rt),
            Self::Tool(e) => e.deliver(rt),
            Self::Schema(e) => e.deliver(rt),
        }
    }
}

// Large games can emit hundreds of reliable events before the runtime exists.
// Keep a hard byte budget and a count bound, but do not discard small startup
// events merely because a busy join exceeds the old global 256-row limit.
const STARTUP_EVENT_LIMIT: usize = 2048;
const STARTUP_EVENT_BYTES: usize = 4 * 1024 * 1024;

/// Startup buffer until the client's runtime exists. Reliable events are
/// bounded globally; unreliable events are deliberately dropped before Play.
#[derive(Default)]
pub(crate) struct Pending {
    queue: VecDeque<BufferedEvent>,
    bytes: usize,
    dropped: usize,
    refused: usize,
}

impl Pending {
    pub(crate) fn refuse(&mut self, reason: &str) {
        self.refused += 1;
        if self.refused <= 3 { log::warn!("join: remote event refused ({reason}); {} refused", self.refused); }
    }

    // Only `send` may enqueue production events, after assigning their size.
    fn push(&mut self, event: Event) {
        if event.reliable { self.push_buffered(BufferedEvent::Remote(event)); }
    }

    fn push_buffered(&mut self, event: BufferedEvent) {
        let size = event.size();
        if self.queue.len() >= STARTUP_EVENT_LIMIT || self.bytes.saturating_add(size) > STARTUP_EVENT_BYTES {
            self.dropped += 1;
            if self.dropped <= 3 { log::warn!("join: reliable event startup queue full ({} dropped)", self.dropped); }
            return;
        }
        self.bytes += size;
        self.queue.push_back(event);
    }

    fn send_animation(&mut self, game: &mut crate::game::Game, event: AnimationEvent) {
        if game.with_live_client(|rt| {
            while let Some(queued) = self.queue.pop_front() {
                self.bytes -= queued.size();
                queued.deliver(rt);
            }
            event.deliver(rt);
        }).is_none() {
            self.push_buffered(BufferedEvent::Animation(event));
        }
    }

    fn send_tool(&mut self, game: &mut crate::game::Game, event: ToolEvent) {
        if game.with_live_client(|rt| {
            while let Some(queued) = self.queue.pop_front() {
                self.bytes -= queued.size();
                queued.deliver(rt);
            }
            event.deliver(rt);
        }).is_none() {
            self.push_buffered(BufferedEvent::Tool(event));
        }
    }

    fn send_sound(&mut self, game: &mut crate::game::Game, event: SoundEvent) {
        if game.with_live_client(|rt| {
            while let Some(queued) = self.queue.pop_front() {
                self.bytes -= queued.size();
                queued.deliver(rt);
            }
            event.deliver(rt);
        }).is_none() {
            self.push_buffered(BufferedEvent::Sound(event));
        }
    }

    fn send_schema_event(&mut self, game: &mut crate::game::Game, event: SchemaEvent) {
        if game.with_live_client(|rt| {
            while let Some(queued) = self.queue.pop_front() {
                self.bytes -= queued.size();
                queued.deliver(rt);
            }
            event.deliver(rt);
        }).is_none() {
            self.push_buffered(BufferedEvent::Schema(event));
        }
    }

    /// Dispatch in receipt order; if there is no live runtime, retain the
    /// queue intact rather than dropping it during handover.
    pub(crate) fn flush(&mut self, game: &mut crate::game::Game) {
        if self.queue.is_empty() { return; }
        game.with_live_client(|rt| {
            while let Some(event) = self.queue.pop_front() {
                self.bytes -= event.size();
                event.deliver(rt);
            }
            // One dispatch for the whole drained queue (deliveries queue
            // their invocations; see Event::deliver).
            rt.dispatch();
        });
    }

    pub(crate) fn send(&mut self, game: &mut crate::game::Game, mut event: Event, tuple: &Value) {
        if game.with_live_client(|rt| {
            while let Some(queued) = self.queue.pop_front() {
                self.bytes -= queued.size();
                queued.deliver(rt);
            }
            event.deliver(rt);
        }).is_none() && event.reliable {
            // Exact same byte accounting and cap as before, but only on the
            // fallback path where the event actually enters the startup queue.
            event.size = tuple.to_string().len();
            self.push(event);
        }
    }

    pub(crate) fn send_client_invoke(&mut self, game: &mut crate::game::Game, mut invoke: ClientInvoke, tuple: &Value) {
        if game.with_live_client(|rt| {
            while let Some(queued) = self.queue.pop_front() {
                self.bytes -= queued.size();
                queued.deliver(rt);
            }
            invoke.deliver(rt);
        }).is_none() {
            invoke.size = tuple.to_string().len();
            self.push_buffered(BufferedEvent::ClientInvoke(invoke));
        }
    }
}

/// Read an incoming remote's argument list. `replication.rs` unwraps
/// `OnClientEvent`'s sole Tuple (type 29) parameter into the argument list
/// itself (`[arg0, ...]`), so an array *inside* it (always a `$remote_array`
/// object after normalization) remains one Lua table. The older `[[arg0, ...]]`
/// wrapper is accepted too; a bare JSON array is never a single normalized
/// table argument, so unwrapping `[ [...] ]` cannot shift arguments.
pub(crate) fn arguments(value: &Value, resolve: &dyn Fn(&str) -> Option<Ref>) -> Result<Vec<Xfer>> {
    let outer = value.as_array().ok_or("invalid remote tuple")?;
    let tuple = if outer.len() == 1 { outer[0].as_array().unwrap_or(outer) } else { outer };
    if tuple.len() > MAX_ARGS { return Err("too many remote arguments"); }
    check_budget(value)?;
    tuple.iter().map(|v| convert(v, resolve, 0)).collect()
}

fn check_budget(value: &Value) -> Result<()> {
    let mut stack = vec![(value, 0usize)];
    let (mut items, mut bytes) = (0usize, 0usize);
    while let Some((v, depth)) = stack.pop() {
        items += 1;
        if items > MAX_ITEMS || depth > MAX_DEPTH * 3 + 4 { return Err("remote nesting or item limit exceeded"); }
        match v {
            Value::String(s) => bytes = bytes.saturating_add(s.len()),
            Value::Array(a) => stack.extend(a.iter().map(|v| (v, depth + 1))),
            Value::Object(o) => {
                bytes = bytes.saturating_add(o.keys().map(String::len).sum::<usize>());
                stack.extend(o.values().map(|v| (v, depth + 1)));
            }
            _ => bytes = bytes.saturating_add(8),
        }
        if bytes > MAX_BYTES * 2 { return Err("remote byte limit exceeded"); }
    }
    Ok(())
}

fn hex(value: &Value) -> Result<Vec<u8>> {
    let s = value.as_str().ok_or("invalid remote bytes")?;
    if s.len() % 2 != 0 || s.len() > MAX_BYTES * 2 { return Err("invalid remote bytes"); }
    s.as_bytes().chunks_exact(2).map(|c| {
        let digit = |b: u8| match b {
            b'0'..=b'9' => Some(b - b'0'), b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10), _ => None,
        };
        Ok((digit(c[0]).ok_or("invalid remote bytes")? << 4) | digit(c[1]).ok_or("invalid remote bytes")?)
    }).collect()
}

fn components(value: &Value, n: usize) -> Result<Vec<f32>> {
    let a = value.as_array().filter(|a| a.len() == n).ok_or("invalid remote datatype")?;
    a.iter().map(|v| {
        let x = v.as_f64().filter(|x| x.is_finite()).ok_or("invalid remote number")? as f32;
        if x.is_finite() { Ok(x) } else { Err("remote number out of range") }
    }).collect()
}

fn udim(value: &Value) -> Result<LUDim> {
    let a = value.get("$udim").and_then(Value::as_array).filter(|a| a.len() == 2).ok_or("invalid remote UDim")?;
    let scale = components(&Value::Array(vec![a[0].clone()]), 1)?[0];
    let offset = a[1].as_i64().and_then(|n| i32::try_from(n).ok()).ok_or("invalid remote UDim offset")?;
    Ok(LUDim { scale, offset })
}

fn convert(value: &Value, resolve: &dyn Fn(&str) -> Option<Ref>, depth: usize) -> Result<Xfer> {
    if depth > MAX_DEPTH { return Err("remote nesting limit exceeded"); }
    if value.get("$remote_variant").is_some() {
        if value.as_object().is_none_or(|o| o.len() != 1) { return Err("invalid typed remote value"); }
        let normalized = rustudio_join::normalize_remote_variant(value, depth).map_err(|_| "invalid typed remote value")?;
        return convert(&normalized, resolve, depth + 1);
    }
    match value {
        Value::Null => return Ok(Xfer::Nil),
        Value::Bool(b) => return Ok(Xfer::Bool(*b)),
        Value::Number(n) => return n.as_f64().filter(|x| x.is_finite()).map(Xfer::Num).ok_or("invalid remote number"),
        Value::String(s) => return Ok(Xfer::Str(s.as_bytes().to_vec())),
        _ => {}
    }
    let o = value.as_object().filter(|o| o.len() == 1).ok_or("unsupported remote value")?;
    let (tag, data) = o.iter().next().ok_or("unsupported remote value")?;
    match tag.as_str() {
        "$ref" => match data {
            Value::Null => Ok(Xfer::Nil),
            Value::String(id) => Ok(resolve(id).map_or(Xfer::Nil, Xfer::Inst)),
            _ => Err("invalid remote reference"),
        },
        "$enum" => {
            let e = data.as_object().ok_or("invalid remote EnumItem")?;
            let enum_type = e.get("type").and_then(Value::as_str).ok_or("remote EnumItem missing type")?;
            let value = e.get("value").and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok()).ok_or("invalid remote EnumItem value")?;
            let item = LEnumItem::from_value(enum_type, value).unwrap_or_else(|| {
                // Forward-compatible with enum values newer than our API dump.
                let name = e.get("name").and_then(Value::as_str)
                    .map_or_else(|| value.to_string(), str::to_owned);
                LEnumItem { enum_type: enum_type.to_owned(), name, value }
            });
            Ok(Xfer::EnumItem(item))
        }
        "$bytes_hex" => Ok(Xfer::Str(hex(data)?)),
        "$buffer_hex" => Ok(Xfer::Buffer(hex(data)?)),
        "$remote_array" => {
            let items = data.as_array().ok_or("invalid remote array")?;
            let mut result = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                result.push((Xfer::Num((i + 1) as f64), convert(item, resolve, depth + 1)?));
            }
            Ok(Xfer::Table(result))
        }
        "$remote_map" => {
            let items = data.as_array().ok_or("invalid remote dictionary")?;
            let mut result = Vec::with_capacity(items.len());
            let mut keys = HashSet::new();
            for item in items {
                let pair = item.as_array().filter(|a| a.len() == 2).ok_or("invalid remote dictionary")?;
                let key = match &pair[0] {
                    Value::String(s) => s.as_bytes().to_vec(),
                    Value::Object(o) if o.len() == 1 && o.contains_key("$bytes_hex") => hex(&o["$bytes_hex"])?,
                    _ => return Err("invalid remote dictionary key"),
                };
                if !keys.insert(key.clone()) { return Err("duplicate remote dictionary key"); }
                result.push((Xfer::Str(key), convert(&pair[1], resolve, depth + 1)?));
            }
            Ok(Xfer::Table(result))
        }
        "$vector3" => { let v = components(data, 3)?; Ok(Xfer::V3(Vec3::new(v[0], v[1], v[2]))) }
        "$vector2" => { let v = components(data, 2)?; Ok(Xfer::V2(Vec2::new(v[0], v[1]))) }
        "$ray" => {
            let parts = data.as_array().filter(|a| a.len() == 2).ok_or("invalid remote Ray")?;
            let origin = components(parts[0].get("$vector3").ok_or("invalid remote Ray")?, 3)?;
            let direction = components(parts[1].get("$vector3").ok_or("invalid remote Ray")?, 3)?;
            Ok(Xfer::Ray(LRay { origin: Vec3::new(origin[0], origin[1], origin[2]),
                direction: Vec3::new(direction[0], direction[1], direction[2]) }))
        }
        "$color3" => { let v = components(data, 3)?; Ok(Xfer::C3([v[0], v[1], v[2]])) }
        "$udim" => Ok(Xfer::UDim(udim(value)?)),
        "$udim2" => {
            let a = data.as_array().filter(|a| a.len() == 2).ok_or("invalid remote UDim2")?;
            Ok(Xfer::UDim2(LUDim2 { x: udim(&a[0])?, y: udim(&a[1])? }))
        }
        "$brickcolor" => {
            let n = data.as_u64().and_then(|v| u16::try_from(v).ok()).ok_or("invalid remote BrickColor")?;
            let color = rbx_dom_weak::types::BrickColor::from_number(n).ok_or("invalid remote BrickColor")?;
            Ok(Xfer::Brick(color))
        }
        "$cframe" => {
            if !data.get("rotation").is_some_and(Value::is_array) { return Err("invalid remote CFrame"); }
            components(&data["position"], 3)?;
            components(&data["rotation"], 9)?;
            let frame = rustudio_live::cframe::frame(data).ok_or("invalid remote CFrame")?;
            Ok(Xfer::CF(Xform::from_cframe(&frame)))
        }
        _ => {
            // The tag names a protocol datatype (safe to log); one refused
            // value drops the whole remote argument, so say which kind.
            static UNSUPPORTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = UNSUPPORTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if n <= 8 || n.is_power_of_two() {
                log::warn!("join: remote value has unsupported datatype tag={tag} ({n} so far)");
            }
            Err("unsupported remote datatype")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn client_created_mesh_is_local_and_unrelated_server_sets_do_not_rename_it() {
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        game.with_live_client(|rt| rt.lua.load(r#"
            local ring = Instance.new("Part", workspace); ring.Name = "LocalRing"
            local mesh = Instance.new("SpecialMesh", ring)
            assert(mesh.Name == "Mesh" and mesh.ClassName == "SpecialMesh")
        "#).exec().unwrap()).unwrap();
        let ws = game.doc.workspace().unwrap();
        // `find_child` searches by class, not name.
        let ring = game.doc.find_named(ws, "LocalRing").unwrap();
        let mesh = game.doc.find_named(ring, "Mesh").unwrap();
        assert!(!game.doc.replicated_peer.contains_key(&ring));
        assert!(!game.doc.replicated_peer.contains_key(&mesh));
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"create", "id":"9:1", "node":{"id":"9:1", "class_name":"Workspace", "properties":{}}}),
            json!({"kind":"create", "id":"9:2", "node":{"id":"9:2", "class_name":"Part", "name":"ServerPart", "parent":"9:1", "properties":{}}}),
            json!({"kind":"set", "id":"9:2", "fields":{"Name":"ServerRenamed"}}),
        ]);
        crate::live_bridge::replay(&mut game, &changes);
        assert_ne!(live.referent("9:2"), Some(ring));
        assert_eq!(game.doc.find_named(ring, "Mesh"), Some(mesh));
        game.with_live_client(|rt| rt.lua.load(r#"
            assert(workspace.LocalRing.Mesh.ClassName == "SpecialMesh")
            assert(workspace.ServerRenamed.ClassName == "Part")
        "#).exec().unwrap()).unwrap();
        let handover = rustudio_join::live_world::LiveWorld::new();
        flush_outgoing_events(&mut game, &mut live, &handover);
        assert_eq!(handover.pending_remote_events(), 0, "local construction is not a RemoteEvent");
    }

    #[test]
    fn live_animation_wire_reaches_runtime_and_poses_remote_rig() {
        use rbx_dom_weak::types::Variant;
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        // Deterministic local clip behind a numeric asset ID: exercise the
        // real Animator loader and pose pipeline without an HTTP request.
        game.with_live_client(|rt| rt.lua.load(r#"
            local seq = Instance.new("KeyframeSequence"); seq.Loop = true
            for i = 0, 1 do
                local k = Instance.new("Keyframe", seq); k.Time = i
                local p = Instance.new("Pose", k); p.Name = "HumanoidRootPart"
                local q = Instance.new("Pose", p); q.Name = "Limb"; q.CFrame = CFrame.new(0, 2, 0)
            end
            local localId = game:GetService("KeyframeSequenceProvider"):RegisterKeyframeSequence(seq)
            local load = __rs_anim_load
            __rs_anim_load = function(id)
                if id == "rbxassetid://12345" then return load(localId) end
                return load(id)
            end
        "#).exec().unwrap()).unwrap();
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        let actions = vec![
            json!({"kind":"create", "id":"1:1", "node":{"id":"1:1", "class_name":"Workspace", "properties":{}}}),
            json!({"kind":"create", "id":"1:2", "node":{"id":"1:2", "class_name":"Model", "name":"RemoteRig", "parent":"1:1", "properties":{}}}),
            json!({"kind":"create", "id":"1:3", "node":{"id":"1:3", "class_name":"Part", "name":"HumanoidRootPart", "parent":"1:2", "properties":{"Anchored":true,"CFrame":{"$cframe":{"position":[10,0,0],"rotation_id":2}}}}}),
            json!({"kind":"create", "id":"1:4", "node":{"id":"1:4", "class_name":"Part", "name":"Limb", "parent":"1:2", "properties":{"CFrame":{"$cframe":{"position":[0,0,0],"rotation_id":2}}}}}),
            json!({"kind":"create", "id":"1:5", "node":{"id":"1:5", "class_name":"Motor6D", "parent":"1:3", "properties":{"Part0":{"$ref":"1:3"},"Part1":{"$ref":"1:4"}}}}),
            json!({"kind":"create", "id":"1:6", "node":{"id":"1:6", "class_name":"AnimationController", "parent":"1:2", "properties":{}}}),
            json!({"kind":"create", "id":"1:7", "node":{"id":"1:7", "class_name":"Animator", "parent":"1:6", "properties":{
                "AnimationId0":12345,
                "AnimTrackPlayState0":{"anim_track_play_state":{"playing":true,"playback_speed":1.0,"ref_step_id_for_time_position":99.0}},
                "AnimTrackMetadata0":{"anim_track_metadata":{"looped":true,"priority":0}},
                "AnimTrackWeight0":{"anim_track_weight":{"weight_target":1.0,"weighted_fade_time":0.0,"ref_step_id_for_weight":100.0}}
            }}}),
        ];
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &actions);
        assert!(live.refused_properties().is_empty(), "{:?}", live.refused_properties());
        crate::live_bridge::replay(&mut game, &changes);
        let animator = live.referent("1:7").unwrap();
        game.with_live_client(|rt| {
            let tracks = rustudio_engine::runtime::domains::anim::anim_tracks::replicated_state(&rt.lua);
            assert_eq!(tracks.iter().filter(|t| t.owner == animator && t.mirrored && t.playing).count(), 1);
        }).unwrap();
        let ctx = egui::Context::default();
        for _ in 0..4 { game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false); }
        let root = live.referent("1:3").unwrap();
        let limb = live.referent("1:4").unwrap();
        let frame = |r| match game.doc.prop(r, "CFrame") { Some(Variant::CFrame(cf)) => cf.position, _ => panic!("missing frame") };
        assert_eq!(frame(root).x, 10.0);
        assert!((frame(limb).x - 10.0).abs() < 0.01 && (frame(limb).y - 2.0).abs() < 0.01, "remote rig follows mirrored animation: {:?}", frame(limb));
        changes.clear();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"set", "id":"1:7", "fields":{"AnimTrackPlayState0":{"anim_track_play_state":{"playing":false,"playback_speed":1.0,"ref_step_id_for_time_position":101.0}}}})
        ]);
        crate::live_bridge::replay(&mut game, &changes);
        game.with_live_client(|rt| {
            let tracks = rustudio_engine::runtime::domains::anim::anim_tracks::replicated_state(&rt.lua);
            assert!(!tracks.iter().any(|t| t.owner == animator && t.mirrored && t.playing));
        }).unwrap();
        // The local-player identity can arrive later than its rig. A mirror
        // started before that identity must stop even without another slot set.
        changes.clear();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"set", "id":"1:7", "fields":{"AnimTrackPlayState0":{"anim_track_play_state":{"playing":true,"playback_speed":1.0,"ref_step_id_for_time_position":102.0}}}})
        ]);
        crate::live_bridge::replay(&mut game, &changes);
        let players = game.doc.find_child(game.doc.dom.root_ref(), "Players").unwrap();
        let player = game.doc.dom.insert(players, rbx_dom_weak::InstanceBuilder::new("Player"));
        let model = live.referent("1:2").unwrap();
        game.doc.set_prop_live(players, rbx_dom_weak::ustr("LocalPlayer"), Variant::Ref(player));
        game.doc.set_prop_live(player, rbx_dom_weak::ustr("Character"), Variant::Ref(model));
        game.with_live_client(|rt| {
            rustudio_engine::anim_replicate::sync_live(&rt.lua, std::iter::empty());
            let tracks = rustudio_engine::runtime::domains::anim::anim_tracks::replicated_state(&rt.lua);
            assert!(!tracks.iter().any(|t| t.owner == animator && t.mirrored && t.playing), "late local character must not keep a server mirror");
        }).unwrap();
    }

    #[test]
    fn live_sound_create_and_playing_changes_reach_runtime_in_order() {
        use rustudio_engine::runtime::{ext::SoundCmd, RunMode};
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"create", "id":"3:1", "node":{"id":"3:1", "class_name":"Workspace", "properties":{}}}),
            json!({"kind":"create", "id":"3:2", "node":{"id":"3:2", "class_name":"Sound", "parent":"3:1", "properties":{"Playing":true}}}),
            json!({"kind":"set", "id":"3:2", "fields":{"Playing":false}}),
            json!({"kind":"set", "id":"3:2", "fields":{"Playing":true}}),
        ]);
        crate::live_bridge::replay(&mut game, &changes);
        let sound = live.referent("3:2").unwrap();
        game.with_live_client(|rt| {
            let w = rustudio_engine::runtime::world(&rt.lua).unwrap();
            assert_eq!(w.requests.sounds, vec![(sound, SoundCmd::Play), (sound, SoundCmd::Pause), (sound, SoundCmd::Resume)]);
            assert!(w.input.sound_playing.contains(&sound));
        }).unwrap();
    }

    #[test]
    fn live_sound_server_boolean_events_are_ordered_and_validated() {
        use rustudio_engine::runtime::{ext::SoundCmd, RunMode};
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"create", "id":"3:1", "node":{"id":"3:1", "class_name":"Workspace", "properties":{}}}),
            json!({"kind":"create", "id":"3:2", "node":{"id":"3:2", "class_name":"Sound", "parent":"3:1", "properties":{"Playing":false}}}),
            json!({"kind":"event", "id":"3:2", "name":"PlayingUpdatedFromServer", "arguments":[true]}),
            json!({"kind":"event", "id":"3:2", "name":"PlayingUpdatedFromServer", "arguments":[false]}),
            json!({"kind":"event", "id":"3:2", "name":"PlayingUpdatedFromServer", "arguments":[true]}),
            json!({"kind":"event", "id":"3:2", "name":"PlayingUpdatedFromServer", "arguments":[true]}),
            json!({"kind":"event", "id":"3:1", "name":"PlayingUpdatedFromServer", "arguments":[true]}),
            json!({"kind":"event", "id":"3:2", "name":"PlayingUpdatedFromServer", "arguments":[1]}),
        ]);
        crate::live_bridge::replay(&mut game, &changes);
        let sound = live.referent("3:2").unwrap();
        assert_eq!(pending.refused, 2);
        game.with_live_client(|rt| {
            let w = rustudio_engine::runtime::world(&rt.lua).unwrap();
            assert_eq!(w.requests.sounds, vec![(sound, SoundCmd::Play), (sound, SoundCmd::Pause), (sound, SoundCmd::Resume)]);
            assert!(w.input.sound_playing.contains(&sound));
            assert!(matches!(w.d().prop(sound, "Playing"), Some(rbx_dom_weak::types::Variant::Bool(true))));
        }).unwrap();
    }

    /// The server's TimePosition event is validated, stored like the script
    /// setter, and — while the sound plays — queued as an immediate seek.
    #[test]
    fn live_sound_time_position_event_is_validated_stored_and_seeks() {
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"create", "id":"3:1", "node":{"id":"3:1", "class_name":"Workspace", "properties":{}}}),
            json!({"kind":"create", "id":"3:2", "node":{"id":"3:2", "class_name":"Sound", "parent":"3:1", "properties":{"Playing":false}}}),
            json!({"kind":"event", "id":"3:2", "name":"PlayingUpdatedFromServer", "arguments":[true]}),
            json!({"kind":"event", "id":"3:2", "name":"TimePositionUpdatedFromServer", "arguments":[2.5, 0]}),
            json!({"kind":"event", "id":"3:2", "name":"TimePositionUpdatedFromServer", "arguments":["bad"]}),
            json!({"kind":"event", "id":"3:1", "name":"TimePositionUpdatedFromServer", "arguments":[1.0]}),
        ]);
        crate::live_bridge::replay(&mut game, &changes);
        let sound = live.referent("3:2").unwrap();
        assert_eq!(pending.refused, 2);
        game.with_live_client(|rt| {
            let w = rustudio_engine::runtime::world(&rt.lua).unwrap();
            assert_eq!(w.requests.sounds, vec![(sound, rustudio_engine::runtime::ext::SoundCmd::Play)]);
            assert_eq!(w.requests.sound_seeks, vec![(sound, 2.5)]);
            assert_eq!(w.input.sound_pos.get(&sound).copied(), Some(2.5));
            assert!(matches!(w.d().prop(sound, "TimePosition"), Some(rbx_dom_weak::types::Variant::Float64(t)) if (t - 2.5).abs() < 1e-9));
        }).unwrap();
    }

    #[test]
    fn live_combined_update_waits_for_rig_then_plays_and_stops() {
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        game.with_live_client(|rt| rt.lua.load(r#"
            __rs_anim_load = function()
                return {joints = {}, frames = {}, length = 1, loop = true, priority = Enum.AnimationPriority.Core}, false
            end
        "#).exec().unwrap()).unwrap();
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"create", "id":"1:1", "node":{"id":"1:1", "class_name":"Workspace", "properties":{}}}),
            json!({"kind":"create", "id":"1:2", "node":{"id":"1:2", "class_name":"Model", "name":"RemoteRig", "properties":{}}}),
            json!({"kind":"create", "id":"1:3", "node":{"id":"1:3", "class_name":"AnimationController", "parent":"1:2", "properties":{}}}),
            json!({"kind":"create", "id":"1:4", "node":{"id":"1:4", "class_name":"Animator", "parent":"1:3", "properties":{}}}),
            json!({"kind":"event", "id":"1:4", "name":"OnCombinedUpdate", "arguments":["rbxassetid://12345",true,0.0,1.0,1.0,0.0,2,true,81]}),
        ]);
        let animator = live.referent("1:4").unwrap();
        game.with_live_client(|rt| {
            assert!(!rustudio_engine::runtime::domains::anim::anim_tracks::replicated_state(&rt.lua).iter().any(|t| t.owner == animator && t.playing));
        }).unwrap();
        changes.clear();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"set", "id":"1:2", "fields":{"Parent":{"$ref":"1:1"}}})
        ]);
        crate::live_bridge::replay(&mut game, &changes);
        game.with_live_client(|rt| {
            let tracks = rustudio_engine::runtime::domains::anim::anim_tracks::replicated_state(&rt.lua);
            assert_eq!(tracks.iter().filter(|t| t.owner == animator && t.mirrored && t.playing).count(), 1);
        }).unwrap();
        changes.clear();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"event", "id":"1:4", "name":"OnCombinedUpdate2", "arguments":["rbxassetid://12345",false,0.0,1.0,1.0,0.0,2,1]}),
        ]);
        game.with_live_client(|rt| {
            let tracks = rustudio_engine::runtime::domains::anim::anim_tracks::replicated_state(&rt.lua);
            assert!(!tracks.iter().any(|t| t.owner == animator && t.mirrored && t.playing));
        }).unwrap();
        let invalid = json!({"id":"1:4", "name":"OnCombinedUpdate", "arguments":["bad"]});
        assert!(AnimationEvent::read(&invalid, &live, &game.doc).is_err());
    }

    #[test]
    fn client_fire_server_is_queued_without_guessing_a_remote() {
        use rbx_dom_weak::InstanceBuilder;
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        live.apply(&mut game.doc, &[
            json!({"kind":"create", "id":"1:1", "node":{"id":"1:1", "class_name":"ReplicatedStorage", "parent":null, "properties":{}}}),
            json!({"kind":"create", "id":"1:2", "node":{"id":"1:2", "class_name":"RemoteEvent", "name":"Wire", "parent":"1:1", "properties":{}}}),
        ], &mut converter);
        let storage = game.doc.find_child(game.doc.dom.root_ref(), "ReplicatedStorage").unwrap();
        let script = game.doc.dom.insert(storage, InstanceBuilder::new("LocalScript").with_property("Source", r#"
            game:GetService("ReplicatedStorage").Wire:FireServer("join", 2, {true, false})
        "#));
        game.with_live_client(|rt| { rt.run_script(script); rt.dispatch(); }).unwrap();
        // The Play Solo delivery loop used to drain and lose this in a live tick.
        game.play_tick_hidden(1.0 / 60.0, &mut (), false);
        let handover = rustudio_join::live_world::LiveWorld::new();
        flush_outgoing_events(&mut game, &mut live, &handover);
        assert_eq!(handover.pending_remote_events(), 1);
        flush_outgoing_events(&mut game, &mut live, &handover);
        assert_eq!(handover.pending_remote_events(), 1, "the VM outbox was drained only once");
    }

    /// Exercise the live input queue, local handler, outgoing bridge, and a
    /// subsequent replicated GUI property notification. The input event is
    /// injected here; touch hit-testing is covered separately in gui_input.
    #[test]
    fn live_gui_click_queues_remote_and_replicated_text_notifies_client() {
        use rbx_dom_weak::{InstanceBuilder, types::Variant};
        use rustudio_engine::{gui::GuiEvent, runtime::RunMode};
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        live.apply(&mut game.doc, &[
            json!({"kind":"create", "id":"1:1", "node":{"id":"1:1", "class_name":"ReplicatedStorage", "properties":{}}}),
            json!({"kind":"create", "id":"1:2", "node":{"id":"1:2", "class_name":"RemoteEvent", "name":"Wire", "parent":"1:1", "properties":{}}}),
            json!({"kind":"create", "id":"1:3", "node":{"id":"1:3", "class_name":"TextButton", "name":"Button", "parent":"1:1", "properties":{"Text":"before"}}}),
        ], &mut converter);
        let storage = game.doc.find_child(game.doc.dom.root_ref(), "ReplicatedStorage").unwrap();
        let button = live.referent("1:3").unwrap();
        let observed = game.doc.dom.insert(storage, InstanceBuilder::new("StringValue").with_name("Observed"));
        let script = game.doc.dom.insert(button, InstanceBuilder::new("LocalScript").with_property("Source", r#"
            local button = script.Parent
            local storage = game:GetService("ReplicatedStorage")
            button.MouseButton1Click:Connect(function() storage.Wire:FireServer("tap") end)
            button:GetPropertyChangedSignal("Text"):Connect(function() storage.Observed.Value = button.Text end)
        "#));
        game.with_live_client(|rt| { rt.run_script(script); rt.dispatch(); }).unwrap();
        game.play.as_mut().unwrap().game.gui_events.push(GuiEvent::Fire(button, "MouseButton1Click", vec![]));
        game.play_tick_hidden(1.0 / 60.0, &mut (), false);
        let handover = rustudio_join::live_world::LiveWorld::new();
        flush_outgoing_events(&mut game, &mut live, &handover);
        assert_eq!(handover.pending_remote_events(), 1);

        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"set", "id":"1:3", "fields":{"Text":"from server"}}),
        ]);
        crate::live_bridge::replay(&mut game, &changes);
        assert_eq!(game.doc.prop(button, "Text"), Some(Variant::String("from server".into())));
        assert_eq!(game.doc.prop(observed, "Value"), Some(Variant::String("from server".into())));
    }

    /// A synthetic round update: server-created PlayerGui instances plus a
    /// server event carrying a table. This checks runtime delivery and document
    /// state, not GPU rendering or any particular game's remote protocol.
    #[test]
    fn received_round_event_updates_server_created_player_gui() {
        use rbx_dom_weak::{InstanceBuilder, types::Variant, ustr};
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        live.apply(&mut game.doc, &[
            json!({"kind":"create","id":"1:1","node":{"id":"1:1","class_name":"Players","properties":{}}}),
            json!({"kind":"create","id":"1:2","node":{"id":"1:2","class_name":"Player","name":"Fixture","parent":"1:1","properties":{}}}),
            json!({"kind":"create","id":"1:3","node":{"id":"1:3","class_name":"PlayerGui","parent":"1:2","properties":{}}}),
            json!({"kind":"create","id":"1:4","node":{"id":"1:4","class_name":"ScreenGui","name":"Round","parent":"1:3","properties":{"Enabled":false}}}),
            json!({"kind":"create","id":"1:5","node":{"id":"1:5","class_name":"TextLabel","name":"Choice","parent":"1:4","properties":{"Text":"waiting"}}}),
            json!({"kind":"create","id":"1:6","node":{"id":"1:6","class_name":"ReplicatedStorage","properties":{}}}),
            json!({"kind":"create","id":"1:7","node":{"id":"1:7","class_name":"RemoteEvent","name":"RoundEvent","parent":"1:6","properties":{}}}),
        ], &mut converter);
        let players = live.referent("1:1").unwrap();
        let player = live.referent("1:2").unwrap();
        game.doc.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        let storage = live.referent("1:6").unwrap();
        let script = game.doc.dom.insert(storage, InstanceBuilder::new("LocalScript").with_property("Source", r#"
            local gui = game:GetService("Players").LocalPlayer.PlayerGui.Round
            game:GetService("ReplicatedStorage").RoundEvent.OnClientEvent:Connect(function(data)
                gui.Enabled = data.active
                gui.Choice.Text = data.maps[1] .. ":" .. tostring(data.seconds)
            end)
        "#));
        game.with_live_client(|rt| { rt.run_script(script); rt.dispatch(); }).unwrap();
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"event","id":"1:7","name":"OnClientEvent","arguments":[
                {"$remote_map":[["active",true],["seconds",30],["maps",{"$remote_array":["Station","Factory"]}]]}
            ]})
        ]);
        assert_eq!(game.doc.prop(live.referent("1:4").unwrap(), "Enabled"), Some(Variant::Bool(true)));
        assert_eq!(game.doc.prop(live.referent("1:5").unwrap(), "Text"), Some(Variant::String("Station:30".into())));
        assert_eq!(pending.refused, 0);
    }

    /// A server's `ParticleEmitter:Emit(n)` / `:Clear()` replicate as the
    /// schema events `OnEmitRequested` / `OnClearRequested` and must reach
    /// the viewport's effects queue — 1,024+ of them arrived at one emote
    /// and were dropped as uninterpreted. Another class's same-named event
    /// stays uninterpreted.
    #[test]
    fn server_particle_emit_reaches_the_effects_queue() {
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        live.apply(
            &mut game.doc,
            &[
                json!({"kind":"create","id":"1:1","node":{"id":"1:1","class_name":"Part","properties":{}}}),
                json!({"kind":"create","id":"1:2","node":{"id":"1:2","class_name":"ParticleEmitter","parent":"1:1","properties":{}}}),
            ],
            &mut converter,
        );
        let before = rustudio_render::effects::queued_len(game.doc.id);
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(
            &mut game,
            &mut live,
            &mut converter,
            &mut pending,
            &mut changes,
            &[
                json!({"kind":"event","id":"1:2","name":"OnEmitRequested","arguments":[7.0]}),
                json!({"kind":"event","id":"1:2","name":"OnClearRequested","arguments":[]}),
                // Not ours: a Part's same-named event must not queue.
                json!({"kind":"event","id":"1:1","name":"OnEmitRequested","arguments":[7.0]}),
            ],
        );
        assert_eq!(
            rustudio_render::effects::queued_len(game.doc.id),
            before + 2,
            "Emit and Clear queue for the emitter; the Part's event does not"
        );
        assert_eq!(pending.refused, 0);
    }

    /// The engine's own names and classes for replicated effect events
    /// (RCCService 2020 `v8datamodel`: `CustomParticleEmitter::requestBurst`
    /// → `OnEmitRequested`, `requestClear` → `OnClearRequested`,
    /// `Trail::requestClear` → `OnClearRequested`), the count it carries,
    /// and a refusal that says which of the three ways it failed.
    #[test]
    fn received_effect_events_read_the_engine_shape_and_name_their_refusal() {
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        live.apply(
            &mut game.doc,
            &[
                json!({"kind":"create","id":"1:1","node":{"id":"1:1","class_name":"Part","properties":{}}}),
                json!({"kind":"create","id":"1:2","node":{"id":"1:2","class_name":"ParticleEmitter","parent":"1:1","properties":{}}}),
                json!({"kind":"create","id":"1:3","node":{"id":"1:3","class_name":"Trail","parent":"1:1","properties":{}}}),
            ],
            &mut converter,
        );
        // `Emit()` with no argument is the engine's 16, not one particle.
        let (r, req) = server_fx_request(
            &json!({"kind":"event","id":"1:2","name":"OnEmitRequested","arguments":[]}),
            &live, &game.doc,
        ).unwrap();
        assert_eq!(r, live.referent("1:2").unwrap());
        assert!(matches!(req, FxReq::Emit(16)), "no argument reads as Emit(), 16");
        // A boxed number is still the count.
        let (_, req) = server_fx_request(
            &json!({"kind":"event","id":"1:2","name":"OnEmitRequested","arguments":[{"$number":7.0}]}),
            &live, &game.doc,
        ).unwrap();
        assert!(matches!(req, FxReq::Emit(7)));
        // `Trail:Clear()` replicates the same `OnClearRequested` as an emitter's.
        let before = rustudio_render::effects::queued_len(game.doc.id);
        apply_ordered(
            &mut game, &mut live, &mut converter, &mut Pending::default(), &mut Vec::new(),
            &[json!({"kind":"event","id":"1:3","name":"OnClearRequested","arguments":[]})],
        );
        assert_eq!(rustudio_render::effects::queued_len(game.doc.id), before + 1, "Trail:Clear queues");
        // A Part is not an emitter; an id this client never received is not an
        // instance. Each says which, instead of vanishing.
        assert_eq!(
            server_fx_request(
                &json!({"kind":"event","id":"1:1","name":"OnEmitRequested","arguments":[3]}),
                &live, &game.doc,
            ).unwrap_err(),
            FxRefusal::NotAnEmitter
        );
        assert_eq!(
            server_fx_request(
                &json!({"kind":"event","id":"9:9","name":"OnEmitRequested","arguments":[3]}),
                &live, &game.doc,
            ).unwrap_err(),
            FxRefusal::Unresolved
        );
    }

    #[test]
    fn live_invoke_yields_until_a_correlated_result_and_preserves_nil() {
        use rbx_dom_weak::{InstanceBuilder, types::Variant};
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        live.apply(&mut game.doc, &[
            json!({"kind":"create", "id":"1:1", "node":{"id":"1:1", "class_name":"ReplicatedStorage", "parent":null, "properties":{}}}),
            json!({"kind":"create", "id":"1:2", "node":{"id":"1:2", "class_name":"RemoteFunction", "name":"Call", "parent":"1:1", "properties":{}}}),
            json!({"kind":"create", "id":"1:3", "node":{"id":"1:3", "class_name":"NumberValue", "name":"State", "parent":"1:1", "properties":{}}}),
        ], &mut converter);
        let storage = game.doc.find_child(game.doc.dom.root_ref(), "ReplicatedStorage").unwrap();
        let observed = game.doc.dom.insert(storage, InstanceBuilder::new("StringValue").with_name("Observed").with_property("Value", "waiting".to_string()));
        let script = game.doc.dom.insert(storage, InstanceBuilder::new("LocalScript").with_property("Source", r#"
            local storage = game:GetService("ReplicatedStorage")
            local a, b, c = storage.Call:InvokeServer("ask")
            storage.Observed.Value = tostring(a) .. ":" .. tostring(b) .. ":" .. tostring(c) .. ":" .. tostring(storage.State.Value)
        "#));
        game.with_live_client(|rt| { rt.run_script(script); rt.dispatch(); }).unwrap();
        let id = game.with_live_client(|rt| *rt.active_invoke_ids().iter().next().unwrap()).unwrap();
        let handover = rustudio_join::live_world::LiveWorld::new();
        flush_outgoing_events(&mut game, &mut live, &handover);
        assert_eq!(handover.pending_server_calls(), 1);
        assert_eq!(game.doc.prop(observed, "Value"), Some(Variant::String("waiting".into())));
        // A result for a different token must not resume this coroutine.
        finish_live_invoke(&mut game, &live, &json!({"request_id":id+1,"ok":true,"values":[1]}));
        assert_eq!(game.doc.prop(observed, "Value"), Some(Variant::String("waiting".into())));
        let action = json!({"kind":"live_invoke_result", "request_id":id, "ok":true, "values":[7,null,"done"]});
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"set", "id":"1:3", "fields":{"Value":1.0}}),
            action,
            json!({"kind":"set", "id":"1:3", "fields":{"Value":2.0}}),
        ]);
        assert_eq!(game.doc.prop(observed, "Value"), Some(Variant::String("7:nil:done:1".into())));
        let state = live.referent("1:3").unwrap();
        assert_eq!(game.doc.prop(state, "Value"), Some(Variant::Float64(2.0)));
        assert!(game.with_live_client(|rt| rt.active_invoke_ids().is_empty()).unwrap());
    }

    #[test]
    fn live_invoke_to_local_only_remote_fails_without_leaking_waiter() {
        use rbx_dom_weak::{InstanceBuilder, types::Variant};
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let storage = game.doc.find_child(game.doc.dom.root_ref(), "ReplicatedStorage").unwrap();
        let observed = game.doc.dom.insert(storage, InstanceBuilder::new("StringValue").with_name("Observed"));
        let script = game.doc.dom.insert(storage, InstanceBuilder::new("LocalScript").with_property("Source", r#"
            local remote = Instance.new("RemoteFunction", game.ReplicatedStorage)
            local ok, err = pcall(function() remote:InvokeServer() end)
            game.ReplicatedStorage.Observed.Value = ok and "unexpected" or tostring(err)
        "#));
        game.with_live_client(|rt| { rt.run_script(script); rt.dispatch(); }).unwrap();
        let handover = rustudio_join::live_world::LiveWorld::new();
        flush_outgoing_events(&mut game, &mut rustudio_live::live::Live::new(), &handover);
        assert_eq!(handover.pending_server_calls(), 0);
        assert!(matches!(game.doc.prop(observed, "Value"), Some(Variant::String(s)) if s.contains("not received")));
        assert!(game.with_live_client(|rt| rt.active_invoke_ids().is_empty()).unwrap());
    }

    #[test]
    fn outgoing_values_are_bounded_and_keep_wire_references() {
        let mut live = rustudio_live::live::Live::new();
        let mut doc = rustudio_core::doc::Document::new_place();
        live.apply(&mut doc, &[json!({"kind":"create", "id":"1:9", "node":{
            "id":"1:9", "class_name":"Folder", "parent":null, "properties":{}}})],
            &mut rustudio_live::snapshot::ValueConverter::default());
        let r = live.referent("1:9").unwrap();
        let mut budget = MAX_ITEMS;
        assert_eq!(outbound_value(&Xfer::Inst(r), &live, &doc, 0, &mut budget).unwrap(), json!({"$ref":"1:9"}));
        // A local child must not be substituted with its replicated parent.
        let child = doc.dom.insert(r, rbx_dom_weak::InstanceBuilder::new("Part"));
        assert_eq!(outbound_value(&Xfer::Inst(child), &live, &doc, 0, &mut budget).unwrap(), json!({"$ref":null}));
        assert_eq!(replicated_ancestor(child, &live, &doc), None);
        // Roblox marshals an instance the peer does not have as nil.
        assert_eq!(outbound_value(&Xfer::Inst(Ref::new()), &live, &doc, 0, &mut budget).unwrap(), json!({"$ref":null}));
        assert_eq!(outbound_value(&Xfer::Inst(Ref::none()), &live, &doc, 0, &mut budget).unwrap(), json!({"$ref":null}));
        let table = Xfer::Table(vec![(Xfer::Num(2.0), Xfer::Bool(false)), (Xfer::Num(1.0), Xfer::Bool(true))]);
        assert_eq!(outbound_value(&table, &live, &doc, 0, &mut budget).unwrap(), json!({"$remote_array":[true,false]}));
        assert!(outbound_value(&Xfer::Num(f64::NAN), &live, &doc, 0, &mut budget).is_err());
        let frame = Xform { pos: Vec3::new(3.0, 4.0, 5.0), rot: glam::Mat3::from_cols(
            Vec3::new(0.0, 0.0, -1.0), Vec3::Y, Vec3::new(1.0, 0.0, 0.0)) };
        let wire = outbound_value(&Xfer::CF(frame), &live, &doc, 0, &mut budget).unwrap();
        assert_eq!(wire, json!({"$cframe":{"position":[3.0,4.0,5.0],"rotation":[0.0,0.0,1.0,0.0,1.0,0.0,-1.0,0.0,0.0]}}));
        assert!(matches!(convert(&wire, &|_| None, 0), Ok(Xfer::CF(roundtrip)) if roundtrip == frame));
        let color = rbx_dom_weak::types::BrickColor::from_number(21).unwrap();
        assert_eq!(outbound_value(&Xfer::Brick(color), &live, &doc, 0, &mut budget).unwrap(), json!({"$brickcolor":21}));
        let bad = Xform { pos: Vec3::splat(f32::NAN), ..frame };
        assert!(outbound_value(&Xfer::CF(bad), &live, &doc, 0, &mut budget).is_err());
    }

    #[test]
    fn replicated_event_reaches_client_listener_with_typed_arguments() {
        use rbx_dom_weak::InstanceBuilder;
        use rustudio_core::doc::Document;
        use rustudio_engine::runtime::{RunMode, Runtime, Side, World};
        let mut doc = Document::new_place();
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        live.apply(&mut doc, &[json!({"kind":"create", "id":"1:2", "node":{
            "id":"1:2", "class_name":"RemoteEvent", "name":"Wire", "parent":null, "properties":{}}})], &mut converter);
        let remote = live.referent("1:2").unwrap();
        let storage = doc.find_child(doc.dom.root_ref(), "ReplicatedStorage").unwrap();
        doc.dom.transfer_within(remote, storage);
        let script = doc.dom.insert(storage, InstanceBuilder::new("LocalScript").with_name("Listener")
            .with_property("Source", r#"game.ReplicatedStorage.Wire.OnClientEvent:Connect(function(n, t, inst, ray)
                print("REMOTE_RECEIVED", n, t[1], inst.Name, typeof(ray), ray.Origin.X, ray.Direction.Y)
            end)"#));
        // The shape `replication.rs` + `runtime_delta.rs` actually emit:
        // OnClientEvent's tuple unwrapped one level, variants normalized.
        let event = Event::read(&json!({"kind":"event", "id":"1:2", "name":"OnClientEvent", "arguments":[
            2.5,
            {"$remote_array":["nested"]},
            {"$ref":"1:2"},
            {"$ray":[{"$vector3":[1,2,3]},{"$vector3":[0,-1,0]}]}
        ]}), &live, &doc).unwrap();
        let rt = Runtime::new().unwrap();
        let mut world = World::new(doc, RunMode::Client);
        world.side = Side::Client;
        rt.enter(world);
        rt.bind_globals().unwrap();
        rt.run_script(script);
        rt.dispatch();
        event.deliver(&rt);
        let output = rt.leave().output;
        assert!(output.iter().all(|(level, _)| *level != rustudio_core::log::Level::Error), "{output:?}");
        assert!(output.iter().any(|(_, text)| text.contains("REMOTE_RECEIVED") && text.contains("2.5")
            && text.contains("nested") && text.contains("Wire") && text.contains("Ray")
            && text.contains("-1")), "{output:?}");
    }

    #[test]
    fn ordered_batch_replays_creates_before_event_and_applies_later_set_after_it() {
        use rbx_dom_weak::{InstanceBuilder, types::Variant};
        use rustudio_engine::runtime::RunMode;

        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let storage = game.doc.find_child(game.doc.dom.root_ref(), "ReplicatedStorage").unwrap();
        let observed = game.doc.dom.insert(storage, InstanceBuilder::new("NumberValue")
            .with_name("Observed").with_property("Value", -1.0_f64));
        // Register before the replicated remote exists. ChildAdded must be
        // replayed before the event so the callback can connect in time.
        let script = game.doc.dom.insert(storage, InstanceBuilder::new("LocalScript")
            .with_name("OrderedListener").with_property("Source", r#"
                local storage = game:GetService("ReplicatedStorage")
                storage.ChildAdded:Connect(function(child)
                    if child.Name == "Wire" then
                        child.OnClientEvent:Connect(function(n)
                            storage.Observed.Value = storage.State.Value * 10 + n
                        end)
                    end
                end)
            "#));
        assert!(game.with_live_client(|rt| { rt.run_script(script); rt.dispatch(); }).is_some());

        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        let actions = vec![
            json!({"kind":"create", "id":"1:1", "node":{
                "id":"1:1", "class_name":"ReplicatedStorage", "parent":null, "properties":{}}}),
            json!({"kind":"create", "id":"1:2", "node":{
                "id":"1:2", "class_name":"NumberValue", "name":"State", "parent":"1:1", "properties":{}}}),
            json!({"kind":"create", "id":"1:3", "node":{
                "id":"1:3", "class_name":"RemoteEvent", "name":"Wire", "parent":"1:1", "properties":{}}}),
            json!({"kind":"set", "id":"1:2", "fields":{"Value":1.0}}),
            json!({"kind":"event", "id":"1:3", "name":"OnClientEvent", "arguments":[7]}),
            json!({"kind":"set", "id":"1:2", "fields":{"Value":2.0}}),
        ];
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &actions);
        crate::live_bridge::replay(&mut game, &changes);
        let state = live.referent("1:2").unwrap();
        assert_eq!(game.doc.prop(state, "Value"), Some(Variant::Float64(2.0)));
        assert_eq!(game.doc.prop(observed, "Value"), Some(Variant::Float64(17.0)),
            "listener must see the pre-event value, not the final set");
        assert_eq!(pending.refused, 0);
    }

    #[test]
    fn incoming_tool_signals_reach_listeners_in_order_without_echo() {
        use rbx_dom_weak::{InstanceBuilder, types::Variant};
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        live.apply(&mut game.doc, &[
            json!({"kind":"create","id":"1:1","node":{"id":"1:1","class_name":"ReplicatedStorage","properties":{}}}),
            json!({"kind":"create","id":"1:2","node":{"id":"1:2","class_name":"Tool","name":"Gear","parent":"1:1","properties":{}}}),
        ], &mut converter);
        let storage = live.referent("1:1").unwrap();
        let observed = game.doc.dom.insert(storage, InstanceBuilder::new("StringValue")
            .with_name("Observed").with_property("Value", "".to_owned()));
        let script = game.doc.dom.insert(storage, InstanceBuilder::new("LocalScript").with_property("Source", r#"
            local s = game:GetService("ReplicatedStorage")
            s.Gear.Activated:Connect(function() s.Observed.Value ..= "A" end)
            s.Gear.Deactivated:Connect(function() s.Observed.Value ..= "D" end)
        "#));
        game.with_live_client(|rt| { rt.run_script(script); rt.dispatch(); }).unwrap();
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"event","id":"1:2","name":"Activated","arguments":[]}),
            json!({"kind":"event","id":"1:2","name":"Deactivated","arguments":[]}),
            json!({"kind":"event","id":"1:2","name":"Activated","arguments":[123]}),
        ]);
        assert_eq!(game.doc.prop(observed, "Value"), Some(Variant::String("AD".into())));
        let handover = rustudio_join::live_world::LiveWorld::new();
        flush_outgoing_events(&mut game, &mut live, &handover);
        assert_eq!(handover.pending_remote_events(), 0);
    }

    #[test]
    fn replicated_attribute_signals_observe_each_ordered_value() {
        use rbx_dom_weak::{InstanceBuilder, types::Variant};
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let storage = game.doc.find_child(game.doc.dom.root_ref(), "ReplicatedStorage").unwrap();
        let observed = game.doc.dom.insert(storage, InstanceBuilder::new("StringValue")
            .with_name("Observed").with_property("Value", "".to_owned()));
        let script = game.doc.dom.insert(storage, InstanceBuilder::new("LocalScript")
            .with_property("Source", r#"
                local storage = game:GetService("ReplicatedStorage")
                storage.ChildAdded:Connect(function(child)
                    if child.Name == "Item" then
                        child:GetAttributeChangedSignal("Phase"):Connect(function()
                            storage.Observed.Value ..= tostring(child:GetAttribute("Phase"))
                        end)
                    end
                end)
            "#));
        game.with_live_client(|rt| { rt.run_script(script); rt.dispatch(); }).unwrap();
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"create","id":"1:1","node":{"id":"1:1","class_name":"ReplicatedStorage","parent":null,"properties":{}}}),
            json!({"kind":"create","id":"1:2","node":{"id":"1:2","class_name":"Folder","name":"Item","parent":"1:1","properties":{}}}),
            json!({"kind":"attribute","id":"1:2","attribute_update":{"name":"Phase","known":true,"value":1}}),
            json!({"kind":"attribute","id":"1:2","attribute_update":{"name":"Phase","known":true,"value":2}}),
        ]);
        assert_eq!(game.doc.prop(observed, "Value"), Some(Variant::String("12".into())));
    }

    #[test]
    fn replicated_boolean_attribute_updates_are_visible_to_live_scripts() {
        use rbx_dom_weak::{InstanceBuilder, types::Variant};
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let storage = game.doc.find_child(game.doc.dom.root_ref(), "ReplicatedStorage").unwrap();
        let observed = game.doc.dom.insert(storage, InstanceBuilder::new("StringValue")
            .with_name("Observed").with_property("Value", "".to_owned()));
        let script = game.doc.dom.insert(storage, InstanceBuilder::new("LocalScript")
            .with_property("Source", r#"
                local storage = game:GetService("ReplicatedStorage")
                storage.ChildAdded:Connect(function(child)
                    if child.Name == "RoundState" then
                        child:GetAttributeChangedSignal("Active"):Connect(function()
                            storage.Observed.Value ..= tostring(child:GetAttribute("Active")) .. ","
                        end)
                    end
                end)
            "#));
        game.with_live_client(|rt| { rt.run_script(script); rt.dispatch(); }).unwrap();
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"create","id":"1:1","node":{"id":"1:1","class_name":"ReplicatedStorage","parent":null,"properties":{}}}),
            json!({"kind":"create","id":"1:2","node":{"id":"1:2","class_name":"Folder","name":"RoundState","parent":"1:1","properties":{},"attributes_known":true,"attributes":{"Active":false}}}),
            json!({"kind":"attribute","id":"1:2","attribute_update":{"name":"Active","known":true,"value":true}}),
            json!({"kind":"attribute","id":"1:2","attribute_update":{"name":"Active","known":true,"value":false}}),
            json!({"kind":"attribute","id":"1:2","attribute_update":{"name":"Active","known":true,"value":true}}),
        ]);
        assert_eq!(game.doc.prop(observed, "Value"), Some(Variant::String("true,false,true,".into())));
    }

    #[test]
    fn received_value_changes_reach_listeners_in_batch_order() {
        use rbx_dom_weak::{InstanceBuilder, types::Variant};
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let storage = game.doc.find_child(game.doc.dom.root_ref(), "ReplicatedStorage").unwrap();
        let observed = game.doc.dom.insert(storage, InstanceBuilder::new("StringValue")
            .with_name("Observed").with_property("Value", "".to_owned()));
        let script = game.doc.dom.insert(storage, InstanceBuilder::new("LocalScript").with_property("Source", r#"
            local storage = game:GetService("ReplicatedStorage")
            storage.ChildAdded:Connect(function(child)
                if child.Name == "RoundStatus" then
                    child.Changed:Connect(function(value)
                        storage.Observed.Value ..= value .. ":" .. child.Value .. ","
                    end)
                end
            end)
        "#));
        game.with_live_client(|rt| { rt.run_script(script); rt.dispatch(); }).unwrap();
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"create","id":"1:1","node":{"id":"1:1","class_name":"ReplicatedStorage","parent":null,"properties":{}}}),
            json!({"kind":"create","id":"1:2","node":{"id":"1:2","class_name":"StringValue","name":"RoundStatus","parent":"1:1","properties":{"Value":"lobby"}}}),
            json!({"kind":"set","id":"1:2","fields":{"Value":"round"}}),
            json!({"kind":"set","id":"1:2","fields":{"Value":"result"}}),
        ]);
        assert_eq!(game.doc.prop(observed, "Value"), Some(Variant::String("round:round,result:result,".into())));
    }

    #[test]
    fn streamed_out_instance_is_readable_in_removal_callback() {
        use rbx_dom_weak::{InstanceBuilder, types::Variant};
        use rustudio_engine::runtime::RunMode;

        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let storage = game.doc.find_child(game.doc.dom.root_ref(), "ReplicatedStorage").unwrap();
        let observed = game.doc.dom.insert(storage, InstanceBuilder::new("StringValue")
            .with_name("Observed").with_property("Value", "waiting".to_owned()));
        let script = game.doc.dom.insert(storage, InstanceBuilder::new("LocalScript")
            .with_name("RemovedListener").with_property("Source", r#"
                local storage = game:GetService("ReplicatedStorage")
                storage.ChildRemoved:Connect(function(child)
                    if child.Name == "Departing" then
                        storage.Observed.Value = child.Name .. ":" .. tostring(child.Parent == nil)
                    end
                end)
            "#));
        game.with_live_client(|rt| { rt.run_script(script); rt.dispatch(); }).unwrap();
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"create", "id":"1:1", "node":{
                "id":"1:1", "class_name":"ReplicatedStorage", "parent":null, "properties":{}}}),
            json!({"kind":"create", "id":"1:2", "node":{
                "id":"1:2", "class_name":"Folder", "name":"Departing", "parent":"1:1", "properties":{}}}),
        ]);
        crate::live_bridge::replay(&mut game, &changes);
        changes.clear();
        let child = live.referent("1:2").unwrap();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"remove", "id":"1:2"}),
        ]);
        assert!(live.referent("1:2").is_none(), "wire id must no longer resolve");
        assert!(game.doc.exists(child), "callback still needs the instance");
        crate::live_bridge::replay(&mut game, &changes);
        assert_eq!(game.doc.prop(observed, "Value"), Some(Variant::String("Departing:true".into())));
    }

    #[test]
    fn startup_fallback_accounts_exact_serialized_tuple_size() {
        let mut game = crate::game::Game::new(None); // no live runtime
        let mut pending = Pending::default();
        let tuple = json!([["line\nquote\"", "é", 42]]);
        let expected = tuple.to_string().len();
        let event = Event { remote: Ref::new(), args: vec![Xfer::Num(42.0)], size: 0, reliable: true };
        pending.send(&mut game, event, &tuple);
        assert_eq!(pending.queue.len(), 1);
        assert_eq!(pending.bytes, expected);
        assert_eq!(pending.queue.front().unwrap().size(), expected);
        let event = Event { remote: Ref::new(), args: Vec::new(), size: 0, reliable: false };
        pending.send(&mut game, event, &tuple);
        assert_eq!(pending.queue.len(), 1, "unreliable events are still dropped before play");
        assert_eq!(pending.bytes, expected);
        // The encoded-size quota remains enforced independently of the
        // event-count limit, including bytes from JSON escaping.
        let mut large_pending = Pending::default();
        let large_tuple = json!([["\n".repeat(MAX_BYTES)]]);
        assert!(arguments(&large_tuple, &|_| None).is_ok());
        let encoded_size = large_tuple.to_string().len();
        let fit = STARTUP_EVENT_BYTES / encoded_size;
        assert!(fit < STARTUP_EVENT_LIMIT);
        for _ in 0..=fit {
            let event = Event { remote: Ref::new(), args: Vec::new(), size: 0, reliable: true };
            large_pending.send(&mut game, event, &large_tuple);
        }
        assert_eq!(large_pending.queue.len(), fit);
        assert_eq!(large_pending.dropped, 1);
        assert_eq!(large_pending.bytes, fit * encoded_size);
    }

    #[test]
    fn startup_event_burst_stays_bounded_without_old_256_event_drop() {
        let mut pending = Pending::default();
        for n in 0..=STARTUP_EVENT_LIMIT {
            pending.push(Event { remote: Ref::new(), args: vec![Xfer::Num(n as f64)], size: 8, reliable: true });
        }
        assert_eq!(pending.queue.len(), STARTUP_EVENT_LIMIT);
        assert_eq!(pending.dropped, 1);
        assert_eq!(pending.bytes, STARTUP_EVENT_LIMIT * 8);
        for (n, event) in pending.queue.iter().enumerate() {
            assert!(matches!(event, BufferedEvent::Remote(Event { args, .. }) if matches!(args.as_slice(), [Xfer::Num(value)] if *value == n as f64)));
        }
    }

    #[test]
    fn queued_events_precede_immediate_events_when_runtime_becomes_available() {
        use rbx_dom_weak::{InstanceBuilder, types::Variant};
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let storage = game.doc.find_child(game.doc.dom.root_ref(), "ReplicatedStorage").unwrap();
        let remote = game.doc.dom.insert(storage, InstanceBuilder::new("RemoteEvent").with_name("Wire"));
        let observed = game.doc.dom.insert(storage, InstanceBuilder::new("StringValue")
            .with_name("Observed").with_property("Value", "".to_owned()));
        let script = game.doc.dom.insert(storage, InstanceBuilder::new("LocalScript").with_property("Source", r#"
            game.ReplicatedStorage.Wire.OnClientEvent:Connect(function(n)
                game.ReplicatedStorage.Observed.Value ..= tostring(n)
            end)
        "#));
        game.with_live_client(|rt| { rt.run_script(script); rt.dispatch(); }).unwrap();
        let mut pending = Pending::default();
        for n in [1.0, 2.0] {
            pending.push(Event { remote, args: vec![Xfer::Num(n)], size: 10, reliable: true });
        }
        let event = Event { remote, args: vec![Xfer::Num(3.0)], size: 0, reliable: true };
        pending.send(&mut game, event, &json!([[3]]));
        assert!(pending.queue.is_empty());
        assert_eq!(pending.bytes, 0);
        assert_eq!(game.doc.prop(observed, "Value"), Some(Variant::String("123".into())));
    }

    #[test]
    fn remote_queue_sizing_synthetic_benchmark() {
        use std::{hint::black_box, time::Instant};
        // Cost of the eliminated sizing work only, not a full dispatch or a
        // phone benchmark. Compare both loops on the same validated tuples.
        let tuples = [json!([[]]), json!([[1, true, "hello", {"$remote_array": [1, 2, 3]}]]),
            json!([["x".repeat(1024), "line\nquote\""]])];
        for tuple in &tuples {
            assert!(arguments(tuple, &|_| None).is_ok());
            const ITERATIONS: usize = 20_000;
            let start = Instant::now();
            let mut old_bytes = 0usize;
            for _ in 0..ITERATIONS {
                old_bytes += black_box(tuple).to_string().len();
            }
            let old = start.elapsed();
            let start = Instant::now();
            let mut new_bytes = 0usize;
            for _ in 0..ITERATIONS {
                if black_box(false) { new_bytes += black_box(tuple).to_string().len(); }
            }
            let new = start.elapsed();
            black_box((old_bytes, new_bytes));
            eprintln!("remote sizing only: {} JSON bytes, {ITERATIONS} iterations; unconditional {old:?}, no-queue {new:?}", tuple.to_string().len());
        }
    }

    #[test]
    fn startup_queue_is_bounded_and_drops_unreliable_events() {
        let mut pending = Pending::default();
        let remote = Ref::new();
        let event = |reliable| Event { remote, args: vec![Xfer::Num(1.0)], size: 10, reliable };
        pending.push(event(false));
        assert_eq!(pending.queue.len(), 0);
        for _ in 0..=STARTUP_EVENT_LIMIT { pending.push(event(true)); }
        assert_eq!(pending.queue.len(), STARTUP_EVENT_LIMIT);
        assert_eq!(pending.dropped, 1);
        assert_eq!(pending.bytes, STARTUP_EVENT_LIMIT * 10);
    }

    #[test]
    fn flat_server_tuples_keep_zero_args_multiple_args_and_a_single_table() {
        let resolve = |_: &str| None;
        assert!(arguments(&json!([]), &resolve).unwrap().is_empty());
        let multi = arguments(&json!(["Spectate", 2, true, null]), &resolve).unwrap();
        assert_eq!(multi.len(), 4);
        assert!(matches!(&multi[0], Xfer::Str(s) if s == b"Spectate"));
        assert!(matches!(multi[1], Xfer::Num(n) if n == 2.0));
        // One array table passed by the server is one argument, not spread.
        let one_table = arguments(&json!([{"$remote_array":[10, 20]}]), &resolve).unwrap();
        assert_eq!(one_table.len(), 1);
        assert!(matches!(&one_table[0], Xfer::Table(t) if t.len() == 2));
    }

    #[test]
    fn raw_tuple_preserves_nested_table_binary_and_instance() {
        let instance = Ref::new();
        let args = json!([[{"$remote_variant":{"type":12,"value":2.5}},
            {"$remote_variant":{"type":30,"value":[{"$remote_variant":{"type":9,"value":true}}]}},
            {"$remote_variant":{"type":28,"value":{"$ref":"1:9"}}},
            {"$remote_variant":{"type":2,"value":{"$bytes_hex":"00ff"}}}]]);
        let values = arguments(&args, &|id| (id == "1:9").then_some(instance)).unwrap();
        assert!(matches!(values[0], Xfer::Num(n) if n == 2.5));
        assert!(matches!(&values[1], Xfer::Table(t) if matches!((&t[0].0, &t[0].1), (Xfer::Num(n), Xfer::Bool(true)) if *n == 1.0)));
        assert!(matches!(values[2], Xfer::Inst(r) if r == instance));
        assert!(matches!(&values[3], Xfer::Str(s) if s == &[0, 255]));
    }

    #[test]
    fn refuses_unsupported_and_malformed_values_without_shifting_arguments() {
        let resolve = |_: &str| None;
        assert!(arguments(&json!([[1, {"$unknown":2}, 3]]), &resolve).is_err());
        assert!(arguments(&json!([[{"$bytes_hex":"xz"}]]), &resolve).is_err());
        assert!(arguments(&json!([[{"$remote_map":[["x",1],["x",2]]}]]), &resolve).is_err());
        assert!(arguments(&json!([vec![0; MAX_ARGS + 1]]), &resolve).is_err());
        assert!(arguments(&json!([["x".repeat(MAX_BYTES * 2 + 1)]]), &resolve).is_err());
    }

    #[test]
    fn missing_instance_becomes_nil_and_vectors_keep_their_type() {
        let values = arguments(&json!([[{"$ref":"gone"},{"$vector3":[1,2,3]}]]), &|_| None).unwrap();
        assert!(matches!(values[0], Xfer::Nil));
        assert!(matches!(values[1], Xfer::V3(v) if v == Vec3::new(1.0, 2.0, 3.0)));
    }

    #[test]
    fn enum_items_and_rays_round_trip_in_both_directions() {
        let live = rustudio_live::live::Live::new();
        let doc = rustudio_core::doc::Document::new_place();
        let mut budget = MAX_ITEMS;
        // Roblox PartType: Ball = 0, Block = 1, Cylinder = 2.
        let item = LEnumItem::from_value("PartType", 2).expect("PartType.Cylinder in API dump");
        let wire = outbound_value(&Xfer::EnumItem(item.clone()), &live, &doc, 0, &mut budget).unwrap();
        assert_eq!(wire, json!({"$enum":{"type":"PartType","name":"Cylinder","value":2}}));
        match convert(&wire, &|_| None, 0).unwrap() {
            Xfer::EnumItem(back) => assert_eq!(back, item),
            other => panic!("expected EnumItem, got {other:?}"),
        }
        // Inbound from replication's kind-7 variant wrapper.
        let wrapped = json!({"$remote_variant":{"type":7,"value":{"$enum":{"type":"PartType","value":0,"enum_id":4}}}});
        match convert(&wrapped, &|_| None, 0).unwrap() {
            Xfer::EnumItem(back) => {
                assert_eq!(back.enum_type, "PartType");
                assert_eq!(back.value, 0);
                assert_eq!(back.name, "Ball");
            }
            other => panic!("expected EnumItem, got {other:?}"),
        }
        let ray = LRay { origin: Vec3::new(1.0, 2.0, 3.0), direction: Vec3::new(0.0, -5.0, 0.5) };
        let wire = outbound_value(&Xfer::Ray(ray), &live, &doc, 0, &mut budget).unwrap();
        match convert(&wire, &|_| None, 0).unwrap() {
            Xfer::Ray(back) => assert_eq!(back, ray),
            other => panic!("expected Ray, got {other:?}"),
        }
    }

    #[test]
    fn live_on_client_invoke_replies_with_wire_request_id_and_typed_values() {
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        live.apply(&mut game.doc, &[
            json!({"kind":"create", "id":"1:1", "node":{"id":"1:1", "class_name":"ReplicatedStorage", "parent":null, "properties":{}}}),
            json!({"kind":"create", "id":"1:2", "node":{"id":"1:2", "class_name":"RemoteFunction", "name":"Ask", "parent":"1:1", "properties":{}}}),
        ], &mut converter);
        let remote = live.referent("1:2").unwrap();
        game.with_live_client(|rt| {
            rt.lua.load(r#"
                local rf = game:GetService("ReplicatedStorage"):WaitForChild("Ask")
                assert(game:GetService("RunService"):IsStudio() == false, "live client is not Studio")
                rf.OnClientInvoke = function(item, localOnly)
                    assert(typeof(item) == "EnumItem" and item == Enum.PartType.Ball)
                    assert(localOnly == nil, "client-only argument must arrive as nil")
                    return Enum.Material.Neon, Ray.new(Vector3.new(1, 2, 3), Vector3.new(0, -1, 0))
                end
            "#).exec().unwrap();
            rt.dispatch();
        }).unwrap();

        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"sequence":1,"kind":"event","id":"1:2","name":"RemoteOnInvokeClient","arguments":[
                -37,
                [{"$remote_variant":{"type":7,"value":{"$enum":{"type":"PartType","value":0}}}},
                 {"$remote_variant":{"type":28,"value":{"$ref":null}}}]
            ]}),
        ]);
        crate::live_bridge::replay(&mut game, &changes);
        game.play_tick_hidden(1.0 / 60.0, &mut (), false);

        let handover = rustudio_join::live_world::LiveWorld::new();
        flush_outgoing_events(&mut game, &mut live, &handover);
        assert_eq!(handover.pending_client_replies(), 1, "OnClientInvoke queued one reply");
        flush_outgoing_events(&mut game, &mut live, &handover);
        assert_eq!(handover.pending_client_replies(), 1, "reply was not emitted twice");
        // Also verify the exact values `queue_client_reply` received.
        let neon = LEnumItem::from_value("Material", 288).unwrap();
        let mut budget = MAX_ITEMS;
        assert_eq!(
            outbound_value(&Xfer::EnumItem(neon), &live, &game.doc, 0, &mut budget).unwrap(),
            json!({"$enum":{"type":"Material","name":"Neon","value":288}}),
        );
        let _ = remote;
    }

    #[test]
    fn live_tool_equip_unequip_hotbar_and_grip_follow_character() {
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let mut live = rustudio_live::live::Live::new();
        let doc = rustudio_core::doc::Document::new_place();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"create","id":"1:1","node":{"id":"1:1","class_name":"Players","parent":null,"properties":{}}}),
            json!({"kind":"create","id":"1:2","node":{"id":"1:2","class_name":"Player","name":"Me","parent":"1:1","properties":{"UserId":42}}}),
            json!({"kind":"create","id":"1:3","node":{"id":"1:3","class_name":"Backpack","parent":"1:2","properties":{}}}),
            json!({"kind":"create","id":"1:4","node":{"id":"1:4","class_name":"Tool","name":"Lantern","parent":"1:3","properties":{"RequiresHandle":true}}}),
            json!({"kind":"create","id":"1:5","node":{"id":"1:5","class_name":"Part","name":"Handle","parent":"1:4","properties":{
                "Size":{"$vector3":[1,1,2]},
                "CFrame":{"$cframe":{"position":[0,0,0],"rotation_id":2}}
            }}}),
            json!({"kind":"create","id":"1:10","node":{"id":"1:10","class_name":"RemoteEvent","name":"UseGear","parent":"1:4","properties":{}}}),
            json!({"kind":"create","id":"1:6","node":{"id":"1:6","class_name":"Model","name":"Me","parent":null,"properties":{}}}),
            json!({"kind":"create","id":"1:7","node":{"id":"1:7","class_name":"Humanoid","parent":"1:6","properties":{"RigType":0}}}),
            json!({"kind":"create","id":"1:8","node":{"id":"1:8","class_name":"Part","name":"HumanoidRootPart","parent":"1:6","properties":{
                "Anchored":true,"CFrame":{"$cframe":{"position":[0,3,0],"rotation_id":2}}
            }}}),
            json!({"kind":"create","id":"1:9","node":{"id":"1:9","class_name":"Part","name":"Right Arm","parent":"1:6","properties":{
                "CFrame":{"$cframe":{"position":[1.5,4.5,0],"rotation_id":2}}
            }}}),
            json!({"kind":"set","id":"1:1","fields":{"LocalPlayer":{"$ref":"1:2"}}}),
            json!({"kind":"set","id":"1:2","fields":{"Character":{"$ref":"1:6"}}}),
        ]);
        let ws = game.doc.workspace().unwrap();
        let model = live.referent("1:6").unwrap();
        if game.doc.dom.get_by_ref(model).unwrap().parent() != ws {
            game.doc.dom.transfer_within(model, ws);
        }
        crate::live_bridge::replay(&mut game, &changes);
        let ctx = egui::Context::default();
        game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        game.with_live_client(|rt| {
            rt.lua.load(r#"assert(game:GetService("Players").LocalPlayer.Character ~= nil, "live character bound")"#).exec().unwrap();
        }).unwrap();

        // Client EquipTool → tool moves into character, Equipped fires with
        // Parent already the character, hotbar marks it active.
        game.with_live_client(|rt| {
            rt.lua.load(r#"
                local lp = game:GetService("Players").LocalPlayer
                local tool = lp.Backpack:WaitForChild("Lantern")
                _G.events = {}
                tool.Equipped:Connect(function()
                    table.insert(_G.events, "equipped:" .. tostring(tool.Parent == lp.Character))
                end)
                tool.Activated:Connect(function() tool.UseGear:FireServer("use") end)
                tool.Unequipped:Connect(function()
                    table.insert(_G.events, "unequipped:" .. tostring(tool.Parent == lp.Backpack))
                end)
                lp.Character.Humanoid:EquipTool(tool)
            "#).exec().unwrap();
            rt.dispatch();
        }).unwrap();
        game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        let tool = live.referent("1:4").unwrap();
        let handle = live.referent("1:5").unwrap();
        let arm = live.referent("1:9").unwrap();
        assert_eq!(game.doc.dom.get_by_ref(tool).unwrap().parent(), model, "tool parented into character on equip");
        let first_grip = rustudio_engine::tool_grip::right_grip_of(&game.doc, tool).expect("classic R6 tool creates RightGrip");
        let hotbar = game.play_hotbar();
        assert_eq!(hotbar.len(), 1);
        assert_eq!(hotbar[0].0, "Lantern");
        assert!(hotbar[0].2, "hotbar highlights the equipped tool");
        // Handle was posed relative to the right arm's grip, not left at origin.
        let arm_pos = rustudio_render::scene::xform_of(&game.doc, arm).unwrap().pos;
        let handle_pos = rustudio_render::scene::xform_of(&game.doc, handle).unwrap().pos;
        assert!((handle_pos - arm_pos).length() < 4.0, "handle follows hand grip: arm={arm_pos:?} handle={handle_pos:?}");

        // UnequipTools → back into Backpack (previously stayed in character in live mode).
        game.with_live_client(|rt| {
            rt.lua.load(r#"game:GetService("Players").LocalPlayer.Character.Humanoid:UnequipTools()"#).exec().unwrap();
            rt.dispatch();
        }).unwrap();
        game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        let bp = live.referent("1:3").unwrap();
        assert_eq!(game.doc.dom.get_by_ref(tool).unwrap().parent(), bp, "unequipped tool returned to Backpack");
        assert_ne!(game.doc.dom.get_by_ref(first_grip).map(|w| w.parent()), Some(arm), "old RightGrip removed from hand");
        assert!(!game.play_hotbar()[0].2, "hotbar no longer highlights it");
        game.with_live_client(|rt| {
            let ev: Vec<String> = rt.lua.globals().get::<mlua::Table>("_G").unwrap()
                .get::<mlua::Table>("events").unwrap()
                .sequence_values::<String>().collect::<mlua::Result<Vec<_>>>().unwrap();
            assert!(ev.iter().any(|s| s == "equipped:true"), "{ev:?}");
            assert!(ev.iter().any(|s| s == "unequipped:true"), "{ev:?}");
        }).unwrap();

        // Exercise the same local Tool a second time: classic gears can fail
        // specifically after an unequip/re-equip cycle.
        game.with_live_client(|rt| {
            rt.lua.load(r#"local lp = game:GetService("Players").LocalPlayer; lp.Character.Humanoid:EquipTool(lp.Backpack.Lantern)"#).exec().unwrap();
            rt.dispatch();
        }).unwrap();
        game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        assert_eq!(game.doc.dom.get_by_ref(tool).unwrap().parent(), model, "re-equipped tool returns to character");
        let second_grip = rustudio_engine::tool_grip::right_grip_of(&game.doc, tool).expect("classic R6 tool recreates RightGrip");
        assert_ne!(first_grip, second_grip, "re-equip must not reuse the detached weld");
        assert!(game.play_hotbar()[0].2, "re-equipped tool highlighted");
        let arm_pos = rustudio_render::scene::xform_of(&game.doc, arm).unwrap().pos;
        let handle_pos = rustudio_render::scene::xform_of(&game.doc, handle).unwrap().pos;
        assert!((handle_pos - arm_pos).length() < 4.0, "re-equipped handle follows hand: {handle_pos:?}");
        // A gear's local activation handler may also send an ordinary
        // RemoteEvent. Verify that independent route.
        game.with_live_client(|rt| {
            rt.fire(tool, "Activated", vec![]);
            rt.dispatch();
        }).unwrap();
        let handover = rustudio_join::live_world::LiveWorld::new();
        flush_outgoing_events(&mut game, &mut live, &handover);
        assert_eq!(handover.pending_remote_events(), 1, "gear activation handler queues its RemoteEvent");
        // The server can correct a locally equipped Tool back to Backpack.
        // This must release the local weld and must not echo another parent
        // write back to the server.
        changes.clear();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"set","id":"1:4","fields":{"Parent":"1:3"}}),
        ]);
        crate::live_bridge::replay(&mut game, &changes);
        game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        assert_eq!(game.doc.dom.get_by_ref(tool).unwrap().parent(), bp, "server correction returns tool to Backpack");
        assert_ne!(game.doc.dom.get_by_ref(second_grip).map(|w| w.parent()), Some(arm), "server correction removes local RightGrip");
        game.with_live_client(|rt| {
            let w = rt.world_mut().unwrap();
            assert!(!w.outbox.iter().any(|m| matches!(&m.kind, rustudio_engine::runtime::RemoteKind::ToolParent(_))), "server correction must not echo");
        }).unwrap();

        // Server-initiated equip (replicated Parent change into character).
        changes.clear();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"set","id":"1:4","fields":{"Parent":"1:6"}}),
        ]);
        crate::live_bridge::replay(&mut game, &changes);
        game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        assert!(game.play_hotbar()[0].2, "server-equipped tool is tracked and highlighted");
        let arm_pos = rustudio_render::scene::xform_of(&game.doc, arm).unwrap().pos;
        let handle_pos = rustudio_render::scene::xform_of(&game.doc, handle).unwrap().pos;
        assert!((handle_pos - arm_pos).length() < 4.0, "server-equipped handle posed at hand: {handle_pos:?}");
        changes.clear();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"set","id":"1:4","fields":{"Parent":"1:3"}}),
        ]);
        crate::live_bridge::replay(&mut game, &changes);
        game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        assert!(!game.play_hotbar()[0].2, "server-unequipped tool released");
        game.with_live_client(|rt| {
            let ev: Vec<String> = rt.lua.globals().get::<mlua::Table>("_G").unwrap()
                .get::<mlua::Table>("events").unwrap()
                .sequence_values::<String>().collect::<mlua::Result<Vec<_>>>().unwrap();
            assert_eq!(ev.iter().filter(|s| s.as_str() == "equipped:true").count(), 3, "{ev:?}");
            assert_eq!(ev.iter().filter(|s| s.as_str() == "unequipped:true").count(), 3, "{ev:?}");
        }).unwrap();
    }

    #[test]
    fn live_client_has_player_gui_before_scripts_and_is_not_studio() {
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        game.with_live_client(|rt| {
            rt.lua.load(r#"
                local lp = game:GetService("Players").LocalPlayer
                assert(lp ~= nil, "LocalPlayer bound")
                local gui = lp:FindFirstChildOfClass("PlayerGui")
                assert(gui ~= nil, "local PlayerGui exists before server container arrives")
                assert(game:GetService("RunService"):IsStudio() == false)
                assert(game:GetService("RunService"):IsClient() == true)
            "#).exec().unwrap();
        }).unwrap();
    }

    #[test]
    fn live_right_grip_flushes_create_prop_and_remove_with_session_scope() {
        use rustudio_engine::runtime::RunMode;
        let mut game = crate::game::Game::new(None);
        game.start_play(RunMode::Client, &mut (), false, None);
        let mut live = rustudio_live::live::Live::new();
        let mut converter = rustudio_live::snapshot::ValueConverter::default();
        let mut pending = Pending::default();
        let mut changes = Vec::new();
        apply_ordered(&mut game, &mut live, &mut converter, &mut pending, &mut changes, &[
            json!({"kind":"create","id":"1:1","node":{"id":"1:1","class_name":"Players","parent":null,"properties":{}}}),
            json!({"kind":"create","id":"1:2","node":{"id":"1:2","class_name":"Player","name":"Me","parent":"1:1","properties":{"UserId":42}}}),
            json!({"kind":"create","id":"1:3","node":{"id":"1:3","class_name":"Backpack","parent":"1:2","properties":{}}}),
            json!({"kind":"create","id":"1:4","node":{"id":"1:4","class_name":"Workspace","parent":null,"properties":{}}}),
            json!({"kind":"create","id":"1:5","node":{"id":"1:5","class_name":"Model","name":"Me","parent":"1:4","properties":{}}}),
            json!({"kind":"create","id":"1:6","node":{"id":"1:6","class_name":"Humanoid","parent":"1:5","properties":{}}}),
            json!({"kind":"create","id":"1:7","node":{"id":"1:7","class_name":"Part","name":"Right Arm","parent":"1:5","properties":{}}}),
            json!({"kind":"create","id":"1:8","node":{"id":"1:8","class_name":"Tool","name":"Sword","parent":"1:3","properties":{}}}),
            json!({"kind":"create","id":"1:9","node":{"id":"1:9","class_name":"Part","name":"Handle","parent":"1:8","properties":{}}}),
            json!({"kind":"set","id":"1:1","fields":{"LocalPlayer":{"$ref":"1:2"}}}),
            json!({"kind":"set","id":"1:2","fields":{"Character":{"$ref":"1:5"}}}),
        ]);
        let ws = game.doc.workspace().unwrap();
        let model = live.referent("1:5").unwrap();
        if game.doc.dom.get_by_ref(model).unwrap().parent() != ws {
            game.doc.dom.transfer_within(model, ws);
        }
        crate::live_bridge::replay(&mut game, &changes);

        let handover = rustudio_join::live_world::LiveWorld::new();
        handover.set_counters(rustudio_join::live_world::Counters { self_peer: 7, ..Default::default() });

        // Equip tool -> queues RightGripCreate and registers "7:1" in Live.
        game.with_live_client(|rt| {
            rt.lua.load(r#"
                local lp = game:GetService("Players").LocalPlayer
                lp.Backpack.Sword.Parent = lp.Character
            "#).exec().unwrap();
            rt.dispatch();
        }).unwrap();
        flush_outgoing_events(&mut game, &mut live, &handover);
        assert_eq!(handover.pending_right_grip_ops(), (1, 0, 0));
        let tool = live.referent("1:8").unwrap();
        let weld = rustudio_engine::tool_grip::right_grip_of(&game.doc, tool).expect("RightGrip created");
        assert_eq!(live.id_of(weld), Some("7:1"));
        assert!(!game.doc.replicated_peer.contains_key(&weld));

        // Animate Tool.Grip -> queues RightGripChange.
        game.with_live_client(|rt| {
            rt.lua.load(r#"
                local lp = game:GetService("Players").LocalPlayer
                lp.Character.Sword.Grip = CFrame.new(0, 0.5, -1) * CFrame.Angles(0, math.rad(45), 0)
            "#).exec().unwrap();
            rt.dispatch();
        }).unwrap();
        flush_outgoing_events(&mut game, &mut live, &handover);
        assert_eq!(handover.pending_right_grip_ops(), (1, 1, 0));

        // Unequip tool -> queues RightGripRemove and unregisters "7:1".
        game.with_live_client(|rt| {
            rt.lua.load(r#"
                local lp = game:GetService("Players").LocalPlayer
                lp.Character.Sword.Parent = lp.Backpack
            "#).exec().unwrap();
            rt.dispatch();
        }).unwrap();
        flush_outgoing_events(&mut game, &mut live, &handover);
        assert_eq!(handover.pending_right_grip_ops(), (1, 1, 1));
        assert_eq!(live.id_of(weld), None);
    }
}

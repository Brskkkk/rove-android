//! **Telling a live client's runtime what its own document just did.**
//!
//! Play Solo replicates through `replicate::apply`, which is a `Runtime` call:
//! every instance copied in is parented by `apply_parent_replicated`, so
//! `ChildAdded`, `DescendantAdded` and `AncestryChanged` fire, scripts that
//! arrive where they run are collected, and the world a `LocalScript` walks is
//! the world it was handed.
//!
//! A live join does not have that. `rustudio_live::Live::apply` writes the
//! document *directly* — that is what makes applying a 4096-row patch a memcpy
//! rather than a geometry rebuild — and the client's `Runtime` therefore never
//! heard about any of it. The consequences were exactly the reports:
//!
//! * the player's `Character` arrives after `start_play`, with `Animate` and
//!   `Health` inside it, and no `PlayerModule` was ever told the character
//!   exists, so the character slid around unanimated;
//! * a tool replicated into the `Backpack` never appeared in it;
//! * a `PlayerGui` screen replicated in was drawn (the editor reads the
//!   document for that) but its scripts never started;
//! * every `ChildAdded` in the place — which is how most Roblox code is
//!   written — was never fired.
//!
//! This module replays `Live`'s own record of what it did
//! ([`LiveChange`]) through the client runtime, which is where the signals
//! come from. It is deliberately *not* a second replication path: the document
//! is already right, and nothing here writes a property or a parent a second
//! time. It fires the signals and starts the scripts.

use rbx_dom_weak::types::Ref;
use rustudio_live::live::LiveChange;

use crate::game::Game;

/// Replay one batch's worth of document changes through the live client's
/// runtime.
///
/// A no-op unless a `RunMode::Client` session is playing: before `start_play`
/// there is no client runtime to tell, and in any other mode the join's window
/// is not the thing owning the document.
fn replay_inner(game: &mut Game, changes: &[LiveChange]) -> Option<Vec<(Ref, usize)>> {
    let _scope = rustudio_core::bench::scope("live_replay");
    if changes.is_empty() {
        return None;
    }
    let live = game
        .play
        .as_ref()
        .is_some_and(|s| s.mode == rustudio_engine::runtime::RunMode::Client);
    if !live {
        return None;
    }
    // Collect departing subtrees first only if this batch contains any Removals.
    let mut departing = std::collections::HashSet::new();
    for change in changes {
        if let LiveChange::Removed { child, .. } = *change {
            if game.doc.exists(child) {
                departing.extend(game.doc.dom.descendants_of(child).map(|i| i.referent()));
            }
        }
    }
    let departing_animators: std::collections::HashSet<Ref> = if departing.is_empty() {
        std::collections::HashSet::new()
    } else {
        departing
            .iter()
            .copied()
            .filter(|r| game.doc.class_of(*r).is_some_and(|c| c == "Animator"))
            .collect()
    };
    let mut created: Vec<Ref> = Vec::new();
    let mut sounds: std::collections::HashSet<Ref> = std::collections::HashSet::new();
    let mut animation_slots = Vec::new();
    let mut copied_children = Vec::new();
    let mut copied_code = Vec::new();
    for (idx, change) in changes.iter().enumerate() {
        match *change {
            LiveChange::Created { child, .. } => {
                created.push(child);
                if !departing.contains(&child) {
                    if let Some(i) = game.doc.dom.get_by_ref(child) {
                        if i.class == "Animator" {
                            animation_slots.extend(i.properties.keys().filter_map(|name| {
                                rustudio_engine::anim_replicate::is_slot_prop(name.as_str())
                                    .map(|slot| (child, slot))
                            }));
                        }
                    }
                    if let Some(copied) = game.sync_live_template_child(child) {
                        copied_children.push((idx, copied));
                    }
                }
            }
            LiveChange::Reparented { child, .. } if !departing.contains(&child) => {
                if let Some(copied) = game.sync_live_template_child(child) {
                    copied_children.push((idx, copied));
                }
            }
            LiveChange::ScriptCode { script } if !departing.contains(&script) => {
                if let Some(copy) = game.sync_live_template_code(script) {
                    copied_code.push(copy);
                }
            }
            LiveChange::Property { instance, name } => {
                let s = name.as_str();
                if (s == "Playing" || s == "SoundId")
                    && game.doc.class_of(instance).is_some_and(|c| c == "Sound")
                {
                    sounds.insert(instance);
                } else if let Some(slot) = rustudio_engine::anim_replicate::is_slot_prop(s) {
                    if !departing.contains(&instance)
                        && game.doc.class_of(instance).is_some_and(|c| c == "Animator")
                    {
                        animation_slots.push((instance, slot));
                    }
                }
            }
            _ => {}
        }
    }
    game.with_live_client(|rt| {
        if !departing_animators.is_empty() {
            rustudio_engine::anim_replicate::forget_live(&rt.lua, &departing_animators);
        }
        let mut copied_iter = copied_children.into_iter().peekable();
        for (idx, change) in changes.iter().enumerate() {
            let copied = match copied_iter.peek() {
                Some(&(ci, _)) if ci == idx => copied_iter.next().map(|(_, c)| c),
                _ => None,
            };
            match *change {
                // **A create is a parent edge, not a new instance.** The
                // instance is already in the document (with all of its
                // properties, which `Live` converted in one pass). What the
                // runtime has to do is what a `Parent` write does: fire
                // `ChildAdded`/`DescendantAdded` on the ancestors, and queue any
                // script in the subtree that now runs here. `notify_parent` is
                // that path for an instance it has never seen — it does not
                // write the parent, it *reports* the one the document has.
                LiveChange::Created { child, parent } => {
                    // Destroyed again later in the same batch: nothing to
                    // report, and `notify_parent` would name a ref the document
                    // no longer has.
                    if rt.has(child) && !departing.contains(&child) {
                        // Before the signals: a ChildAdded handler reads the
                        // posed parts, as after a script's Parent write.
                        rt.pose_streamed_enter(child, Ref::none());
                        rt.notify_created_refs(child);
                        rt.notify_live_sound(child, false);
                        rt.notify_parent(child, Ref::none(), parent, vec![child]);
                        rt.reconcile_received_tool_parent(child, Ref::none(), parent);
                        rt.reconcile_received_tool_handle(child);
                        rt.reconcile_received_right_grip(child);
                        // Every create has its own record, even if its parent
                        // arrived in this batch. Queue just this instance; a
                        // reparent of an existing subtree below still walks it.
                        rt.start_created_script(child);
                    }
                }
                LiveChange::Reparented { child, old, new } => {
                    if rt.has(child) && !departing.contains(&child) {
                        rt.pose_streamed_enter(child, old);
                        rt.notify_parent(child, old, new, vec![child]);
                        rt.reconcile_received_tool_parent(child, old, new);
                        rt.reconcile_received_tool_handle(child);
                        rt.reconcile_received_right_grip(child);
                        rt.start_scripts_in(child);
                    }
                }
                // A live removal detaches the subtree rather than freeing it
                // before callbacks can inspect their ChildRemoved argument.
                // The runtime fires the hierarchy signals, stops departing
                // scripts, and tracks the subtree for normal Lua-aware GC.
                LiveChange::Removed { child, old } => {
                    if rt.has(child) {
                        rt.notify_streamed_out(child, old);
                    }
                }
                LiveChange::Property { instance, name } => {
                    // Count ordinary Sound property writes before filtering.
                    // Playback can also arrive as a separate server event;
                    // lack of a Playing property write does not rule that out.
                    if sounds.contains(&instance)
                        && (name.as_str() == "Playing" || name.as_str() == "SoundId")
                    {
                        log::info!(
                            "audio: replicated {} write arrived (in the runtime: {})",
                            name.as_str(),
                            rt.has(instance),
                        );
                    }
                    // Character lifecycle is delivered separately by player
                    // binding, but the replicated property change must not
                    // wait for a Humanoid (or disappear for non-local players).
                    if rt.has(instance) {
                        if name.as_str() == "Playing" || name.as_str() == "SoundId" {
                            rt.notify_live_sound(instance, name.as_str() == "SoundId");
                        }
                        let hidden_anim_slot = rustudio_engine::anim_replicate::is_slot_prop(name.as_str())
                            .is_some_and(|slot| animation_slots.contains(&(instance, slot)));
                        if !hidden_anim_slot { rt.notify_prop(instance, name.as_str()); }
                        match name.as_str() {
                            "Grip" => rt.reconcile_received_tool_grip(instance),
                            "Part1" => rt.reconcile_received_right_grip(instance),
                            _ => {}
                        }
                    }
                }
                LiveChange::Attribute { instance, name } => {
                    if rt.has(instance) { rt.notify_attribute(instance, name.as_str()); }
                }
                LiveChange::Health { instance, old_bits, new_bits } => {
                    if rt.has(instance) {
                        rt.notify_health(instance, f32::from_bits(old_bits), f32::from_bits(new_bits));
                    }
                }
                LiveChange::TeamMembership { player, old, new } => {
                    if rt.has(player) {
                        if old.is_some() && rt.has(old) { rt.fire(old, "PlayerRemoved", vec![rt.inst(player)]); }
                        if new.is_some() && rt.has(new) { rt.fire(new, "PlayerAdded", vec![rt.inst(player)]); }
                    }
                }
                LiveChange::ScriptCode { script } => {
                    if rt.has(script) {
                        rt.start_scripts_in(script);
                    }
                }
            }
            if let Some((child, parent, subtree)) = copied {
                if rt.has(child) && rt.has(parent) {
                    rt.notify_parent(child, Ref::none(), parent, subtree);
                    rt.start_scripts_in(child);
                }
            }
        }
        for script in copied_code {
            if rt.has(script) {
                rt.start_scripts_in(script);
            }
        }
        // Always invoke `sync_live` even when `animation_slots` is empty:
        // it also retries deferred `OnCombinedUpdate` / slot mirrors once a
        // rig finishes parenting into Workspace, releases destroyed animators,
        // and stops remote mirrors once `LocalPlayer.Character` arrives.
    });
    // A Sound that is already `Playing = true` when it replicates reports no
    // `Playing` change, so nothing starts it: the world's music and ambience
    // stayed silent. Asked after the runtime is released (starting a sound
    // touches the audio, not this runtime).
    for child in created {
        if game.doc.exists(child) && !departing.contains(&child) {
            game.note_live_sound(child);
        }
    }
    Some(animation_slots)
}

/// Replay one batch's worth of document changes through the client runtime,
/// ending with the animator sync and Luau dispatch.
pub(crate) fn replay(game: &mut Game, changes: &[LiveChange]) {
    if let Some(slots) = replay_inner(game, changes) {
        flush_live(game, slots);
    }
}

/// Replay's firing half only: signals queue in wire order, but no animator
/// sync or dispatch runs. Returns the animator slots `flush_live` owes the
/// runtime (`None` when nothing fired), so a caller splitting a chunk at
/// many signal positions — a join backlog — dispatches once at the chunk
/// boundary instead of at every split.
pub(crate) fn replay_queued(
    game: &mut Game,
    changes: &[LiveChange],
) -> Option<Vec<(Ref, usize)>> {
    replay_inner(game, changes)
}

/// The deferred half of `replay`: animator sync (always, even with no slots
/// — it also retries deferred mirrors), then the Luau dispatch.
pub(crate) fn flush_live(game: &mut Game, animation_slots: Vec<(Ref, usize)>) {
    let live = game
        .play
        .as_ref()
        .is_some_and(|s| s.mode == rustudio_engine::runtime::RunMode::Client);
    if !live {
        return;
    }
    game.with_live_client(|rt| {
        rustudio_engine::anim_replicate::sync_live(&rt.lua, animation_slots);
        rt.dispatch();
    });
}

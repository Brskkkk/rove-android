# Faithfulness findings, 2026-12-14

> **Draft.** Read from two external references; no code was copied from
> either. Claims need device verification before they are called parity.

Sources:

* `docs/rove-docs.md` — the decoded wire format as a working client implements
  it: top-level packets, `ID_DATA` item layouts (0..=43), property types
  (0..=71) including the `ID_ISR` variants, `AnimTrack*` slots
  (PropertyType 65/66/67).
* The 2026 macOS Studio decompilation under `/tmp/rbxstudio` (`rbx/`,
  `humanoid/`, `animation/`, `network/`, `physics/`). Symbol names and
  reconstructed control flow are clues, not a specification.

Method: take a behaviour our client implements, find the rule in the
decompiled class, and compare. Everything below was checked that way. Items
with a commit hash were changed; items without one already matched.

## Divergences found and fixed

| Behaviour | Engine rule | What we did | Where |
|---|---|---|---|
| Assembly scope | A `WeldConstraint` initialises through `createKernelJoint`, which keeps `CFrame0 = Part0.CFrame⁻¹ · Part1.CFrame` and joins two *primitives of one world root*; `Model` membership plays no part | Carried only the character model's own parts, so a model cloned beside the body and Motor6D'd to it kept its parts at creation-time CFrames — "it followed, but it was off" | `dbdd19f`, `c9df91b` (`Rig::refresh_attached`) |
| A replayed animation | The play state has **no** generation counter: `bool playing + f32 speed + f64 ref_step` (PropertyType 65), and `Animator::computeTimePositionFromRefStepId` is `speed·(step_now − ref_step)/240` (0x1058d8f14), inverse at 0x1058d8f4e. A replay re-anchors `ref_step` | Restarted a mirrored track only when our own `play_gen` (three padding bytes) moved, which a real server never writes: the first emote played, every replay was read as "no change" | `9fb6a57` (`anim_replicate::reanchor_time`) |
| `PropertyType 8` | Documented as the engine's `ContentId` in compressed form (`u8 hdr` = prefix index `hdr>>1`, `zigzag64` when `hdr & 1`, else a string); type 33 is `BinaryString` | Read only as `len + bytes`; an odd `hdr` would have swallowed the rest of the item loop rather than one value | `6539026` |
| `Humanoid:PlayEmote` | `playEmoteLua` resolves the name in the Humanoid's `HumanoidDescription` ("No emote exists with name %s"), then `playEmoteInternal` checks, in order: play-client context ("You can only play emotes on the client"), `Players.LocalPlayer == GetPlayerFromCharacter(model)` ("…for the LocalPlayer"), `RigType == R15` ("…only supported for R15 characters"), and only then plays the track on the Animator | No checks at all, and raised "Character has no Animate script" whenever the character carried no `Animate` — which a character streamed from a real server never does here (the real client's `Animate` comes from its CoreScripts), so every live emote failed there | `8fec8da` (`domains/anim_lib.luau`) |

## Checked and already faithful

* **Accoutrement placement order** — the accessory's own joint first, then
  `RigidConstraint.Attachment1`, then the first Handle `Attachment` matched by
  name, then nothing (`Humanoid::scaleAccessory`). `rig::attach_accessories`
  matches, including rejecting an identity `C0·C1⁻¹`.
* **Kernel joint capture timing** — a `WeldConstraint` that arrives without a
  stored `CFrame0` (the wire carries neither `State` nor `CFrame0`) takes its
  offset from the parts' frames at activation (`runtime::weld_snaps`), which is
  when `createKernelJoint` would.
* **`AnimTrack*` slot decoding on the live path** — `sync_live_slot` reads the
  **wire** order (`playing` at byte 0, `speed` at 1, `ref_step` at 5;
  `looped` at 0 and `priority` at 1 for metadata; `weight`/`fade` at 0/4 for
  weight), which is the documented layout and the opposite of the studio
  in-memory order.
* **Property-type coverage** — every documented id has a decoder arm except
  `0` (nil, handled at the variant layer), `23`/`45` (unused) and `64`
  (reserved).
* **`ID_DATA` item coverage** — every item the docs list from 0x01 to 0x29 has
  a decoder arm with an exact-length test.
* **`ParticleEmitter:Emit(n)` default** — 16 when the argument is missing
  (`api-dump.json`), and the receive path reads the event's argument, not the
  id.
* **Emote resolution source** — the name comes from the Humanoid's own
  `HumanoidDescription` (`GetEmotes`), as `playEmoteLua` does.
* **A replicated `Sound.Playing` write is a property assignment, not
  `Play()`.** `LegacySoundImpl::playingUpdatedFromServer` (0x106607b48) sets
  the hidden `PlayingSetOnly` boolean and calls `setIsPlaying`, which reloads
  only when turning on, then pauses/resumes the playback channel and raises
  `Playing` — the position survives, and nothing restarts from zero.
  `runtime::notify_live_sound` maps `true`→`Play`/`Resume` and `false`→`Pause`
  off the property, and `notify_live_sound_playing` (the hidden boolean) does
  the same without manufacturing events. A `TimePosition` write seeks the
  channel and raises `TimePosition` only when the value actually changed
  (`timePositionUpdatedFromServer`, 0x106607b70).

## Divergences found and still open

1. **Server-driven tracks on our own Animator are dropped**
   (`anim_replicate::sync_live_slot` → `forget_live`). The real client shows a
   track the server started on the local character; we assume the local
   `Animate` script owns the rig and discard the slot. Counted now as
   `anim_slot_own_dropped` so a capture can show whether it happens. Fixing it
   needs the echo of our own published tracks filtered out (`RemoteTracks`),
   else movement animations play twice.
2. **`AnimTrackWeight`'s own `ref_step` is ignored.** The fade is a state, not
   a duration: `Animator::evalWeight` / `computeRemainingFadeTime` (0x1058d8f8a
   / 0x1058d9004) subtract `(step_now − ref_step)/240` from the fade time, so
   a fade received late should be shorter than the slot says. We apply the
   slot's fade as received.
3. **Play-mode slots use a private layout** (16 bytes: seconds, speed,
   playing, 3 bytes of generation) while the wire is 13 bytes with a step
   anchor. Self-consistent, but two layouts for one concept is what caused the
   replay bug; consolidating on the wire layout would remove the class.
4. **Server-made `ParticleEmitter`s draw nothing** — still unexplained. The
   receive path is fine (the emit arrives as `ID_DATA` item 7, an event
   invocation on the emitter) and the draw path now counts its exits per frame
   (`fx_emit_list`, `fx_emit_nohost`, `fx_emit_off`, `fx_emit_far`,
   `fx_emit_empty`). The Studio graphics-side `CustomEmitter::requestEmit(int)`
   in this slice does not even read its count argument, so the decompile adds
   nothing there.
5. **Prompt selection** — no `MaxPromptsVisible`, no indicator publication
   (`ENGINE-FIDELITY-AUDIT.md` already records this).
6. **`api_stubs.rs` is a defaults table, not a gap list.** Reading it as
   evidence of a missing implementation is a trap: `PlayEmote` looked stubbed
   and is implemented in `anim_lib.luau`. Before calling something missing,
   grep the `.luau` domains too.

## Next candidates (unchecked, cheap to check)

* `Sound` start/stop rules: which property writes start, restart or stop a
  replicated `Sound` (the class does not appear in this decompile slice, so it
  needs another capture or the 2020 RCCService artifact).
* `Tool` / `RightGrip`: `Humanoid` names `getGrip` only for the `Weld` placed
  on equip; a game that ships its own grip weld is a separate case.
* `Explosion` and `Fire`/`Smoke`/`Sparkles` — legacy effects, drawn from class
  defaults we take from Studio 0.745.
* `Humanoid` state on *received* characters: we interpolate and do not run the
  state machine for them, which is the danger of anything reading
  `Humanoid:GetState()` on another player.

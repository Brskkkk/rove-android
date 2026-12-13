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

## Divergences found and fixed, second pass

| Behaviour | Engine rule | What we did | Where |
|---|---|---|---|
| A server's track on *our own* Animator | A replicated play state is applied to the local player's Animator like any other rig's: that is how a server-side `LoadAnimation(...):Play()` on a player's character reaches that player | The live reader dropped every slot whose Animator sat inside the local character, assuming the local `Animate` script owned it — so a server-driven emote or cutscene on your own character never played | `anim_replicate::sync_live_slot` (now counted as `anim_slot_own_applied`) |
| A fade already in progress | `Animator::computeRemainingFadeTime` measures what is left of a fade from the weight slot's own reference step: `fade − (step_now − ref_step)/240`. The fade is a state, not a duration | Took the slot's `fade` as a duration starting now, so a weight change received late faded longer than the engine would | `anim_replicate` (`sync_live_slot`, with a `ServerClock` estimate origin-ed on the last play state received) |
| Play-mode slot layouts | The wire's `PropertyType 65/66/67`: `u8 playing, f32 speed, f64 ref_step` (13 B), `u8 looped, i16 priority` (3 B), `f32 weight, f32 fade, f64 ref_step` (16 B) | Stored a private 16-byte play state (`f64 seconds, f32 speed, u8 playing, 24-bit generation`) and a private metadata order — two sets of meanings for one concept, and the generation byte is what hid the replay bug for so long | `anim_replicate` (`play_state`/`weight`/`metadata`, `publish`, `sync_slot`) |
| `MaxPromptsVisible` | At most that many prompts are reported shown (`ProximityPromptService`, measured default 16) | Every selected prompt was reported, however many there were | `domains/gui_input.luau` (`publish_prompts`) |
| Indicators | A prompt in range that is not the selected one gets an *indicator*: `IndicatorShown`/`IndicatorHidden` on the prompt and on the service, capped by `MaxIndicatorsVisible` (measured default 16); a `Style = Custom` prompt is drawn by the game and gets no built-in indicator | The events existed in the signal table but were never fired | `domains/gui_input.luau` (`select_prompts` now also hands back the eligible candidates) |

## Divergences found and still open

1. **Server-made `ParticleEmitter`s draw nothing** — still unexplained, and this one
   cannot be settled by reading: the receive path is right (the emit arrives as
   `ID_DATA` item 7, an event invocation on the emitter) and the frame loop counts
   each way an emitter can leave without drawing (`fx_emit_list`, `fx_emit_nohost`,
   `fx_emit_off`, `fx_emit_far`, `fx_emit_empty`, plus `fx_emit_lost` for particles
   over budget), and now also counts effect entries the mark journal adds and
   drops (`fx_refresh_added`, `fx_refresh_dropped`) and the list size on a rebuild
   (`fx_refresh_list`). A capture therefore separates the two halves: a listed
   emitter that draws nothing leaves through one of `frame`'s exits (no host ⇒
   the parent part is never posed, `off` ⇒ configuration, `far` ⇒ distance),
   while an emitter that never reaches the list is a streaming or mark-journal
   problem (`fx_refresh_list` = 0 for a world that has emitters). The Studio side
   adds nothing — its `CustomEmitter::requestEmit(int)` never reads the count.
2. **`ProximityPrompt.MaxIndicatorDistance` is not applied.** Its documented rule
   (0 means "use `MaxActivationDistance`") is not something I could confirm from the
   decompile, so indicators currently use the activation distance. Worth a device
   check before implementing.
3. **Prompt selection has no `Style` gate on `PromptShown`**: a `Custom` prompt still
   fires `PromptShown`/`PromptHidden` (only the indicator is skipped). Whether the
   engine suppresses the events as well is unverified.
4. **A live session still starts a received track at zero** instead of at the
   position its reference step implies, because the server's step clock is not
   shared. The clock estimate this pass added is used only for a fade's remaining
   time (a difference of two server-side steps, so no shared origin is needed).
5. **`api_stubs.rs` is a defaults table, not a gap list.** Reading it as evidence of
   a missing implementation is a trap: `PlayEmote` looked stubbed and is implemented
   in `anim_lib.luau`, and the prompt signal table already had
   `IndicatorShown`/`IndicatorHidden` while nothing ever fired them. Before calling
   something missing, grep the `.luau` domains too.

## Next candidates (unchecked, cheap to check)

* `Sound` start/stop rules for a *replicating* property write beyond `Playing`
  (`TimePosition` seeks; `PlaybackSpeed`, `Looped`, `Volume` are ordinary writes).
* `Tool` / `RightGrip`: `Humanoid` names `getGrip` only for the `Weld` placed on
  equip; a game that ships its own grip weld is a separate case.
* `Explosion` and `Fire`/`Smoke`/`Sparkles` — legacy effects, drawn from class
  defaults taken from Studio 0.745.
* `Humanoid` state on *received* characters: we interpolate and do not run the state
  machine for them, which is the danger of anything reading `Humanoid:GetState()` on
  another player.

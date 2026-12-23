# Work state

## Current status (2026-12-22)

Branch `arena/ee236e70-rove-android`, version 0.5.2. The sandbox has no
Rust/JDK/Android SDK: **CI is the compiler**, and device verification comes
from user-supplied logcats/screenshots. No PR is open (by user decision).

**UniversalApp (Issue 3) — device-confirmed end-to-end** on a Galaxy S20
Ultra (SM-G988U): home feed, experience details pages, live play, GUI
clicks/scrolling. Landed across `1ce2c13` (AppWorld Stepped/Heartbeat),
`7cb18b3` (layout install), `8feaadf` (touch routing), `3f7a996` (seeded
FastFlags), then `d9881b6`+`7ea41c8` (exit-to-shell routing, portrait
start page, no manifest orientation lock) and `8c85ae0`+`04ff39c`
(0.751 audit batches: DeviceSafeInsets from the Android cutout,
ViewportSizeInMM from DisplayMetrics, StyleRule descriptor skip,
schema-event forwarding, outbound GUI press gate removed, serverplaceid
asset fallback, self-weld guard, ConnectParallel stack walk, `@game/`
require without context, mip-budget in-flight accounting).

**Tab S2 / arm32:** GL-only backends past surface creation (`cb897ec`,
Mali-T760 GLES 3.2), material params moved to a storage buffer for the
16 KB uniform limit (`7eef1eb`). **Retest pending** on an arm32 APK from
`7eef1eb` or later (check `files/crash/` newest report if it dies again).

**Open retests/items:**
- Issue 2 (cutscene camera through floor, `566c186`) and first-boot
  startup resilience (`af5ba51`, `4e77b33`): device retest pending.
- BuilderIcons icons render as literal text if the face file is missing
  from the on-device content deployment (ligature substitution itself
  works when the face registers).
- `rbxtemp://` server temp assets: no replication channel yet.
- Join drain: per-frame budget exists, but a single JoinData batch's
  apply is not yet time-sliced mid-batch (multi-second frames possible
  on huge joins).
- Settings WebView subpages need the rebuilt dex (CI does this now;
  local arm32 builds rebuild it when a JDK is present).
- Streaming/GCJob region eviction: not implemented (removals apply via
  replication).
- Join-drain dispatch storms (`06ab55a` follow-up): `live_bridge::replay`
  split into firing (`replay_queued`) + one `flush_live` animator-sync/
  dispatch per `apply_ordered` chunk, flushed before `finish_live_invoke`
  and at chunk end; signal fire order unchanged. `SetHardwareSafeAreaInsets`
  now stores into the device-safe thread-local (the per-frame host cutout
  feed re-asserts the same values on Android). Verified against a
  `be5dafa`-based external analysis: ConnectParallel stack walk, GUI press
  gate removal, `""` anim-id coercion, StyleRule guard, schema-event
  forwarding, frame-rate JNI and exit-to-shell routing were already in
  `8c85ae0`/`04ff39c`/`d9881b6`. The `pre_view` CoW claim did not survive
  checking: `WorldStore::apply_delta_internal` staging clones touched
  shards per packet by design (1024 shards) whether or not a view is held;
  the deep fix is a two-phase validate-then-apply in
  `rove/client-core/src/world.rs`, still open. Normalizer JSON
  double-materialization likewise remains architectural.
- Event-delivery dispatch: `deliver()` in `live_remote.rs` no longer calls
  `rt.dispatch()` per event; `Pending::flush` dispatches once per drain and
  delivered chunks mark `apply_ordered`'s boundary flush. Frame-rate asks
  now also vote with `Window.setFrameRate` (API 30+) beside
  `preferredRefreshRate`. The shader-cache rebuild switch was ported from
  rustudio-android (`src/android/shader_cache.rs`; View > GPU Driver, or
  `RUSTUDIO_SHADER_REBUILD=1` in `debug.rustudio.env`).

Sandbox checkouts may reset to `be5dafa` with all branch work showing as
uncommitted diffs; realign with `git fetch` + `git reset --mixed
origin/arena/ee236e70-rove-android` and verify the diff before committing.

---

# Work state, 2026-12-13 (history)

> **Draft:** claims about Roblox internals, timing, and symptom causes require
> independent verification. The implementation is not device-verified.

Branch `dev`, version 0.5.2 (the player live client: `crates/rustudio-live`,
`crates/rustudio-join`, `src/live_bridge.rs`). `rustudio-org/rustudio` v0.10.2 is a separate editor upstream;
`alexkkork/rove` is a different live-client project. See `docs/UPSTREAM-0.10.2.md`.

## Done on this branch (2026-12-13)

* **The decompiled client was re-cloned and compared against the three things
  the reports name.** Two differences came out of `v8datamodel/Accoutrement.cpp`
  and `physics/WeldConstraint.cpp` (RCCService-2020, the client App tree):
  * A Motor6D between a body part and a part filed **outside** the model (a saw
    cloned into the Workspace and Motor6D'd to the hand) is a *solver joint of
    the same world root* in the client (`createKernelJoint` takes both parts
    whenever they share a world root and inserts the joint into it). It is now a
    chain joint of the rig (`Rig::refresh_attached_with`), so the blade follows
    the hand through the pose the animation writes — rotation *and* animation —
    instead of being a `loose` part placed from its own document CFrame, which is
    exactly "one part follows my rotation but not the animation". An equipped
    Tool's handle (its grip poses it), a part no world root simulates and another
    character's part stay loose; `Rig::joints_outside` puts the posed parts into
    the simulation's skip set (`play.rs`, `play_npc.rs`) so the solver cannot
    fight the pose. An adopted joint is dropped with its Motor6D or far part.
  * `Accoutrement::findFirstMatchingAttachment` **recurses** over the character
    and the first Attachment of the name wins; `attach_accessories` matched only
    the model's *direct children*, so an accessory whose name lived on a part one
    Model deeper (or on a carried part) matched nothing and fell back to the
    legacy head weld — a face accessory placed by the head instead of by its
    attachment. The name map is now built from `descendants_of`, first match in
    walk order, with another accessory's part allowed but never the accessory's
    own Handle; the head fallback is `find_named` (`getHeadSlow`), not a direct
    child.
  * A **WeldConstraint holds what a Weld states**: the relative pose
    `Part0⁻¹ · Part1` it had when it activated (`C0 = Part0.CFrame:Inverse() *
    Part1.CFrame`, `C1` identity) — `CFrame0` is that offset and `CFrame1` is
    not part of the hold, so `body::weld_offset` keeps reading `CFrame0` alone
    and `body::weld_live_offset` is the frame an activation takes now (the
    conversion to a `Weld` in one call, tested). `set_weld_offset` writes the
    identity `CFrame1` beside a re-derived offset so a stray wire frame cannot
    sit beside it. The player takes missing offsets in the WeldActivation
    journal reader before Physics::sync (and again immediately before the
    pre-simulation sync/step): otherwise client-joint frame inspection can
    cache an independently streamed pose, or a falling pose, before the weld
    ever holds it. `character_weld_and_fall_tests::weld_constraint_takes_arrival
    _pose_before_unanchored_parts_move` regresses the one-frame, unanchored
    case with divergent velocities.
  `rig.rs` tests: `a_saw_motor6d_d_to_the_hand_follows_the_hand_and_carries_its_
  welds` (solves the blade off the hand at two root rotations) and
  `an_accessory_matches_an_attachment_nested_in_the_character` (`via == 2` on a
  nested part); `body::joint_endpoint_tests::weld_offset_is_the_relative_pose_of
  _the_two_parts`.
* **The live rig now prints what it holds, by name.** The 06:44 capture has the
  new counters and they say `frozen=0 off_pose=0` on every line: each part the
  rig carries sits exactly where the rig solved it, so the pose write is not
  being lost — the parts that do not follow are parts it never carried. The
  status block therefore also logs `Live: rig joint <class> <name>: <part0> ->
  <part1> [off] open=<n> [joint|carried|carried0|none]` for up to 24 joints
  around the character and `Live: rig carried <part> on <base> via=<n>
  offset=(…) loose=<b>` for up to 12 carried parts, once per change of the
  counts. `Attached::via` (0 joint, 1 accessory joint, 2 accessory attachment
  name, 3 legacy head, 4 loose base) is what makes a misplaced face accessory
  visible instead of a guess.
* **A live mirror started before the join's Player stops when the identity
  arrives.** `live_remote::tests::live_animation_wire_reaches_runtime_and_poses_
  remote_rig` failed on the last assertion ("late local character must not keep
  a server mirror"): a slot mirrored while the Animator was somebody else's
  stayed mirrored after `Players.LocalPlayer.Character` named that model, because
  `sync_live` only acts on slots written and the identity changed no slot.
  `Mirrored` now records which slots were mirrored while the Animator was *not*
  the local character (`remote`), and `sync_live` stops exactly those on the
  first call after the identity arrives — a track the server started on our own
  rig (`anim_slot_own_applied`) is still mirrored, as its comment says.
* **A saw Motor6D'd to the hand from the Workspace now carries its own welds.**
  `Rig::read` scans under the character model, so a joint filed under the saw
  (the saw's own Motor6D to the arm) was invisible: the blade moved — the
  simulation and the animation carry it — while the parts its WeldConstraints
  hold stayed where they spawned. The live rig reader now keeps the rigid
  joints it meets in its marks that touch the rig but sit outside the model
  (`Character::live_outside_joints`) and hands them to `Rig::read_with`. A Tree
  mark is often the streamed container rather than the joint itself, so the
  marked subtree is searched and its connected WeldConstraint chain is kept;
  those external edges are added directly even when the joint lives under an
  unrelated Model rather than either endpoint Part. The regression also swings
  the shoulder Transform to prove both the Motor6D chain and the external
  WeldConstraint stay attached through animation.
  (That round placed the far end as a `loose` part; the decompile comparison
  below made it a chain joint, which is what the client does — the loose path
  now only carries a grip's Tool handle, another character's part and parts no
  world root simulates, through `Rig::place_loose`.) A `State` write on a
  WeldConstraint now re-reads the rig (its activation is what `weld_offset`
  reads). The 08:19 device log still identifies itself as `0.5.2 (unknown
  commit)`, so it cannot verify this fix; however, its recurring
  `BuzzSaw`/`LeftHandleMain` `loose=true` zero-offset entries alongside
  intermittent Motor6Ds with missing endpoints exposed a promotion bug: an
  outside Motor6D first seen while its far part was ineligible could leave a
  loose placeholder that prevented the later completed joint from entering
  the rig pose. `refresh_attached_with` now removes only that `via=4` loose
  placeholder when the external joint becomes eligible, then adopts it as a
  posed chain joint. `streamed_outside_motor_promotes_a_stale_loose_part_to_the
  _rig_pose` regresses the stale-placeholder transition. The next capture still
  reports `unknown commit`, so it cannot verify this fix; its Noli rig itself is
  fully connected (`open=0`, `frozen=0`, `off_pose=0`) while the character's
  standard animation assets repeatedly fail to load. Comparing frame order with
  `Motor6DJoint::setPoseCFrameLua` in the 2026 Studio decompile exposed another
  concrete mismatch: the app prepared the local rig before physics, then stepped
  the Animator later in the client-script phase and excluded the owned character
  from the later generic joint pass. The new `hum_late_pose` applies the just-
  written Transform to a locally owned live rig in that post-Animator phase;
  `live_owned_character_uses_animator_transform_in_the_same_render_phase`
  covers it and keeps server-owned rigs replication-driven. This corrects a
  one-frame stale pose, but cannot make a failed/missing animation clip move.
  The animation download failures and GPU loss remain separate from the
  WeldConstraint offset behavior.
* **A welded part hanging from another welded part now follows the body.**
  `Rig::solve` placed every `attached` entry in one pass, so a face mask
  welded to a hat that is itself welded to the head stayed where it arrived
  while the Motor6D chain moved on — the shape of the "Motor6D is fine, the
  Welds and WeldConstraints are broken" report. The attached list is now
  settled to a fixpoint, one link per pass. The live status line gained
  `frozen=` (attached parts no solve can place, because the part they hang
  from is not in the joint chain) and `off_pose=` (attached parts whose
  document CFrame is not where the rig puts them): the first separates a weld
  that was never placed from one placed in the wrong spot, the second a pose
  write that is overridden downstream from one that lands and is drawn wrong.
  `rig.rs` has the chained case as a test (`an_accessory_welded_to_a_carried
  _part_follows_the_body_as_well`).
* **The stale duplicate of the engine under `src/` is gone** (220 files, 7.7 MB:
  `src/rig.rs`, `src/runtime.rs`, `src/render.rs`, `src/play.rs`, all of
  `src/domains/`, `src/solver/`, the old shaders and Luau copies, plus five
  unreachable files in the crates). None of it was compiled — `src/lib.rs`
  declared 69 modules — but `build.rs` scanned it for property/event literals,
  so it polluted the engine's `ENGINE_READS` tables. See `docs/CLIENT.md`.
* **Remote characters: one presenter, rotation included.**
  `PhysicsPresentation` now tracks a remote Humanoid's root, and
  `live_remote_presentation.rs` applies its `now − 100 ms` sample to the
  whole rig as a rigid transform. The separate position-only tween is removed.
  Fixes a turning remote player sliding sideways and the per-packet pose snaps.
* **Server-driven bursts (`ParticleEmitter:Emit` / `:Clear`), re-derived
  from the RCCService 2020 decompile.** The event really does exist on the
  wire (`CustomParticleEmitter::requestBurst` / `requestClear` replicate
  `OnEmitRequested` / `OnClearRequested`; `Trail::requestClear` the latter),
  which the earlier note here denied. The receive path now reads the
  event's count the way the engine sends it (16 when the argument is
  missing — it read as one particle, which is invisible), plays
  `Trail:Clear`, folds repeated emits for one emitter into one burst
  instead of overflowing the 4,096-entry queue, and puts a counter on each
  of the five places a burst can be lost (`fx_emit_seen`,
  `fx_emit_applied`, `fx_emit_unresolved` / `fx_emit_not_emitter`,
  `fx_emit_lost`, `fx_request_dropped`) with a bounded log line naming the
  reason. `effects.rs` gained an end-to-end test: a request queued for a
  document is simulated by the frame that draws that document.
* **The joint graph stops re-reading every connector when a streamed frame only
  *adds* bodies.** `pj_studio_constraints` was 7.8–11.1 ms of a live frame in
  both captures, and its cache signature was `(dyn_version, bodies.len(),
  colliders.len())` — `dyn_version` bumps on adds too, so any frame that
  streamed a part in re-read every tracked connector's description. A cached
  description can only go stale when a body *leaves* the world (rapier handles
  carry a generation; a part changes body only through a rebuild, and `build`
  drops the whole old assembly, so `drop_part` removes its body). Every removal
  now goes through `Physics::remove_body`, which counts them, and an add-only
  frame re-reads just the descriptions with no live body at an end.
  `sj_add_only` / `sj_add_only_reads` count it; `sj_full_bodies` should fall to
  zero on a streaming session. Not device-measured — see
  `docs/LIVE-PERFORMANCE-20261202.md`.
* **Welds on the client's own character.** `refresh_live_character_rig` claims
  newly attached parts out of the loose simulation (and releases parts that
  leave), so a part welded on after spawn rides the body instead of being
  simulated loose and falling away.
* **An accessory is placed by its own joint first, as the studio client does.**
  The 2026 macOS decompilation's `Humanoid::scaleAccessory` takes the
  accessory's joint (`Accoutrement` offset `+35`, either end may be the Handle)
  and only when there is none does it match the Handle's first Attachment name
  against the character; `rebuildAllAccoutrementWelds` keeps exactly one joint
  per accessory. `Rig::attach_accessories` went straight to the name match and,
  failing that, put the handle `+0.6` above the head's centre — and `solve`
  writes `attached` *after* the joint chain, so the guess overwrote the server's
  AccessoryWeld. A face accessory whose name matched nothing sat on top of the
  head: the "my face looked offset" report. The joint now supplies the same
  `C0 · C1⁻¹` the chain solves (identity means the joint states no offset and
  the name match decides as before), and the legacy hat fallback uses the
  accessory's stored `AttachmentPoint` through `rig::legacy_accessory_frames`,
  shared with `avatar::weld_accessory`. See `docs/CHARACTER-REPLICATION.md`.
* **A rigid joint's assembly is the world root, not the model — the "saw
  follows but is off" report.** `physics/WeldConstraint.c` funnels every state
  change of a `WeldConstraint` into `createKernelJoint`, which stores
  `CFrame0 = Part0.CFrame⁻¹ · Part1.CFrame` once and hands both *primitives*
  to the world's joint list; it never looks at `Model` membership. Our
  `Rig::refresh_attached` carried only parts inside the character model, so a
  model cloned beside the character and Motor6D'd to the hand (the saw) put
  its root on the hand and left its own parts where the server made them. The
  walk now crosses out of the model, gathers each carried part's own joints
  (its subtree, and the model that holds it), and stops at another character
  (a holder with a `Humanoid`) or an equipped `Tool`. A joint outside the
  character subtree that touches a carried part now marks the rig dirty.
  Test: `a_model_jointed_onto_the_body_beside_it_is_carried_whole`.
* **A replayed animation is a moved reference step — the "the emote worked
  once" report.** `docs/rove-docs.md` gives the real `AnimTrackPlayState`
  codec (`PropertyType 65`: `bool playing + f32 speed + f64 ref_step`, 13 B;
  `66`: `bool looped + i16 priority`; `67`: `f32 weight + f32 fade + f64
  ref_step`) and the 2026 Studio decompilation gives the arithmetic:
  `Animator::computeTimePositionFromRefStepId` = `speed · (step_now −
  ref_step) / 240` and its inverse `computeRefStepIdFromTimePosition`
  (`animation/Animator.c`, 0x1058d8f14 / 0x1058d8f4e). A track replayed in
  the same slot therefore looks *identical* on the wire — same id, `playing`
  still true — except that the anchor moves; there is no generation counter.
  `anim_replicate` only restarted on its own `play_gen` (three padding bytes
  our Play-mode slots write, which a real server leaves zero), so the first
  play ran and every replay afterwards was read as "still playing, nothing
  changed". The live reader now keeps the anchor and re-anchors the mirrored
  track, landing a replay at 0 through the same 240 Hz arithmetic
  (`reanchor_time`, test `a_moved_reference_step_re_anchors_the_position`).
  Slots the server drives on *our own* Animator are still dropped (the
  local Animate script owns the rig) but are counted now as
  `anim_slot_own_dropped` — a server-side emote on the local character would
  otherwise be invisible with no trace.
* **A destroyed root part no longer panics the rig read.** The carry walk
  added with the assembly-scope fix (`rigid_edges_under`) called
  `descendants_of` on whatever ref it was handed, and a live update that
  removes the root part leaves a joint still naming it (and the rig's own
  root as `Ref::none()`): `descendants_of` panics on a ref that is not in the
  DOM, which took the frame down in `Live character rig regression`. The walk
  now returns for a ref the document no longer has, the placed-set loop skips
  a rig without a root, and `rig` has a test for the sequence (read, destroy
  the root, read again, refresh).
* **Animator slots now have one set of meanings, the wire's.** The play
  state, metadata and weight slots are stored in the wire's layouts and field
  meanings everywhere (`u8 playing, f32 speed, f64 ref_step` / `u8 looped,
  i16 priority` / `f32 weight, f32 fade, f64 ref_step`), instead of a private
  Play-mode 16-byte state that carried a 24-bit restart generation and a
  plain-seconds double. The restart signal is the moved reference step in
  both paths, which is what the engine itself uses
  (`Animator::computeTimePositionFromRefStepId` /
  `computeRefStepIdFromTimePosition`). Consequence: a speed or weight change
  keeps the anchor, so the far side adjusts the track it is running instead
  of restarting it, and only a start, a replay or a mid-flight placement
  moves it.
* **A server's track on your own character now plays.** The live reader
  dropped every slot whose Animator sat inside the local character ("the
  local `Animate` script owns it"), so a server-driven emote, cutscene or
  emote replay on the local rig did nothing. The engine applies a replicated
  play state to the local player's Animator like any other rig's; that is how
  a server-side `LoadAnimation(...):Play()` on a player's character reaches
  that player. Counted as `anim_slot_own_applied`.
* **A fade received late fades shorter.** `Animator::computeRemainingFadeTime`
  is `fade − (step_now − ref_step)/240` off the weight slot's own reference
  step; we passed the slot's fade through as a fresh duration. A `ServerClock`
  estimate (origin-ed on the last play state received, zero latency assumed)
  supplies `step_now`; it is only used for this difference, so a track's
  position still starts at zero on receipt.
* **Proximity prompts: `MaxPromptsVisible` and indicators.** Publication now
  caps what it reports as shown at `ProximityPromptService.MaxPromptsVisible`
  (measured default 16) and fires `IndicatorShown`/`IndicatorHidden` on the
  prompt and the service for the eligible prompts that did not make the cut,
  capped by `MaxIndicatorsVisible`, skipping `Style = Custom` prompts (the
  game draws those itself). The signals were already in the table; nothing
  ever fired them. `select_prompts` now returns its eligible candidates
  alongside the selection so publication can tell the two sets apart, and the
  idle path clears a leftover indicator for a prompt that was removed.
* **`Humanoid:PlayEmote` now follows the engine's order, and works on a
  streamed rig.** `Humanoid::playEmoteInternal` (0x105ac00a8) checks, in this
  order: a `Players`-and-DataModel context, then "You can only play emotes on
  the client" (`isPlayClientLaunchIntent`/non-network-edit launch), then
  `Players.LocalPlayer == Players:GetPlayerFromCharacter(model)` else "You can
  only play emotes for the LocalPlayer", then `RigType == R15` else "Playing
  emotes is only supported for R15 characters"; `playEmoteLua` (0x105ac086e)
  resolves the name through the Humanoid's `HumanoidDescription` first and
  raises "No emote exists with name %s". `anim_lib.luau`'s `PlayEmoteAsync`
  had none of those checks and, worse, raised "Character has no Animate
  script" when the character carried no `Animate` — which a character
  streamed from a real server never does here (the real client's comes from
  its CoreScripts), so every live emote failed there. The checks are in
  order now, and with no Animate script's `PlayEmote` BindableFunction the
  track is loaded and played on the Animator itself (priority Action), which
  is what the engine does. (The earlier note that `PlayEmote` was an
  `api_stubs` default was wrong: `api_stubs.rs` is the fallback table, and
  `anim_lib.luau` implements it.)
* **`PropertyType 8` no longer desyncs a packet when it is the engine's
  compressed `ContentId`.** `docs/rove-docs.md` documents type 8 as
  `ContentId` (compressed: `u8 hdr` = prefix index in `hdr >> 1`, then a
  `zigzag64` when `hdr & 1` else a string) while type 33 `BinaryString` is
  `readContentId` — the two readings consume the same bytes while that bit
  is clear, which is why join data decodes either way, so `0x08` keeps its
  plain read and only falls back to the content-id form when the claimed
  length cannot fit the buffer. A wrong guess there used to lose the rest of
  the item loop rather than one value.
* **Server-made emitters that draw nothing now name the way out**:
  `fx_emit_list`, `fx_emit_nohost`, `fx_emit_off`, `fx_emit_far`,
  `fx_emit_empty` per frame, next to the existing `fx_emit_lost` for a burst
  that never found its emitter. The cause is still open; the counters decide
  it from the next capture instead of another guess.
* **The proximity-prompt query no longer runs on frames that cannot change its
  answer** (`140b084`). The 2026-12-14 capture put ~18-19 ms of every 41 ms
  live frame in `dstep_gui_input` → `input_prompts`, in `input_prompt_context`
  on the older build and in `input_prompt_select` on the newer one — the same
  constant cost in whichever prompt phase ran the document query first. The
  selection sample says the loop cannot be it (`in_range=0` always, the closest
  of twenty to forty tracked prompts 21-25 studs away), so `PromptGrid::sync`
  now reports whether any prompt-relevant mark touched a prompt and
  `G.prompt_candidates` answers `nil` when none did and the character stayed in
  the same cell; the Lua side reuses the candidate set it holds. The
  prompt-relevant property list gained `Enabled`, `Exclusivity`,
  `KeyboardKeyCode`, `RequiresLineOfSight`, `UIOffset`, `HoldDuration`, `Style`,
  `ObjectText`, `ActionText`, `ClickablePrompt` — the skip is only sound if
  every input marks. Counters (`prompt_grid_skips`, `_marks`, `_dirty`,
  `_rebuilds`, `_scanned`, `_candidates`) and `input_prompt_candidates` (phase
  35) say which path a frame took on the next capture. Not device-measured.

## Done earlier on this branch (committed and pushed)

* Marker readiness gating restored after finding that the old overlay compared
  marker requests to total replies, not marker replies. The old `1/1345`
  interpretation was invalid.
* No permanent drain freeze when `dropped() != 0`: one backlog overflow froze
  the drain for a whole session.
* Audio: decoded PCM cache (one decode per asset), `PcmReader`, loop = rewind.
* Assets: refusals remembered per session (bounded), unversioned asks gated.
* Frame cap: `game_fps_on` / `game_fps` (60/90/120/144), in-game menu row,
  `PlayCap` stepping whole game frames.
* Fast flags: `client_flags::set_override`/`overrides` + an in-game Fast
  Flags page; `client_flags` module wired into rustudio-core.
* 144 Hz: Android window `preferredRefreshRate` request based on the cap and panel
  modes; actual refresh rate requires on-device verification.
* Remotes: instance arguments resolve to the nearest replicated ancestor.

## Next, in order

0. **Re-capture with `140b084` and read the prompt line first.** Steady state
   was 41 ms with `dstep_gui_input` 19.5-19.8 ms; the skip should take those
   frames to `dstep_gui_input` ≈ 0.5-1 ms and `play_tick` ≈ 13-14 ms, with
   `prompt_grid_skips` ≈ 1.0/frame. `prompt_grid_rebuilds` at 1.0/frame with
   `prompt_grid_scanned` ≈ 34 000 instead means the grid is told `Marks::All`
   every frame (a `mark_all` in the frame path, or a reader falling
   `JOURNAL_READER_LAG` behind) — that becomes the bug to fix.
1. **The rig's weld churn, from `Live: character rig status`.** In the same
   capture the counts run 6/9 → 19/30 → 6/9 within a second (`acc=3`, `open`
   1-2) with every `weld_*` wire counter at zero: welds and Motor6Ds inside
   our own character are created and removed repeatedly, and one weld always
   names a part that is not in the document. Decide what creates them before
   touching the joint code; the log line should name the classes that appear
   and disappear, not just the totals.
2. **Emitters held at the DataModel root.** `join: effect create
   class=ParticleEmitter parent=DataModel total=…512` against
   `parent=Attachment total=…1024`: a create whose parent has not replicated
   waits at the root (`waiting_for_parent`) and has no host transform there, so
   a burst on it is one nothing is seen of. Count what is still waiting at the
   end of a session before changing the create path.

1. **Hermite segments and an adaptive delay** in place of the linear/slerp
   sample (`docs/CHARACTER-REPLICATION.md`). The camera must also follow the
   interpolated root rather than the document's, or it still jitters with the
   packet arrival — that is the next visible smoothness step.
2. **Ragdolls on the receiving side**: a ragdoll (Humanoid state Ragdoll, joints
   disabled) has no root pose to buffer, so it must read the received part
   CFrames per limb, not the Humanoid pose.
3. **Reset character on the live path**: confirm the client branch before
   changing it (0.10.2's `Health = 0` on the Server side has no consumer
   here).
4. **Server→client remotes**: the core-GUI Manual quality path and gears.
   The outbound side now names instances; the inbound side needs the same
   review (`LiveChange` → runtime gates in `src/live_bridge.rs`).
5. **Port from 0.10.2**, one commit at a time, tests after each:
   classic Gear tools (`eda25356`), `Player:Kick` (`087832ae`), asset
   batch rate-limit fallback (`583abea2`), frames-through-players
   unreliability fixes (`583abea2`), and the op speedups
   (`41e519a`, `4dec21e`, `a438447`, `0d79b6a`, `6c36ed5`, `706bdaa`).

## Budget

Workspace must stay under 128 MB / 10,000 files. `.git` and `target/` live
inside `rove-android`; `target/` is snapshot-excluded, `.git` is not — keep
packs shallow (`--depth 1`) and avoid `git gc --aggressive` (it once cost
the saved patch).

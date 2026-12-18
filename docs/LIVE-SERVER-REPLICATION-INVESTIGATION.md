# Live server communication investigation

Historical comparison: user-supplied RCCService 2020 decompilation at b1a8d24a9fecd25d891ff5768431ab648647be3b; current servers, flags and security policy can differ. No decompiled code was copied.

## Paths and limits

* Server event item 7 is decoded using the session schema and assigned a sequence alongside world updates. OnClientEvent and RemoteOnInvokeClient resolve the exact received instance, convert a bounded tuple and dispatch to the client VM; InvokeServer results are correlated by session/receiver/request and inserted into the ordered action stream. Reliable startup messages have 2,048-message / 4 MiB bounds. Unreliable messages received before the runtime are dropped. Payloads exceeding local conversion limits or unsupported types are refused, not silently serialized as a different call. Unresolved instance arguments become nil.
* Client FireServer/InvokeServer flow from VM outbox through exact live receiver mapping, schema codec, session queue and transport. The recorded aggregate `written` count is not server acceptance or evidence about a particular button. Instance arguments for client-only instances become nil. Remote table keys and types have implementation restrictions; see `src/live_remote.rs` for exact guards.
* GUI button local callbacks and reflected native event replication are separate paths. A LocalScript may FireServer in response to a local click, while server-side listener replication requires a received GUI object, listener counts and a usable schema event descriptor. Native clicks may be filtered by server policy. Lack of local callback, listener mapping, outgoing encoding or server acceptance can each produce the same visible failure. `Touched`/`TouchEnded` were not modified.
* Server attributes arrive as creation `AttributesReplicate` snapshots or item 21 changes. They are converted to the instance attribute map and replayed to attribute signals. Workspace singleton binding uses the same local instance scripts read. Client SetAttribute currently has local semantics; item 21 being bidirectional at wire level does not mean the implementation sends arbitrary local attribute edits or that the server accepts them.
* When a live instance has already been bound, a duplicate create used to return before applying its authoritative attribute snapshot. Same-class repeated creates now apply only their attribute snapshot to the existing instance, preserving signals; ordinary duplicate-create behavior is unchanged. This is a real path defect, not proof that the reported ServerLoaded value used that path. Synthetic regression added.
* Item 21 for an unknown target is dropped by both the canonical store and live document; property sets have a pending mechanism. Historical RCC `readChangedAttributeItem` checks its resolved target and otherwise skips it, so deferring this without evidence of current protocol ordering would risk incorrect reordering or reviving stale instances. Capture target-order diagnostics/traffic before choosing a change.
* Server native Tool Activated/Deactivated event receipts were decoded but not dispatched. Received zero-argument Tool signals now dispatch locally in action order, without creating an outbound echo; unrelated classes and malformed signatures are ignored. This is separate from forwarding local activations to the server. Whether a current server emits these events for this game is unverified.

## Observations and next evidence

The 16:24 export has OnClientEvent deliveries both with and without a listener, later buffered listener deliveries, and aggregate outbound writes without refusals. Those observations do not establish which remote represents the panel or whether a callback executed. Workspace snapshots were logged as not provided and no relevant update was observed; absence in these logs is not proof the server never transmitted one. The later GUI-click diagnostics were not present in this export.

Capture a new session on a known commit, identify the button and tap times, and include fresh GUI local-click, schema/listener, remote receipt/refusal and outbound logs. Compare a controlled server-side counter/acknowledgment if accessible. Distinguish an encoded transport write from server validation and script execution. For attributes capture whether the snapshot/update exists, target identity/order, and value type, without logging arbitrary private payloads. Current tests are synthetic; neither server acceptance nor Android device behavior is established by them.

## 2026-12-10 follow-up (logs 21:28–21:31)

Observed: server GUI and server-side click reception now work per the user.
Prompts still never show: every recorded selection sample across sessions has
`in_range=0 on_screen=0 shown=0` (even when `enabled=23 in_workspace=20
positioned=20`). No historical export ever recorded a prompt in range.

### Attributes

* The globals packet (`129`) only lists top containers: `ReplicationDecoder::globals`
  builds stub creates with empty `properties` and no `received_creation_complete`.
  That is one of the two per-join `Workspace attribute snapshot state=not provided`
  logs, and it is expected — not evidence about the wire.
* The second log is the full Workspace create. After the fix below,
  `state=not provided` means the record as delivered carried no
  `AttributesReplicate` blob at all (neither the normalizer nor the raw
  fallback could find one); `state=known` means a blob existed and was
  decoded. A per-create `normalize … complete=… pre_has=…` line was drafted
  but not shipped: `rove-client-core` has no logger and gained no dependency
  for a diagnostic the `state`/`raw_blob` pair now answers.
* Two Workspace item-21 updates arrived (`known=true value_present=true`) but no
  `loading flag update` line followed, so they were not named `ServerLoaded` (or
  carried no usable name). The update log now includes `class`, `name_len` and
  `gate=` (true only for Workspace/ServerLoaded) so the next export settles this.
* Historical RCC 2020: `ChangeAttributeItem::read` is instance id + name string
  + serialized variant, matching this client's item-21 decode; initial attributes
  ride the `AttributesReplicate` property (`Instance::get/setAttributesReplicate`).
  `readChangedAttributeItem` skips updates whose target does not resolve.
* Fix (two layers): the session converts raw wire blobs before publishing —
  `inject_raw_attribute_blobs` decodes `properties.AttributesReplicate` on raw
  creates into `attributes`/`attributes_known` and `fields.AttributesReplicate`
  on raw sets into `attribute_snapshot`, never overwriting a normalizer
  snapshot — while `Live` skips the raw key in both property loops so the blob
  can never become a script-visible property. (The decode does not live in
  `Live`: that crate depends on rove-client-core for tests only.) Regressions:
  `raw_attribute_blobs_are_converted_to_normalized_keys` (session) and
  `raw_attribute_blob_property_is_skipped_and_never_stored` (Live).
  For the next export: `state=known raw_blob=true` = raw path with the blob,
  `state=known raw_blob=false` = normalized/compacted path that found the
  blob, `state=not provided raw_blob=false` = the create carried no blob —
  the server did not send Workspace's initial attributes there.

### Prompts

* Engine defaults are not the blocker: the bundled reflection database answers
  `ProximityPrompt.MaxActivationDistance=10`, `Enabled=true`,
  `RequiresLineOfSight=true` when a create omits them (API-stub defaults are not
  consulted for this class). The 3×3×3-cell grid covers ±32 studs.
* The eligibility test is `(prompt position − root.Position).Magnitude ≤
  MaxActivationDistance`. The sample now also reports `zero_range` (prompts whose
  activation distance reads ≤ 0), `max_act`, `min_dist` (closest tracked prompt
  to the character root) and `root_mag` (root distance from the world origin).
  Together they distinguish a stored/decoded zero range from a character-root or
  prompt-position mismatch in the next export. Distances and counts only; no
  names or payloads.
* Client→server prompt input already exists (engine message → `PromptAction` →
  session queue) but cannot be exercised until a prompt is shown. The 2020 tree
  contains no ProximityPrompt server files, so that server's prompt-input path
  remains unverified.

### Remotes

`OnClientEvent` receipts are buffered until a listener connects (`scheduling N
buffered` lines) and aggregate client writes report `0 refused`. These remain
delivery observations, not per-callback execution proof.

## 2026-12-11 follow-up (log 01:05)

Confirmed working in `rustudio-logs-20261211-010529.txt`:

* The full Workspace create carried its attribute blob this time:
  `Workspace attribute snapshot state=known count=6 loading_flag=Some(true)
  raw_blob=true`, and the loading gate read `ServerLoaded state=true`.
  The earlier `state=not provided raw_blob=false` pair is the globals stub
  plus a pre-complete create — both expected.
* Prompts: first samples with `shown>0` ever recorded
  (`in_range=2 on_screen=2 shown=1` at 01:05:26; `zero_range=0
  max_act=10.0 min_dist=6.0`).

Server emote ("The Strongest", fully server-side `Created`/`Destroyed`):

* The emote's SFX (`rbxassetid://118574462245862`) started on the client at
  01:04:48 and 01:04:56, and the instance counters churn in the same windows
  (`+…437…+560 then −1010`; worker 10 s wall `creates=1540 removes=1502`) —
  the server-created effect instances **do reach** the client's DataModel.
* What is missing is what makes them visible:
  - one-shot `ParticleEmitter:Emit(n)` from the server has **no inbound
    wire path**: `rustudio-render/effects.rs` only drains the local
    `REQUESTS` queue (its `f.server` mapping is Studio-Run, not live);
  - `apply_ordered` silently `continue`s every `kind="event"` action whose
    name is not `OnClientEvent` / `RemoteOnInvokeClient` / `OnCombinedUpdate`
    / `PlayingUpdatedFromServer` / `Activated` — an emit or animation
    signal would land there today;
  - effect draws are skipped entirely while a texture asset is unresolved
    (`texture_id → None → continue`);
  - the `rbxassetid://0` animation failure is the game's own config
    (`AssetID = "rbxassetid://0"`), not this client.
* One remote was refused at 01:05:24 (`unsupported remote datatype`) — the
  whole argument tuple was dropped.

New diagnostics in this change (all bounded, value-free):

* `join: event action not interpreted class=… name=…` (first 16, then
  powers of two) — names the dropped schema events;
* `join: remote value has unsupported datatype tag=…` (first 8, then
  powers of two);
* `join: effect create class=… parent=… total=…` (per-class powers of two)
  and `join: effect property class=… name=… (n/24)` for
  ParticleEmitter/Sparkles/Beam/Trail/Fire/Smoke/Explosion;
* `asset cache: hits=… misses=… downloads=… failed=…` at powers of two —
  proves whether a warm session re-downloads (misses≈downloads) or reads
  the disk cache (hits dominate).

Asset loading: downloads prefer the Studio login session's downloader
(keeps `Roblox-Place-Id`), fall back to public asset delivery, and only
*transient* errors back off — the join's 403 flood (`not approved for the
requester` / `not authorized` / `archived`) is refused content, not
throttling. The disk cache lives at `~/.cache/rustudio` (`RUSTUDIO_CACHE_DIR`
overrides); the new counters report its hit rate directly.

## 2026-12-11 follow-up (logs 21:43 / 21:53 — sound/animation sync, emote, R6)

Two games in these logs: emote place `serverplaceid=113460761680653`,
battlegrounds `88615311464962` (dozens of first-visit animation/sound
downloads; sound assets 403 `not authorized` en masse — authorization,
not backoff).

### Shipped: the user's sync design (start now, seek to the sender's
### position when the asset arrives)

- **Animation** — `AnimationTrack.TimePosition` written while the clip was
  still loading collapsed to 0 (`length` is 0 until the sequence arrives),
  so a late asset started at 0 and, because `OnCombinedUpdate` carries a
  TIME bit only on changes, stayed permanently behind. `anim_tracks.rs`
  now keeps a `pending_time` request (Play still restarts at 0 and clears
  it) and clamps it against the real length the moment the sequence loads.
  Test `time_position_written_while_loading_applies_when_the_clip_arrives`
  added to android.yml.
- **Sound** — `TimePositionUpdatedFromServer` (2 args, first is the
  position in seconds) arrived as a skipped event; only
  `PlayingUpdatedFromServer` was delivered. `SoundEvent` (live_remote.rs)
  now carries both; `Runtime::notify_live_sound_time` stores the position
  like the script setter (reads and the next Play agree), seeks a playing
  or paused sound at once via `sound_seeks`, fires Changed, and never
  manufactures Played/Paused. `playbackActionSync` (0 = play; 3 observed
  just before stop + TimePosition) stays in the bounded skipped log —
  PlayingUpdated already covers its state effect.
- session.rs now logs bounded TimePosition argument values
  (`arguments=2 [num:…]`) to confirm the wire shape on-device.

### Emote — still no visuals; evidence narrowed

- Instances, `Enabled` property sets (10 ParticleEmitters + Beam
  Transparency at 21:46:41), SFX and asset loads all arrive. The
  `effect property` log now prints the scalar value, so the next log shows
  whether `Enabled` is true or false.

**Corrected (2026-12-13, RCCService 2020 decompile): a burst does exist on
the wire.** The earlier note here — "no emit item exists; `Emit` is
local-only" — was wrong. `Client/App/v8datamodel/CustomParticleEmitter.cpp`
registers the hidden event descriptors `OnEmitRequested` (`void(int)`) and
`OnClearRequested` (`void()`), and `requestBurst` / `requestClear` fire the
local signal and then `RemoteEventDesc::replicateEvent(…, OnlyTarget)` for
them; `Trail.cpp` registers `OnClearRequested` too. They travel as item
type 7 (Event Invocation), which is why the action stream already showed
`class=ParticleEmitter name=OnEmitRequested`: it is not a `RemoteEvent`
and not a property, so no property table or `ParticleEmitter.c` grep would
show it.

What that leaves as invisibility paths, each now a counter
(`live_remote.rs` / `effects.rs`, listed in MECHANICS.md "The server's copy
of a burst"): `fx_emit_unresolved` (the id is not an instance in this
client's document — the server emitted on something that never replicated
here), `fx_emit_not_emitter`, `fx_request_dropped`, `fx_emit_lost` (the
emitter left the document, has no host transform, or is past
`FX_MAX_DIST` before the frame), and the draw skipping an unresolved
texture. `CLASSES` still lacks Fire/Smoke/Explosion, and a one-shot
emitter with `Rate = 0` can only show a burst that arrives.

### R6 misplacement — narrowed to accessories/head, instrumented

- User: most of the character is fine; **accessories and parts of the head
  are off from the first frame**; a real client shows the same place
  correctly. The rig-status line now carries `joints= welds= open= acc=
  attached=` (re-logged on any change) to say whether the AccessoryWelds
  ever enter the joint chain and whether the attachment match carries the
  handles. Regression test `server_built_accessory_resolves_onto_the_head_
  without_a_handle_cframe` pins the rig math for a Handle with no CFrame
  (the weld is the placement). Also seen: `EmotePreferenceHandler:14
  attempt to index nil with 'Value'` (client emote script erroring).

- All four R6 binds: `received_pose=true locally_owned=true joints=6`; no
  weld/joint/pose error lines; refused-classes report never fired (no
  unknown classes). `rig status` now also prints `welds=N open=M`
  (Weld/WeldConstraint/ManualWeld/Motor6D whose Part0/Part1 is
  unresolved) so the next log can answer "the welds are broken" with
  counts.

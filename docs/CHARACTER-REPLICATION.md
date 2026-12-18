# How Roblox replicates other players' characters, and where rove's live client stands

> **Draft:** claims about Roblox internals, timing, and symptom causes require
> independent verification. The implementation is not device-verified.

Read from the decompiled macOS Studio 2026 client
(`github.com/kingdudely/Roblox-Studio-MacOS-2026`, `rbx/Interpolator.c`,
`rbx/PhysicsReceiverS2.c`, `rbx/PhysicsSenderS2.c`, `rbx/NetworkOwnerJob.c`)
and from Studio's Play (test-play runs the same paths: `isStudio` only
changes who owns the character, not the packet format or the smoothing).

## What the engine does

1. **The owner sends root frames, not transforms of every joint.** The
   client that owns a character sends `PhysicsSenderS2` messages carrying
   the *root* part's `CFrame`, linear and angular velocity, and the send
   timestamp — roughly every 1/60 s, unreliable. Joints stay local: the
   server and every other client rebuild the pose from the rig's
   Motor6D/AnimationConstraint state, which replicates as data, not at
   60 Hz.
2. **Receivers buffer and interpolate.** `PhysicsReceiverS2` pushes each
   frame into a per-part `Interpolator` buffer (a ring of
   `{pos, orient, linVel, angVel, time}`). Rendering samples the buffer at
   `clientTime − delay` where the delay is a smoothed, adaptive value
   (about **100 ms**: one to two packet intervals plus jitter margin).
   Between two frames the sample is a **cubic Hermite spline**
   (`Interpolator::interpolateHermiteSpline` → `getHermitePV`,
   `getHermiteCFrame`): position and curvature from the frame's own velocity,
   orientation from a logarithm-map (quaternion) interpolation, velocity
   from the spline derivative. **There is no lerp-toward-the-latest-position
   anywhere.** Extrapolation past the newest frame is capped and decays to
   zero velocity.
3. **The delay absorbs loss.** A dropped frame costs nothing: the sample
   time is still inside the buffer. Only a gap longer than the delay
   produces a visible correction, and even then it is a Hermite segment, not
   a snap.
4. **Ordering is per part.** A frame is applied by `(part, time)`: an older
   frame arriving late is discarded, so a reordered packet cannot move a
   character backwards.

## What rove's live client does (0.5.2, this branch)

`crates/rustudio-join` receives the same root frames, and
`live_world.rs`/`src/live_bridge.rs` apply them as property writes on the
received character. The visible limits:

* Remote players are **not simulated**; they are posed from the document,
  so a write moves the root and the rig follows, which is right, but the
  write lands at **arrival time**, with no buffer and no delay. At 30–60 ms
  Wi-Fi jitter this is a visible step per packet.
* The interpolator therefore has to be added on the **received** side:
  keep a small ring per part, sample at `now − ~0.1 s`, Hermite between the
  two frames that bracket the sample (position and velocity both, since the
  frame carries velocity), and only then write the pose.
* Ragdolls and tools break for the same reason they broke in Studio before
  `bebe6b9`: the rig's non-motor parts (welded accessories, gear handles)
  are carried by `Rig::refresh_attached`, so a remote part welded by a game
  script must be attached to the *received* rig too, and a ragdoll
  (Humanoid state Ragdoll, joints disabled) must fall through physics on
  the owning side and replicate as root frames — which it does — with the
  receiving side reading the resulting part CFrames, not the Humanoid pose.

## The fixes this branch carries (2026-12-09)

| Fix | File | Symptom in the 2026-12-08 capture |
| --- | --- | --- |
| Marker readiness gate and corrected diagnostics | `rove/client-core/src/replication_out.rs`, `crates/rustudio-join/src/session.rs` | Old `markers 1/1345` compared unrelated counters; it does not establish missing replies |
| No permanent drain freeze after a drop | `crates/rustudio-join/src/live_world.rs` | 4096 batches queued, minutes-old data, no local character |
| Decoded PCM cache + rewind loops | `crates/rustudio-engine/src/audio.rs` | one sound restarted 104× in 45 s, each a full decode |
| Delivery refusal remembered per session | `crates/rustudio-core/src/assets.rs` | 211× 403 for 113 ids in 42 min |
| Remote args name their replicated ancestor | `src/live_remote.rs` | a gear passing its tool/character sent nil |
| FFlags client-handled | `crates/rustudio-core/src/client_flags.rs`, `game_menu.rs` | — (feature request) |
| Frame cap 60/90/120/144 + real display rate | `rustudio_settings.rs`, `app.rs`, `android/jni.rs`, `manifest.yaml` | — (feature request) |

## The receiving side, 2026-12-13

Two of the limits above are closed. Both are render/simulation-side: the wire
carries the same frames in the same format.

| Change | File | What it fixes |
| --- | --- | --- |
| One presenter per remote rig, sampled at `now − 100 ms`, applied as a rigid transform (position *and* rotation) to the whole rig | `crates/rustudio-player/src/live_physics_presentation.rs` (a Humanoid root is now tracked) and `live_remote_presentation.rs` (the position-only tween is gone) | a remote player turning in place slid sideways, limb/weld poses snapped per packet, and two independent histories could alternate an old and a new pose |
| A part welded to the client's own character after spawn is claimed out of the loose simulation, and released when it leaves the character | `crates/rustudio-player/src/play.rs` (`refresh_live_character_rig`) | a gear handle / gown / accessory welded on mid-game was simulated loose and fell away from the body — the "welds are broken" report |

The sample is not a Hermite spline yet: position and rotation are interpolated
linearly (slerp for rotation) with the received frame's velocity used only for a
bounded 80 ms prediction past the newest frame, and a teleport or a 1 s gap
restarts the segment instead of replaying it. The engine's cubic Hermite
(`Interpolator::interpolateHermiteSpline`) is a refinement of this, not a
different design.

## Still open

* The Hermite segment itself (curvature from the frame's velocity) in place of
  the linear/slerp interpolation, and an adaptive delay instead of the fixed
  100 ms.
* `HumanoidRootPart` camera: the camera must follow the *interpolated* root,
  not the last received one, or it jitters with the packet arrival. The camera
  module still reads the document's root.
* Battlegrounds VFX: Effects' `ParticleEmitter` under a received character
  needs the character's `AncestryChanged`/`ChildAdded` to reach the FX
  system before the emitter's first `Enabled` write (the write is dropped
  when the node is not yet in the runtime: see `live_bridge.rs`'s
  `rt.has` gates). Server-made emitters that draw nothing now say which way
  out they took, per frame: `fx_emit_list`, `fx_emit_nohost` (the host part
  or attachment was not posed — the leading suspect), `fx_emit_off`
  (`Enabled` false, or `Rate` 0 with no burst), `fx_emit_far`,
  `fx_emit_empty` (stepped, no particles). A burst that never reached an
  emitter is counted separately as `fx_emit_lost`.

## Accessories: what the decompiled studio client does, and what the rig did differently

Read from the 2026 macOS Studio decompilation under `/tmp/rbxstudio`
(`humanoid/Humanoid.part001.c`, `humanoid/Humanoid.part002.c`,
`rbx/AccoutrementProp.c`, `free/_free_r.part004.c`). No decompiled code is
copied here; these are the rules a reader can check against those files.

**The order the client decides an accessory's body part in**
(`Humanoid::scaleAccessory`, 0x105ab83f4):

1. **The accessory's own joint.** `Accoutrement` carries its joint at a fixed
   offset (`+35`); the code asks `JointInstanceProp::getPart0` and takes
   *the other* end when Part0 is the Handle. Whichever way round the joint was
   written, the joint decides.
2. **A RigidConstraint's `Attachment1`**, when
   `DFFlag::UseRigidConstraintForAccessories` is on: the part is
   `Attachment::findPartAncestor(Attachment1)`.
3. **The Handle's first Attachment child**, matched against the character by
   `Accoutrement::findFirstMatchingAttachment` — matched by *name*, over the
   character. With `DFFlag::AvatarR15PlusAccoutrementAttachmentAncestor` the
   target is the matched attachment's nearest BasePart ancestor, otherwise
   its direct BasePart parent.
4. Nothing (`PartAncestor = nullptr`) — the accessory is not scaled at all.

`RBX::rebuildAllAccoutrementWelds(ModelInstance)` (0x105aba823) walks the
model's `Accoutrement` children and calls
`Accoutrement::rebuildWeldOrRigidConstraint(acc, false)` for each:
**one joint per accessory, re-derived, never accumulated**. The same call is
made from the description loader (`rbx/DescriptionHelper.c`) and from the
scale/rig paths, which is why a hat that is resized or re-added does not end
up with two welds holding it in two places.

The engine's own vocabulary for the standard attachment names is visible in
the head-scaling code (`Humanoid.part002.c` 0x105aca8a2ff):
`FaceCenterAttachment`, `FaceFrontAttachment`, `HairAttachment`,
`HatAttachment`, `NeckRigAttachment`. `Accoutrement.AttachmentPoint` is a
**stored** CFrame property (`AccoutrementProp::getAttachmentPoint` returns
`this + 8`), not a derived one; `AttachmentPos` / `Forward` / `Right` / `Up`
are views of it (`getAttachmentPosCallback` and friends), which is what
`domains/avatar_props.rs` already models.

**What `Rig::attach_accessories` did instead** (before this change): it went
straight to rule 3 — attachment names only — and, when nothing matched, put
the handle at a hard-coded `+0.6` studs above the head's centre. Two things
followed from that:

* A **server-built** accessory weld was ignored. In a live session the
  AccessoryWeld arrives with the accessory, already saying where the handle
  is; the name match either agreed (fine) or found nothing, and then the
  legacy hat position won. That is a face accessory placed **on top of the
  head** instead of on the face: "my face looked offset".
* It won *late*. `Rig::solve` writes the Motor6D/weld chain first and
  `attached` entries after it, so the guess overwrote the placement the chain
  had just solved from the same weld.

**Now:** the joint is read first, exactly as rule 1 does — any enabled rigid
joint under the accessory whose other end is a part of the character and not
part of the accessory itself supplies the offset (`C0 · C1⁻¹` for a
JointInstance or RigidConstraint pair, `CFrame0` for a WeldConstraint, both via
`body::joint_frames`, which is the same call the joint chain uses, so the two
write the same transform). Attachment matching stays as rule 3, and the legacy
hat fallback now uses the accessory's `AttachmentPoint`
(`rig::legacy_accessory_frames`, shared with `avatar::weld_accessory`, which
already read it) instead of a bare +0.6 — so a hat that *is* authored with an
attachment point lands where it was authored.

A joint whose `C0 · C1⁻¹` is exactly identity states **no** offset (a wire
create that carried no C0/C1); it does not decide, and the name match does as
before, rather than collapsing the handle onto the body part's centre.

**Not changed**: `Motor6D` handling is already the studio rule —
`Part1 = Part0 · C0 · Transform · C1⁻¹` with the animation's `Transform`
(`Rig::solve`), and Motor6Ds/Welds/ManualWelds/AnimationConstraints all enter
the same ordered chain. What is still worth checking against a capture is the
*churn* the 2026-12-14 log shows (`Live: character rig status` running
6/9 → 19/30 → 6/9 joints/welds inside a second with `open` 1-2), which is
joints being created and removed inside our own character, not a placement
rule.

## Assembly scope: the world root, not the model

Also read from `/tmp/rbxstudio` this round (`physics/WeldConstraint.c`,
`physics/WeldConstraintProp.c`, `physics/Constraints.c`). Rules, not code:

* **Every** state change of a `WeldConstraint` (Enabled, Part0, Part1, a
  parent/scope change) funnels into one routine, `createKernelJoint`. It first
  removes the old kernel joint, and then, only when the constraint is
  `Enabled` and both `Part0` and `Part1` are non-null **and in the same world
  root as the constraint**, it (a) stores `CFrame0 = Part0.CFrame⁻¹ ·
  Part1.CFrame` — only when its own dirty bit says the cached one is stale —
  and (b) hands the two parts' *primitives* to the world's joint list. A
  joint, therefore, is one edge between two primitives in a world root. Two
  constraints on the same pair, or a `Weld`/`Motor6D` alongside, do not
  compose: the last one to initialize owns the edge.
* **The model is not the assembly.** Nothing in that routine looks at
  `Model` membership; `World::insertJoint` moves whichever side of the edge
  the solver needs, across model boundaries.
* `Rig::refresh_attached` used to carry only the character model's own parts
  (`in_model`). A game's saw — cloned into the Workspace beside the character,
  Motor6D'd to the hand, its parts held to each other by its own welds — put
  its root on the hand and left the rest of itself where the server made it:
  *it followed, but it was off*. The walk now crosses out of the model once a
  joint reaches out of it, gathering the joints of each carried part as it
  goes (a part's own subtree, and the model that holds it), and stops at
  another character (a holder with a `Humanoid`) and at an equipped `Tool`
  (its grip places it). `ch.carried` then keeps those parts out of the loose
  simulation, and a joint that touches a carried part now marks the rig dirty
  even though it lives outside the character subtree.
  Test: `rig::tests::a_model_jointed_onto_the_body_beside_it_is_carried_whole`.
* The weld's own offset is captured the way the client captures it — the
  first time both parts are in the world (`runtime::weld_snaps`), not from
  `CFrame0`, which the wire does not carry.

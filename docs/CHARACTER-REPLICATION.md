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
  `rt.has` gates).

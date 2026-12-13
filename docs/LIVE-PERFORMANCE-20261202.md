# Live performance capture, 2026-12-02

Source: user-supplied Android log `rustudio-logs-20261202-044657.txt`,
latest session only (`--since '12-02 04:44:00'`). The file contains duplicated
logcat/export lines and an earlier session; the summary tool deduplicates
reported windows. Numbers are medians of 17 window means, **not** frame
percentiles. Nested sections overlap and must not be summed.

| Reported scope | Median ms/frame |
| --- | ---: |
| frame | 80.0 |
| play_tick | 54.8 |
| p6_client_lua | 36.1 |
| pc_tcs_enabled / pc_ensure_ui | 16.6 / 16.6 |
| physics_solve | 12.4 |
| viewport | 15.1 |
| scene_sync / ss_part_draw | 7.3 / 7.1 |

The median of frame-window means corresponds to approximately 12.5 FPS, not a
per-frame FPS percentile. The report's CPU scopes are wall times and can
include waits; it does not prove which expression in `pc_tcs_enabled` is slow.
GPU scene timestamp window means range from 6.5 to 42.3 ms; these are consumed
asynchronous results, not every frame, and exclude UI and presentation. Turnip
Mesa 26.3.1 was active and weak-GPU mode was on. Latest ISR diagnostics report
2718 received / decoded, zero rejected, and eight unresolved records; this
is not proof that all replication behavior is correct. At the end the log
reports 202,889 instances total and 2,259 Workspace BaseParts, including
replicated and locally instantiated content.

The chat service cache now watches relevant tree journal marks and avoids an
unconditional first-service root search on a cache hit; it still validates the
cached instance and falls back to a full search on affected structure or a
lost journal. `pc_service_validate` and its nested `pc_service_rescan` report
that specific work inside `pc_tcs_enabled`. A synthetic large-root test compares
full scans and validated hits, but neither that nor this pre-change log proves a
phone FPS improvement. Match scene, camera, build, driver, warm-up, and duration
when taking an after capture. Do not equate this result with performance of the
official client without measuring it under the same conditions.

## Other large costs to investigate together

The same capture also points to several concurrent candidates, not just chat:

* `p6b_lua` is 35.4 ms/frame and contains `p6b_rt_step` (21.3 ms/frame).
  The roughly 14 ms difference between these *median window means* is not an
  exact self-time measurement; it may include client input, layout, event
  callbacks, and dispatch. New `p6b_*` sections distinguish these on the next
  capture, including the already-existing mirror and layout sections.
* `physics_solve` is 12.4 ms/frame, including preparation and potentially a
  wait for worker work. Newly exposed `ph_*` and `sv_*` subsections distinguish
  joint preparation, world stepping, collision, gathering, islands, solving,
  and integration. `physics_frame_ticks` reports world ticks per display frame,
  excluding environment catch-up; zero-valued or absent solver-specific scopes
  do not establish that work took no time (the active solver/path matters).
* `viewport` is 15.1 ms/frame and `vp_sync_draws` is 7.1 ms/frame, while
  `scene_sync` is separately 7.3 ms/frame. These are nested or may overlap with
  other scopes, not independent costs to add. Scene timestamps are asynchronous
  GPU scene-only measurements, not frame GPU or present time.
* Input styles have a 2.8 ms median and 8.2 ms maximum window mean; they are
  worth examining after the larger client and solver costs. Frame-window maxima
  are not individual hitch maxima.

Worker timings can be delivered in a later window, and count totals are divided
by display frames, not solver batches. Use the same build and scene for all
comparisons. The present log predates the new subdivisions, so it cannot identify
which callback, solver stage, or dependency invalidation dominates yet. The
probes do not change the fixed simulation rate or game behavior.

## Second capture, same day (`rustudio-logs-20261202-131722.txt`)

A later export from the same phone (SM-G988U, Adreno 650, Android API 31),
covering sessions at 12:38, 13:09 and 13:13. Its last session ran MM2 for four
minutes; 32 timing windows, medians of window means, so again not percentiles.

| Reported scope | Median ms/frame | Max window mean |
| --- | ---: | ---: |
| frame | 90.4 | 861.8 |
| play_tick | 61.2 | 114.2 |
| p6_client_lua | 37.6 | 77.6 |
| p6b_lua | 36.9 | 76.6 |
| p6b_rt_step | 19.8 | 56.3 |
| rt_dispatch1 | 17.1 | 34.6 |
| viewport | 15.6 | 732.6 |
| physics_solve | 15.4 | 20.9 |
| ph_joints | 14.1 | 18.9 |
| ph_world_step | 1.3 | 2.3 |
| p6b_input_events | 8.2 | 22.2 |
| scene_sync / ss_part_draw | 8.1 / 7.8 | 38.8 / 38.1 |

Three things this capture changes:

* **The solver is not the physics cost.** `ph_joints` (14.1 ms) is nearly all of
  `physics_solve` (15.4 ms) while `ph_world_step` is 1.3 ms and every `sv_*`
  stage is at or below 1.1 ms. The time is in what the frame applies and syncs
  before the world steps — `apply_joints`, `prune_ropes` and the solver's
  connector sync — not in stepping. Those three have scopes (`pj_*`) but the
  window report was not listing them; it is now, with rt_dispatch's rounds
  (`dis_*`) and the mark categories behind the scene's re-reads.
* **Frames get slower the longer the session runs**, 16.2 frames/s in the first
  windows to 10.5 in the last, with 105–163 gaps over 50 ms per 10 s in every
  window. Resident memory rose 1117 → 2934 MB over the same four minutes and the
  GPU's account 443 → 1335 MB. The growth is one texture per streamed part
  (`part texture`: 118 → 145 allocations, 216 → 256 MB, none released) plus the
  GUI's prewarmed textures (`prewarmed 192 MB ×3`) and the material arrays
  (`material albedo`, `material surface`, `material emission and tint`:
  173 + 173 + 87 MB). A phone's GPU memory is system memory: this is a budget
  to lower, and the decay is the reason to.
* **The device is on the vendor Adreno driver**, not Turnip: the log's turnip
  line says it is off because an earlier start with it did not reach its first
  frames. `RUSTUDIO_LOWEND=0` is not set, so weak-GPU mode starts automatic
  quality at level 1 and raises it as frames allow; with 90 ms frames the
  emergency path (`render > 250 ms` twice) is reachable — `r_submit`'s 309.9 ms
  and `vp_render`'s 318.1 ms window maxima are large enough to trigger it.

The same session crashed three times, all one panic: `descendants_of` given a
referent the DOM no longer holds, from `skin::lookup` while a streamed rig was
being replaced. Fixed separately; it is not a frame-time item.

## Scene metadata invalidation

A subsequent scoped scene change ignores velocity and network-owner metadata
when propagating BasePart dependency invalidations. Pose and visual changes,
non-part dependencies and structural changes still invalidate as before;
`ReplicationPV` is deliberately not skipped because it can carry a pose. The
new `ss_dep_physics_skipped` field counts avoided owner-edge visits per frame,
not distinct part rebuilds or time saved: multiple marks can target the same
owner, and other marks can still require its rebuild. Compare this counter with
`ss_full_parts`, `ss_part_draw`, and frame timing on a matched device capture;
no after capture or measured FPS gain is available yet.

## The chat step's DataModel walk (found from this capture's own report)

`dstep_players_chat` held 10.8–17.0 ms of `rt_domains_step` in the same windows,
and `pc_ensure_ui` was that whole time: the chat step's `tcs_enabled` asked
whether the place runs TextChatService, missed its cache, and answered by
walking the DataModel through `__index` — twice a frame, once for the question
and once to re-validate the answer it had just derived in Lua. It missed because
the cache treated *any* journal mark it had not seen as evidence: a chat message
marks the journal, and the client's own tree edits bumped the document revision.
So in a live game it missed every frame.

The cache now asks only what can change the answer: a `ChatVersion` write on the
service, or a tree edit that could reorder the services under the root. A reset
journal costs one read and re-stamps. `crates/rustudio-engine/src/domains/
players_chat.rs`, with tests for both sides (`chat_traffic_does_not_invalidate_
the_chat_version_answer`).

This is a CPU win of up to ~20 ms/frame in the affected windows; it has not been
measured on a device yet — the next capture's `pc_ensure_ui` should read ~0.

## The second phone's frame, itemised

Median per-frame on `SM-N986U` (Adreno 650, Turnip), one 10 s window:

```
frame = 66.9
  play_tick      43.0
    p3_physics     9.5-12.8   (ph_joints 8.1-11.6, of which pj_studio_constraints 7.8-11.1)
    p6_client_lua 27.6
      p6b_rt_step 16.7-18.8
        rt_dispatch1 12.2-15.8   (dis_immediate 19.5-19.9 — nests in it)
        rt_domains_step 3.0      (dstep_players_chat 0.2, was 10.8-17.0)
      p6b_input_events 5.6       (input_prompts 6.0 in the earlier capture)
  viewport       15.6-21.2   (ss_part_draw 9.9, vp_render 2.3-4.3)
  scene_sync     10.3        (ss_part_draw's parent)
  sig_flush      22.8        (runs inside dis_immediate, a step's own fires)
```

Two things this already says. Rendering is not the bottleneck: `vp_render` is
2.3–4.3 ms of a 66.9 ms frame, and `r_submit` ~1.5. And chat is no longer a
cost — `dstep_players_chat` fell to 0.2 with `pc_ensure_ui` at 0.0, so the
`ChatVersionWatch` fix held on device.

What is left is two loops, not two features:

- `sig_flush` 22.8 inside `dis_immediate` 19.9 (both windows' maxima are from
  different frames; they overlap rather than add). `sig_flush` runs the
  immediate fires a step's own property writes queued.
- `pj_studio_constraints` 7.8–11.1 of `ph_joints` 8.1–11.6 — the joint graph's
  connector sync, with `pj_apply_joints` at only 0.5.

### What was changed, and what it should show

`sig_flush` had no attribution: 22.8 ms could be three handlers of guest code or
thirty thousand queued fires. `World::fire` queues per *instance* (`listening`),
not per event, so a part with one Changed handler also queues its Touched,
ChildAdded and attribute fires; `deliver_immediate` opened each of those with a
`Reentry` entry — a `String` allocation and two hash operations — before
`deliver` collected empty handler and waiter vectors. It now asks
`is_listened` first and returns before allocating. `is_listened` is a superset
of what `deliver` can run (it ignores the connect sequence and already counts a
destroyed instance's retired `AncestryChanged` handlers), and "borrowed" is kept
distinct from "nothing connected" — `has_handlers_try` returns `Err(())` for the
borrow, so the fire is deferred rather than dropped.

New counts, all in the report's per-frame counts line (not milliseconds):
`sig_fires` (immediate fires a flush queued), and for the joint sync
`sj_full_reads`, `sj_full_new`, `sj_full_bodies`, `sj_full_refs`, `sj_joints`,
`sj_dirty`. The `sj_*` set exists because a full re-read is the only path that
reads every constraint, and a streaming client can force one every frame:
`sj_full_bodies` counts fulls caused by `dyn_version` / body / collider counts,
`sj_full_refs` those caused by the constraint list changing. If
`pj_studio_constraints` is large while `sj_dirty` is near `sj_joints` every
frame, the cache is being defeated and the fix is in the cache's signature;
if `sj_dirty` is small, the cost is the per-joint pass itself.

No after-measurement yet: these counters need one device capture, and the
`sig_flush` change is a per-fire allocation removal whose size follows
`sig_fires`, which the same capture reports.

## Second capture (SM-G988U, Adreno 650, **no Turnip**)

The same place on a slower phone, `turnip: not used — off since a start with
Turnip didn't reach its first frames`, so this runs the stock Adreno vulkan
driver. Rendering is still not the frame: `vp_render` 2.1, `r_submit` 0.8.

```
frame = 65.0 (58.2-69.4 over the last three windows)
  play_tick       42.7   (66% of the frame)
    p3_physics_step  11.2  (ph_joints 10.2 = pj_apply 0.4 + pj_studio_constraints 9.8)
    p6_client_lua    26.3  (p6b_lua 25.6)
      p6b_rt_step  19.3  (rt_dispatch1 17.3, rt_domains_step 1.1, rt_timers 0.9)
        rt_dispatch1's dis_immediate 19.9, sig_flush 22.0
      p6b_input_events 4.2
  viewport        15.3   (vp_sync_draws 7.4, vp_render 2.1)
  scene_sync       5.5   (ss_part_draw 5.3)
```

### Three instrumentation faults this capture exposed

All three are the report lying, not the engine, and all three are fixed here.

1. **`sig_flush` 22.0 inside a `dis_immediate` of 13.9 — more than its parent.**
   `flush_immediate` is re-entered from inside its own handlers (a handler that
   writes a property flushes again), and every nested entry opened its own
   `sig_flush` scope, so the same wall time was counted several times. Only the
   outermost flush is timed now; the counts (`sig_fires`) still add up across
   every flush.

2. **`dis_immediate` and `sig_flush` are not children of `rt_dispatch1`.**
   `dispatch()` runs three times a frame — inside the step (`rt_dispatch1`),
   after the render events (`p6b_render_dispatch`), and at the step's end
   (`rt_dispatch2`) — and the `dis_*` accumulates cover all three. Against one
   caller they read 116–145% of it. The coverage line no longer claims that
   parentage, and `dis_all` / `dis_calls` give the frame-wide total and the call
   count they actually nest inside.

3. **The counts read 0.0.** `bench::add`'s first argument is the amount the
   report reads (`section_total(name).0`); every other count-style section
   passes its count there (`ss_full_parts`, `pc_heap_*`,
   `input_prompt_tracked_count`). `sj_*` and `sig_fires` passed it in the
   `calls` slot, so the report printed zeros beside a 9.8 ms
   `pj_studio_constraints`. Fixed to the convention.

`play_tick`'s parts also account for only 88% of it, and the missing 5 ms was
`p3_physics_publish` — now in the coverage line.

### Still open

`pj_studio_constraints` (9.0–9.8 ms/frame) against `pj_apply_joints` 0.4. It
describes every constraint from the document once a frame; `gather_studio`
then reads those connectors once per physics *tick* (5–12 a frame) and was
outside every scope — now `sv_joints`. Between the two, the next capture says
whether the per-frame description sync or the per-tick gather is the 10 ms.

## Sound and Reset Character on a join (device report)

Two behaviours a person reports as one thing — "the game doesn't work" — and
the log could not answer either.

### Sound: the world's own sounds never started

A Sound that the server replicates with `Playing = true` (the world's music,
ambience, a looped emitter) reports **no `Playing` change**: it was already
true when it arrived. Everything that starts a sound keys off that change
(`notify_live_sound`, `runtime.rs`), so nothing started it. The one pass that
would have — `start_autoplay_sounds` — ran once, inside `start_play`, on the
frame the first instances landed (the log's `start_play` at 62 instances,
`Players` at 546 twenty seconds later): an empty world. Sounds a *script*
plays were unaffected, which is why some sound worked and the place's own
did not.

Fixes: the pass now remembers what it has asked (`autoplay_asked`, once per
Sound), so it can run more than once; a replicated `Created` Sound is handed to
it from the change stream (`live_bridge::replay` → `note_live_sound`) instead of
walking 116k instances per frame. And every start now says so in logcat —
`audio: start <id> (start #n, <k> playing, frame <f>)` — because the start log
was written to a file only when `RUSTUDIO_AUDIO_LOG` was set, which made "is it
even playing?" unanswerable from the very capture that reported it.

### Reset Character: nothing was sent

The menu reset does reach the play state (`reset_request`), and for a join it
already had the right shape — do not kill anything locally, ask the server.
But it derived the character from `s.character`, the **client-side binding**
the camera and controls use, and only when that existed. On a join where the
client did not take the bound-character path, `s.character` is empty while
`Players.LocalPlayer.Character` names the model just fine, so `Reset Character`
did nothing at all and printed nothing. It now reads the Player and its
Character out of the replicated world (`local_player_ref` /
`live_player_character`) and, when there is genuinely nothing to name, says so
instead of being silent.

### What the wire has, and what this client uses

The reset request itself exists and is encoded properly — `RequestCharacterItem`
(`[131, 8, u32 spawn_flags, u32_str avatar_token, Guid player]`,
`replication_out::request_character`), validated against the session's
canonical world immediately before the write. So no, it is not a `Died` event:
the server owns the character, and it respawns on request.

What this client does **not** have is any *property write* uplink. `ClientRemote`
(`live_world.rs`) is `Event`, `Call`, `ResetCharacter`, `Contacts`,
`CharacterAnimation` — no `ChangeProperty`. That is the structural gap behind
the reset (and why "tell the server the Humanoid died" is not available), and
it is the next thing to build if a reset request alone is not enough.

## Why the same game is smooth in Play Solo and 5-16 fps joined

The report has been read the wrong way twice, so here is the measured
comparison first.

| | Play Solo (`RunMode::Play`, two DataModels) | Live join (`RunMode::Client`) |
|---|---|---|
| core scripts | yes | yes (same place) |
| renderer, UI, resolution | same | same |
| **physics** | **gameplay worker thread** | **frame thread** |
| `physics_solve_worker` | non-zero | **0.0** |
| `p3_physics_step` vs `ph_joints` | overlapped | **equal** (10.5/9.3, 10.9/10.0) |
| `pj_studio_constraints` | off-thread | **9.3-10.0 ms on the frame** |

`start_play_threaded` (`play_worker.rs`) refuses `RunMode::Client` on purpose:
"a live client's document is written by the join every frame, and the worker
would own it: two documents, one of them stale." So a join runs its whole
physics step — which on these places is nearly all `pj_studio_constraints` —
inline, once per frame, with nothing to overlap it against. Play Solo hands
the same work to the worker and the frame runs alongside it.

That is a real structural difference and it is worth about 10 ms of a 65 ms
frame. It is **not** the whole story, and saying it was would be the third
time the report had misled us.

### What the frame actually contains (join, SM-G988U)

```
frame            65      (10.7-17.2 fps; the pacing line agrees: 10.6-16.2 fps)
  play_tick      46.9    physics 12.4 (inline) + client Lua 29.5 + character 3.1
    p6b_lua      29.0    rt_step 20.8
      rt_dispatch1 17.2  dis_immediate 19.9, sig_flush 22.0 (nested, overlap)
    p6b_input_events 5.6
      input_prompts  5.6 (input_prompt_context) — when prompts are on screen
  viewport       18.6    vp_sync_draws 5.1, vp_render 4.3
  scene_sync      4.1    ss_part_draw 3.9
```

So the frame is ~46% guest Luau, ~19% inline physics, ~29% viewport/draw. The
renderer is not the problem. **`sig_flush` — the immediate signal flush — is
the single largest engine cost**, and `rt_dispatch1` is where it runs.

### The measurement that was wrong, twice

1. `dis_immediate` / `sig_flush` are accumulated under **every** `dispatch`
   call in the frame (three of them), so they are not children of
   `rt_dispatch1`; against one caller they read 116-145% of it. And nested
   flushes each opened their own `sig_flush` scope, counting the same wall
   time more than once (22.0 ms "inside" a 13.9 ms parent).
2. `rt_timers` was a bare `let _st = scope(...)` binding that lived to the end
   of the function, so the second dispatch and heap collection counted inside
   it. Now block-scoped.

Both are fixed; `dis_all` / `dis_calls` give the frame-wide total and the call
count so the next capture can say "N ms over M dispatches".

### The clip counter was also unreadable

`physics_elapsed_clipped` reported `5837.4 ms over 63 occurrences` in one 10 s
window — values far above the 66.7 ms cap per frame, which cannot come from
the 1/15 s clamp as written. It is read as *several* problems in one number:
a join's catch-up burst (a few frames, then normal) and a phone running at
10 fps (where the cap is below the real frame time, so `time()` and physics
run slow on **every** frame) produce the same line.

`animation delta clipped` was tried next and was the wrong instrument: it is
`dt - elapsed` on the **session** clock, not `Humanoid.AnimationTimeDelta`,
so it is the same wall-time number under a different name.

What was actually established, and all that the capture supports:

- the 10 s windows are exactly 10.054-10.129 s apart, so the counter delta
  arithmetic and the `frame` timings are consistent;
- measured pacing is 6.4-16.2 fps and `frame` is 58-93 ms, i.e. the frame
  scope does explain the pacing (nothing large is hiding outside it);
- `physics_frame_ticks` is 11.4-12.0 per frame: at 60-93 ms frames, physics
  is averaging **11-12 ticks per frame**, not the 4 a 60 Hz game would run.
  Whether a live client should be ticking the server's world that often is
  the next question, and it is the same question as the worker difference.

Added: `physics_clip_streak` (consecutive clipped frames, a count) and a
one-time Warning at 120 in a row, so the next capture says which of the two
it is without guessing; `dis_calls` is now reported as a count.

## The capture that answered half the questions

Two fresh sessions (`01:17` and `01:19`). Neither ended in a kick: both say
`session: ended (stopped)`, `0 stalled write(s), 0 refused` — a user Leave.

### Sound: the fix is only half-working

`audio: start <id> (start #n, k playing, frame f)` now shows what the file-only
log could not:

```
28  rbxasset://sounds/action_footsteps_plastic.mp3   (a CoreScript's footsteps)
 0  anything else
 0  "a replicated Sound arrived already playing"
```

So sounds *do* start, the "already playing, so not a restart" guard fired zero
times (it is not over-skipping), and the world's own sounds never appear at
all. The footsteps are a CoreScript calling `Play()`; the place's Sound
instances are not reaching `start_sound` by any path.

`note_live_sound` is therefore the wrong hypothesis, or it is never called, or
the Sounds are not arriving with `Playing = true`. The next capture counts it
before the class filter and prints the class, SoundId, Playing and container of
every replicated create, which separates those three cases with one number.

### `dis_all` was timed on every entry, `dis_calls` counted every one

```
dis_calls=49.7 per frame   dis_all=22.2 ms   rt_dispatch1=17.5 ms
```

That is impossible for a parent: one of its three callers alone is 78% of it.
`dispatch` is re-entered from inside the handlers it runs, so a scope on every
entry counted the same wall time repeatedly. Now counted on entry, timed only
at the outermost call — the same fault as `sig_flush`, in the same function
family, and the reason `sig_flush` (23.1) still sits inside a `dis_all` (22.2)
it cannot exceed.

### Physics is not where the 5 fps is

`physics_frame_ticks=12.0` at 61.6 ms frames is exactly 60 Hz. No catch-up, no
spiral. `pj_studio_constraints=9.2` of a 61.6 ms frame is 15%, and the worker
question (Play Solo runs physics off-thread) is worth that 15%, not the frame.

The frame is: `play_tick 41.9` (physics 10.9 + client Lua 23.9 + character
4.8), `viewport 11.4`, `scene_sync 6.9`. Of the Lua, `rt_dispatch1 17.5` is
nearly all of `p6b_rt_step 19.4`, and `sig_flush 23.1` is inside it.
**Guest Luau's own engine time — the signal flush — is the largest engine cost
in a live frame, and it is now the only one that matters.**

### New: the worker queue is measurable idle time

```
worker-to-editor queue: 668 batches, mean 35.3 ms, max 111.9 ms
worker-to-editor drain: peak 32 batches/frame, 10135 actions/frame, 19.7 ms
```

A 60 ms frame cannot drain 32 batches and 10k actions in 19.7 ms *and* be the
whole story, but the queue wait (mean 35 ms) is a latency cost the person
feels as input lag even when the frame is fine. Worth watching, not chasing.

## The capture that found the sound bug's door

`audio: replicated create reached the autoplay pass` fired **9,685 times**:

```
258  Sound   SoundId=131323304  Playing=Some(false)  in world=true   ← all of them
      Playing=Some(true) at create: 0
```

Three distinct SoundIds in the whole world (`131323304` ×254, plus
`142247768` and `10209803`). **Every one arrives with `Playing = false`**, and
my "arrived already playing" check therefore declines on all of them —
correctly. So the Sounds exist, they are in Workspace, and creation is not the
problem.

What that leaves: the server starts them later with a `Playing` property
change, and either that write never arrives, or it arrives and is dismissed.
`join sound:` says `tracks=13, fetch_attempts=61` — and every start in the
whole capture is `action_jump.mp3` or `action_footsteps_plastic.mp3`. Not one
of the world's three SoundIds is ever fetched. `notify_live_sound` is the only
place a replicated `Playing` becomes a play, so it is now logged on **every**
call (including the "nothing to do" case) and the bridge logs every
`Playing`/`SoundId` write before any filter. The next capture names which of
the two it is in one line.

## Optimisation, from the same capture's own numbers

- **`fire` formatted a string per call, before knowing there was anyone to
  tell.** The `listening` check is now first, and `name.to_string()` happens
  once, only for a fire that is actually queued. `signal_mode.defers` was also
  called twice per fire; once now.
- **The claim log was once per streaming step**: 5,000+ `streamed part(s)
  claimed` lines in one session, each an INFO format plus a logcat write on the
  frame thread. Once a second now, with the count since the last line.
- **New counts, before touching the hot path**: `fire_unlistened` and
  `fire_listened_instance` split `World::fire`'s calls into "no listener on
  this instance" and "a listener on some *other* event" — the second is the
  one a per-event listener set would fix, and at ~29 queued fires a frame out
  of 12 physics ticks it could be most of `sig_flush`. Measuring it before
  changing it, because a per-event set that misses is slower than the status
  quo for a real listener.
- **`p1_streamed_roots`**: how many subtree roots one streaming step claims
  from. One root per part means every part walks its own subtree, which is
  what the claim path's walk cost is.

## Re-examining luaur as the runtime (2026-12-03)

Asked again, with the fork's head moved on. The three objections from the
earlier review were re-tested rather than restated; one is now genuinely
fixed, and the other two are unchanged. Recording the result so this does not
get re-litigated from memory.

### What is fixed

`b2e46717` (2026-12-03) **"code-gen: fix the ARM64 codegen gate"** is a real
bug and a good catch. `is_supported()` guarded its two target blocks with
`#[cfg(CODEGEN_TARGET_A64)]` / `#[cfg(CODEGEN_TARGET_X64)]`, but those names are
plain `const bool`s derived from `target_arch` — nothing emits those cfgs.
`#[cfg]` on an unknown bare name is not an error, it is simply never true, so
both blocks were compiled out on *every* target and `is_supported()` returned
`false` unconditionally. The A64 encoders were dead code. That is exactly the
shape of bug this port is prone to (the same silent-cfg pattern cost us the
`cfg!(windows)`/`target_os` class of problem before), so it is worth noting.

Consequences: all three Android targets now compile in their CI
(`aarch64-linux-android`, `armv7-linux-androideabi`, `x86_64-linux-android`,
green on `b2e46717`). **"Does not build for Android" is no longer true.**

It also immediately exposed a second bug, because codegen had never actually
*run* before: `Test — ubuntu-latest` and `Test — windows-latest` now fail with
`attempt to multiply with overflow` at
`const_prop_state_get_combined_array_load_offset_op.rs:24` —

```rust
let array_addr_offset = function.int_op(op_b_inst)
    * core::mem::size_of::<luaur_vm::records::lua_t_value::TValue>() as i32;
```

Faithful to upstream `OptimizeConstProp.cpp:1230` (`intOp(...) * sizeof(TValue)`),
but C++ signed overflow is UB-that-wraps in practice while Rust debug panics, so
it fires the moment a const array index exceeds `i32::MAX / 16`. Turning codegen
back on is what made it reachable. Not a blocker for us — we would build release
— but "fixed a lot of bugs" is not yet the branch's state: the codegen switch-on
is mid-surgery.

### What has not changed, and decides the swap

**1. Its bytecode version cannot load the Player app.** luaur is
`LBC_VERSION_MAX = 11` (`crates/luaur-common/src/enums/luau_bytecode_tag.rs:16`),
`LBC_TYPE_VERSION_TARGET = 3`. Upstream Luau is `LBC_VERSION_MAX = 14` at
`0.748`. That gap matters to rove specifically, because rove does not only
compile *our* bytecode — it parses **Roblox's**:

- `crates/rustudio-join/src/bytecode_format.rs:135` accepts only versions
  `6 | 9 | 13 | 14` (fixtures are `luau-v9`), and
- `crates/rustudio-engine/src/player_experience.rs:83` hard-requires
  `bytecode_version == 14 && type_version == 3` for the signed Player CoreGui
  patch, then hands those raw bytes to the VM as `ChunkMode::Binary`.

Point (2) is the one that decides it: the Player InExperience app is Roblox's
own compiled v14 bytecode, signature-checked and hash-pinned. A VM whose max is
11 cannot execute it, and bytecode cannot be "upgraded" without the matching
compiler. So the fork can host a game's `Source` text only; it cannot host the
signed Player app, which is what makes a joined session look like Roblox at all.
The user's own plan — *"then upstream later"* — is therefore not a nice-to-have,
it is the **precondition** for any swap, not a follow-up to one.

**2. The 5x figure is not in the project's own measurements.** `docs/PERFORMANCE.md`
on that branch reports, against `-O3 -DNDEBUG -flto` upstream C++ Luau on its
12-program suite, best-of-N, interleaved, PGO CI binaries:

> geomean **0.99x (znver3) / 1.00x (generic)**. Eight of twelve are faster than
> the reference; `mandel` is the one large remaining gap.

and is explicit that earlier 1.2-1.7x-looking per-program numbers were
artifacts: the suite was once "0.873x → 0.803x" after a change that *looked*
good per program, and a measurement bug "showed up as a 25% swing on identical
work". By the port's own standard, 5x is not supported by its numbers; ~1.0x is
a very good result for a 1:1 translation and is what it claims.

This matters for the decision: the live frame is ~62 ms with **guest Luau at
`rt_dispatch1` 10-22 ms + `sig_flush` 20-34 ms**, and the largest single item
inside `sig_flush` turned out not to be the interpreter at all (see below). A
VM at 1.0x versus `mlua`'s vendored Luau would move a fraction of the frame,
and not the largest one. The 5x case, if it were true, would be worth the
migration cost; at 1.0x it is not, on these numbers.

### What the frame is actually made of (new, from the same capture)

`sig_flush` read 20-34 ms/frame while `sig_fires = 0.0` — *zero* handlers ran
in a 34 ms flush. That is only possible if the time was the runtime's `\0`
frame hooks, which `runtime_signals::flush_immediate` runs through the same
loop but which are not fires. They are `animate_step` and `tween_step`
(`domains::anim::run_hook`). Both — and `animator`, `anim_tracks_advance`,
`anim_tracks_pose`, `anim_keyframes_parallel` under them — were already
`bench::scope`d but were **absent from the join report's name list**, so the
single largest item in a live frame was being printed as "the flush". Five
names added in `2d5685e`; no new scopes, no new cost. The next capture says
which of them it is, and whether posing reaches the worker pool at all.

**Decision: stay on `mlua`.** The fork's own measurements put it at parity, not
5x; it still cannot load the v14 Player app; and the frame's biggest item is
not the interpreter. Revisit when v14 lands upstream in the fork — that is the
gate, and it is the user's own stated plan.

## The sound capture settles it: no `Playing` ever arrives (2026-12-03)

Third capture, 16,802 lines, 84 s of a joined session. It answers the question
the last two could not, and the answer is not the one being investigated.

**The two new log lines were correct and both fired.** The replay's `Playing`/
`SoundId` counter fired on every replicated `Sound` property write — but the
*value* is the answer:

```
grep -c 'Playing=true'                                     0
grep -c 'audio: replicated Sound changed'               123
grep -c 'Playing=false'                                123
grep -c 'Playing=(true|Some(Bool(true)))'                 0
```

Every replicated Sound property event in the whole session is
`Playing=false`. There is **no `Playing = true` in the capture at all** — not
at replication, not later, not once. 250 Sounds replicate (9 distinct SoundIds,
all in Workspace, all `Playing=false`), 12,818 creates reach the autoplay pass,
and not one asks to play.

**So the wire decoder is not dropping it.** That was the remaining doubt. It is
answered by the ack ledger, which is rove's own accounting of *every* property
change the server sent (`property ack diagnostics: received=…`):

```
join live: receive · 7284 pkt (7282 rep) · 47184 inst · … · 7283 rows … 503040 written here
```

503,040 property writes observed and 47,184 instances tracked. If the server
ever put `Sound.Playing = true` on the wire it would be in
`property_changes_received`, and the replay's counter would print it. Neither
happens. **The server never sends it.**

**What that means for the fix.** The previous plan (count more, then find the
filter) cannot work: there is nothing to filter. The two remaining candidates
are both on the *outbound* side or in the world model, not in replication:

1. the game starts its sounds from a server script that keeps running only
   while the player's character is set up the way it expects, and the client
   never sends what completes that (we have **no property-write uplink** —
   `ClientRemote` is `Event | Call | ResetCharacter | Contacts |
   CharacterAnimation`), or
2. the sound is a `SoundId` write followed by a delayed `Playing=true` that
   lands outside the 84 s window (unlikely: 12,818 creates do autoplay, and
   none of the 9 ids ever plays).

**The re-triggering is real and is a separate bug** — and it is the "plays once
then never" the user describes. `179235828` is started 13 times, `start #1` →
`#13`, at frames 796, 798, 800, 802, … — every second frame, ~170 ms apart,
`live_tracks` constant at 1. Same `Sound` `Ref`, so same `sound_key`, so
`audio.play(key, …)` restarts the file before it can be heard each time. A
sound that is replaced every 170 ms is indistinguishable from silence. The
"already playing, so not a restart" guard exists for exactly this and **it never
logged** (`grep -c 'is already playing'` = 0), which means the guard's
`tracks[key].id == id && audio.is_playing(key)` test is false on every one of
those re-triggers — the track's id or the audio state is not what the guard
expects. That is a self-contained bug with a one-line cause, and it is worth
fixing before the server-side question.

## Syncing with upstream rustudio: what the attempt established (2026-12-03)

Attempted the cherry-pick sync the user asked for: upstream's engine / render /
physics / core / player / luau-vm commits only, no Studio (`src/`) work. The
result is worth recording precisely, because it is not a matter of effort.

**The histories are disjoint.** `rustudio-org/rustudio` and this mirror have
**no common commit** (`git merge-base` is empty; the clone is not shallow —
`git rev-parse --is-shallow-repository` says false). `git merge upstream/main`
is therefore impossible. Every commit has to be replayed individually.

**Triage: 322 commits ahead.** 42 are pure `src/` (Studio UI) — excluded by the
user's direction. 16 are merges, 17 docs-only, 11 CI, ~24 web/proxy. That
leaves **155 candidates** touching `engine`, `render`, `physics`, `core`,
`player`, `luau-vm`.

**129 of 155 apply cleanly**, which is much better than the aggregate diff
suggests (`engine` alone reads as +19,553/−12,193, but most of that is
upstream's own churn since the branch point, not a mismatch with us). 32 landed
on the first pass, including genuinely relevant work:

- *Stop re-posing streamed joints and budget Play's first replication* (#53)
- *Animator bindings: journal marks are read in place*
- *Attributes keep non-UTF-8 strings byte for byte*
- *Play: Cameras never replicate to clients*
- *FloatCurveKey: Time, Value and Interpolation are writable*
- *WaitForChild resumes the waiting script when the child arrives*
- *Luau: a load error fails `luau_load` instead of returning the message*
- *UIGradient hard edges stay sharp*, *UICorner per-corner radii*, *MeshSize
  reads InitialSize*, *ScriptProfilerService* members, *Color3 contrast methods*

**But the set does not compile, and the reason is structural.** The applied
commits are not self-contained: they call helpers added by commits that
conflicted. Three examples, each traced to its source:

| symbol the build needs | provided by |
|---|---|
| `Document::visit_marks_for` | `1ea813bb` *Play frame-time fixes* (conflicted) |
| `gui::walk::Walk::fullscreen_ext` | `2d42c610` *UIStroke* (not applied) |
| `rustudio_core::{engine,client}_flags` | `efe3ebd9` *Color3 contrast* — applied, but the `core` half came from a conflicted commit |

The keystone is `1ea813bb` — upstream's **"Play frame-time fixes: StyleSheets,
bulk destroy and arrival, background stalls"**, which is precisely the kind of
commit worth having. It is 18 files and **17 conflict hunks across 8 files**
(`runtime.rs` 7, `physics.rs` 3, `scene.rs` 2, plus `doc.rs`, `gui_input.rs`,
`world_part.rs`, `runtime_ext.rs`, `play.rs`). Its `doc.rs` hunk alone is an
enum-discriminant collision: we assign `Modal = 25 … LiveExternalAttachments =
28`, it assigns `StepPhysics = 25 … StyleProps = 27` — a real merge, not a
whitespace fight.

So the honest shape of the job: the conflict-free 32 are accidental and
incomplete; the value is in the conflicted ones, and each needs its 10–20
hunks read and reconciled by hand against two divergent trees. That is
doable — it is not doable *blind*, and each one has to be compiled, which
means one CI round-trip (≈6–10 min) per candidate.

**Also found while doing this:** `render_thread.rs` was never declared in
`crates/rustudio-render/src/lib.rs`. It was therefore unreachable from any
crate, which is why "it exists and is tested" and "nothing calls it" were both
true. Declaring it (`117d845e`) plus the port is what makes the render split
real.

### The keystone, attempted properly (2026-12-03)

`1ea813bb` was replayed alone on a clean tree so its conflicts were the only
variable: **8 files, 17 hunks**. All were resolved by hand — the enum collision
in `doc.rs` (ours `25–28`, theirs `25–27` → ours 25–28, theirs renumbered
29–31), additive hunks kept from both sides, and two `physics.rs` hunks taken
from upstream whole because they thread a new `own_root`/`weightless` binding
through the mass path.

It then needed four things our tree has never had, each found only after the
previous one compiled:

1. `Document::visit_marks_for` — the journal visitor `1ea813bb` exists to use.
2. `ext::DeviceInput` (a 23-line struct + `Default`).
3. **`rustudio_core::devices`** — a *1,098-line module* that does not exist in
   our tree at all.
4. `crate::mech::DEVICE_*` constants that `devices.rs` uses.

So `1ea813bb` is not "Play frame-time fixes" in any separable sense: it is the
**Device Simulator** (device frames, display scaling, safe areas, orientation,
`CurrentScreenOrientation`/`MouseEnabled` change events), the native
**StyleSheet engine** (`gui_style_match.rs`, 670 lines), the journal visitor,
and the scene/physics fixes — landed together, each depending on the last.

That is the finding, and it settles the method question the earlier section
left open: **upstream's commits are not independently cherry-pickable.** An
apparently self-contained perf commit is a slice through four subsystems, and
a mirror that lacks those subsystems cannot take it without taking them too —
at which point it is the bulk re-base, and the bulk re-base is not possible
either (no merge base).

What *is* available, and should be used: the **32 commits measured to apply
cleanly and to be free of these dependencies** (listed in the earlier section),
which are mostly self-contained fixes — `WaitForChild` resumption, non-UTF-8
attribute strings, `luau_load` error paths, camera replication, per-corner
`UICorner`, `MeshSize`, `FloatCurveKey` writability, the profiler service.
They need one more compile round to confirm the set is closed, which is the
next step rather than more cherry-picking.

### What landed (2026-12-03, `9fcbdcf`)

32 upstream commits, merged. CI: `check (windows-latest)` **success**,
`linux-release` **success**, `join` ubuntu and windows **success**, `lockfile`
**success**. (Ubuntu's `check` runner stalled past 15 minutes on the same
commit — the same runner flakiness that has cost most of a day; the code is
identical on both platforms.)

The set that survives without the missing subsystems:

- **`#53` stop re-posing streamed joints and budget Play's first replication** —
  the one most likely to move the joined frame.
- The client makes its own PlayerGui on joining; the server's arrives after.
- Play: cameras never replicate to clients.
- Join data: stale records the server lists as invalid are skipped.
- Team Create: 0xa9 LZ4-wrapped replication packets.
- Remote calls: nil in a tuple goes as tag 0x00.
- Attributes keep non-UTF-8 strings byte for byte.
- `WaitForChild` resumes the waiting script when the child arrives.
- Luau: a load error fails `luau_load` instead of returning it as the function.
- UICorner per-corner radii, UIGradient hard edges, MeshSize from InitialSize,
  FloatCurveKey writability, ScriptProfilerService members.
- Water mesh duplicate `WATER_RAY_DROP` offset; adorn near-plane clipping.
- Physics: the frame step cap's throttle fraction, named and tested.
- Bench: a thread not started yet is named by its function.

Excluded on purpose, with the reason recorded above: `1ea813bb` (Device
Simulator + native StyleSheets + journal visitor + scene/physics, 1098-line
`devices.rs` absent here), and the three commits that call
`visit_marks_for` / `Walk::fullscreen_ext` / `rustudio_core::engine_flags`.
Dropping them was not a judgement call — they cannot compile without the
subsystems, and the subsystems are the bulk re-base.

### 2026-12-03 R15 scene dependency fan-out

The `15:31:36` Android capture reports `scene_sync=5.0 ms`,
`vp_sync_draws=9.1 ms`, about 582 moved scene candidates and 138 full
scene/draw-resolution candidates per frame. These timings are nested in the
frame scopes: they are not newly discovered additive costs. The capture does
not distinguish how many full redraws were caused by clothing-atlas sibling
motion, so it cannot establish a device speedup for this change.

`ScenePart::deps` included every other R15 atlas body part because its colour
can affect a clothing composite. The old dependency fan-out also rebuilt the
whole draw when any such sibling's **CFrame** changed, although the colour
atlas does not depend on pose. Track pose dependencies separately for skin
and fitted garments; a BasePart CFrame mark still rebuilds the owners that
actually use its pose. Other changes, including colour, size, tree changes,
and non-BasePart dependencies, keep the prior conservative invalidation.
Updates remain driven by the existing document change journal, not a new
full-world walk. A new `ss_dep_pose_skipped` count will show the actual
avoided fan-out on device; `sd_*` and `skin_lookup` were already nested
scopes, now included in the live timing report for attribution.

A second potential problem predates this change: `skin::RigIndex::build`
walks the entire document after a rig invalidation. The capture did not count
such scans, so this may or may not be significant in that run. The new
`skin_rig_full_scans` count exposes it; replacing it requires change-stream
tracking of additions, removals and reparenting rather than another per-frame
world walk.

### 2026-12-13 The joint graph's signature: an add-only body change is not a full re-read

Both captures put `pj_studio_constraints` at 7.8-11.1 ms of a 61-67 ms frame —
two thirds of `ph_joints` and the largest single item the engine itself owns
(the rest of `play_tick` is the dispatch loop running the place's own handlers).
It is the per-frame pass that reads every tracked connector's description out of
the document; the cache re-reads one only when the journal marks it, *or* when
its signature changed:

```
sig = (dyn_version, world.bodies.len(), world.colliders.len())
```

`dyn_version` bumps for every dynamic body the world adds **or** removes, so a
socket-streamed place re-read every constraint's description on any frame that
brought parts in — which is most frames of a session.

The cache needs less than that. A description holds body handles
(`solver_joints::End.body`), and a live handle stays the same body for as long
as the body lives: rapier's handles carry a generation, so a dead one reads as
absent. A part only changes which body it is on by being dropped and rebuilt,
and `Physics::build` drops the whole closure it rebuilds — every part of the old
assembly and every welded neighbour — so the old assembly empties and
`Physics::drop_part` removes its body. Body removals now all go through
`Physics::remove_body`, which counts them (`bodies_removed`).

A frame whose signature moved while `bodies_removed` did not and neither the
body nor the collider count shrank is therefore **add-only**, and it cannot have
invalidated a description whose ends still hold live bodies. It re-reads only
the ones with a handle the world no longer holds, and keeps the rest.

An end *without* a body is not retried on its own: it is an anchored part's
static side or a Ref that has not replicated yet, and both arrive as journal
marks — a constraint is a dep of its own attachments and their parts, so an
`Anchored` write, a re-parent, or the instance turning up marks it. A part that
gains a body any other way rebuilds an assembly first, which removes the old
body and takes the full path. The one value a description takes from a collider
is an anchored end's mass (`studio_mass`), which is why a frame that *lost* a
collider still takes the full read; a new one (a streamed anchored part) does
not, and a description picks up a replaced collider's mass on the next mark that
touches it, as it did before this signature existed.

`sj_add_only` counts those frames, `sj_add_only_reads` the descriptions they
re-read, and `sj_full_bodies` should now stay at zero in a streaming session
unless a frame also removed a body (a character respawning, a part leaving the
world, an assembly rebuilt around a change).

Two scopes now divide what is left of the pass: `pj_refresh` (the descriptions a
non-full frame re-reads — the journal's, the `volatile` ends', a stale handle's)
and `pj_keep` (the per-connector hand-over to the solver: one `upsert` per
changed description, one `keep` for every other tracked constraint).

**Not measured on a device**: there is no after-capture. If a later log shows
`pj_studio_constraints` still at 8-11 ms with `sj_full_bodies` at zero and
`sj_add_only` rising, the cost is `pj_keep` or `pj_refresh` (the ends that must
be read every frame whatever the journal says: a Humanoid's own joints and
client-owned movers), not the full read — and `sj_dirty` against `sj_joints`
says how many of them there are.

## 2026-12-14 — the proximity-prompt step, from the first log with the fx roll-up in it

Capture: `rustudio-logs-20261214-005646.txt` (rustudio 0.5.2, aarch64, Samsung
SM-N986U / SM8250 / Adreno 650, Android 13). Two runs, thirteen windows each.
Steady state is `frame` ≈ 41 ms both runs, and the order does not change between
them:

| scope | run 03:53 | run 00:54 |
|---|---|---|
| `frame` | 41.6 | 40.9 |
| `play_tick` | 32.7 | 31.7 |
| `p6_client_lua` | 30.6 | 26.6 |
| `p6b_rt_step` | 21.8 | 21.0 |
| `rt_domains_step` | 20.6 | 20.3 |
| `dstep_gui_input` | 19.8 | 19.5 |
| `input_prompts` | 18.2 | 19.1 |
| `input_prompt_context` | **18.0** | 0.1 |
| `input_prompt_select` | 0.2 | **19.0** |
| `sig_flush` | 21.1 | 21.8 |
| `viewport` | 7.8 | 7.9 |
| `p3_physics_step` | 0.3 | 0.4 |

(The medians of the windows in each run.) The prompt step is the largest single
engine item in the frame, and the build that added the context caching moved the
cost from phase 27 to phase 28 without changing it: **a constant ~18-19 ms per
frame whatever the run, landing in whichever prompt phase runs the query first.**
That shape is not a loop over candidates — see below.

`sj_full_bodies` is 0.1, `sj_joints` 1.0, `sj_add_only` 0.0: the joint cache
change holds, the full read is not happening, and nothing in the physics is
large enough to matter (`p3_physics_step` 0.3-0.4 ms, `physics_solve` 0.3-0.4,
`live_apply_ordered` 1.3). Replication is not the cost either.

### What the prompt step's own diagnostics say

`Live prompt selection sample` every 180 steps: `character=true root=true
camera=true enabled=23..43 in_workspace=20..40 positioned=20..40 in_range=0
on_screen=0 shown=0 max_act=10.0 min_dist=21.2..24.6`. Between twenty and forty
prompts are tracked, **none is ever in range**, nothing is ever shown, and the
closest sits 21-25 studs away. The per-prompt loop in `select_prompts` is
therefore twenty to forty `IsDescendantOf` + property reads + a distance
compare, which cannot be 19 ms; the loop was never the cost. What is left in
that phase is `G.prompt_candidates` — the `PromptGrid` query — and, in the older
build, the `GetService("Players")` walk `prompt_context` did every frame before
`local_player` was cached.

### The change

The grid now reports whether its answer *could* have changed, and the selection
reuses the set it already holds when the answer is no:

- `PromptGrid::sync` returns `false` when no prompt-relevant mark touched a
  prompt this frame and no rebuild happened (the marks are still drained: a
  reader that skips without draining overflows and rebuilds the whole
  Workspace instead).
- `G.prompt_candidates` answers `nil` when `sync` said `false` *and* the
  character is still in the same `PROMPT_CELL_STUDS` cell as the previous call
  (the cell decides which nine cells `nearby` reads). `select_prompts` then
  returns the table it returned last time — publication only ever reads it.
- The document's prompt-relevant property list gained the properties the
  selection loop compares a candidate on beyond the frames it already marked:
  `Enabled`, `Exclusivity`, `KeyboardKeyCode`, `RequiresLineOfSight`,
  `UIOffset`, `HoldDuration`, `Style`, `ObjectText`, `ActionText`,
  `ClickablePrompt`. Without `Enabled` in it, a prompt enabled by a script would
  stay hidden behind a skip until something else moved — the skip is only sound
  if every input marks.
- The mark walk also stopped calling `descendants_of` for a childless marked
  instance (a streamed part, an Attachment, an emitter, a bullet hole): every
  instance a subtree is made of carries its own tree mark, so the walk re-read
  one instance through an iterator that walks a subtree. Containers (Models,
  Folders, the Workspace) still walk.

Instrumentation, because this is unmeasured on a device: `input_prompt_candidates`
(phase 35, the only piece of `select_prompts` that walks the document),
`prompt_grid_sync` / `prompt_grid_rebuild` / `prompt_grid_nearby` (ms), the
counts `prompt_grid_marks` (marks walked), `prompt_grid_dirty` (prompts
re-read), `prompt_grid_candidates` (candidates the loop then filtered),
`prompt_grid_rebuilds` / `prompt_grid_scanned` / `prompt_grid_found` (a full
Workspace walk and what it took) and `prompt_grid_skips` (frames the query was
not run at all). A new coverage line splits `dstep_gui_input` → `input_prompts`
→ its five phases, and `input_prompt_select` → `input_prompt_candidates`.

**Expected on the next capture**: `prompt_grid_skips` ≈ 1.0 per frame in this
world (the character stands still, `min_dist` is constant), `input_prompt_select`
≈ 0 on those frames, `dstep_gui_input` ≈ 0.5-1 ms, `play_tick` ≈ 13-14 ms. If
instead `prompt_grid_rebuilds` is 1.0 per frame, the grid is being told
`Marks::All` every frame (a `mark_all` in the frame path, or a reader falling
`JOURNAL_READER_LAG` behind) and that is the bug — `prompt_grid_scanned` would
be the 34 000 instances each time.

### Still open from this capture

- **Welds and accessories.** `Live: character rig status` logs only changes, and
  in one second `joints`/`welds` run 6/9 → 19/30 → 6/9 while `acc=3 attached=3`
  and `open` is 1-2. The rig's descendants are being added *and removed*
  repeatedly with one weld always naming a part that is not in the document, and
  the counts collapse back to the base rig. That is the shape of a re-attach
  loop, not of missing replication: the next step is to log which class and
  which parent each churn is, not to change the joint code.
- **Welds on the wire.** Every `weld_*` counter is 0.0 for the whole capture
  (`weld_entered_writes` 0.1 on some frames), i.e. the wire delivered no
  `WeldConstraint` `State` / `CFrame0` / endpoint sets at all. Whatever moves
  welds in this place does it by creating and removing them.
- **Emitters.** `fx_emit_seen` = `fx_emit_applied` = 1.5/frame with
  `fx_emit_lost` 2.3 particles: requests reach the queue and are claimed; the
  loss is small and is not the "emitters are broken" report. What is worth a
  look is `join: effect create class=ParticleEmitter parent=DataModel
  total=…512` beside `parent=Attachment total=…1024`: a third of the emitters
  arrive before their parent and are held at the DataModel root
  (`waiting_for_parent`), which is where a burst on a host with no transform
  is lost. Count how many are still waiting at the end of a session before
  changing the create path.
- **`sig_flush` 21 ms** is guest `Changed` handlers and is in every frame of
  both runs with `sig_fires` at 3-15: it is the place's own code, and the scopes
  that would split it (`animate_step`, `tween_step`) are already in the report
  and already small.

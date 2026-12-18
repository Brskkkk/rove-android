# Live Android performance measurements

These diagnostics are for locating latency, not estimating network ping or GPU
performance. Do not include logs containing account/session information in a
public issue or repository.

## MM2 baseline

A user-provided Android MM2 log, collected before the sampling added here,
reported roughly 10–21 FPS over 10-second windows. A late representative window
reported 13.2 FPS, a worst frame gap of 112 ms, and nested wall times of 74.7
ms/frame for `frame`, 53.8 for `play_tick`, and 33.0 for `p6_client_lua`.
The scopes overlap and can include waits; they must not be summed or called CPU
time. Another window reported an initial worst frame gap of 1,094 ms. Packet
`decode+commit` wall durations occasionally exceeded a second. The earlier
`p6b_rt_step=0` reading was missing the normal RunService path and does not mean
that runtime step took zero time. Driver activation was not established from
that log.

A later MM2 capture on an Adreno 650 confirmed Turnip Mesa 26.3.1-lto
was active. Representative settled windows reported 14.7–16.5 FPS,
59.5–66.3 ms/frame, `play_tick` 44.8–49.8 ms/frame, `p6_client_lua`
27.5–31.5, and `dstep_gui_input` 21.5–22.7. The sampled client-update
thread CPU was approximately 27.8–31.7 ms versus wall 28–32 ms per sampled
update. These nested wall scopes are not additive, and the CPU sample does
not measure other threads. The GUI section alone does not identify which
GUI operation is responsible. In stalls, the reliable reader-to-feed queue
mean reached 552.6–1,761 ms with maxima of 5,395–6,134 ms; those figures
exclude wire transit before the read and cannot establish total packet latency.
A candidate build and same-device comparison are still needed.

A subsequent capture with the first GUI breakdown showed roughly 19–22 ms/frame
in `input_step_client`; in representative settled windows `input_styles` was
0–0.8 ms/frame, `input_prune` 0–0.4, and `input_prompts` about 0.1. Mouse,
focus and topbar each rounded to 0.0. These scopes do not explain the remaining
GUI time. Additional instrumentation now covers roots, state, haptics, inspect,
tracking, tools, page layouts, drags, adornments and touch-button startup. The
capture is a new diagnostic baseline, not evidence of an improvement.

The next MM2 capture identified `input_tools` as the dominant GUI scope at
roughly 19–21 ms/frame in settled windows (for example, frame 58.7 ms,
`play_tick` 44.2, `dstep_gui_input` 20.6 and `input_tools` 20.3). Another
window showed 23.8 ms in `input_tools`. This encompasses the local-player,
character and tool lookup and occasional equip events, not a demonstrated
cause within them. New nested tool scopes split these operations; gather a new
capture before choosing a targeted optimization. They add profiling overhead.

The candidate tool tracker caches its lookup dependencies and only repeats
Luau's player/character/tool lookups after a relevant change. The new
`input_tools_watch` scope measures the revision/dependency check, while the
other tool subscopes count only refreshes. A CI synthetic comparison prints
baseline and cached loop times with both a stable document and unrelated
property churn; it is not a substitute for the same-device MM2 comparison.
No Android improvement is assumed until that comparison is collected.

A subsequent S20 Ultra MM2 capture of the candidate reported 17.3–22.5 FPS
in several settled windows. At 13:59:40, the section report was `frame=47.7`,
`play_tick=37.1`, `input_step_client=19.3`, `input_prompts=19.0`, and
`input_tools=0.0` ms/frame. Earlier in the same capture a window had
`input_tools=0.9` and `input_tools_player=0.9`. This supports a large reduction
in the measured tool scope compared with the earlier capture, but the scenes
and scheduling are not controlled enough to attribute the entire frame-time
change or predict FPS. These are nested wall times, not additive CPU costs.

`step_prompts` already consumes a class-signal-maintained `ProximityPrompt` set;
there is no per-frame Workspace descendant scan to eliminate. Its scope also
includes dialog/prompt UI startup, hold processing, player/root/camera lookup,
selection, and show/hide notifications. The capture does not establish which
of those costs the 19 ms or how many prompts were tracked. A new candidate
splits these into `input_prompt_start`, `input_prompt_holds`,
`input_prompt_context`, `input_prompt_select`, and `input_prompt_publish` and
reports a mean tracked count per step. Counts cover the DataModel, not merely
Workspace or nearby prompts. Subscopes and counting add measurement overhead;
collect the same-device comparison before choosing a native filter. Any native
filter must preserve script-visible defaults, transforms for Parts, Attachments
and Models, activation distances, order/exclusivity, line of sight, holds and
show/hide transitions. In particular, an empty prompt set alone is not grounds
to skip dialog startup or pending prompt cleanup.

The next S20 Ultra capture (with those subscopes) recorded zero tracked
prompts in its reported windows. At 16:24:34 it reported 13.2 FPS, 74.7 ms
`frame`, 24.4 ms `input_prompts`, 24.2 ms `input_prompt_context`, and 0.0 ms
`input_prompt_select` per frame. Other windows showed context at 14.3–26.2 ms.
This identifies context lookup—not a per-prompt loop—as the measured scope;
wall time can still include scheduling. The candidate skips context/selection
only when both tracked and previously shown sets are empty, while still
starting UI, advancing holds, and invoking prompt-service publication. A prompt
that streams in or was shown and then removed takes the normal path. A CI
synthetic comparison times the previous and candidate paths with zero prompts;
its artificial Player child counts are not a substitute for phone measurements.
A later report attributed 25–44 ms/frame to `input_prompt_publish`, but the
underlying 17:16 log was not available for independent verification. The next
build keeps the service lookup and Enabled read every idle step, including
immediate recreation after removal, and reuses a private, read-only empty set
instead of allocating it each frame. `input_prompt_service` and
`input_prompt_enabled` nest inside publication to distinguish the service
lookup from the Enabled read; the residual includes loop work, Lua call and
profiling overhead. These are wall scopes and may include descheduling or GC;
`vp_render` is not a GPU timing. The prompt tracking line also reports idle
steps (both tracked and shown sets empty), so a zero tracked count alone is not
mistaken for proof that publication had nothing to hide. The extra scopes have
measurement overhead, and no phone FPS improvement is claimed without a new
capture. A time-throttled service visit is not equivalent: it can delay service
creation after removal.

The earlier capture also reported a frame with 9,776 actions and a separate maximum
of 15.3 ms apply/replay, but these maxima need not describe the same frame.
Queue and gameplay latency must be measured before imposing any drain budget.

### Other MM2 scopes and interpretation

In that same capture, the 12:47:44 window recorded `scene_sync=5.1`,
`viewport=8.2` and nested `vp_render=2.1` ms/frame; at 12:48:34 those
were 9.0, 15.5 and 3.1 respectively. `p2_character` / `p3_physics_step`
were 3.2 / 5.8 and 4.3 / 9.9. These are wall scopes, not GPU timestamps;
`vp_render` itself includes renderer-side CPU culling and command encoding,
not just GPU execution. The difference from `viewport` does not isolate
culling. Scene sync already uses document journal marks, including tree and
non-BasePart dependencies (meshes, decals, clothing and terrain); a queue
limited to five part properties would miss visible changes. The solver already
uses fixed colliders for anchored assemblies. Streamed-claim log counts report
new parts checked for ownership, not evidence that sleeping bodies woke.

The 12:48:24 worker-to-editor line reports 785 **batches consumed during the
window**, not a 785-batch backlog, with a mean age of 52.9 ms and max 228.4 ms.
The worker's 10-second decode+commit **wall** total reached 4,900.7 ms in one
window; sampled thread CPU was 233.2 ms for 53 packets, not a measurement of
10-second total CPU. Neither establishes CPU starvation. Coalescing ordered
property changes or delaying the queue behind a hard per-frame budget can
change script-observable signals and remote ordering or increase lag, so it
requires a proven safe boundary and latency measurements. No drain budget is
applied in the current candidate: its `worker-to-editor drain` line reports
independent per-frame maxima for batch count, action count and apply/replay wall
time. It excludes taking the queue, includes scheduling and some surrounding
bookkeeping, and does not report a queue depth or a strict per-batch cost.

For incoming RemoteEvents, the candidate only serializes the validated source
arguments to compute their exact startup quota size when a reliable event
actually has to be queued. Immediate delivery still drains queued events first;
unreliable startup events are still dropped and the same count and serialized
byte limits apply. This removes a known allocation on the immediate-delivery
path, but its contribution to MM2 frame time has not been measured. The live
CI test `remote_queue_sizing_synthetic_benchmark` compares the old sizing work
with a no-queue branch for three synthetic tuples on the same runner. It omits
argument conversion, runtime dispatch, and device effects; it cannot establish
a frame-time improvement.

The `replay` template-copy vector and character-focus lookup remain unchanged
pending representative profiles and template-active correctness coverage. The
pose uplink already uses the owned root; changing the focus lookup to that root
alone would miss cases where the server owns the character or binding is not
complete.

Additional candidate-build diagnostics expose the existing viewport, scene
and physics subscopes, plus streamed-part scanning and claim time. The
streamed-part pass now skips its Workspace walk when the document, Workspace
and tree revision are unchanged; a changed tree still triggers the same full
scan. A synthetic CI comparison measures the old walk against the revision
check for a stable 10,000-part document. The Android before/after time and
fraction of frames with unchanged trees are not yet measured. The existing
claim code processes newly present parts, not all subsequent ownership-only
changes; the revision gate does not fix that separate ownership gap.

The actual SSAO apply shader samples `scene_copy` via `ssao_encoded_scene`:
removing the copy without changing that shader would use stale scene data.
SSAO cost and policy therefore need GPU timing and visual comparisons. The
candidate avoids the second MaterialVariant lookup for unobscured Plastic
parts and avoids allocating/formatting a referent string per renderer item
update, retaining the prior material seed; parity tests cover both. A CI
microbenchmark compares the old and new identity calculation on the same
synthetic inputs, but does not measure the full Android frame.

## Repeatable comparison

Use the same release build configuration, device, graphics settings, game,
server population, position and camera, and comparable thermal/charging state.
After the world settles, capture at least two minutes of play, including a
repeatable movement path. Compare the 10-second `Live: frame pacing` lines,
including worst gaps and gaps over 50 ms, not just average FPS. Record any join,
asset download, server or scene differences. Compare at least one baseline and
one candidate build; repeat when variability is large. A desktop CI fixture is
useful for correctness and reproducibility but does not establish Android FPS.

New 10-second aggregate diagnostics:

* `Live: section wall ms/frame` lists nested scopes. It includes scheduling and
  waits, can include work handed back by the gameplay worker, and is not GPU
  time. `p6b_rt_step` includes the normal client RunService path. GUI
  subscopes expose pruning, styles (including nested rule/index/match/apply
  work and watch reset), prompts, mouse, focus, topbar, roots, state, effects,
  inspect, tracking, tools, pages, drags, adornments and touch buttons. Unlisted
  overhead still contributes to `dstep_gui_input`; zero can also mean no calls
  in that window. The scopes add instrumentation overhead.
* `Live: sampled client update` compares wall time to CPU time on the thread
  executing the client update, sampled once per 16 display-frame numbers. It
  does not account for CPU used by other threads or GPU work. Samples may not
  represent all frames; a benchmark draining counters can reset the series.
* `session: sampled decode+commit` compares wall and CPU time for one in 16
  ingests on the session thread. It is a sample, not the total worker CPU.
* `session: reliable reader-to-feed` measures from completion of a reliable
  stream read to processing, including a blocked queue send. It excludes time
  before the read and all datagrams, and is not network latency. The maximum
  queued count is observed after a dequeue, not a time-weighted queue depth.
* `worker-to-editor queue` starts when a batch is published after processing;
  it is neither wire latency nor the reliable reader queue.

GPU timing requires supported timestamp-query features and explicit enablement;
see `docs/ANDROID.md`. Mesa being bundled is not evidence the selected device
actually used it. These measures must precede targeted changes and be repeated
afterward; do not infer an FPS gain from build flags or a synthetic benchmark.

## Remote-character presentation, 2026-12-13

A joined client used to run two render-only histories for one remote character:
`PhysicsPresentation` (per-part, sampled at `now − 100 ms`, linear + slerp with a
bounded prediction) for loose parts, and a separate per-model position tween in
`live_remote_presentation.rs` for Humanoid rigs. The tween ignored rotation and
had no delay, so a remote player turning in place slid sideways and every packet
was a visible step; two histories for one rig can also alternate an old and a
new pose.

The rig is now driven by the physics history: `PhysicsPresentation` tracks a
remote Humanoid's **root**, and `apply_remote_presentation` moves every movable
part of that rig as one rigid transform (`rigid_presentation`, from the root's
authoritative pose to the sampled one). The per-model tween and its constants
are gone; the buffer sample is unchanged for loose parts.

This does not claim an FPS change. It adds one `move_item` per rig part when the
sample differs from the document pose (previously the tween also moved every
part, by a translation), and removes the per-frame `ClassIndex` update and
Humanoid walk from the old path. A same-device capture should be compared for
`live_buffer_draw`, `live_buffer_record` and frame time before any number is
written down.

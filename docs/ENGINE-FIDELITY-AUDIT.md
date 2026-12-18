# Engine fidelity and performance audit

This is an incremental comparison, not a claim of complete Roblox compatibility.
The public `kingdudely/Roblox-Studio-MacOS-2026` repository at `f7489b6`
contains decompiled C-like fragments labelled Studio 0.735, macOS x86-64.
It is neither a complete engine source release nor a measurement of the Android
client. Symbol names and reconstructed control flow are clues, not a formal
specification. No source code was copied from it; validate behavior against
Roblox and documented APIs before making parity claims.

## Initial observations

* `collision/BroadPhaseSpatialGridHierarchical.c` contains named hierarchical
  broad-phase ray-cast, shape-cast and collider operations. Rustudio uses a
  Rapier physics broad phase, an engine `QueryGrid` for part queries, and a
  separate `PromptGrid` for prompts. These do not establish that one shared
  index exists in Roblox, nor that any grid is faster on a particular phone.
  Measure query counts, update cost, memory and accuracy before redesigning.
* `network/PhysicsReceiverS2.c` includes remote-time parameters and frame-buffer
  methods; `rbx/MechanismInterpolationParallelManager.c` includes assembly
  interpolation tasks. Rustudio's remote presentation currently interpolates
  using worker-publication timestamps and bounded humanoid prediction. This is
  an architectural difference, not proof of identical wire timing or a claim
  that Studio's full interpolation algorithm has been reconstructed.
* `network/InstanceObjectManager.c` names separate processing for added,
  removed and dependency-changed instances. These names show work staging in
  this artifact, not its complexity or CPU cost. In Rustudio, the live replica
  currently revisits all unresolved references and waiting parents at the end
  of each `Live::apply` call. During initial loading the editor now passes up
  to 64 ordered actions per call instead of one. In an unoptimized x86-64
  synthetic run with 2,048 no-op actions and 2,000 unresolved references,
  single-action calls took 1,683.7 ms versus 26.0 ms for chunks of 64. Both
  retained 2,000 unresolved refs. This isolates repeated scans; it does not
  measure Android, Roblox, a real world, FPS, or end-to-end load time. Run the
  ignored `benchmark_unresolved_refs_single_actions_vs_chunks` test to repeat.
* `rbx/BestPromptsAndIndicators.c` contains a destructor in this snapshot, not
  the selection logic. Roblox's published API describes visibility limits and
  indicators. Rustudio's existing prompt selector does not yet implement
  `MaxPromptsVisible` or indicator selection/publication; adding those needs
  parity tests for exclusivity, priority, movement and lifecycle before it can
  be described as faithful.

## Next measurements

For the same Android device, place, account, camera and build mode, record
join duration, peak queue depth/dropped batches, main-thread drain time, frame
percentiles and remote-character presentation before and after. Use synthetic
microbenchmarks to isolate suspected hot paths, and real captures to establish
whether those paths matter. The previous device log shows queue overflow, but
no device capture yet verifies the chunked-drain fix.

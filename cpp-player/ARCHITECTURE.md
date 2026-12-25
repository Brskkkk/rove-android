# Focused C++ player — cut-list and module map

Direction (user pivot, 25 Dec 2026): read the Rustudio/Rove Rust source as a
behaviour spec only. Do NOT transliterate Rustudio files. Build a new,
focused native C++ player that works like the official Roblox player for
live play, cut down to only what joining and playing a place needs —
place-ID join in, live world out. Native Luau VM in-process (no JVM, no
GC pauses in the frame path). System Vulkan only on Android (no
Turnip/PanVK/adrenotools/Mesa/custom drivers). The Rust v9 APK
(A2159788, dev.rove.player) stays untouched as fallback.

Source inspected on rove-player-build in rove-android-gh @ c6b03d8
(branch refactor/live-client-decoupling; v9 delivered state). Rust tree
accounting (wc -l at inspection): src 133,786; rustudio-engine 124,444;
rustudio-player 40,526; rustudio-core 40,342; rustudio-render 35,721;
rustudio-physics 32,372; rustudio-join 18,206; rustudio-net 12,554;
rustudio-account 10,041; rustudio-vm 7,668; rove/client-core 47,358;
rove/rust-client/src 49,538. Total counted 563,716 lines — most of it is
Studio/editor and is dropped below, not ported.

## Keep the behaviour, rewrite it in C++ (module map)

| Rust behaviour (spec source) | C++ module | Status |
|---|---|---|
| Place-ID home entry: parse_place_id (rustudio-player live_join.rs) | place_id.hpp/cpp | DONE m1, tested |
| Join allocation shape: JoinTarget/PrivateInvite/request_shape, isTeleport (rustudio-join allocation.rs, login.rs) | join_target.hpp/cpp | DONE m1 shape+tests; HTTP/TLS in m3 |
| Replicated instance tree: Document world (rustudio-core, rove/client-core world/instance_state) | instance.hpp/cpp (live-only World) | DONE m1 minimal, tested |
| Ordered replication apply, once-per-frame budget drain (live_remote::apply_ordered, live_join frame driver) | replication.hpp/cpp | DONE m1 op model+budget, tested; full wire codec m3 |
| Session/allocation/login/WebTransport + integrity/program-check (rustudio-join session.rs, live_world.rs, program_check.rs; rove/client-core session/wire/transport) | bridge.rs C ABI over the existing path (m2, done in this branch) | allocation/sign-in/session stay in Rust as-is; C++ drives them via RoveBridgeTransport |
| Server teleport/redirect → rejoin target (allocation teleport, session redirect gap fixed in Rust v7) | transport.hpp Redirect + join_target.teleport | MODEL DONE m1; triggers when wire lands m3 |
| Orbit camera bound to own Humanoid (play_humanoid.rs camera subject, engine camera) | camera.hpp/cpp | DONE m1 invariants tested (drag always rotates, pitch clamped, focus-follow) |
| Touch zones/filter + joystick/jump (engine touch_input.rs, player raw_input_hook) | input.hpp/cpp InputRouter | DONE m1 routing tested (GUI tap consumed first, left=stick, right=look) |
| Gui layout + topbar inset + Activated (engine gui_walk, rustudio-core mech GUI_TOP_INSET) | gui.hpp/cpp | DONE m1 layout/hit-test; full widget rendering m4 |
| Scene collection for rendering (rustudio-render) | render_list.hpp/cpp | DONE m1 draw-list/cull/sort; Vulkan backend m4 |
| Character prediction / server CFrame trust (live_prediction, physics_codec uplink) | (planned) character.hpp | m5: light controller only, server-authoritative world |
| Luau game scripts + PlayerModule/CoreScripts (rustudio-vm, engine runtime, default_scripts) | vm.hpp interface | INTERFACE ONLY m1 (NullVm); vendor official luau-lang/luau C++ in m5 |
| Sign-in cookie handling (rustudio-account session/quick_login) | transport cookieRef handle | Boundary only m1; sign-in UI m2/m3, cookie never logged |

## Drop entirely (never ported)

- Root Studio shell src/ (133,786 lines): editor app, start page, dock,
  viewport editing, join_window Studio harness (read as spec, not reused).
- StudioLocal/Playtest: fake local server, edit-mode DataModel copy and
  restore (saved_doc/sel/cam), gizmos, selection, undo, play_drag.
- Place/model file I/O: .rbxl/.rbxm open/save/serialization, place upload.
- Editor/cloud systems in rustudio-account: asset upload, plugins, cloud
  editing, examples/probes.
- egui/winit editor chrome, profiler-ui, desktop-only backends.
- Rapier physics world (rustudio-physics 32,372 lines): a joined client
  trusts server replication; it predicts only its own character.
  Porting the whole physics engine is exactly the heaviness being cut.

## Replaced technology

| Was (Rust tree) | Now (C++) |
|---|---|
| mlua pure-Rust luaur (rustudio-vm) | Official Luau C++ VM linked natively (m5) |
| wgpu abstraction | Direct Vulkan, system driver only — NO OpenGL ES/EGL path anywhere in the C++ player or its Android shell |
| egui home/editor UI | Native Android home (place ID + sign-in + settings), in-world Gui via draw commands |
| Rust threads/channels everywhere | One network thread feeding ordered batches; frame thread drains under budget (same shape as live_join, native) |

## Milestones

- m1 (this run, DONE on host): C++ core above — place ID, live World,
  replication drain, join-target shapes, camera, GUI hit-test, touch
  router, render list. 884 core lines + 194 test lines + 59 demo lines.
  Verified: `make test` 66/66 pass under g++ and clang++; ASan/UBSan
  (g++) clean. No network, GPU, Luau or APK yet.
- m2: Android shell — NDK/CMake build of the core, NativeActivity +
  ANativeWindow, home screen (place-ID join, sign-in entry, graphics
  settings), Vulkan clear/triangle on the system driver, CI on a new
  branch (never rove-player-playable until an artifact is secured).
- m3: Wire — allocation HTTP, the five login packets, WebTransport
  session, integrity/program check, replication codec, teleport
  redirect loop. Host replay tests against recorded captures first.
- m4: Rendering + assets — mesh/texture fetch/decode, Vulkan renderer
  consuming the render list, terrain, sky/lighting basics.
- m5: Luau + play — vendored Luau VM with Instance bindings/signals,
  CoreScripts/PlayerModule, character controller + prediction, chat/
  menu, game PlayerGui Activated → Luau events. Device test is Jr's
  phone: camera orbit, game-UI taps, stick/jump movement, chat typing,
  teleport (Survive the Apocalypse Play), clean leave.

## Honest status

Written: ~884 C++ core lines, all host-tested. Verified-exact against a
live server: 0% — the C++ side drives Rove's existing session through bridge.rs, but no device/server run of the C++ build has happened yet,
run Luau (NullVm), or draw on device (no Vulkan backend, no APK).
Whole playable client: early single-digit percent written. Camera and
game-UI tap routing — the two v9 device failures — are fixed as tested
host logic in m1 (camera.hpp invariants, InputRouter GUI-first routing),
but that is not device proof; it must still pass on Jr's phone in m5.


## m2 corrections (branch cpp-player-m2)

- Networking is NOT reimplemented in C++. `crates/rustudio-join/src/bridge.rs`
  (feature `bridge`) wraps the exact v9 path — `start_live` /
  `start_live_teleport` into a `LiveWorld` — behind a small C ABI.
  `RoveBridgeTransport` is the C++ transport. `NullTransport` remains only
  as an honest fail-fast stub for tests/host builds without the bridge.
- Teleport: `PlayerSession` mirrors LiveJoin Phase E — validate the
  redirect (place and/or reserved code; bare signal rejoins the current
  place), tear down world/replication seq/GPU generation, preserve
  auth reference + settings + teleport code, fresh teleport join
  (new ticket inside the Rust path), max 3 rejoins per manual join,
  no app close, no Studio. Same-place + new-code (sea switch) covered
  by host tests.
- Rendering: Vulkan only, system loader/driver. No GLES/EGL fallback
  path is built or linked (CI greps the sources and the .so NEEDED list).
- Delivery gate: no shell/intermediate APK is packaged or sent. The
  first APK dropped in chat is the finished playable client.

## m3 replication ingest (same branch)

- The bridge carries replication: `rove_bridge_take_chunk_json` returns one
  budgeted `LiveWorld::take_replication_chunk` prefix as
  {"actions":[...], "initial_world_tag":bool, "completed":bool}, caller-owned,
  freed with `rove_bridge_free_string`. One chunk per `poll()`.
- C++ side: a small self-contained JSON reader (`json.hpp/cpp`) and
  `ReplicationJsonConverter`, which maps wire actions (create/set/remove/
  attribute/event) to typed Ops exactly as v9's `Live::apply` does —
  waiting-parent creates wire to root and reparent when the parent arrives,
  Name/Parent are structural, attribute snapshots apply only when
  `attributes_known`, `$ref/$string/$number/$int/$enum/$vector3/$cframe`
  values convert (selector/packed/9-number CFrame forms), and unconverted
  shapes are counted, never invented. Events are counted and skipped here;
  script dispatch belongs to the Luau milestone.
- Input uplink is deliberately NOT guessed yet (`sendInput` stays a no-op at
  this seam): it must follow the v9 character pose/physics-frame queue path,
  mapped in the next milestone.
- Host-verified: C++ 139/139 checks (104 m1/m2 + 35 converter/transport).
  Rust bridge chunk tests run in CI (local host disk is too full to build).
  Still nothing device- or server-tested; no APK per the delivery gate.

## m4 input uplink plumbing (same branch)

- The bridge carries the v9 input uplink: `rove_bridge_set_character_pose`
  (root key `(scope << 32) | index`, position f32[3], rotation f64[9],
  velocity f64[3], grounded, explicit HumanoidStateType byte 0..=18) via
  `set_character_pose_with_state_at`, `rove_bridge_clear_character_pose`,
  and `rove_bridge_queue_humanoid_state` (wire-id strings). No wire format
  is reimplemented; the Rust session encodes and sends exactly as v9.
- C++ side: `CharacterPoseInput` on the Transport interface (default
  unsupported), implemented by `RoveBridgeTransport` over optional BridgeApi
  functions; the converter gained the reverse wire-id map and
  `poseRootKey()` (v9 `parse_wire_id` parity: u32 halves, scope 0 rejected).
  The character controller that produces poses (Luau PlayerModule driving
  Humanoid) is the next milestone; until then nothing calls the uplink in
  real play and `sendInput` remains the legacy thin seam.
- Host-verified: C++ 159/159 checks. Vulkan shell: `libroveplayer.so`
  (arm64) now compiles AND links in CI; its NEEDED check needed the NDK's
  llvm-readelf by path (fixed in the workflow). Still no device/server
  proof and no APK per the delivery gate.

## m3+m4 corrections (cpp-player-m2, commits 47fac04..9b038b7)

- m3 replication ingest: the bridge returns one budgeted
  `LiveWorld::take_replication_chunk` as JSON per poll
  (`rove_bridge_take_chunk_json`); C++ `ReplicationJsonConverter` maps wire
  actions to typed Ops (waiting-parent creates, `$ref/$string/$number/$int/
  $enum/$vector3/$color3/$cframe`, attribute snapshots only when known).
  Events are counted+skipped for the Luau milestone; unconverted shapes are
  counted, never invented.
- m4 input uplink plumbing: `rove_bridge_set_character_pose` /
  `clear_character_pose` / `queue_humanoid_state` over the same session, and
  `CharacterPoseInput` on the C++ Transport. Nothing calls the uplink in
  real play yet — the character controller is the Luau milestone.
- CI: run5 host job green (139 C++ + 6 Rust bridge tests); run6 compiled
  `libroveplayer.so` for arm64 but failed finding llvm-readelf; run7 host
  job green (159 C++ + Rust bridge) and Android again linked, failing only
  at the readelf/nm resolution step (`find | head -1` under pipefail).

## m5+m6 (this commit)

- m5 bridge packaging: `crates/rustudio-join` now also builds a cdylib
  (`[lib] crate-type = ["cdylib", "rlib"]`, crate name unchanged). CI cross-
  builds it for `aarch64-linux-android` with `--features bridge`, SONAME
  `librove_bridge.so` set via `-Wl,-soname` at Rust link time, stages it as
  `cpp-player/android/bridge-lib/librove_bridge.so`, and links it into
  `libroveplayer` via `-DROVE_BRIDGE_SO`. CI then proves: NEEDED contains
  `libvulkan.so` + `librove_bridge.so`, no GLES/EGL linkage anywhere, no
  undefined `rove_bridge_*` symbols left in the player lib, and the bridge
  exports `rove_bridge_*`. The .so is a CI artifact, never committed.
- m6 renderer: `DrawCommand` now carries the CFrame basis, `Color`
  (`$color3` -> Vec3 in the converter) and `Transparency`; host-tested
  `Mat4` math (`perspectiveMatrix` Vulkan clip, `viewMatrix`, `modelMatrix`,
  `matMul`). Android shell builds a real Vulkan pipeline — unit cube with
  normals, depth attachment, 80-byte push constants (MVP + RGBA, inside the
  128-byte guarantee), embedded SPIR-V generated from
  `android/shaders/cube.{vert,frag}` by glslangValidator and validated with
  spirv-val (committed header, sources kept). The frame loop polls the
  bridge session, builds the render list from the live world, and draws it;
  MotionEvents route GUI-first into the InputRouter (pointer 0 only for
  now). Still not wired: place-ID entry UI (so no join is issued yet from
  the shell), Luau character/camera-focus binding, meshes/textures (parts
  draw as sized cubes), and any device proof.
- CI readelf step rewritten: direct NDK `llvm-readelf`/`llvm-nm` path first,
  `find -print -quit` fallback, no `find | head` under pipefail.

Host verification for m5+m6 core changes: `make -C cpp-player clean test`
169 passed, 0 failed (159 + 10 new rotation/color/matrix/$color3 checks).
`main_android.cpp` + `bridge_native.cpp` syntax-checked locally against
stub Android headers with `-Werror`; the real compile/link + bridge proof
is CI run8 on this commit. No APK packaged (delivery gate), no FPS claim.
- m8c character controller + camera bind: `CharacterController` resolves
  the local character like v9 (Players.LocalPlayer -> Character ->
  PrimaryPart, with Humanoid.RootPart / HumanoidRootPart / Torso
  fallbacks), integrates movement (router direction, or a game-set
  Humanoid.MoveDirection when nonzero) with WalkSpeed/JumpHeight/
  JumpPower (mech constants; commanded jump speed leaves at 1.06x,
  clamped [0,1000]) and workspace Gravity, grounds on an axis-aligned
  scan of collidable renderable tops (rotated parts ignored by the
  scan), writes the root CFrame back, publishes a pose every step
  (row-major right/up/back, the play.rs order) and queues
  humanoid-state changes only on change (3 Jumping, 5 Freefall,
  8 Running). A far-away replicated CFrame is adopted as a teleport.
  `Transport::poseRootKey/wireIdFor` added; the Rove bridge transport
  overrides them from its converter and `PlayerSession` forwards. The
  Android shell steps the controller while Playing with a monotonic dt
  clamped to 0.1s and follows camera focus to root + 2 studs. CI runs
  51755539018 (m8a) and 51755841705 (m8b) both completed SUCCESS before
  this commit. Host verification: `make -C cpp-player clean test`
  267 passed, 0 failed (234 + 33 m8c). Android compile/link proof is CI
  on this commit. No APK packaged (delivery gate), no device proof yet.

## m9/m10 PlayerModule + Android shell wiring (cpp-player-m2, on top of 118d2a5)

- m9 Luau surface: the loader segfault was string-bearing userdata
  (`EnumItem`, `EnumCategory`, `RBXScriptSignal`) assigned into
  uninitialized `lua_newuserdata` memory — fixed with placement-new plus
  `__gc` destructors (ASan had masked it with zeroed allocations). Added a
  require-cycle guard, `BindableEvent.Event` / `BindableEvent:Fire(...)`
  forwarding arguments, and the PlayerModule load surface (extra
  UIS/RunService/GuiService/Players signals, `VREnabled`, touch/keyboard/
  gamepad booleans, `TouchControlsEnabled`, `AvatarGestures`,
  `VRService:GetUserCFrameEnabled()` = false).
- m10 CFrame/Vector completeness + loader blockers: full CFrame forms
  (`new(Vector3)`, 12-number rotation matrices, `fromOrientation`,
  `fromEulerAngles*`/`Angles`, `ToEulerAnglesYXZ`, `lookAt`/`lookAlong`,
  `fromMatrix`, `Rotation` field, `LookVector`/`RightVector`/`UpVector`/
  `ZVector`, `.p`/`Position`, `PointToWorldSpace`/`PointToObjectSpace`,
  `GetComponents`), plus `Ray`, `RaycastParams`, `OverlapParams` and
  `TweenInfo` datatype bindings (placement-new + `__gc`, `__newindex`
  fields, `AddToFilter`/`RemoveFromFilter`) that PlayerModule touches at
  load. `PlayerScriptsLoader` now runs clean in the host repro
  (`installPlayerModuleScripts` + `runWorldScripts`), including a
  replicated-style Workspace `Camera` / `CurrentCamera` `$ref`.
  Workspace raycast entry points (`Raycast`, `FindPartOnRay*`,
  `GetPartBoundsInBox`) are handled in the instance bridge.
- Android shell wiring (`main_android.cpp`, Vulkan-only unchanged):
  `MainCtx` carries `NativeLuauVm*` (declared after `PlayerSession` so it
  is destroyed first). On first Playing frame or `gpuGeneration()` change
  the VM resets for the new place and attaches the world; while the
  DataModel exists it refreshes globals, retries
  `installPlayerModuleScripts()` until installed, runs world scripts
  (errors logged once), rebuilds GUI from the world per frame
  (`GuiScreen::rebuildFromWorld` + `layout()`), then steps the VM before
  `CharacterController::step()` so a ControlModule-set
  `Humanoid.MoveDirection` is consumed the same frame. VM output drains
  to logcat and clears. Non-Playing clears GUI roots and VM attach state.
  Touch is all-pointer (DOWN/POINTER_DOWN/MOVE/POINTER_UP/UP/CANCEL via
  action index + `AMotionEvent_getPointerCount`); a GUI-first Down that
  consumes in the InputRouter fires `Activated` + `MouseButton1Click`
  into Luau. `VkShell::drawFrame` now takes the `GuiScreen` and draws
  non-ScreenGui elements as ortho quads after world cubes (background
  alpha from `bgTransparency`, bitmap text centered). `player_scripts.cpp`
  added to the Android CMake target.
- NDK signature review (this pass): `AMotionEvent_getPointerCount`
  returns `size_t`, `AMotionEvent_getPointerId/X/Y` take
  `(event, size_t)`, `AMotionEvent_getAction` returns `int32_t` — the
  shell casts accordingly. `main_android.cpp`/`bridge_native.cpp`
  syntax-checked locally with `-Werror` against stub Android headers
  extended with the pointer-count API; the real arm64 compile/link is CI
  on this commit. CI Vulkan-only proofs are unchanged: NEEDED must carry
  `libvulkan.so` + `librove_bridge.so`, no GLES/EGL, no undefined
  `rove_bridge_*` in the player lib.
- Host verification: `make -C cpp-player clean test` 324 passed,
  0 failed (267 m8c + m9/m10 CFrame/Vector/PlayerModule-loader checks).
  Still nothing device- or server-tested from the C++ shell; no FPS
  claim. Remaining after CI: meshes/textures beyond sized cubes.
  No APK packaged (delivery gate: first APK is the finished client).

## m9/m10 CI fix + meshes/textures slice 1 (2026-12-25)

- CI run14 (3cfe7d7): host job SUCCESS in CI (C++ tests + Rust bridge
  tests); Android job failed at `luau_vm.cpp:2128` with clang
  `-Werror,-Wunused-value` (bare `static_cast<...>(lua_newuserdata(...))`
  discarded; g++ host tests did not flag it). Fixed in 93f05b9 by
  assigning the userdata pointer and placement-new, matching every
  other push site. Host clang++ syntax checks (`-Wall -Wextra -Werror
  -fsyntax-only` against stub Android headers) are clean on the
  Android-target sources after the fix.
- Meshes/textures slice 1 (host half only): `DrawCommand` now carries
  `ShapeKind` (Block/Ball/Cylinder/Wedge/CornerWedge from class,
  `Part.Shape`, or a SpecialMesh child's `MeshType`), `meshId` /
  `textureId` content strings (MeshPart `MeshId|MeshContent` +
  `TextureID|TextureContent`; SpecialMesh child `MeshId|MeshContent` +
  `TextureId|TextureContent`, with `Scale`/`Offset` and
  `meshFitToPart=false`), mirroring v9 rustudio-render `scene.rs`.
  Empty content strings count as absent.
- Asset fetch/decode slice: `assets.hpp/cpp` parses `rbxassetid://`
  refs (optional `?version=`, roblox.com `?id=`, bare digits; legacy
  `rbxasset://` invalid), decodes mesh geometry (.mesh v2/v3/v4/v5
  indexed, v1 text, chunked v6/v7, SolidMesh delta-coded with Rust
  field order positions/normals/UVs/colours, CSGMDL, OBJ fallback)
  with Rust-matching normalization (positions `(p-center)/extent`,
  unit normals, colours kept only when present and not all white),
  and textures (PNG/JPEG via vendored stb_image; DDS BC1/BC2/BC3 and
  masked formats). An async `AssetCache` (worker thread, dedupe,
  generation invalidation) fetches through the Rust bridge
  (`rove_bridge_fetch_asset`, existing Rove account session), and
  `$bytes_hex` replication values convert to fetched mesh/texture
  bytes. Procedural Block/Ball/Cylinder/Wedge/CornerWedge geometry
  remains the fallback when content is absent or decoding fails.
  The Android Vulkan shell now uploads real mesh buffers, textures
  and samplers from this cache instead of drawing sized cubes for
  every part; union/CSG geometry via `ensureUnion` keys.
- CSGMDL union bytes parse through the same mesh decoder and are
  keyed via `ensureUnion`/`unionMeshFor`; the shell draws them when
  parsed and falls back to procedural shapes otherwise.
- Still missing: device proof of mesh/texture rendering and of the
  carried input list (camera orbit, game-UI taps, teleport).
  Nothing device-tested yet; the delivery gate means no APK until
  the client is code-complete and CI-green, with device proof
  stated plainly as the remaining step.
- Host verification: 376 passed, 0 failed (336 + 40 asset checks:
  refs, OBJ normalization/UV flip, SolidMesh UV-before-colour
  fixture pinning both payloads, procedural shapes, synthetic DDS
  BC1 decode) under clang++ -Wall -Wextra -Werror.

## Install fix 2: "code is missing" device scanning failure (2026-12-25)

- The corrected APK from the fix above (versionCode 1, CI run
  51781792551 green) still failed to install on Jr's Android 13 phone:
  `INSTALL_FAILED_INVALID_APK: Scanning Failed.: Package .../base.apk
  code is missing`.
- Root cause (Android `ScanPackageUtils.assertCodePolicy`): when a
  package declares `hasCode=true` (the manifest default when the
  attribute is absent), PackageManager requires `classes.dex` in the
  APK. This player is native-only (NativeActivity + .so files, no dex
  at all), and the manifest never declared `android:hasCode="false"`,
  in the source XML or in the binary manifest inside the APK. The
  earlier CI proofs (badging versionCode, zipalign, stored libs,
  non-empty resources.arsc, apksigner) never checked hasCode, so they
  all passed while device scanning still rejected the package.
- Fix: `<application android:hasCode="false" ...>` in
  `cpp-player/android/AndroidManifest.xml`, versionCode bumped to 2.
  CI now proves it on the built APK: no `classes.dex` in the zip AND
  `aapt2 dump xmltree` on the binary manifest shows
  `hasCode=false`. Vulkan/link proofs and the other packaging proofs
  are unchanged. Still no device proof until Jr installs this build.

## Launch fix: v2 instant crash, NativeActivity entry point missing (2026-12-25)

- The hasCode-fixed v3-of-the-line build (versionCode 2, CI run
  51784255600 green) installed on Jr's Android 13 phone but crashed
  instantly on launch. No Java/dex exists in this package, so the
  crash had to be in the native load/startup path.
- Root cause (proven from the shipped APK's libroveplayer.so):
  `ANativeActivity_onCreate` and every other vendored
  native_app_glue symbol were absent from the library's symbol
  table entirely. Nothing in our code references the glue, so the
  linker never pulled the static archive member; only our own
  `android_main` was exported. NativeActivity looks up
  `ANativeActivity_onCreate` via dlsym at launch, finds nothing,
  and the process dies immediately. Every earlier CI proof checked
  packaging/signing/linked-libraries, never the exported entry
  point, so they all passed on a .so that could not start.
- Fix: `target_link_options(roveplayer PRIVATE
  "-Wl,-u,ANativeActivity_onCreate")` in
  `cpp-player/android/CMakeLists.txt` forces the glue member in,
  versionCode bumped to 3, and CI now asserts the built
  libroveplayer.so exports `T ANativeActivity_onCreate`. Vulkan
  and packaging proofs unchanged. Still no device proof until Jr
  launches this build; if it does not start yet, the next step is
  a logcat capture from his phone, not another blind guess.

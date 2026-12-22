# The client, and the editor code around it

Rove is a **Roblox client**. The product is: open the app, pick a place, join,
and play with the game's own scripts, physics, characters and CoreGui. The
rustudio tree it is built on is a full Roblox **Studio**; most of that editor is
dead weight for a client, and this document says what was removed, what is left,
and what the client path actually runs.

## What was removed (2026-12-13)

The root package (`src/`) had grown a second, stale copy of everything that now
lives in `crates/`: the engine's API domains, the rig and avatar code, the
renderer's shaders, the physics solver's test data, and 119 top-level modules
(`src/rig.rs`, `src/runtime.rs`, `src/render.rs`, `src/physics.rs`,
`src/play.rs`, `src/domains/` with 80 files, `src/solver/` with 18, …).

None of it was compiled: a Rust module only exists if something declares it, and
`src/lib.rs` declared 69 modules, not the ~290 files in the tree. It was carried
because the split into crates moved the code without moving the old copies. The
cost was real even so:

* every search, review and agent reading the tree saw two copies of each file,
  and the copy in `src/` was the one that came first;
* `build.rs` scans the whole of `src/` for property and event **name literals**
  to generate the engine's `ENGINE_READS` / `ENGINE_FIRES` tables. The dead copy
  contributed phantom "reads" of names no live code touched, so the gap
  telemetry could not be trusted to mean anything;
* the tree was 15 MB of `src/` for 6.5 MB of code.

`src/` is now only what the crate declares: the app shell (`app.rs`,
`panels.rs`, `viewport.rs`, the Explorer / Properties / script editor / ribbon /
terrain editor / plugin host / toolbox / MCP), the Android glue, the join
window and the live bridge. Those *are* the editor, and they are compiled — see
the next section.

The same sweep removed five unreachable files from the crates
(`rustudio-engine`: `gui_color_glyphs.rs`, `gui_ligatures.rs`;
`rustudio-render`: `graphics.rs`, `lightgrid_gpu.rs`, `perf_log.rs`).

## What is still editor-only

Everything above app.rs is Studio: the Explorer and Properties panels, the
script editor, terrain brushes, the plugin host and Toolbox, project
files/folders, the MCP server, the self-test and screenshot harnesses. The
one piece of the shell the client *does* run is the Start Page: signed in,
it hosts **UniversalApp** (below), and exiting a joined game returns to it
(`home_join_tick`, `src/join_window.rs` — a join begun from the start page
discards its world and reopens the shell instead of restoring the editor).
A joined client never builds the editor panels while Play fills the screen
(`--play-only`, or the join's Play step), but they are still **compiled into
the APK** and their crates' dependencies still link.

Making that a build-time split (`--no-default-features` for a client build) is a
feature-flag project of its own: `app.rs` names every panel, and a client build
needs its own hub rather than a subset of Studio's. Until then the honest
statement is: the *runtime* client path is small, the *binary* is not.

## What the client path runs

0. **UniversalApp** (`crates/rustudio-engine/src/universal_app.rs`): on a
   signed-in start page, Roblox's bundled LuaApp runs as an `AppWorld` —
   see the next section. Picking a game funnels into the same
   `join_place` as the native home (`src/start_page/home.rs`) and the
   editor's join window.
1. **Join** (`crates/rustudio-join`, `src/join_window.rs`): allocation, the five
   login packets, the WebTransport session, the replication decoder.
2. **World** (`crates/rustudio-live`): rove ids → refs, `$`-tagged values →
   Variants, applied directly to the document.
3. **Signals and scripts** (`src/live_bridge.rs`): a batch's `LiveChange`s are
   replayed through the client runtime so `ChildAdded`, `AncestryChanged`,
   `CharacterAdded`, sounds and scripts behave as in a real join. The document
   was already written; nothing here writes it twice.
4. **The game**: `rustudio-player`'s `Game` — the client Luau runtime, the
   Humanoid controller, the solver, the renderer, PlayerGui and CoreGui.

## UniversalApp hosting

UniversalApp is **Roblox's own LuaApp**, bundled as signed Luau chunks
(deployment pinned in `crates/rustudio-core/src/studio_content.rs`). Its
bytes are signature-verified by the engine (`loadstring` checksums), so it
**cannot be patched** — every accommodation is an engine-side hook in
`universal_app.rs` / the service domains (`services.rs`, `services_core.luau`,
`services_gated.rs`, `services_gb`/`services_glb.rs`), never an edit to the
bundled source:

- `AppWorld::step` runs the full frame pipeline (PreAnimation/Stepped,
  physics, Heartbeat, RenderStepped) — without Heartbeat its Rodux stores
  never flush and the shell sits on the loading spinner forever (Issue 1).
- Two FastFlags the shell's feature probes read are seeded true before its
  starter chunk (`LuaAppLayoutParamsInContext2`, `LuaAppCompositionAlways4`
  in `AppWorld::new`); without them a tile tap composed a nil hook call and
  React unmounted the whole tree. The systemic ClientAppSettings fetch
  (`clientsettingscdn.roblox.com/v2/settings/application/RobloxAndroidApp`)
  is not wired; the seeds are the per-flag equivalent.
- Layout and input ride the same `GuiInput` path as Play
  (`AppWorld::draw` installs layout and fires changes; touches route to
  `touch_input` ahead of egui events — the release-drop bug). Painting uses
  canvas coordinates; `AbsolutePosition` counting from `(0,-58)` is
  Roblox's DeviceSafeInsets/CoreUISafeInsets semantics, not clipping.
- `ScreenGui` DeviceSafeInsets resolves to the host's hardware-safe area
  (Android display cutout, fed from `src/android/cutout.rs`), so the
  shell's computed `HardwareSafeAreaInsets` matches the device.
- Orientation is the shell's, not the manifest's: no activity lock; the
  app requests portrait while the start page is up (phone layout, bottom
  nav) and sensor-landscape in the editor/game (`sync_orientation`,
  `src/app.rs`). Exiting a game started from the shell returns to it.
- Settings subpages are WebView-backed in LuaApp (`GenericWebPage`); they
  need the `dev.rustudio.studio.WebViewBridge` dex class
  (`tools/android/java/…`, `src/android/webview.rs`). CI rebuilds the dex
  before packaging and `build-arm32-apk.sh` rebuilds it when a JDK is
  present — a stale committed dex silently removes the class.

Known limits: BuilderIcons ligature glyphs substitute only when the face
file loads from the on-device Studio content; `rbxtemp://` server temp
assets have no replication channel yet; mid-batch join application is not
yet time-sliced (a single JoinData batch can still take a long frame).

## The two fixes this round

**Remote characters are smoothed by one presenter, in rotation as well as
position.** A remote player's root arrives as replicated `CFrame` writes.
`PhysicsPresentation` keeps a per-part history and samples it at `now − 100 ms`;
`RemotePresentation` used to keep a *second*, position-only tween for Humanoid
models, which ignored rotation (a player turning in place slid sideways) and
could alternate with the other history for the same rig. The physics history now
tracks a remote Humanoid's **root** and `live_remote_presentation.rs` applies its
sample to the whole rig as one rigid transform, so limbs, welded accessories and
held gear turn with the body. One history per rig.

**A part welded to the client's own character rides it.** `Rig::read` already
re-collects welded parts (`Rig::refresh_attached`) when the character's joints
change, but the live path never told the solver: a gear handle or accessory
welded on *after* spawn stayed in the loose simulation and was simulated on its
own, so it fell away from the body — which is what "the welds are broken" looks
like. `refresh_live_character_rig` now claims newly attached parts out of the
loose simulation and releases parts that left the character, exactly as the NPC
path (`play_npc.rs`) does for its own rigs. It only does so for a character this
client owns, so a server-owned body is never fought.

Both are render/simulation-side only: no replication format changed and nothing
new is sent to the server.

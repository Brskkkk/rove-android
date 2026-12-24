# Live-client refactor: phones, redirection, heaviness

Branch: `refactor/live-client-decoupling` (off `rove-player-playable` dd7b06b).
Guard: nothing lands on `rove-player-playable` until the v6 APK artifact
(run 51472865727) was downloaded and verified — it was (28,905,826 bytes,
SHA-256 `28273598…c762`, `dev.rove.player`, arm64-v8a, system Vulkan only).
This branch is verified by its own CI/Live runs, not by the player-APK
workflow (that one only triggers on `rove-player-playable`).

## Original working UI vs. this fork — concrete diff

Reference: `origin/main` be5dafa (TouseefX/rove-android), the build in the
user's screenshot: Roblox icon + menu + chat top-left, settings/list +
red leave top-right, thumbstick bottom-left, jump bottom-right, game
PlayerGui (Warning/Play) centre. Our branch is 10 commits / 24 files ahead
of it. Findings, file by file:

1. **The top bar, chat, menu, thumbstick and jump button are not native
   widgets to port.** They are the downloaded Player CoreScripts (Luau)
   running inside the client `Runtime`: prepared by
   `rustudio_engine::player_experience::start()` and installed by
   `install_client_core` (`crates/rustudio-player/src/play.rs:8571`),
   drawn by `Game::draw_view_gui` (`game_view.rs`), fed by
   `rustudio_engine::touch_input` (`Touch::set_enabled/filter`, `Zones`).
   Original (Studio) viewport zone rule, `src/viewport.rs:752`:
   `game = driving && !menu_open && touch_input::game_touch()`, with the
   native fallback stick/jump whenever `!game`. Those exact paths are
   already what the player reuses — `android_app.rs` `raw_input_hook`
   does the same `set_enabled/filter`, and v6 added the missing zones in
   `game_view.rs` (`player_viewport`), gated additionally on
   `core_scripts_active`. The gate is a fallback safety net, not the fix:
   **the fix is CoreScripts actually starting**, which is what the
   original build achieves and what v6's `runtime.rs`
   `start_core_scripts` change addresses (a failed StarterScript now
   clears the `core_scripts` registry so
   `players_chat_ui.luau`'s `core_scripts_active` fallback is not
   suppressed by a dead patch). Keep both: original path first,
   fallback only when the patch truly failed.
2. **CoreGui preparation divergence.** Original Studio:
   `src/join_window.rs` `start_join` calls `player_experience::start()`,
   the play gate waits while `Status::Preparing` (bounded 90 s,
   `join_window.rs:2295`), and `src/app.rs:1061`
   `on_network_recovered` retries a `Status::Failed` preparation.
   Player (pre-v6): preparation started inside the join and a single
   failure was never retried — a phone that dropped the Player download
   once joined with no top bar/chat for the whole session (the v5
   screenshot). v6 ported the retry into `live_join::tick_play_gate`
   (`core_retry_due`: failed + inside 90 s bound + ≥10 s since last
   retry) and moved the first `start()` to app launch in
   `android_app.rs` `MobilePlayer::new`. This increment keeps that and
   treats any further divergence here as a bug against the original.
3. **Home/join shell.** Original home is the Studio Start Page +
   `JoinWindow` (`src/join_window.rs`, `src/start_page/*`) — editor
   chrome. It is deliberately **not** ported: the acceptance rule is a
   separate app that never constructs the Studio shell, and the user
   confirmed the lightweight place-ID join stays. The player's home is
   `android_app.rs` `show_home` (sign-in + place ID + graphics
   settings); the in-game UI above is shared code, not duplicated.
4. **Inventory / game sync.** `live_bridge.rs` and `live_remote.rs` are
   99%-identical renames from `src/` into `crates/rustudio-player/src/`
   (import paths only). `live_remote::apply_ordered` (document writes)
   and `live_bridge::replay` (`ChildAdded`/`DescendantAdded`, Backpack
   tools, PlayerGui scripts) are the *same* code as the working
   original build. The only divergence is the frame driver:
   Studio `join_window::live_join_frame` vs player
   `live_join::frame` — same chunk limits (128 playing / 256 joining),
   same per-chunk `live_physics_before/after`, same drain-budget
   escalation in `rustudio_core::mech`. So inventory/sync symptoms are
   driver/timing/CoreScripts-start issues, not missing sync logic.
   Phase C below changes only the player's driver (one replay per
   frame instead of per chunk); the Studio driver is untouched here.
5. **Teleport/redirect — missing in BOTH builds (the real gap).**
   - Local Play teleports work: engine `play_teleport::Request`
     (`crates/rustudio-engine/src/play_teleport.rs`) →
     player `Game::poll_teleport` (`play_teleport.rs`) loads the
     destination place document → host restarts Play
     (`player_app.rs`). That path is for a *local* server's
     `TeleportAsync`; a joined client's server script never runs here.
   - A real server teleport (e.g. Survive the Apocalypse "Play" →
     reserved match server) never reaches that code. In
     `crates/rustudio-join/src/session.rs` the connection just ends
     (`Stage::Closed("the connection ended")`, logged at the
     `connection_closed` arm); `LiveWorld`
     (`crates/rustudio-join/src/live_world.rs`) has counters/batches but
     **no redirect slot**; `allocation.rs` hard-codes
     `"isTeleport": false` in `request_shape`; `login.rs`
     `player_join_info` hard-codes `"IsTeleportedIn": false`;
     `join::start_live(place_id, seconds, cookie, handover)` has no
     teleport parameter; and the player's `poll_teleport` handler in
     `android_app.rs` simply ended the session. Result: the client
     sits in the frozen old world, or the session ends, and no rejoin
     to the reserved server is ever requested.
   - `JoinTarget`/`PrivateInvite` (`allocation.rs`) already model
     public-server (`gameId`), private-server (`linkCode`/`accessCode`)
     and matchmaker joins — the teleport rejoin reuses the matchmaker
     shape plus `isTeleport: true` (the backend links the pending
     teleport/reserved server to the account's session; the
     `ReservedServerAccessCode` itself is a server-side teleport
     option, carried in `play_teleport::Request` for logging/host use,
     not sent as a gamejoin field until a device capture proves the
     expected key).

## Phases

### Phase A — decouple LiveClient from StudioLocal (this increment)
- New `Game::client_mode: ClientMode { StudioLocal, LiveClient }`
  (`game.rs`). Set to `LiveClient` only by `LiveJoin::start`, cleared by
  `LiveJoin::leave`. Studio's duplicate harness (`src/join_window.rs`)
  never sets it and keeps today's behaviour.
- `PlaySession` already stores `saved_doc/cam/sel`; for `RunMode::Client`
  `start_play` keeps the single replicated document (no server copy —
  Play Solo only clones). The leak was in `stop_play_now`
  (`play.rs`): selection and camera were restored unconditionally.
  Now, in `LiveClient` mode, stop clears selection and keeps the
  current camera instead of resurrecting a pre-join editor
  camera/selection that does not exist in the player; `LiveJoin::leave`
  additionally resets the camera and returns to the player home —
  never the Studio workspace. Leave already goes through
  `LiveJoin::leave` → `android_app` home (`in_viewport = false`).

### Phase B — network thread + channel (already exists; kept as-is)
`start_live` spawns the worker thread (`join.rs`); the handover is
`LiveWorld`, a bounded `Mutex` queue with coalescing and drop-counting.
No protocol/sign-in/join code changes in this increment except the
Phase E allocation/login flags. Follow-up done in the E-2 increment:
Phase C's once-per-frame replay mirrored into the Studio driver
(`src/join_window.rs` `live_join_frame`); the take-chunk deadline path
holds the queue lock only for the take itself (no network wait under
lock in the drain loop).

### Phase C — dirty-flag / frame budget / streaming (this increment, player driver)
- One `live_bridge::replay` per frame: `live_join::frame` now
  accumulates `LiveChange`s across all chunks drained this frame and
  replays once, in order, instead of replaying per chunk. Physics
  before/after stays per chunk; scripts still start before
  `play_tick` the same frame.
- The existing escalating drain budget (`live_drain_budget_for_age`,
  chunk limits 128/256, `take_replication_chunk(deadline, limit)`)
  already bounds Brookhaven-style bursts; this increment adds a
  clamped `RUSTUDIO_LIVE_DRAIN_SCALE` multiplier (pure parser + test)
  and per-frame drain diagnostics (Phase F) so a device report shows
  actions/chunks/queued-batches/ms instead of guessing.
- Streaming join already exists (world drawn from first batches,
  Play starts on settle, `LIVE_SETTLE_QUIET`/`BOUND`). Batched
  moving-part GPU buffers are renderer work (`game_view::sync_draws_of`
  draw cache already exists) — Phase D, with device FPS evidence.

### Phase D — renderer/UI batching (audit: mostly already in the tree)
The wgpu renderer already caches pipelines/bind groups, pools meshes
(`MeshPool`, `upload_pooled`), reuses per-frame cull/batch scratch,
frustum- and occlusion-culls (`RenderStats.draw_calls` /
`culled_batches` / `drawn_instances`), and terrain has dirty flags;
`android_app` already has settings-driven resolution/quality. This
increment surfaces those counters in the player `status()` line
(Phase F) instead of inventing a second batching path. Remaining
work is measurement, not structure: Brookhaven (mass spawn) and
Natural Disaster Survival (mass moving parts) device reports with
the counters on; no FPS claims from host/CI runs.

### Phase E — server teleport/redirect (this increment: E-1)
- `allocation.rs`: `JoinTarget.is_teleport` + `JoinTarget::teleport()`;
  `request_shape` sends it instead of hard-coded `false`.
- `login.rs`: `player_join_info` respects an issued `IsTeleportedIn`
  instead of forcing `false`; `allocation` stamps it into the issued
  join fields for teleport targets.
- `join.rs`: `start_live_teleport(...)` alongside `start_live`
  (signature-compatible), threaded through `run()` → `JoinTarget`.
- `play_teleport::Request`/`Arrival`: carry
  `reserved_server_access_code` (populated from `TeleportOptions` in
  `web_social_teleport.rs`, threaded through `ctx.request` and the
  player `Teleport` struct).
- Player: `poll_teleport` in `LiveClient` mode no longer downloads a
  local destination document (heaviness + wrong world); `android_app`
  now **rejoins live** to `Teleport.place_id` with the teleport flag
  instead of ending the session. Additionally, when a live session
  ends while playing a loaded world (the server-close a teleport
  causes), `LiveJoin` marks a bounded auto-rejoin (max 3 per manual
  join, stage logged) and `android_app` performs the same
  leave → teleport-rejoin, preserving sign-in/account state.
- E-2 (done, numeric signal): `session.rs` ports rove's own
  `parse_application_close` (control channel / application 0:
  `1, len>=8, reason_class u32be, reason_code u32be`) and publishes
  `LiveWorld::publish_redirect(Redirect)`; the connection-closed and
  no-further-stream arms publish `close_kind`/`close_code` too.
  `LiveJoin` consumes it ahead of the ended-session heuristic (same
  max-3 bound) and uses an exact `place_id`/`job_id`/
  `reserved_server_access_code`/`private_server_id` when present.
  Proven today: the close signals carry numeric fields only, no
  place id — so the rejoin is same-place `isTeleport` (backend
  routes the reserved server) and the status line/log name the
  signal (`redirect: app-close class … code …`). Removing the
  heuristic bound and exact-target routing stay gated on a device
  teleport capture that proves a target field.

### Phase F — diagnostics (this increment, player)
`LiveJoin` drain stats (actions, chunks, batches still queued, drain
ms/budget ms) shown in `status()` next to the existing
`core gui: on/off (fallback) · touch: game/fallback` line; join timing
logs from v6 remain. The E-2 increment adds the consumed redirect
summary and the renderer counters (`draws · culled · items · drawn`
from `RenderStats`) to the same status block.

## Verification
Host: `cargo test` for the touched crates if the box allows (it has
OOM'd before at 1.9 GiB — CI on this branch is authoritative), plus
rustfmt parse checks. CI: this branch triggers `ci.yml`, `live.yml`
(fixture world + live rig), `performance-regression.yml` as applicable
— **not** the player APK workflow. Device: v6 retest first (CoreGui/
chat/touch), then this branch's APK only after it is built from
`rove-player-playable` in a follow-up, with a teleport attempt in
Survive the Apocalypse logged.

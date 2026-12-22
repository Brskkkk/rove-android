# Rove — a native Roblox client and Studio for Android/desktop, in Rust

This repository is two projects joined at one seam:

- **[rustudio](README-RUSTUDIO.md)** (this tree, outside `rove/`) — a full
  Roblox **Studio** in Rust (editor, Luau runtime, physics, renderer,
  DataModel) that also runs on Android, where Studio has never run. Its
  crates are `rustudio-core` (document/files/assets), `rustudio-engine`
  (Luau API, simulation, GUI), `rustudio-render` (wgpu), `rustudio-physics`,
  `rustudio-player` (Play/Run and the game viewport), `rustudio-account`
  (sign-in, asset delivery, publishing), `rustudio-net` (Team Create) and
  the app shell in `src/`.
- **[rove](rove/README-MIRROR.md)** (`rove/`) — the network backend:
  gamejoin parsing, the WebTransport/QUIC transport, the replication
  decoder and the live-session state machine (a selective mirror of
  `alexkkork/rove`; see `rove/README-MIRROR.md` for the pinned revisions).
  The transport is ported into `crates/rustudio-join` (session worker) and
  `crates/rustudio-live` (replication → DataModel bridge). rove's VM,
  executor shell, terminal and browser UI are **not** included; there is
  no executor, script injector or anti-cheat bypass anywhere in this tree.

The seam is a bridge that turns rove's replication into DataModel
mutations through the same bounded, journalled path rustudio's own Play
replication uses — one Luau VM, one world, one frame loop. Design:
[`docs/LIVE-JOIN.md`](docs/LIVE-JOIN.md); what the client path runs and what
editor code stays compiled in: [`docs/CLIENT.md`](docs/CLIENT.md).

## The client: UniversalApp

Signed in, the start page **is Roblox's own UniversalApp** (the bundled,
signature-verified LuaApp mobile shell): home feed and search, experience
details pages, in-experience CoreGui (chat, topbar, menus), settings and
account flows — running on rustudio's engine through engine-side hooks
only (the bundled Luau is never patched; it cannot be, its hashes are
verified). Picking a game joins its server through the rove transport in
the same window; leaving the game returns to UniversalApp, and the start
page is portrait (phone layout, bottom navigation) while the
editor/game are landscape. This is device-verified on a Galaxy S20 Ultra
(SM-G988U) and exercised on a Galaxy Tab S2 (arm32); see
[`docs/WORK-STATE.md`](docs/WORK-STATE.md) for the current status and open
retests.

## Building

Everything is built in CI (`.github/workflows/`):

- `android.yml` — APK artifacts for arm64-v8a and x86_64 (debug/release),
  plus the arm32 NDK setup; it also rebuilds the Java dex
  (`ImeBridge` + `WebViewBridge`) before packaging, because the committed
  dex predates `WebViewBridge`.
- `ci.yml` — desktop builds/checks and the headless render harness.
- `live.yml`, `verify.yml`, `performance-regression.yml` — live-session,
  cargo-antt verification and perf-regression checks.

Locally:

```sh
cargo build --release            # desktop (default features include the
                                 # player home and official-server join)
cargo build --release --no-default-features   # Studio-only, no live transport
cargo test --workspace
```

Android APKs from CI are the easy path. A standalone **arm32**
(armeabi-v7a) APK — for devices like the Galaxy Tab S2 that arm64/xbuild
builds don't cover — is built without xbuild:

```sh
tools/android/build-arm32-apk.sh   # needs an Android SDK (ANDROID_HOME);
                                   # rebuilds the Java dex if a JDK is present
```

`tools/android/build-dex.sh` compiles `tools/android/java/` (the IME and
WebView bridges embedded in the APK) into `assets/android/ImeBridge.dex`;
it needs a JDK, an `android.jar` and `d8` from an SDK. Details and the
device notes: [`docs/ANDROID.md`](docs/ANDROID.md),
[`docs/DEVELOPING.md`](docs/DEVELOPING.md).

## Docs

- [`docs/CLIENT.md`](docs/CLIENT.md) — what the client path runs, what
  editor code is compiled in, and how UniversalApp is hosted.
- [`docs/LIVE-JOIN.md`](docs/LIVE-JOIN.md) — the replication bridge design.
- [`docs/WORK-STATE.md`](docs/WORK-STATE.md) — current status, dated
  entries of what landed and what is still open.
- [`docs/ANDROID.md`](docs/ANDROID.md) — the Android app: building,
  touch, the soft keyboard, GPU drivers (Turnip/PanVK), device notes.
- [`docs/DEVELOPING.md`](docs/DEVELOPING.md) — workspace layout,
  command-line harnesses, which crate to edit.
- [`docs/ENGINE-GAPS.md`](docs/ENGINE-GAPS.md),
  [`docs/MECHANICS.md`](docs/MECHANICS.md),
  [`docs/AUTH.md`](docs/AUTH.md), [`docs/TEAMCREATE.md`](docs/TEAMCREATE.md),
  [`docs/PROFILING.md`](docs/PROFILING.md) — engine gaps, tuning numbers,
  sign-in, Team Create, profiler captures.
- [`checks/parity/`](checks/parity/) — per-area Studio parity notes.

## Licence

The combined application, including modifications from rustudio upstream, is
licensed under **GPL-3.0-only**; see [LICENSE](LICENSE). Upstream copyright,
source and modification notices are in [UPSTREAM-NOTICES.md](UPSTREAM-NOTICES.md).
Previously available MIT/Apache-2.0 material retains its original notices in
`LICENSE-MIT` and `LICENSE-APACHE`; rove is MIT-licensed (see
`rove/LICENSE-rove`). Other notices: `rove/THIRD_PARTY.md` and `licenses/`.
The corresponding application source and build scripts are in this repository;
Android CI also provides a source archive for the exact build revision.

rustudio is an independent project, not made or endorsed by Roblox
Corporation. "Roblox" and "Roblox Studio" are trademarks of Roblox
Corporation. This repository doesn't redistribute Roblox Studio or its
content; Studio's built-in content is downloaded from Roblox's own CDN
onto your machine on first launch.

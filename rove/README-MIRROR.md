# `rove/`: rove, kept as the network reference

The base upstream reference was **`alexkkork/rove` at `3c375c274696`**, with
selected `d778554143ce27d4379bf4427401d9701abd6ff1` changes, and is now
previously synchronized through **`0b908876475772dac5665ad7ad227d4c7899d052`** (including
the Roblox **0.749** `BuildKeys` / packet-144 / packet-146 / ticket-checksum
login fix for server close code 280, `Roblox-Place-Id` on asset delivery,
`default_names` / `client_properties`, `created_sequence` receipt identity,
`partition_point` shared-binding lookups, and 18 additional class constructor
defaults). This remains a selective mirror, not a complete copy: the removals
below and workspace-specific adaptations are deliberate.

`client-core/src` and its vendored wtransport were three-way merged with
upstream **`1137731f6736d4240c2301aa9a0f7516174c056c`** (branch
`integration/rove-engine-1216`, Roblox **0.751.0.7511587** `BuildKeys`,
`Roblox/Darwin` `MacPlayer` HTTP/login identity, `NetworkOwnerChanged` →
`NetworkOwnerV3` updates, `Globals.timestamp`, `packed_properties`
`large→typed` overflow preservation & `small_lacks`, `ColdBytes`/`read_uncached`,
`legacy_pv_confirmed`, `contact_state_batch`, raised outgoing RPC limits,
explicit TLS 1.3, and additional revision-tracked physical/material properties),
and further reviewed & synchronized through upstream
**`7deb44e2dfccb86d5fbd355da0adaf8e1ab506e8`** (`da90746..7deb44e`: compact
shared part/joint records, assembly mass/point-velocity/socket refresh fixes,
`json_bounds.rs`, and `rust-client` reference tests; `client-core/` had zero
upstream changes across `1137731..7deb44e`, while `rust-client/src/rust_host/`
remains excluded per the mirror rules below). In addition, `IsrSender` /
`IsrClock` (`app=4, ch=5, wire=10`) with QUIC `DatagramDelivery` acks and
Rove's live-server prediction rewind model have been ported into
`rustudio-join` and `rustudio-player`. All Android adaptations and unknown-capsule
byte redactions are retained. CI and device validation are required before
claiming compatibility.

Upstream's license at this revision is reproduced in
`LICENSE-rove-upstream-9394ab9`; earlier material's MIT notice is retained in
`LICENSE-rove`. This update's distribution terms need maintainer review.

Local adaptations retained on top of `0b9088764`:

- `client-core/src/session.rs`: `SessionCore::with_limits_live` selects lenient
  ISR decoding by constructor instead of `ROVE_LENIENT_ISR` / `ROVE_LIVE_SESSION`.
- `client-core/src/packed_properties.rs`: `PropertyShape::sorted` guards binary
  search because this workspace unifies `serde_json/preserve_order`.
- `client-core/src/rpc.rs`: `prepare_server_call`, `fail_prepared_server_call`,
  `fail_all_prepared_calls`, `encode_client_reply_once`, destroyed-remote
  correlation cleanup, and outbound-queue unwedging used by `rustudio-join`.
- `client-core/src/property_acknowledgments.rs`: `changes_received`,
  `changes_skipped_ineligible`, and `observe_errors` counters read by
  `rustudio-join` diagnostics (identity pruning uses upstream `created_sequence`).
- `client-core/src/replication.rs`: content-free preceding-property error
  context on top of upstream's verified type-8 `BinaryString` decode (which
  supersedes our earlier provisional `PlayerGui.InputBindingMappingsRaw`
  content-prefix fallback, now removed).
- `client-core/src/instance_state.rs`: `DateTime` range check
  (`-17_987_443_200_000..=253_402_300_799_999` ms).
- `rust-client/src/lib.rs` omits removed host modules; `live_runtime.rs` keeps
  caller-supplied input capabilities with the Android/iOS platform fallback;
  `live_session.rs` does not set `ROVE_LENIENT_ISR`.

The env-var switches upstream added (`ROVE_LENIENT_ISR`, `ROVE_LIVE_SESSION`)
are **not** used. This copy of `client-core/src/session.rs` takes the policy as
a constructor argument instead (`SessionCore::with_limits_live`), so a live join
is lenient and a replayed recording is strict, whatever the machine's
environment holds. `rove/client-core` **is** a workspace member used by the
live and join crates. `rove/rust-client` is reference-only, except where
individual files are explicitly included by offline comparisons. Synchronizing
its files does not by itself add their behavior to the Android app; that needs
a separate, tested port. This is a selective copy rather than upstream git
history; use upstream's history and the pinned revision when citing changes.

The ISR decoder also removes shadowing no-op value arms, decodes their known
wire shapes before subsequent fields, and stops at unknown-sized fields rather
than publishing fabricated nulls. Mixed-field packet tests cover its cursor.
`runtime_delta.rs` also normalizes the typed elements inside an untagged
OnClientEvent tuple, leaving nested tables intact; a decoder test covers the
wire shape. This prepares the event handoff but does not itself dispatch it.

The reference-only safety changes do not infer solid terrain from its size or
teleport overlapping characters, use AES-192 for 192-bit keys, avoid treating
unregistered assets as encrypted merely because a default key exists, and
preserve supplied input capabilities with a platform fallback. These are
conservative choices: without terrain collision data, terrain support is not
simulated, and default-key-only encrypted assets need verified identification
before they can be decrypted. The standalone upstream client is incomplete in
this mirror, so its tests must be run in a complete upstream checkout.

The rules for what may be taken from it are in `docs/LIVE-JOIN.md`: the network
backend only (`client-core` plus the transport/session pieces of
`rust-client`), never the executor shell, never a second Luau VM, never its
`ui/`, `terminal/` or `bin/rove-exec`.

## What was removed, and why

| Removed | Reason |
| --- | --- |
| `desktop/` | Upstream's macOS client manager and script execution UI; not the Android game renderer or runtime. It was added after the base revision and is intentionally not imported. |
| `ui/`, `terminal/`, `bin/rove-exec` | The executor/browser-preview front ends. Not part of a game client. |
| `rust-client/src/rust_host/`, `src/main.rs`, `src/bin/`, `decompiler.rs`, `ui_server.rs`, `session_ui.rs`, `dashboard.rs`, `join_cli.rs`, `engine_bridge.rs`, `native_legacy.rs` | The headless-Luau *host*: its own VM owner thread, script catalog executor, decompiler and local dev UI. The client uses rustudio's Luau runtime as the single VM, so none of this is portable — keeping it would invite porting a second VM by accident. |
| `tools/` (except `tools/fixtures/`), `scripts/` | rove's own CLI harness tools and helper scripts; they import the removed host. `tools/fixtures/rust-rewrite/compact/snapshot.json` is kept: `live_runtime.rs`, `runtime_owner.rs` and several tests `include!` it. |
| `examples/` (the `.luau` smoke scripts) | Kept, actually: `rust-client`'s tests `include_str!` them (`bulk_move`, `joint_poses`, `animation_*`, `part_queries`, …). They are test inputs, not the executor. |
| `vendor/roblox-player-scripts-745/API-Dump.json` | Byte-identical in role to the root `api-dump.json` (both are Roblox's 0.745 dump; root copy is the newer 955-class build). `provenance.json` keeps its SHA-256, and `rove/THIRD_PARTY.md` still records where it came from. |
| `runtime/` (C++/CMake) and `stellar-sandbox/` | rove's C++ VM runtime and the executor sandbox. **The `runtime/*.json` and `runtime/*.inc` reference tables are kept** (`class-parents-745.json`, `class-constructors-745.json`, `physics-constructors-745.json`, `physics-initial-velocities-745.json`, `owned-physics-constructors-745.json`, and the `.inc` tables): `rust-client`'s decoders `include_str!` them, and they are the 0.745 class/physics metadata the port reads. `runtime/vendor/` (Luau, nlohmann provenance) is kept for the same reason. Only the C++ translation units and CMake build are gone. |

`ui/keyboard-codes.json` is likewise kept: `rust-client/src/input_bridge.rs`
`include_str!`s it, and it is the key mapping M4 needs.

Everything else — `client-core/` (transport, replication decoder, `WorldStore`,
schema, session core), `rust-client/`'s network/session/physics-prediction
modules, `rust-runtime-sys/` (pinned for reference only), `tests/fixtures/`,
`inputs/`, `vendor/` (patched `quinn-proto`, `wtransport`, `luau`) — is as
rove had it.

Assertions in `client-core`'s tests that referenced removed paths were left in
place rather than edited. `docs/LIVE-JOIN.md` describes the files used by the
port; the exceptions above mean the mirror should not be assumed byte-identical
without checking.

## Upstream tracking (2026-12-09)

`UPSTREAM-REVIEWED` records the latest upstream main revision inspected for
network-critical changes. It **does not** assert the entire vendored tree is at
that revision. Run `tools/check-rove-upstream.sh` to detect a newer main tip;
`.github/workflows/rove-upstream-watch.yml` runs it on changes, on manual
request, and daily once the workflow exists on the repository's default branch.
GitHub scheduled runs do not execute from a workflow present only on `dev`.
Review changes, upstream license terms, local Android adaptations and CI/device
results before changing the reviewed SHA. The watch reports changes; it does
not automatically merge or guarantee compatibility with current Roblox servers.

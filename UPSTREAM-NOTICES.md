# Upstream notices

This project includes modified material from [rustudio](https://github.com/rustudio-org/rustudio), copyright its contributors. The combined application is distributed under GPL-3.0-only; see `LICENSE`. Original notices for material previously made available under MIT or Apache-2.0 remain in `LICENSE-MIT` and `LICENSE-APACHE`. Rove and other third-party components retain their own notices and licenses.

## Animator combined updates

`crates/rustudio-engine/src/anim_replicate.rs` incorporates the combined-update implementation from rustudio commit [`8791ffc96721`](https://github.com/rustudio-org/rustudio/commit/8791ffc96721), authored by cl1ents / rustudio contributors, as present at [`841de624547f`](https://github.com/rustudio-org/rustudio/tree/841de624547f9473691f396bdd438234f7da7de8), GPL-3.0-only. This repository modifies it to interoperate with its separate live replication bridge and render/animation lifecycle. See the Git history for the exact modifications.

The corresponding source for each CI build is the source archive attached to that run and the Git revision recorded by the run. Build instructions are in `README.md` and `docs/ANDROID.md`; build dependencies and versions are listed in the Cargo manifests and `Cargo.lock`.

## GUI constraint fixes

The constraint safety fixes in `crates/rustudio-engine/src/gui.rs`,
`gui_walk.rs` and `runtime_ext.rs`, including their tests, are adapted from
rustudio commits [`6c17a819`](https://github.com/rustudio-org/rustudio/commit/6c17a819)
and [`bede743c`](https://github.com/rustudio-org/rustudio/commit/bede743c),
respectively (rustudio contributors; GPL-3.0-only). They were adjusted to this
branch's existing GUI layout and text-measurement paths.

## DataModel Workspace property

The class-based `DataModel.Workspace` lookup in `runtime_ext.rs` is adapted from
rustudio commit [`9bd8b85b`](https://github.com/rustudio-org/rustudio/commit/9bd8b85b)
(rustudio contributors; GPL-3.0-only), with a test adapted for this branch.

## GUI input lookup

The `Players.LocalPlayer` fast path from rustudio commit
[`4f83b1f4`](https://github.com/rustudio-org/rustudio/commit/4f83b1f4)
was evaluated and reverted here: it skipped lazy service creation. The upstream
native pruning change has not been ported because this branch also tracks
prompt counts.

## Terrain water rebuild

The terrain-water rebuild fix and regression test in
`crates/rustudio-player/src/game_view.rs` are adapted from rustudio commit
[`83b35c27`](https://github.com/rustudio-org/rustudio/commit/83b35c27)
(rustudio contributors; GPL-3.0-only).

## CFrame acknowledgement encoding

The signed zigzag CFrame receipt version fix and regression strategy in
`rove/client-core/src/property_acknowledgments.rs` are adapted from
[alexkkork/rove pull request 14](https://github.com/alexkkork/rove/pull/14),
head commit `612dfb379428`, distributed at that revision under Rove's MIT
license. The queue-draining change is adapted to rustudio-join's own session
architecture; the rest of the upstream PR is not imported.

## Rove client-core updates

Schema allocation bounds, acknowledgment pruning and child-list allocation in `rove/client-core` are
adapted from alexkkork/rove commits `5b23d5e`, `16af6d0` and `a5803ad`; the lightweight
animation-property retention fix and test come from `b048331`. These commits were
published under the MIT license in effect at those revisions. See
`rove/LICENSE-rove` for the original notice. They are not a full upstream sync.

## Rove join compatibility updates (2026-12-09)

Build-specific login values and reference vectors were updated using
[alexkkork/rove commit 923eab4](https://github.com/alexkkork/rove/commit/923eab495fded4bb6e91ba7e7cebdbcba318e9bc).
The reliable-ping channel correction follows the protocol findings in
[7532452](https://github.com/alexkkork/rove/commit/7532452aaa1c618fa4f1d9bf5a3226c14e8b6493).
The legacy-PV evidence check follows
[9394ab9](https://github.com/alexkkork/rove/commit/9394ab9b042d332e93b75ca0a2f88f33a1847d03).
Those commits' upstream repository license is PolyForm Noncommercial 1.0.0
with additional attribution requirements, not the earlier MIT license. The
project's maintainers must review compatibility and distribution permissions
before releasing material derived from those revisions.

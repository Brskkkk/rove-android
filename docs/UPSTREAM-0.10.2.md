# Rustudio 0.10.2 and Rove: separate upstreams

Correction (2026-12-09): the earlier version of this note incorrectly claimed
`alexkkork/rove` and `rustudio-org/rustudio` were the same project. They are
separate repositories. Rove main at `9394ab9` is a live Roblox client with its
own networking and runtime; rustudio 0.10.2 is the Studio/editor codebase.
This branch contains integration of both, and must retain its Android live path.

The current Rove repository's license is PolyForm Noncommercial 1.0.0 plus an
attribution condition, unlike earlier MIT-licensed revisions. Review license
compatibility and permissions before copying recent code. Facts about protocols
and independently written compatibility fixes should be identified separately.

On 2026-12-09 Rove's release history describes session disconnects when reliable
ping responses use an unreliable channel. This branch independently routes the
reliable replies to application 4 channel 1 and datagrams to 4/3; it still needs
on-device confirmation. Rove also reports issues with AdaptivePV and owned-part
physics; this needs separate investigation in this branch.

## Rustudio 0.10.2 port candidates

The two histories are fully divergent (531 commits one way, 540 the other, no
merge base), so "merge upstream" is not a thing that can happen; the useful
operation is **read 0.10.2 and port specific fixes into this branch**.

A consult-only copy of rustudio 0.10.2 is at `/home/user/.cache/scratch/upstream-0.10.2`
(outside the snapshot; re-clone
`git clone --depth 1 https://github.com/rustudio-org/rustudio`).

## Fixes in 0.10.2 worth porting here, in value order

1. **Character assembly follows the root** (`bebe6b9`): the body moves with
   the HumanoidRootPart as one assembly; rove's physics posed only the root
   each frame, so an animation that holds the Torso still (R6 ToolNoneAnim —
   every gear!) left the body behind, 40+ studs away. **This is probably the
   ragdoll/gear visual break the request names.** Files:
   `crates/rustudio-physics/*`, `crates/rustudio-player/src/play*.rs`.
2. **Classic Gear tools** (`eda25356`): the tool weld/equip path and avatar
   properties. `rustudio-core/src/assets.rs`, `rustudio-player/src/play_game.rs`.
3. **`Player:Kick()` disconnect flow** (`087832ae`) — the server's kick is a
   message to the player, not a dropped session.
4. **Asset single-delivery fallback when the batch endpoint rate-limits**
   (`583abea2`) — ours hammers 100k+ asset resolutions.
5. **A per-frame op speedups batch** (`41e519a`, `4dec21e`, `a438447`):
   property reads ~4x, FindFirstChild ~4-20x, GetChildren/GetDescendants
   ~2.7x, Enum lookups ~30x; hierarchy events stop making handles when
   nothing listens; the sandbox frame paces at 60 Hz on a deadline.
   These are Luau-host paths, which is where this client spends its 16-25 ms
   `p6_client_lua` per frame.
6. **`replicatesignal`, FireServer queue depth** (`0d79b6a`, `6c36ed5`):
   2048 events / 8 MiB per step instead of 64 — per-frame remote batches that
   reach the server whole.
7. **Touch listeners re-read each step** (`706bdaa`): a stale pose meant no
   touch was ever detected (their CP9 hang).

Not applicable: Team Create, the desktop app, the browser preview, iOS.

## Method

Port one commit at a time onto `dev`, keeping the 0.5.2 call shape where the
live client depends on it (`Live`, `LiveWorld`, `Handover`), and run the
existing tests. Do not attempt a tree merge.

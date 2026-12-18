> **Update:** The Android runtime now has an opt-in luaur live-bytecode path.
> The pinned luaur interpreter executes structurally validated FASTPCALL hints
> through the normal protected-call fallback (not the optimized fast path). The v13/v14 pcall fixture is executed
> against the C++ oracle. Other unsupported opcodes remain rejected; this is
> not complete VM/host parity, Android live verification, or an FPS result.
> The historical investigation below predates this adapter and may describe
> earlier limitations or tests that have since changed.

# luaur integration assessment

> Historical assessment: the current app has a dual-backend facade and pins
> luaur revision `33afd7b2`. The live bytecode path now permits compatible
> authenticated bytecode on luaur; it has not yet been validated in a live
> Android session. Details below describe the older experimental revision.

Checked against `TouseefX/luaur` branch `arena/09aba5f3-luaur`, commit
`cd667b6cf1bce8a03e82dfbaadc555ba804ada04`. This supersedes the earlier
assessment of `3af25ce`, which only accepted bytecode up to version 11.
The production client continues to use its patched mlua/Luau 745 VM.

## What changed

* The new loader accepts bytecode version headers 3–14 (and experimental
  class version 100); its default compiler target is 13 and a flag selects
  version 14. This is a substantial improvement over the earlier revision.
  Older supported bytecode is not inherently incompatible with Roblox, but
  whether the live server negotiates it for this client has not been shown.
* [CI run 47293055585](https://github.com/TouseefX/luaur/actions/runs/47293055585)
  succeeded, including Linux tests and Android aarch64, armv7 and x86_64
  compile checks. Cross-compilation is not an Android device execution test.
* The new v13/v14 loader tests use real Luau 0.746 compiler fixtures, but
  `crates/luaur-vm/tests/bytecode_version.rs` only calls `luau_load`: it does
  **not execute** those fixtures. Loading and executing are separate gates.

## FASTPCALL limitation (conditional, not a demonstrated game blocker)

The current opcode enum and execution dispatch end with `LOP_CMPPROTO`;
`LOP_FASTPCALL` is not implemented. The vendored Luau 745 header puts
`FASTPCALL` immediately after `CMPPROTO`, at opcode 89. Parsing the luaur
upstream compiler's v14 test fixtures using the client's opcode lengths finds
three `FASTPCALL` instructions in `c1_pcall.v14.bc` and one in
`c3_mix.v14.bc`. The equivalent v13 fixtures have none. Luaur's dispatch
transmutes the byte into its Rust enum: opcode 89 is its `LOP__COUNT` sentinel,
not a working protected call. More generally, unsupported out-of-range opcodes
must not reach that unchecked transmute. Merely raising the version bound does
not establish that all v14 programs can execute safely.

The user states that Roblox does not enable the compiler option that emits
`FASTPCALL` for game bytecode. If so, these fixtures do not establish a game-VM
blocker: my earlier characterization as a blanket blocker was too strong. This
is distinct from ordinary `FASTCALL` instructions, which luaur does implement.
The other missing class/private-field instructions are experimental and the
user says they are not being pushed into Roblox. We have not independently
inspected representative production bytecode or established which compiler
flags the live service uses, so the probe doesn't execute bytecode containing
unsupported instructions. A future adapter should reject unsupported opcodes
before execution rather than assuming they can never arrive.

## Client integration gates

* `luaur-rt::Lua::load` takes `AsRef<str>` and `Chunk::set_mode` is a no-op;
  the signed join challenge loads normalized **binary** bytes. The lower-level
  `luaur-vm::functions::luau_load` accepts a byte pointer and length, so binary
  loading is possible through that API, but a safe adapter needs to preserve the
  client's restricted environment, error handling and bytecode validation.
  In this revision `loadsafe.rs::resolve_import_safe` ignores its environment
  argument and `ResolveImport::run` uses the state globals, unlike the vendored
  Luau loader which uses the supplied environment. An isolated regression with
  both host globals and the supplied environment marked safe reproduced this:
  the client v9 fixture returned the host `bit32.bxor` value (123), not the
  supplied environment's correct 4670. The normal client may configure these
  flags differently; this test does not establish whether a production path is
  exposed. It does show that an adapter cannot assume environment isolation
  under all supported modes. Reproduce the intentionally failing regression
  with `python3 tools/luaur-probe/run.py --check-sandbox`.
* The engine uses raw and patched VM APIs extensively, including the `useratom`
  callback in `runtime_routes.rs`, thread security data, interrupts, coroutines,
  yielding and the watchdog. Callback signatures are not all ABI-identical:
  for example, the client's `useratom` is `extern "C-unwind"`, whereas luaur's
  callback record declares `extern "C"`. A superficial crate rename is not an
  adapter. A scratch-only dependency swap in the actual join crate produced 15
  errors, including the binary loader, `add_meta_field`, and table creation.
  After stubbing those join incompatibilities only to continue a type check,
  the engine reported 1,807 errors (many likely cascading). This scratch build
  used a fake pkg-config response for type-checking, did not link audio, and
  omitted required join semantics, so it is not a working client build. Preserve
  the security and sandbox invariants, and compare behavior with the patched
  production VM (`vendor/luau0-src/PATCHES.md`).
* A working in-app VM selector requires both engine implementations and their
  host integrations to exist. It must select the backend when a session is
  created, report which one is active, and not silently fall back to mlua. No
  functional selector is present yet.
* `tools/luaur-probe/run.py` is an isolated, pinned, checksum-verified test
  harness; it does not link luaur into the app or change its VM. It tests the
  client's existing v9 arithmetic fixture through the raw loader using
  **standard globals**, and a simple source-to-Rust callback through luaur-rt.
  These probes passed locally: the fixture returned 4670, and the callback
  returned 42. A further experimental adapter loads that binary as a
  `luaur-rt::Function` via `exec_raw`, passes a minimal environment containing
  `bit32` to the raw loader, and executes the same fixture successfully. Both pinned upstream
  v13 fixtures (built without FASTPCALL) also load and execute under standard
  globals, though we have not checked all of their return values against an
  oracle. This is not the real challenge environment and must not be used with
  server bytes: the raw loader assumes trusted input. `check_opcodes.py` also
  confirmed the conditional v14 opcode limitation without executing it. These
  are not live challenge or engine integration tests.
* Before a production switch, execute real v13 and v14 fixtures (including
  `FASTPCALL`) against the C++ 745 oracle, run challenge sandbox and malformed
  input tests, port the patched engine hooks, run client/live regressions and
  Android builds, then test on a device. Measure the same scripts and host
  callbacks on the same device; standalone VM benchmarks do not establish an
  end-to-end FPS improvement.

The join crate now has a pinned, opt-in `experimental-luaur` dependency and an
isolated loader adapter; the live join and game runtime still use mlua. The
adapter runs the existing normalizer, rejects unsupported instructions and
vector-double constants, creates a fresh VM, and turns off safeenv import
caching on both globals and the supplied environment. It accepts trusted input
only: these checks are not authentication or full verification. Two further
host prototypes cover userdata type metadata and inheritance of thread identity;
unit tests verify a typed userdata's fields/method and a coroutine inheriting
thread data. The thread hook intentionally does not handle destruction cleanup,
and neither prototype installs the game's real runtime APIs. The real challenge
and game environments, runtime callbacks, watchdogs, and app selector still need
porting. On the local Linux host the adapter and host-prototype tests pass; the
normal join crate also passed `cargo check` without the feature. The targeted
adapter tests can be rerun with
`python3 tools/local-cargo.py test -p rustudio-join --features experimental-luaur --lib luaur_experimental::tests`.
These are host tests, not an Android build or device run.

The standalone raw probe can be recreated with
`python3 tools/bootstrap-local-rust.py` followed by
`python3 tools/luaur-probe/run.py`; see the setup documentation for the local
compiler and verified crate-source limitations.

## Further host work (experimental, not the game VM)

The experimental engine module now installs a native luaur `Vector3` type,
with component reads, common vector methods and protected metatable. An
isolated test compiles a fixture with the existing mlua compiler settings,
normalizes its binary, and executes it against that luaur binding. The port is
not a complete `Vector3` parity implementation: error text/stack details and
`FromNormalId`/`FromAxis` are examples still missing. `luaur_host` now also has
identity encoding/restoration and a safepoint execution-budget prototype; tests
cover nested coroutines, a sample guarded callback, VM isolation and a timed
loop. The sample guard is **not** the engine's real capability enforcement, and
safepoint interrupts are **not** its cross-thread watchdog. Thread destruction
cleanup is still absent. None of these adapters is installed in the game's
runtime. Do not run untrusted replicated scripts in this VM.

To see the isolated host execute (after the documented bootstrap):

```
python3 tools/local-cargo.py run -p rustudio-join --example luaur_vector3_demo --features experimental-luaur
```

The example prints `typeof=Vector3, magnitude=5, dot=0, cross=(8, -6, 0)`.
This is a small host demonstration, **not** an Android app option, live game,
or working luaur backend. A diagnostic scratch swap of the actual game engine
still produced 1,807 errors, including missing ffi APIs, userdata traits and
object APIs; many are cascading and the scratch swap is not a game build.

## Construct and optimized protected-call follow-up

A Luau 0.746 (`12a6ba75883272c79b66b59815efef4c574196f6`)
`luau-compile -O1 --fflags=DebugLuauUserDefinedClasses=true` probe of
`local function f(t) return t.a end; return f { a = 42, b = "test" }`
emits both `CONSTRUCT` and `FINCONSTRUCT`, despite defining no class; its
bytecode version is 100. This does not establish whether Roblox currently
sends such bytecode. Android rejects version 100 explicitly rather than
running instructions it cannot validate.

`CONSTRUCT` clones a table template from a typed feedback slot when the
callee is not a class; class values additionally require class-specific
matching and object creation. `FINCONSTRUCT` falls through to CALL for a
non-object, but can skip it for constructed objects. Accepting either opcode
requires validated feedback-slot references, correct loader and interpreter
semantics, and tests; replacing them with NOPs is not correct.

The pinned luaur `FASTPCALL` implementation currently selects only Luau's
normal-call fallback. The optimized path additionally needs cached builtin
closures kept alive by GC, synthetic protected call frames, error handlers,
and continuation/unwind handling for returns, errors and yields. Merely
turning on `LuauCompileFastpcall` does not implement that runtime path. Do not
advertise it as optimized until those parts and native-code fallback are
implemented and tested.

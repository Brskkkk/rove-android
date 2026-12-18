//! Manual baseline for the same precompiled v14 FASTPCALL fixture on each VM.
//! Run: cargo test -p rustudio-vm --test fastpcall_bench -- --ignored --nocapture
//! This includes protected-call successes, errors, xpcall and coroutine yields;
//! it measures host calls and the entire fixture, not just opcode dispatch.
//! It is not an Android frame-rate or optimized-FASTPCALL measurement.

use std::time::Instant;
use rustudio_vm::{Backend, ChunkMode, Function, Lua};

#[test]
#[ignore = "manual timing experiment; not a performance regression gate"]
fn protected_call_fixture_baseline() {
    const ITERATIONS: usize = 10_000;
    let bytes = include_bytes!("fixtures/fastpcall_semantics.v14.bc");
    for backend in [Backend::Mlua, Backend::Luaur] {
        let lua = Lua::new_with_backend(backend);
        let f: Function = lua.load(&bytes[..]).set_mode(ChunkMode::Binary)
            .set_name("=fastpcall_benchmark").into_function().unwrap();
        for _ in 0..100 {
            let result: String = f.call(()).unwrap();
            assert_eq!(result, "fastpcall-ok");
        }
        let start = Instant::now();
        for _ in 0..ITERATIONS {
            let result: String = f.call(()).unwrap();
            assert_eq!(result, "fastpcall-ok");
        }
        let elapsed = start.elapsed();
        eprintln!("{backend:?}: {ITERATIONS} fixture runs in {elapsed:?} ({:.0} ns/run)",
            elapsed.as_nanos() as f64 / ITERATIONS as f64);
    }
}
